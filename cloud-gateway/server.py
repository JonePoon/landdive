#!/usr/bin/env python3
"""Landdive Cloud 托管智能路由网关（纯 Python 3.12 标准库实现）."""

from __future__ import annotations

import argparse
import collections
import datetime
import http.server
import json
import os
import pathlib
import sys
import threading
import time
import urllib.error
import urllib.request
from typing import Any

VERSION = "0.16.0"
ROUTES = [
    "GET /healthz",
    "GET /v1/models",
    "GET /v1/account/usage",
    "POST /v1/chat/completions",
]


def _utc_now_iso() -> str:
    return datetime.datetime.now(datetime.timezone.utc).isoformat()


def _current_month_prefix() -> str:
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m")


def has_image_content(messages: Any) -> bool:
    """检测 OpenAI chat messages 中是否包含 image_url 视觉内容."""
    if not isinstance(messages, list):
        return False
    for msg in messages:
        if not isinstance(msg, dict):
            continue
        content = msg.get("content")
        if isinstance(content, list):
            for part in content:
                if not isinstance(part, dict):
                    continue
                if part.get("type") == "image_url" or "image_url" in part:
                    return True
    return False


def extract_usage(payload: Any) -> tuple[int, int]:
    """从 OpenAI 兼容响应体中提取 (input_tokens, output_tokens)."""
    if not isinstance(payload, dict):
        return 0, 0
    usage = payload.get("usage")
    if not isinstance(usage, dict):
        return 0, 0
    in_tok = usage.get("prompt_tokens", usage.get("input_tokens", 0))
    out_tok = usage.get("completion_tokens", usage.get("output_tokens", 0))
    try:
        return max(0, int(in_tok or 0)), max(0, int(out_tok or 0))
    except (TypeError, ValueError):
        return 0, 0


def calculate_cost_usd(
    upstream_cfg: dict[str, Any], input_tokens: int, output_tokens: int
) -> float:
    in_price = float(upstream_cfg.get("input_price_per_1m_usd", 0.0))
    out_price = float(upstream_cfg.get("output_price_per_1m_usd", 0.0))
    return (input_tokens * in_price + output_tokens * out_price) / 1_000_000.0


class GatewayState:
    """线程安全的网关配置、限流窗口与账单状态."""

    def __init__(self, config: dict[str, Any]) -> None:
        self.config = config
        self.lock = threading.RLock()
        self.upstreams: dict[str, dict[str, Any]] = config.get("upstreams", {})
        self.routing: dict[str, Any] = config.get("routing", {})
        self.timeout_sec: float = float(config.get("request_timeout_sec", 120))
        self.usage_log_path = pathlib.Path(
            config.get("usage_log_path", "usage.jsonl")
        )

        self.users_by_token: dict[str, dict[str, Any]] = {}
        self.usage_by_user: dict[str, dict[str, Any]] = {}
        self.rpm_windows: dict[str, collections.deque[float]] = {}

        for user in config.get("users", []):
            token = user["token"]
            uid = user["id"]
            self.users_by_token[token] = user
            self.usage_by_user[uid] = {
                "input_tokens": 0,
                "output_tokens": 0,
                "spent_usd": 0.0,
                "requests": 0,
            }
            self.rpm_windows[uid] = collections.deque()

        self._load_existing_usage()

    def _load_existing_usage(self) -> None:
        """重启时从 usage.jsonl 恢复当月已消耗额度."""
        if not self.usage_log_path.exists():
            return
        month_prefix = _current_month_prefix()
        try:
            with self.usage_log_path.open("r", encoding="utf-8") as fh:
                for line in fh:
                    line = line.strip()
                    if not line:
                        continue
                    try:
                        rec = json.loads(line)
                    except json.JSONDecodeError:
                        continue
                    if not str(rec.get("ts", "")).startswith(month_prefix):
                        continue
                    uid = rec.get("user_id")
                    if uid in self.usage_by_user:
                        st = self.usage_by_user[uid]
                        st["input_tokens"] += int(rec.get("input_tokens", 0))
                        st["output_tokens"] += int(rec.get("output_tokens", 0))
                        st["spent_usd"] += float(rec.get("cost_usd", 0.0))
                        st["requests"] += 1
        except OSError:
            pass

    def authenticate(self, auth_header: str | None) -> dict[str, Any] | None:
        if not auth_header:
            return None
        parts = auth_header.strip().split(" ", 1)
        if len(parts) != 2 or parts[0].lower() != "bearer":
            return None
        return self.users_by_token.get(parts[1].strip())

    def check_limits(self, user: dict[str, Any]) -> tuple[bool, str | None]:
        """校验滑动窗口 RPM 限流与月度预算熔断."""
        uid = user["id"]
        rpm_limit = int(user.get("rpm_limit", 60))
        budget = float(user.get("monthly_budget_usd", 0.0))
        now = time.monotonic()

        with self.lock:
            usage = self.usage_by_user[uid]
            if budget >= 0 and usage["spent_usd"] >= budget:
                return (
                    False,
                    f"Monthly budget exceeded ({usage['spent_usd']:.6f}/{budget:.6f} USD)",
                )

            window = self.rpm_windows[uid]
            cutoff = now - 60.0
            while window and window[0] < cutoff:
                window.popleft()
            if rpm_limit > 0 and len(window) >= rpm_limit:
                return False, f"Rate limit exceeded ({rpm_limit} RPM)"

            window.append(now)
            return True, None

    def get_user_usage(self, user: dict[str, Any]) -> dict[str, Any]:
        uid = user["id"]
        budget = float(user.get("monthly_budget_usd", 0.0))
        with self.lock:
            st = self.usage_by_user[uid]
            spent = round(st["spent_usd"], 8)
            remaining = round(max(0.0, budget - spent), 8)
            return {
                "user_id": uid,
                "tier": user.get("tier", "free"),
                "input_tokens": st["input_tokens"],
                "output_tokens": st["output_tokens"],
                "requests": st["requests"],
                "spent_usd": spent,
                "monthly_budget_usd": budget,
                "remaining_usd": remaining,
                "rpm_limit": int(user.get("rpm_limit", 60)),
            }

    def record_usage(
        self,
        user: dict[str, Any],
        upstream_name: str,
        model: str,
        input_tokens: int,
        output_tokens: int,
        cost_usd: float,
        fallback_used: bool,
        stream: bool,
    ) -> None:
        uid = user["id"]
        record = {
            "ts": _utc_now_iso(),
            "user_id": uid,
            "tier": user.get("tier", "free"),
            "upstream": upstream_name,
            "model": model,
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "cost_usd": round(cost_usd, 8),
            "fallback_used": fallback_used,
            "stream": stream,
        }
        with self.lock:
            st = self.usage_by_user[uid]
            st["input_tokens"] += input_tokens
            st["output_tokens"] += output_tokens
            st["spent_usd"] += cost_usd
            st["requests"] += 1

            try:
                if self.usage_log_path.parent:
                    self.usage_log_path.parent.mkdir(parents=True, exist_ok=True)
                with self.usage_log_path.open("a", encoding="utf-8") as fh:
                    fh.write(json.dumps(record, ensure_ascii=False) + "\n")
            except OSError:
                pass

    def list_models(self) -> list[dict[str, Any]]:
        now_ts = int(time.time())
        model_ids: list[str] = ["landdive-auto", "landdive-fast", "landdive-pro"]
        aliases = self.routing.get("aliases", {})
        for alias in aliases:
            if alias not in model_ids:
                model_ids.append(alias)
        for up_cfg in self.upstreams.values():
            m = up_cfg.get("model")
            if m and m not in model_ids:
                model_ids.append(m)
        return [
            {
                "id": mid,
                "object": "model",
                "created": now_ts,
                "owned_by": "landdive-cloud",
            }
            for mid in model_ids
        ]

    def resolve_route(
        self, requested_model: str, messages: Any
    ) -> tuple[str, dict[str, Any], str]:
        """根据请求模型与消息内容解析 (upstream_name, upstream_cfg, target_model)."""
        aliases = self.routing.get("aliases", {})

        if requested_model == "landdive-auto":
            if has_image_content(messages):
                up_name = self.routing.get("auto_vision_upstream")
            else:
                up_name = self.routing.get("auto_text_upstream")
            up_cfg = self.upstreams[up_name]
            return up_name, up_cfg, up_cfg["model"]

        if requested_model in aliases:
            up_name = aliases[requested_model]
            up_cfg = self.upstreams[up_name]
            return up_name, up_cfg, up_cfg["model"]

        if requested_model in self.upstreams:
            up_cfg = self.upstreams[requested_model]
            return requested_model, up_cfg, up_cfg["model"]

        # 自定义模型名直通默认上游
        up_name = self.routing.get("default_upstream") or next(iter(self.upstreams))
        up_cfg = self.upstreams[up_name]
        return up_name, up_cfg, requested_model


class GatewayHTTPServer(http.server.ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(
        self,
        server_address: tuple[str, int],
        state: GatewayState,
        handler_cls: type[http.server.BaseHTTPRequestHandler],
    ) -> None:
        self.state = state
        super().__init__(server_address, handler_cls)


class GatewayHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
        if os.environ.get("LANDDIVE_GATEWAY_QUIET") == "1":
            return
        super().log_message(format, *args)

    @property
    def state(self) -> GatewayState:
        return self.server.state  # type: ignore[attr-defined]

    def _send_json(
        self,
        status: int,
        payload: dict[str, Any],
        extra_headers: dict[str, str] | None = None,
    ) -> None:
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        if extra_headers:
            for k, v in extra_headers.items():
                self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)

    def _send_error_json(self, status: int, message: str, err_type: str) -> None:
        self._send_json(
            status,
            {
                "error": {
                    "message": message,
                    "type": err_type,
                    "code": status,
                }
            },
        )

    def _require_auth(self) -> dict[str, Any] | None:
        user = self.state.authenticate(self.headers.get("Authorization"))
        if user is None:
            self._send_error_json(
                401, "Invalid or missing Bearer token", "authentication_error"
            )
            return None
        return user

    def do_GET(self) -> None:
        path = self.path.split("?", 1)[0]
        if path == "/healthz":
            self._send_json(
                200,
                {
                    "status": "ok",
                    "version": VERSION,
                    "routes": ROUTES,
                },
            )
            return

        if path == "/v1/models":
            self._send_json(
                200,
                {
                    "object": "list",
                    "data": self.state.list_models(),
                },
            )
            return

        if path == "/v1/account/usage":
            user = self._require_auth()
            if user is None:
                return
            self._send_json(200, self.state.get_user_usage(user))
            return

        self._send_error_json(404, f"Route not found: {path}", "not_found_error")

    def do_POST(self) -> None:
        path = self.path.split("?", 1)[0]
        if path != "/v1/chat/completions":
            self._send_error_json(404, f"Route not found: {path}", "not_found_error")
            return

        user = self._require_auth()
        if user is None:
            return

        allowed, reason = self.state.check_limits(user)
        if not allowed:
            self._send_error_json(429, reason or "Too many requests", "rate_limit_error")
            return

        try:
            content_len = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            self._send_error_json(400, "Invalid Content-Length", "invalid_request_error")
            return

        raw_body = self.rfile.read(content_len) if content_len > 0 else b"{}"
        try:
            req_data = json.loads(raw_body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            self._send_error_json(400, f"Invalid JSON body: {exc}", "invalid_request_error")
            return

        if not isinstance(req_data, dict):
            self._send_error_json(400, "JSON body must be an object", "invalid_request_error")
            return

        requested_model = str(req_data.get("model") or "landdive-auto")
        messages = req_data.get("messages", [])
        is_stream = bool(req_data.get("stream", False))

        try:
            up_name, up_cfg, target_model = self.state.resolve_route(
                requested_model, messages
            )
        except KeyError as exc:
            self._send_error_json(
                500, f"Misconfigured upstream route: {exc}", "gateway_config_error"
            )
            return

        self._forward_with_fallback(
            user=user,
            req_data=req_data,
            primary_name=up_name,
            primary_cfg=up_cfg,
            primary_model=target_model,
            is_stream=is_stream,
        )

    def _open_upstream(
        self, up_cfg: dict[str, Any], payload: dict[str, Any]
    ) -> Any:
        url = up_cfg["base_url"].rstrip("/") + "/chat/completions"
        data = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        headers = {
            "Content-Type": "application/json",
            "Accept": "text/event-stream" if payload.get("stream") else "application/json",
        }
        api_key = up_cfg.get("api_key")
        if api_key:
            headers["Authorization"] = f"Bearer {api_key}"

        req = urllib.request.Request(url, data=data, headers=headers, method="POST")
        return urllib.request.urlopen(req, timeout=self.state.timeout_sec)

    def _forward_with_fallback(
        self,
        user: dict[str, Any],
        req_data: dict[str, Any],
        primary_name: str,
        primary_cfg: dict[str, Any],
        primary_model: str,
        is_stream: bool,
    ) -> None:
        fallback_name = self.state.routing.get("fallback_upstream")
        attempts: list[tuple[str, dict[str, Any], str, bool]] = [
            (primary_name, primary_cfg, primary_model, False)
        ]
        if (
            fallback_name
            and fallback_name != primary_name
            and fallback_name in self.state.upstreams
        ):
            fb_cfg = self.state.upstreams[fallback_name]
            attempts.append((fallback_name, fb_cfg, fb_cfg["model"], True))

        last_err_status = 502
        last_err_body = b""

        for idx, (up_name, up_cfg, target_model, is_fallback) in enumerate(attempts):
            forward_payload = dict(req_data)
            forward_payload["model"] = target_model
            has_next = idx + 1 < len(attempts)

            try:
                resp = self._open_upstream(up_cfg, forward_payload)
            except urllib.error.HTTPError as exc:
                err_body = exc.read()
                if exc.code >= 500 and has_next:
                    last_err_status = exc.code
                    last_err_body = err_body
                    continue
                # 4xx 或无兜底的 5xx 直接透传给客户端
                self.send_response(exc.code)
                self.send_header(
                    "Content-Type",
                    exc.headers.get("Content-Type", "application/json; charset=utf-8"),
                )
                self.send_header("Content-Length", str(len(err_body)))
                self.send_header("X-Landdive-Upstream", up_name)
                self.send_header("X-Landdive-Fallback", "true" if is_fallback else "false")
                self.end_headers()
                self.wfile.write(err_body)
                return
            except (urllib.error.URLError, TimeoutError, OSError) as exc:
                if has_next:
                    last_err_status = 502
                    last_err_body = str(exc).encode("utf-8")
                    continue
                self._send_error_json(
                    502, f"Upstream connection failed: {exc}", "upstream_error"
                )
                return

            with resp:
                if is_stream:
                    self._relay_sse(resp, user, up_name, up_cfg, target_model, is_fallback)
                else:
                    self._relay_json(resp, user, up_name, up_cfg, target_model, is_fallback)
                return

        self._send_error_json(
            last_err_status,
            f"All upstreams failed: {last_err_body.decode('utf-8', errors='replace')}",
            "upstream_error",
        )

    def _relay_json(
        self,
        resp: Any,
        user: dict[str, Any],
        up_name: str,
        up_cfg: dict[str, Any],
        target_model: str,
        is_fallback: bool,
    ) -> None:
        raw = resp.read()
        in_tok, out_tok = 0, 0
        try:
            parsed = json.loads(raw.decode("utf-8"))
            in_tok, out_tok = extract_usage(parsed)
        except (UnicodeDecodeError, json.JSONDecodeError):
            pass

        cost = calculate_cost_usd(up_cfg, in_tok, out_tok)
        self.state.record_usage(
            user=user,
            upstream_name=up_name,
            model=target_model,
            input_tokens=in_tok,
            output_tokens=out_tok,
            cost_usd=cost,
            fallback_used=is_fallback,
            stream=False,
        )

        self.send_response(resp.status)
        self.send_header(
            "Content-Type",
            resp.headers.get("Content-Type", "application/json; charset=utf-8"),
        )
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("X-Landdive-Upstream", up_name)
        self.send_header("X-Landdive-Model", target_model)
        self.send_header("X-Landdive-Fallback", "true" if is_fallback else "false")
        self.end_headers()
        self.wfile.write(raw)

    def _relay_sse(
        self,
        resp: Any,
        user: dict[str, Any],
        up_name: str,
        up_cfg: dict[str, Any],
        target_model: str,
        is_fallback: bool,
    ) -> None:
        self.send_response(resp.status)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.send_header("X-Landdive-Upstream", up_name)
        self.send_header("X-Landdive-Model", target_model)
        self.send_header("X-Landdive-Fallback", "true" if is_fallback else "false")
        self.end_headers()

        in_tok, out_tok = 0, 0
        try:
            while True:
                line = resp.readline()
                if not line:
                    break
                self.wfile.write(line)
                self.wfile.flush()

                text = line.decode("utf-8", errors="ignore").strip()
                if text.startswith("data:"):
                    data_str = text[5:].strip()
                    if data_str and data_str != "[DONE]":
                        try:
                            chunk = json.loads(data_str)
                            c_in, c_out = extract_usage(chunk)
                            if c_in or c_out:
                                in_tok, out_tok = c_in, c_out
                        except json.JSONDecodeError:
                            pass
        except (BrokenPipeError, ConnectionResetError):
            pass
        finally:
            self.close_connection = True
            cost = calculate_cost_usd(up_cfg, in_tok, out_tok)
            self.state.record_usage(
                user=user,
                upstream_name=up_name,
                model=target_model,
                input_tokens=in_tok,
                output_tokens=out_tok,
                cost_usd=cost,
                fallback_used=is_fallback,
                stream=True,
            )


def load_config(config_path: str | None) -> dict[str, Any]:
    candidates: list[pathlib.Path] = []
    if config_path:
        candidates.append(pathlib.Path(config_path))
    else:
        here = pathlib.Path(__file__).resolve().parent
        candidates.extend(
            [
                here / "config.json",
                here / "config.example.json",
            ]
        )
    for path in candidates:
        if path.exists():
            with path.open("r", encoding="utf-8") as fh:
                return json.load(fh)
    raise FileNotFoundError(
        f"No gateway config found in: {[str(p) for p in candidates]}"
    )


def create_server(
    config: dict[str, Any],
    host: str | None = None,
    port: int | None = None,
) -> GatewayHTTPServer:
    bind_host = host if host is not None else str(config.get("host", "0.0.0.0"))
    bind_port = port if port is not None else int(config.get("port", 8787))
    state = GatewayState(config)
    return GatewayHTTPServer((bind_host, bind_port), state, GatewayHandler)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Landdive Cloud Managed Smart Routing Gateway"
    )
    parser.add_argument("--config", "-c", default=None, help="Path to config.json")
    parser.add_argument("--host", default=None, help="Override listen host")
    parser.add_argument("--port", type=int, default=None, help="Override listen port")
    args = parser.parse_args(argv)

    config = load_config(args.config)
    server = create_server(config, host=args.host, port=args.port)
    addr, port = server.server_address
    print(f"Landdive Cloud Gateway v{VERSION} listening on http://{addr}:{port}")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        print("\nShutting down Landdive Cloud Gateway...")
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())

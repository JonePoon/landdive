#!/usr/bin/env python3
"""Landdive Cloud 托管智能路由网关单元测试."""

from __future__ import annotations

import http.server
import json
import os
import pathlib
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
from typing import Any

# 允许直接通过 python -m unittest cloud-gateway/test_gateway.py 运行
GATEWAY_DIR = pathlib.Path(__file__).resolve().parent
if str(GATEWAY_DIR) not in sys.path:
    sys.path.insert(0, str(GATEWAY_DIR))

import server as gw  # noqa: E402


class MockUpstreamServer(http.server.ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(self, name: str, fail_500: bool = False) -> None:
        self.upstream_name = name
        self.fail_500 = fail_500
        self.received_requests: list[dict[str, Any]] = []
        super().__init__(("127.0.0.1", 0), MockUpstreamHandler)


class MockUpstreamHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
        return

    def do_POST(self) -> None:
        srv: MockUpstreamServer = self.server  # type: ignore[assignment]
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length).decode("utf-8"))
        srv.received_requests.append(body)

        if srv.fail_500:
            err = json.dumps({"error": {"message": "upstream boom"}}).encode("utf-8")
            self.send_response(500)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(err)))
            self.end_headers()
            self.wfile.write(err)
            return

        if body.get("stream"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.send_header("Connection", "close")
            self.end_headers()
            chunks = [
                {
                    "id": "chatcmpl-stream-1",
                    "object": "chat.completion.chunk",
                    "model": body["model"],
                    "choices": [{"index": 0, "delta": {"content": "hello "}}],
                },
                {
                    "id": "chatcmpl-stream-1",
                    "object": "chat.completion.chunk",
                    "model": body["model"],
                    "choices": [{"index": 0, "delta": {"content": "landdive"}}],
                },
                {
                    "id": "chatcmpl-stream-1",
                    "object": "chat.completion.chunk",
                    "model": body["model"],
                    "choices": [],
                    "usage": {"prompt_tokens": 100, "completion_tokens": 50},
                },
            ]
            for ch in chunks:
                line = f"data: {json.dumps(ch)}\n\n".encode("utf-8")
                self.wfile.write(line)
                self.wfile.flush()
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
            self.close_connection = True
            return

        resp_payload = {
            "id": f"chatcmpl-{srv.upstream_name}",
            "object": "chat.completion",
            "model": body["model"],
            "choices": [
                {
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": f"ok from {srv.upstream_name}:{body['model']}",
                    },
                    "finish_reason": "stop",
                }
            ],
            "usage": {"prompt_tokens": 1000, "completion_tokens": 500},
        }
        raw = json.dumps(resp_payload).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


class CloudGatewayTest(unittest.TestCase):
    def setUp(self) -> None:
        os.environ["LANDDIVE_GATEWAY_QUIET"] = "1"
        self.tmpdir = tempfile.TemporaryDirectory()
        self.usage_log = pathlib.Path(self.tmpdir.name) / "usage.jsonl"

        self.vision_up = MockUpstreamServer("vision_primary")
        self.text_up = MockUpstreamServer("text_fast")
        self.flaky_up = MockUpstreamServer("flaky_primary", fail_500=True)
        self.fallback_up = MockUpstreamServer("fallback")

        self.threads: list[threading.Thread] = []
        for srv in (self.vision_up, self.text_up, self.flaky_up, self.fallback_up):
            t = threading.Thread(target=srv.serve_forever, daemon=True)
            t.start()
            self.threads.append(t)

        config = {
            "host": "127.0.0.1",
            "port": 0,
            "usage_log_path": str(self.usage_log),
            "request_timeout_sec": 10,
            "upstreams": {
                "vision_primary": {
                    "base_url": f"http://127.0.0.1:{self.vision_up.server_address[1]}/v1",
                    "api_key": "k-vision",
                    "model": "qwen-vl-max",
                    "input_price_per_1m_usd": 2.0,
                    "output_price_per_1m_usd": 6.0,
                },
                "text_fast": {
                    "base_url": f"http://127.0.0.1:{self.text_up.server_address[1]}/v1",
                    "api_key": "k-text",
                    "model": "deepseek-chat",
                    "input_price_per_1m_usd": 1.0,
                    "output_price_per_1m_usd": 2.0,
                },
                "flaky_primary": {
                    "base_url": f"http://127.0.0.1:{self.flaky_up.server_address[1]}/v1",
                    "api_key": "k-flaky",
                    "model": "flaky-model",
                    "input_price_per_1m_usd": 1.0,
                    "output_price_per_1m_usd": 1.0,
                },
                "fallback": {
                    "base_url": f"http://127.0.0.1:{self.fallback_up.server_address[1]}/v1",
                    "api_key": "k-fallback",
                    "model": "gpt-4o-mini",
                    "input_price_per_1m_usd": 0.5,
                    "output_price_per_1m_usd": 1.0,
                },
            },
            "routing": {
                "auto_vision_upstream": "vision_primary",
                "auto_text_upstream": "text_fast",
                "fallback_upstream": "fallback",
                "default_upstream": "text_fast",
                "aliases": {
                    "landdive-fast": "text_fast",
                    "landdive-pro": "flaky_primary",
                },
            },
            "users": [
                {
                    "id": "user-pro",
                    "token": "tok-pro",
                    "tier": "pro",
                    "monthly_budget_usd": 10.0,
                    "rpm_limit": 60,
                },
                {
                    "id": "user-tiny-budget",
                    "token": "tok-tiny",
                    "tier": "free",
                    "monthly_budget_usd": 0.001,
                    "rpm_limit": 60,
                },
                {
                    "id": "user-low-rpm",
                    "token": "tok-rpm",
                    "tier": "free",
                    "monthly_budget_usd": 10.0,
                    "rpm_limit": 1,
                },
            ],
        }

        self.gateway = gw.create_server(config, host="127.0.0.1", port=0)
        self.base_url = f"http://127.0.0.1:{self.gateway.server_address[1]}"
        t_gw = threading.Thread(target=self.gateway.serve_forever, daemon=True)
        t_gw.start()
        self.threads.append(t_gw)

    def tearDown(self) -> None:
        for srv in (
            self.gateway,
            self.vision_up,
            self.text_up,
            self.flaky_up,
            self.fallback_up,
        ):
            srv.shutdown()
            srv.server_close()
        self.tmpdir.cleanup()

    def _request(
        self,
        method: str,
        path: str,
        body: dict[str, Any] | None = None,
        token: str | None = None,
    ) -> tuple[int, dict[str, str], bytes]:
        headers: dict[str, str] = {}
        data = None
        if token is not None:
            headers["Authorization"] = f"Bearer {token}"
        if body is not None:
            headers["Content-Type"] = "application/json"
            data = json.dumps(body).encode("utf-8")
        req = urllib.request.Request(
            self.base_url + path, data=data, headers=headers, method=method
        )
        try:
            with urllib.request.urlopen(req, timeout=5) as resp:
                return resp.status, dict(resp.headers.items()), resp.read()
        except urllib.error.HTTPError as exc:
            return exc.code, dict(exc.headers.items()), exc.read()

    def test_healthz(self) -> None:
        status, _, raw = self._request("GET", "/healthz")
        self.assertEqual(status, 200)
        data = json.loads(raw.decode("utf-8"))
        self.assertEqual(data["status"], "ok")
        self.assertEqual(data["version"], "0.16.0")
        self.assertIn("POST /v1/chat/completions", data["routes"])

    def test_models_list(self) -> None:
        status, _, raw = self._request("GET", "/v1/models")
        self.assertEqual(status, 200)
        data = json.loads(raw.decode("utf-8"))
        ids = {m["id"] for m in data["data"]}
        self.assertTrue({"landdive-auto", "landdive-fast", "landdive-pro"}.issubset(ids))

    def test_unauthorized_401(self) -> None:
        status, _, _ = self._request("GET", "/v1/account/usage")
        self.assertEqual(status, 401)
        status2, _, _ = self._request(
            "POST",
            "/v1/chat/completions",
            body={"model": "landdive-auto", "messages": [{"role": "user", "content": "hi"}]},
            token="wrong-token",
        )
        self.assertEqual(status2, 401)

    def test_smart_routing_text_and_vision(self) -> None:
        # 纯文本请求 → text_fast
        status, headers, raw = self._request(
            "POST",
            "/v1/chat/completions",
            body={
                "model": "landdive-auto",
                "messages": [{"role": "user", "content": "hello text"}],
            },
            token="tok-pro",
        )
        self.assertEqual(status, 200)
        self.assertEqual(headers.get("X-Landdive-Upstream"), "text_fast")
        self.assertEqual(json.loads(raw)["model"], "deepseek-chat")

        # 含 image_url 的视觉请求 → vision_primary
        status_v, headers_v, raw_v = self._request(
            "POST",
            "/v1/chat/completions",
            body={
                "model": "landdive-auto",
                "messages": [
                    {
                        "role": "user",
                        "content": [
                            {"type": "text", "text": "describe image"},
                            {
                                "type": "image_url",
                                "image_url": {"url": "data:image/png;base64,AAAA"},
                            },
                        ],
                    }
                ],
            },
            token="tok-pro",
        )
        self.assertEqual(status_v, 200)
        self.assertEqual(headers_v.get("X-Landdive-Upstream"), "vision_primary")
        self.assertEqual(json.loads(raw_v)["model"], "qwen-vl-max")

    def test_sse_streaming_and_usage_billing(self) -> None:
        status, headers, raw = self._request(
            "POST",
            "/v1/chat/completions",
            body={
                "model": "landdive-auto",
                "stream": True,
                "messages": [{"role": "user", "content": "stream me"}],
            },
            token="tok-pro",
        )
        self.assertEqual(status, 200)
        self.assertIn("text/event-stream", headers.get("Content-Type", ""))
        text = raw.decode("utf-8")
        self.assertIn("hello ", text)
        self.assertIn("landdive", text)
        self.assertIn("data: [DONE]", text)

        # 检查 /v1/account/usage 扣费与 usage.jsonl 账单
        u_status, _, u_raw = self._request("GET", "/v1/account/usage", token="tok-pro")
        self.assertEqual(u_status, 200)
        usage = json.loads(u_raw.decode("utf-8"))
        self.assertEqual(usage["tier"], "pro")
        self.assertEqual(usage["input_tokens"], 100)
        self.assertEqual(usage["output_tokens"], 50)
        self.assertGreater(usage["spent_usd"], 0.0)
        self.assertLess(usage["remaining_usd"], usage["monthly_budget_usd"])

        lines = self.usage_log.read_text(encoding="utf-8").strip().splitlines()
        self.assertEqual(len(lines), 1)
        rec = json.loads(lines[0])
        self.assertTrue(rec["stream"])
        self.assertEqual(rec["user_id"], "user-pro")

    def test_fallback_on_upstream_500(self) -> None:
        status, headers, raw = self._request(
            "POST",
            "/v1/chat/completions",
            body={
                "model": "landdive-pro",
                "messages": [{"role": "user", "content": "trigger 500"}],
            },
            token="tok-pro",
        )
        self.assertEqual(status, 200)
        self.assertEqual(headers.get("X-Landdive-Upstream"), "fallback")
        self.assertEqual(headers.get("X-Landdive-Fallback"), "true")
        self.assertEqual(json.loads(raw)["model"], "gpt-4o-mini")
        self.assertEqual(len(self.flaky_up.received_requests), 1)
        self.assertEqual(len(self.fallback_up.received_requests), 1)

    def test_budget_exceeded_429(self) -> None:
        # 第一次请求消耗 1000 in + 500 out @ text_fast = 0.002 USD > 0.001 USD 预算
        status1, _, _ = self._request(
            "POST",
            "/v1/chat/completions",
            body={
                "model": "landdive-auto",
                "messages": [{"role": "user", "content": "first"}],
            },
            token="tok-tiny",
        )
        self.assertEqual(status1, 200)

        # 第二次请求触发月度预算熔断 429
        status2, _, raw2 = self._request(
            "POST",
            "/v1/chat/completions",
            body={
                "model": "landdive-auto",
                "messages": [{"role": "user", "content": "second"}],
            },
            token="tok-tiny",
        )
        self.assertEqual(status2, 429)
        self.assertIn("Monthly budget exceeded", raw2.decode("utf-8"))

    def test_rpm_limit_429(self) -> None:
        status1, _, _ = self._request(
            "POST",
            "/v1/chat/completions",
            body={
                "model": "landdive-auto",
                "messages": [{"role": "user", "content": "req 1"}],
            },
            token="tok-rpm",
        )
        self.assertEqual(status1, 200)

        status2, _, raw2 = self._request(
            "POST",
            "/v1/chat/completions",
            body={
                "model": "landdive-auto",
                "messages": [{"role": "user", "content": "req 2"}],
            },
            token="tok-rpm",
        )
        self.assertEqual(status2, 429)
        self.assertIn("Rate limit exceeded", raw2.decode("utf-8"))


if __name__ == "__main__":
    unittest.main()

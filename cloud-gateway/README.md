# Landdive Cloud Managed Smart Routing Gateway

纯 Python 3.12 标准库实现的 Landdive Cloud 商业托管聚合网关原型，零第三方依赖，直接适配 Landdive 客户端首位预设 `landdive-cloud`（`model = "landdive-auto"`、`LANDDIVE_CLOUD_TOKEN`）。

## 目录结构

```text
cloud-gateway/
├── server.py            # 网关主程序（ThreadingHTTPServer + urllib.request）
├── config.example.json  # 上游、路由规则与用户额度配置模板
├── test_gateway.py      # 完整单元测试（Mock 上游 + 全链路验收）
└── README.md            # 使用与部署说明
```

## 快速启动

```bash
cp cloud-gateway/config.example.json cloud-gateway/config.json
# 编辑 cloud-gateway/config.json 填入上游 API Key 与用户 Token
python cloud-gateway/server.py --config cloud-gateway/config.json --port 8787
```

## HTTP 接口

| 方法与路径 | 鉴权 | 说明 |
| --- | --- | --- |
| `GET /healthz` | 无 | 健康检查，返回 `{"status":"ok","version":"0.16.0","routes":[...]}` |
| `GET /v1/models` | 无 | OpenAI 兼容模型列表（含 `landdive-auto`、`landdive-fast`、`landdive-pro` 及上游别名） |
| `GET /v1/account/usage` | Bearer Token | 查询当前用户的 `tier`、已用 Token、`spent_usd`、`monthly_budget_usd` 与 `remaining_usd` |
| `POST /v1/chat/completions` | Bearer Token | 智能路由、RPM 滑动窗口限流、月度预算熔断、非流式与 SSE 流式透传、5xx 自动兜底与 `usage.jsonl` 记账 |

## 智能路由与容灾

- **`landdive-auto`**：自动检测 `messages` 中是否包含 `image_url`，视觉请求路由至 `auto_vision_upstream`（如 `qwen-vl-max`），纯文本请求路由至低成本快速上游 `auto_text_upstream`（如 `deepseek-chat`）。
- **别名与直通**：支持 `routing.aliases` 映射（如 `landdive-fast`、`landdive-pro`），未命中的自定义模型名直通 `default_upstream`。
- **5xx 自动兜底**：主上游返回 5xx 或连接异常时，自动切换至 `fallback_upstream` 并通过响应头 `X-Landdive-Fallback: true` 标记。

## 运行测试

```bash
python -m unittest cloud-gateway/test_gateway.py -v
```

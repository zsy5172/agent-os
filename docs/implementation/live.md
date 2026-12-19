---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-19
---

# GPT-Live 通话与任务委派

对应[提案 21](../proposals/21-gpt-live.md) 和[验收 A86–A90](../proposals/12-implementation-plan.md)。实现基于 `b12cf70`。

## 接通

默认关闭。在 Main 的配置中加入以下内容，密钥由运行 Main 的服务读取。也可把 `api_key_file` 换成 `api_key_env = "OPENAI_API_KEY"`。两个字段同时设置会使配置校验失败。

```toml
[live]
api_key_file = "/etc/agent-os/keys/live"
voice = "marin"
# instructions = "用简短自然的中文交谈。需要查询或操作时委派给后台助手。"
```

保护密钥文件，只给服务用户读取权限。重新载入配置并刷新页面。浏览器需要 HTTPS 或本机回环地址及麦克风权限。反向代理需允许 `/api/live` 的 WebSocket 升级并保留原始 Host、Origin，按[管理端](admin-backend.md)配置可信代理和外部来源。终止 TLS 的代理可见通话内容。

首页的“呼叫总管”绑定当前管理实例，会话页的“语音通话”绑定当前实例。开始前确认接听者及其权限。麦克风数据经 Main 发给 OpenAI。挂断、静音、插话都保留已投递的任务。需要取消时请明确说出要求，以实例的回复为准。

## 实现

- `admin/live.rs` 校验 Cookie、Origin、Host，并在 10 秒内等待首条带 CSRF 的启动消息。校验通过才连接上游，等待 `session.started` 最多 15 秒。通话中每秒以及投递和回传前检查会话、归档状态和管理权。失效时关闭，不切换目标。
- 每通电话独占一条上游连接，默认地址为 `wss://api.openai.com/v1/live/sessions`，模型为 `gpt-live-1.2`。只在服务端握手使用 Bearer 密钥。测试用的 `url` 会接收同一密钥，只配置可信地址。明文测试仅限 `127.0.0.1`。协议见 [WebSocket](https://developers.openai.com/api/docs/guides/voice-websockets?api=live) 和[客户端委派](https://developers.openai.com/api/docs/guides/live-delegation?delegation-mode=client)。
- `web/public/microphone.js` 在 24 kHz AudioContext 中每 20 毫秒输出 480 个单声道小端 PCM16 样本。浏览器检查 WebSocket 排队字节和播放时长，以 600 毫秒为阈值。连续检测到语音时清空本地播放。Main 接受完整样本，每条上行最多 24,000 字节，逐帧转发，单次写入限时 2 秒。正常挂断时等待 `session.closed` 最多 2 秒。
- 只有上游发给 `client` 的委派会触发投递。按 `offset_ms` 整理用户转写，等待约 850 毫秒，尾段到达后再等 650 毫秒，合并同句话内的更正。缺少对应转写时要求追问。语音停顿和时间窗口是启发式判断，跨长停顿的改口可能需要重述。助手字幕只显示在页面。
- 复用网页来信、审计和幂等机制。以会话 ID 和委派 ID 生成稳定来信键。后续来信标明最近来信或提问所对应的 ID，保留用户原话。多任务交错时用户可以直接说出任务名。只回传本通话来信对应的 `progress`、`ask` 和 `reply`，进度在每次轮询内合并。超过 500 个 UTF-8 字节时提示查看全文，以保守满足 500 token 上限。
- 原始音频、完整转写缓冲、会话映射和上游协议帧只在内存中。已委派的用户话语按普通来信保存。重拨启动新会话，迟到的回复留在原实例会话页。

## 验证

`cargo test --locked --test a86_live` 通过两段真实 WebSocket 连接模拟上游，覆盖鉴权与目标变更、转写乱序和去重、并发通话隔离、进度和追问、取消的成功与失败回执、PCM 编解码、提前或超限上传、挂断超时、归档和登出。另让上游停止读取音频，验证写入持续阻塞时 Main 结束通话并提示重拨。浏览器回归在 `web/tests/e2e/admin.spec.ts`，使用 Chromium 模拟麦克风。

2026-12-19 另用 Chromium 经终止 TLS 的反向代理访问嵌入式管理页。启用模拟麦克风，加入 120 毫秒延迟、上行 70,000 字节/秒和下行 100,000 字节/秒限制。观察到插话清空播放、两项委派分别回传、静音停止上行、解除后继续，正常挂断、上游断开及 Main 重启后麦克风轨道均结束。上游使用合成事件，未验证 OpenAI 实网语音质量、真实麦克风回声或计费。

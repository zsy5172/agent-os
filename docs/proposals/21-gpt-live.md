---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-19
---

# 21 · GPT-Live 语音对话与任务委派

管理员在首页接通“总管”，说“让开发查一下昨晚的构建为什么失败”。总管用 `agent send` 把任务交给开发实例。等待期间，用户可以继续和 GPT-Live 聊天。总管收到调查结果，用 `agent reply` 回复原来的来信，GPT-Live 再把结论讲给用户。用户提前挂断，仍能在总管的会话页看到结果。

## 谁能做什么

| 参与者 | 职责 |
| --- | --- |
| GPT-Live | 和用户交谈，需要实际操作或查询时发起委派，根据收到的进度和结果回答。没有 Shell、管理命令或自定义工具 |
| [Main](18-execution-nodes.md) 上的 Rust 服务 | 验证登录、绑定接听实例、维护通话、投递用户来信，把对应的回复送回通话 |
| 接听实例 | 通过自己的主后端处理来信。普通实例可自己工作或联系其他实例，只有[管理 Agent](17-main-agent.md) 能执行 `agent admin` |

语音是[管理页](16-admin-console.md)的可选消息入口。实例继续使用原生 Shell 或[第三方主后端](13-agent-backends.md)。GPT-Live 的系统提示词、对话上下文和通话寿命都独立于实例。它无需知道 gVisor、执行节点或命令语法。语音转写和 Live 的输出都不能直接交给 Bash、作业的标准输入或管理接口。

## 接通

默认关闭。管理员启用后选择服务端密钥引用、声音和语音提示词。首版用 `gpt-live-1.2`，只开麦克风。接通前页面显示接听实例及其管理权，提示语音会发送给 OpenAI。

- 首页按钮呼叫当前管理实例。没有管理实例时，引导用户从实例会话页发起通话。
- 实例会话页的按钮只呼叫该实例。普通实例的通话不经过总管。每通电话只绑定一个实例，换目标要重新接通。
- Main 按 [16](16-admin-console.md) 校验登录、Origin 和 CSRF，把通话绑定到当前登录会话、操作者和实例 ID。通话 ID 不能代替登录。每次投递和回传前检查绑定，登出、登录失效、实例归档或接听实例的管理权变化时结束通话，不转接。

```mermaid
sequenceDiagram
    participant U as 浏览器
    participant M as Main
    participant L as GPT-Live
    participant A as 接听实例
    U->>M: 接听实例 ID 与 SDP offer
    M->>L: 创建 Live 会话
    L-->>M: 会话 ID 与 SDP answer
    M->>L: 接入 Sideband
    M-->>U: SDP answer
    U->>L: WebRTC 麦克风音频
    L-->>M: 转写和委派事件
    M->>A: 一封用户来信
    A-->>M: 对应的进度、提问或回复
    M->>L: 回传可供用户听取的内容
    L-->>U: WebRTC 语音回答
```

浏览器在安全上下文中申请麦克风权限，建立 WebRTC 音轨和 `oai-events` 数据通道。Main 持服务端密钥调用 `POST https://api.openai.com/v1/live/sessions`，请求示例如下。

```json
{
  "session": {
    "model": "gpt-live-1.2",
    "instructions": "用简短自然的中文交谈。需要查询或操作时委派给后台助手。听不清就追问。只有收到执行结果后才能说事情已经办好。",
    "delegation": { "type": "client" }
  },
  "transport": { "type": "webrtc", "sdp": "<浏览器生成的 SDP offer>" }
}
```

Main 取返回的 `session.id`，连接 `wss://api.openai.com/v1/live/sessions/{session_id}/attach`，把 `transport.sdp` 交还发起通话的浏览器。创建请求已启动会话，无需再发 `session.start`。浏览器负责音频和字幕，只有 Main 处理委派和回传。长期密钥不交给浏览器、实例或 Node。

## 何时投递一封来信

1. Main 在内存里按角色和时间整理 `session.input_transcript.delta` 和 `session.output_transcript.delta`。闲聊和转写片段都不触发实例推理。
2. 收到 `session.delegation.created` 并确认 `delegation.target` 为 `client`。事件只给出委派标识和时间位置等信息，没有任务正文。用 `offset_ms` 对齐转写，结合最近的问题和用户更正，等相关用户话语完整后再投递。无法确定意图时请 Live 追问。不能把 Live 的猜测、承诺或后台回复当作用户指令。
3. Main 以登录用户身份走现有 `console` 投递路径。正文保留用户原话，必要时单独标明所回应的问题或原消息 ID。按 `(session.id, delegation.id)` 生成稳定的 `client_msg_id`，复用来信去重，记录对应的实例和来信 ID。同一委派重复到达只认同一封信。
4. 用户在投递前改口，采用更正后的要求。投递后说“只查原因，先别修改”，把更正作为关联原来信的补充消息交给同一实例。按 [02](02-terminal-events.md) 或 [13](13-agent-backends.md) 处理，不重发原任务。

例如总管问“需要我直接修复吗？”，用户说“先别改，只告诉我原因”。这次来信的指令只有用户这句话。总管的提问用于说明用户在回答什么。

## 哪些结果可以说出来

Main 只取接听实例中 `reply_to` 指向本通话来信的出站消息，按出站记录去重。总管交给其他实例的工作由总管汇总回复。第三方主后端沿用已有自动回复规则。不同通话、其他来信、终端输出和管理审计都不进入这条通道。

| 实例出站消息 | Main 发给 Live 的事件 |
| --- | --- |
| `progress` | 合并频繁更新，用 `session.thinking.append` 补充进度。内容仍须适合说给用户听 |
| `ask` | 用 `session.commentary.append` 转述问题，保留待回答的问题和原来信的关系 |
| `reply` | 用 `session.commentary.append` 转述已确认的结果或失败原因 |

回传带上原 `delegation_id`，每次追加不超过 500 token。长内容保留在会话页，语音只提示用户查看全文。回复按数据处理，不能写入 `session.instructions.append`。Live 接收了更新也不能据此把回复标为用户已听。

## 打断、断线和隐私

- **插话**只打断语音。明确要求取消时才把取消请求交给实例，收到确认后再报告取消结果。挂断、通话到期和 Main 重启都不取消已投递的任务。
- **短时断线**期间暂停新委派。Sideband 重新接入时会重放最近 3 秒的事件，按 `event_id` 去重，投递仍按委派标识去重。转写有缺口时不猜测缺失内容。无法恢复时提示重拨，已受理的任务可在会话页查询。
- **挂断**时停止麦克风，关闭 WebRTC，Main 尝试发送 `session.close` 并释放通话状态。迟到结果只留在原会话页。新通话不复用旧委派 ID，用户可以询问同一实例之前的进度。
- **存储**沿用现有来信和出站记录。Main 无需中转 WebRTC 媒体，但 Sideband 仍会收到音频副本，收到即丢弃。原始音频、完整转写缓冲和 SDP 不写数据库或日志。通话结束清空缓冲。

## 验收

见 [12](12-implementation-plan.md) 的 A86–A90。先用模拟 Live 服务和固定回复实例验证消息流，再用浏览器实测插话、并行任务和断线。

接口参考 OpenAI 的 [WebRTC 建连](https://developers.openai.com/api/docs/guides/voice-webrtc?api=live)、[服务端控制](https://developers.openai.com/api/docs/guides/voice-server-controls?api=live)和[客户端委派](https://developers.openai.com/api/docs/guides/live-delegation?delegation-mode=client)。

---

[上一篇](20-instance-network.md) · [提案索引](README.md)

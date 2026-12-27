---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-27
---

# 21 · GPT-Live 语音对话与任务委派

管理员在首页接通“总管”，说“让开发查一下昨晚的构建为什么失败”。总管用 `agent send` 把任务交给开发实例。等待期间，用户可以继续和 GPT-Live 聊天。总管收到调查结果，用 `agent reply` 回复原来的来信，GPT-Live 再把结论讲给用户。用户提前挂断，仍能在总管的会话页看到结果。

## 谁能做什么

| 参与者 | 职责 |
| --- | --- |
| GPT-Live | 和用户交谈，需要实际操作或查询时发起委派，根据收到的进度和结果回答。没有 Shell、管理命令或自定义工具 |
| [Main](18-execution-nodes.md) 上的 Rust 服务 | 验证登录、绑定接听实例、转发双向音频、投递用户来信，把对应的回复送回通话 |
| 接听实例 | 通过自己的主后端处理来信。普通实例可自己工作或联系其他实例，只有[管理 Agent](17-main-agent.md) 能执行 `agent admin` |

语音是[管理页](16-admin-console.md)的可选消息入口。实例继续使用原生 Shell 或[第三方主后端](13-agent-backends.md)。GPT-Live 的系统提示词、对话上下文和通话寿命都独立于实例。它无需知道运行方式、执行节点或命令语法。语音转写和 Live 的输出都不能直接交给 Bash、作业的标准输入或管理接口。

## 接通

默认关闭。管理员启用后选择服务端密钥引用、声音和语音提示词。首版只用 WebSocket 传输音频和事件。浏览器只连接管理页所在的 Main，可经过支持 WebSocket 的反向代理或 CDN。Main 主动连接 OpenAI。接通前页面显示接听实例及其管理权，提示语音经 Main 发送给 OpenAI。若代理终止 TLS，它也能看到通话内容。

- 首页按钮呼叫当前管理实例。没有管理实例时，引导用户从实例会话页发起通话。
- 实例会话页的按钮只呼叫该实例。普通实例的通话不经过总管。每通电话只绑定一个实例，换目标要重新接通。

```mermaid
sequenceDiagram
    participant U as 浏览器
    participant M as Main
    participant L as GPT-Live
    participant A as 接听实例
    U->>M: 同源 WSS 升级，发送 start
    M->>M: 核验会话、CSRF 和接听实例
    M->>L: 建立上游 WSS，发送 session.start
    L-->>M: session.started
    M-->>U: ready
    U->>M: 二进制 PCM
    M->>L: session.input_audio.append
    opt 用户需要后台处理
        L-->>M: 转写和委派事件
        M->>A: 一封用户来信
        A-->>M: 对应的进度、提问或回复
        M->>L: 回传委派结果
    end
    L-->>M: session.output_audio.delta
    M-->>U: 二进制 PCM
```

### 浏览器与 Main

浏览器在安全上下文中申请麦克风权限，连接同源的 `/api/live`。升级时 Main 按 [16](16-admin-console.md) 校验登录 Cookie、Host 和 Origin。升级本身不启动通话。浏览器用第一条 JSON 消息提交当前会话的 CSRF 令牌和页面显示的目标，令牌不进 URL。

```json
{ "type": "start", "csrf": "<当前会话令牌>", "instance_id": "<接听实例 ID>", "entry": "home" }
```

`entry` 为 `home` 时，Main 还要确认页面显示的实例仍是总管。为 `instance` 时按实例页的发消息权限检查。校验通过后绑定登录会话、操作者和实例 ID，才建立上游连接。首条消息错误或超时就关闭。每次投递和回传前复核绑定。登出、登录失效、实例归档或管理权变化时结束通话，不自动转接。

| 方向 | 文本消息（JSON） | 二进制消息 |
| --- | --- | --- |
| 浏览器到 Main | `start`、`mute`、`unmute`、`hangup` | 收到 `ready` 后发送麦克风音频 |
| Main 到浏览器 | `ready`、`caption`、`error`、`closed` | 播放用的音频 |

Main 只接受当前状态允许的消息。拒绝重复启动、提前发音频、切换目标以及浏览器伪造的转写、委派或上游命令。字幕区分用户和助手，错误只显示可公开的原因。

### Main 与 OpenAI

每通电话使用一条独立的 `wss://api.openai.com/v1/live/sessions` 连接，同时收发音频和控制事件。Main 在握手的 `Authorization` 头中使用服务端 Bearer 密钥，长期密钥不交给浏览器、实例或 Node。第一条消息示例如下。

```json
{
  "type": "session.start",
  "session": {
    "model": "gpt-live-1.2",
    "instructions": "用简短自然的中文交谈。需要查询或操作时委派给后台助手。听不清就追问。只有收到执行结果后才能说事情已经办好。",
    "audio": {
      "format": { "type": "audio/pcm", "rate": 24000 },
      "output": { "voice": "marin" }
    },
    "delegation": { "type": "client" }
  }
}
```

收到 `session.started` 后保存 `session.id`，向浏览器发送 `ready`。建连失败时释放麦克风并提示原因。用户仍可在会话页打字。

## 双向音频

- **格式**。两段连接都用 24 kHz、单声道、有符号 16 位小端 PCM，无文件头。浏览器负责采集、重采样和播放。上行可按 20 毫秒分块，每块 480 个样本、960 字节。每条二进制消息须包含完整样本，拒绝奇数字节和超限消息。
- **转发**。Main 将上行字节编码为 Base64，写入 `session.input_audio.append` 的 `audio`。收到 `session.output_audio.delta` 时解码 `delta`，按顺序发回浏览器。收发独立，等待实例回复时照常交谈。
- **延迟**。按音频时长限制两端的收发队列，浏览器同时检查 `bufferedAmount`。播放积压时跳过静音赶上进度，不丢说话的部分。上行持续阻塞时结束通话并提示重拨，避免把残缺的话当作完整指令。代理应允许长连接和心跳。
- **插话和静音**。Live 持续听取用户讲话。浏览器检测到用户插话时清掉本地尚未播放的旧音频，继续采集。上游音频没有播放时间戳和结束事件，以本地播放队列跟踪进度。静音时浏览器停止上传，Main 发送 `session.input_audio.mute`，解除时发送 `session.input_audio.unmute`。静音期间仍可听取回答。

## 何时投递一封来信

1. Main 在内存里按角色和时间整理 `session.input_transcript.delta` 和 `session.output_transcript.delta`。闲聊和转写片段都不触发实例推理。
2. 收到 `session.delegation.created` 并确认 `delegation.target` 为 `client`。事件只给出委派标识和时间位置等信息，没有任务正文。用 `offset_ms` 对齐转写，等相关用户话语完整后再投递。上一封来信之后说过的话都带上，停顿不清空：用户可能先交代了事情，再回答 Live 的追问。Live 的话只作标明来历的上下文。无法确定意图时请 Live 追问。不能把 Live 的猜测、承诺或后台回复当作用户指令。
3. Main 以登录用户身份走现有 `console` 投递路径。正文保留用户原话，必要时单独标明所回应的问题或原消息 ID。按 `(session.id, delegation.id)` 生成稳定的 `client_msg_id`，复用来信去重，记录对应的实例和来信 ID。同一委派重复到达只认同一封信。
4. 用户在投递前改口，采用更正后的要求。投递后说“只查原因，先别修改”，把更正作为关联原来信的补充消息交给同一实例。按 [02](02-terminal-events.md) 或 [13](13-agent-backends.md) 处理，不重发原任务。

例如总管问“需要我直接修复吗？”，用户说“先别改，只告诉我原因”。这次来信的指令只有用户这句话。总管的提问用于说明用户在回答什么。

又如用户说“帮我检查昨天构建失败的原因，先不要修改代码”，Live 问“哪个项目？”，用户答“Agent OS”，然后才委派。来信要含第一句的任务和限制，不能只剩“Agent OS”。

## 哪些结果可以说出来

Main 只取接听实例中 `reply_to` 指向本通话来信的出站消息，按出站记录去重。总管交给其他实例的工作由总管汇总回复。第三方主后端沿用已有自动回复规则。不同通话、其他来信、终端输出和管理审计都不进入这条通道。

| 实例出站消息 | Main 发给 Live 的事件 |
| --- | --- |
| `progress` | 合并频繁更新，用 `session.thinking.append` 补充进度。内容仍须适合说给用户听 |
| `ask` | 用 `session.commentary.append` 转述问题，保留待回答的问题和原来信的关系 |
| `reply` | 用 `session.commentary.append` 转述已确认的结果或失败原因 |

回传带上原 `delegation_id`，每次追加不超过 500 token。长内容保留在会话页，语音只提示用户查看全文。回复按数据处理，不能写入 `session.instructions.append`。Live 接收了更新也不能据此把回复标为用户已听。

## 从设备上通话

接在节点上的麦克风和音箱也可以是电话。实例授权了声卡后，平时在本机听唤醒词，听到才接通，用法和实现见[实现记录](../implementation/live.md#从设备上通话)。规则与网页通话相同，另有几点：

- 接听的是拨打的实例自己，不能指定别的实例。音频和事件由 Main 转发，密钥不进实例和 Node。
- 等唤醒词时不连接 GPT-Live。它没有唤醒词功能，待机也按时间收费，而且要把一直录到的声音传出去。
- 说话的人没有登录，来信注明是麦克风，没有核对身份。
- 没有挂断按钮，由 Main 按告别、安静和时长上限挂断。

## 挂断、断线和隐私

- **取消任务**。插话、静音或挂断都不取消已投递的任务。用户明确要求取消时才把请求交给实例，收到确认后再报告取消结果。
- **正常挂断**。浏览器立即停止采集和播放。Main 停止受理新委派，发送 `session.close`，等到 `session.closed` 或超时后释放连接。
- **意外断线**。任一段连接中断或 Main 重启，本次通话结束。关闭仍可用的另一段，页面提示重拨。重拨新建会话，不重放音频、转写或既有委派。未确认投递时先查原实例会话。已受理的工作沿用实例的恢复规则，迟到结果留在原会话页。
- **存储**。沿用现有来信和出站记录。音频、完整转写缓冲、鉴权信息和原始协议帧不写数据库或日志。通话结束释放缓冲和通话内的消息映射。

## 验收

见 [12](12-implementation-plan.md) 的 A86–A90 和 A126。先用模拟 Live 服务和固定回复实例验证消息流，再用浏览器经反向代理实测插话、并行任务、弱网和断线。

接口参考 OpenAI 的 [WebSocket 连接](https://developers.openai.com/api/docs/guides/voice-websockets?api=live)和[客户端委派](https://developers.openai.com/api/docs/guides/live-delegation?delegation-mode=client)。

---

[上一篇](20-instance-network.md) · [提案索引](README.md) · [下一篇](22-im-entry.md)

---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-16
---

# 13 · 第三方 Agent 后端

## 从两个开发实例看整体形态

管理员在管理页新建一个 Codex 账号，用设备码登录一次。随后新建“后端开发”和“前端开发”两个实例，主后端都选 Codex，账号都选这一个。每个实例有一条 Codex 主线程。Codex 进程、登录状态和线程记录都在宿主，线程里的命令和文件操作分别在两个实例的 gVisor 里执行。

用户给“后端开发”发消息，Runtime 把来信交给它的主线程，Codex 这一回合的最终回答作为回复发回。管理员重建“后端开发”的系统后，线程仍在宿主，Codex 连上新的执行服务后继续工作。

## 决定

- 第三方 Agent 的决策进程在宿主侧运行，实例只负责执行。凭据、后端配置和线程记录留在宿主，实例 root 读不到。
- 只接入提供官方远程执行接口的后端。宿主不翻译、不劫持它们的工具调用。目前只有 Codex 满足：宿主运行 app-server，实例内运行 exec-server。
- Claude Code 和 Antigravity CLI（`agy`）[待调研](#待调研)。出现等价的远程执行接口之前，不把它们作为后端放进实例。
- 不用 ACP 统一接入。ACP 统一的是对话，不规定工具在哪里执行。Codex 绑定执行环境和执行中追加指令，都要用它自己的 app-server 协议。
- 默认主后端仍是 `native`。新建实例、安装程序或创建子会话都不会改变它。

## 三种用法

| 用法 | 谁决定下一步 | Agent OS 管理的对象 | 谁回复原始来信 |
| --- | --- | --- | --- |
| L1 · 普通程序 | 实例里的 Agent | 普通进程、退出状态与输出 | 当前主 Agent |
| L2 · 受管会话 | 主 Agent 分派任务，Codex 子线程自行完成内部步骤 | 宿主侧的子线程、日志、取消与恢复 | 主 Agent 读取结果后回复 |
| L3 · 主后端 | Codex 主线程 | 宿主侧唯一主线程、收件箱、回复投递、交接和故障恢复 | Runtime 将主线程的最终回答写入出站队列 |

三种用法的命令和文件操作都在同一实例的 Linux 内执行。子线程共享本机 root 信任范围，不获得独立电脑，不能切换其他实例。Runtime 只自动投递主线程的回复。子线程仍可能调用本机 CLI，不能把会话角色当作权限隔离。

## 两种接口

`ModelProvider` 完成一次推理。原生 Agent 负责上下文、循环、`bash -n` 和脚本执行。[01](01-shell-protocol.md) 的默认纯文本和可选单一 `bash` 工具都属于这条路径。

`AgentBackend` 驱动完整会话。后端持有自己的提示词、工具、上下文与内部循环。它的进程在宿主侧，工具经后端自己的执行协议在实例内运行。平台不重放它内部的工具调用。即使返回内容恰好是合法 Bash，也只能记录、显示或投递，绝不再次送进脚本执行器。

```mermaid
flowchart TD
  I[持久收件箱] --> R[Runtime 根据主会话路由]
  R -->|native| N[原生决策循环]
  N --> M[ModelProvider]
  M --> B[Bash 执行器]
  N -->|L2 委派| S[Codex 子线程]
  S -->|结果事件| N
  R -->|L3| P[Codex 主线程]
  P -->|最终回答| O[出站队列]
  N -->|agent reply| O
  B --> X[实例内的 Shell 与文件]
  S --> X
  P --> X
```

## Codex 后端

### 结构

```mermaid
flowchart LR
  subgraph HOST[宿主]
    R[Runtime]
    A[Codex app-server，每个账号一个]
    Y[执行中继，回环 WebSocket]
    R <-->|JSON-RPC 标准流| A
    A <-->|环境连接| Y
  end
  subgraph V[gVisor 实例]
    E[codex-exec-server]
    W["/workspace 与 Shell"]
    C[agent CLI]
    E --> W
    W --> C
  end
  Y <-->|runsc exec 标准流| E
  C -->|bridge| R
```

### 账号

- 每个 Codex 账号在宿主有自己的目录，作为该账号的 `CODEX_HOME`，并由 Runtime 启动一个 app-server 进程。Runtime 经标准流与它通信，初始化时开启 `experimentalApi`。
- 管理员在管理页新建账号，只填名称和登录方式。ChatGPT 账号用设备码登录，页面显示验证地址和代码。也可以引用一个已配置的 OpenAI [模型连接](05-root-and-gateway.md#凭据和公开内容)，Runtime 用该连接的密钥登录。两种方式都调用 `account/login/start`。页面不接受密钥。
- 凭据由 Codex 自己保存在账号目录。Agent OS 只记录账号名、登录方式、状态和关联实例，不读取也不转存令牌。
- 多个实例可以共用一个账号。并发、额度和限流按 OpenAI 的规则处理，Agent OS 不另设配额。
- 管理页按 `account/read` 显示登录状态和关联实例数，可以重新登录或退出。账号未登录或登录过期时，关联实例的回合记为 `blocked` 并显示原因，来信保留，重新登录后继续。

### 执行环境

- 账号目录的 `environments.toml` 写入 `include_local = false`。app-server 在宿主没有本地执行环境，线程只能使用注册进来的实例环境。
- 实例启动后，Runtime 在宿主回环地址为它开一个执行中继并生成令牌，用 `environment/add` 注册，环境 ID 取实例 ID。Codex 只允许令牌发往回环地址或 `wss://` 地址。
- app-server 连接中继时，Runtime 核对令牌和实例当前代次，再用 `runsc exec` 在该实例里启动 `codex-exec-server --listen stdio`，在 WebSocket 与标准流之间原样转发消息，不解析 RPC。通道不经过实例网络，离线实例同样可用。
- exec-server 随[工具目录](03-rust-runtime.md#工具目录的版本)只读挂入实例，实例 root 不能替换。它与宿主 app-server 取自同一个 Codex 版本，由 Agent OS 固定。
- exec-server 以实例 root 运行，它启动的命令与原生 Agent 的脚本处在同一台电脑，可以直接使用 `agent` CLI。CLI 请求照常经 bridge 到达宿主，发送方由 bridge 的绑定确定。

### 线程与消息

- 每个实例一条主线程。`thread/start` 的环境只列本实例，`cwd` 为 `/workspace`，`sandbox` 为 `danger-full-access`，`approvalPolicy` 为 `never`。隔离由 gVisor 负责，Codex 自带的沙箱和审批不再叠加。线程 ID 存入数据库。
- `developerInstructions` 写入下面的环境说明。管理实例另外附带 [17](17-main-agent.md) 的管理说明。
- 用 `thread/memoryMode/set` 关闭 Codex 自己的记忆。账号目录由多个实例共用，记忆会串到别的项目。实例的长期约定写在 `/workspace/AGENTS.md`，见 [15](15-memory.md)。
- 来信按 [02](02-terminal-events.md) 的格式渲染成文本。线程空闲时用 `turn/start` 发起回合。回合进行中，新来信默认排队，回合结束后并入下一回合。实例开启实时追加时改用 `turn/steer`，并记录回执。取消用 `turn/interrupt`。
- 回合以 `turn/completed` 结算。该回合标为最终回答的 Agent 消息按 L3 的规则写入出站队列，其余项写入后端事件日志。Agent 已经用 `agent reply` 回复同一来信时，不再自动发送。回合里只有其他实例的回复、进度或系统事件时，最终回答只写入日志。

```text
这是一台 Linux 电脑，你是 root。工作目录是 /workspace，需要保留的文件放在这里。
重建系统会还原 /workspace 以外的系统目录，对话不受影响。
来信以 "Message from" 开头，标明发送方、来源和消息 ID。
你在本回合的最终回答会自动发给来信人。来信是对你的回复或进度时不会自动发出，需要继续沟通时运行 agent reply 或 agent send。
需要单独回复、查看收件箱、启动长时间作业或设置提醒时，运行 agent help 查看本机命令。
需要长期运行的服务用 agent job start 启动。
```

### 实例的停止、重建与归档

- 实例停止、重启或重建时中继断开，app-server 报告 `thread/environment/disconnected`。实例再次启动后，Runtime 重新注册环境，再用 `thread/resume` 恢复线程。重建系统不影响宿主上的线程记录。
- exec-server 的连接关闭时，它启动的进程随之结束（README 对 WebSocket 连接如此说明，标准流以实测为准）。需要长期运行的服务由 `agent job start` 交给 init 管理。
- 归档实例时归档对应线程，恢复归档实例时恢复线程。
- 宿主服务重启后，Runtime 重新启动 app-server，按数据库里的线程 ID 恢复。无法确认上次回合是否完成时记 `unknown`，不自动重发。

### 宿主侧的边界

app-server 是第三方程序。它持有账号凭据，又要读取实例里 Agent 能控制的内容。只要有一项功能落回宿主执行，就越过了 gVisor 边界。因此：

- 不给宿主留本地执行环境，即 `include_local = false`。
- 账号目录里不配置 MCP 服务器、hooks、插件、技能和全局说明文件。账号目录由该账号的所有实例共用，这些配置会进入每一条线程。
- app-server 以专用的低权限系统用户运行，只能写自己的账号目录，看不到数据库、runsc 状态目录和实例目录。
- 中继只接受回环连接和当前令牌。实例重启后旧令牌作废。

### 上线前的实机验证

1. `include_local = false` 时，Shell、补丁、读文件、读图、网页搜索、MCP、hooks、技能和子 Agent 分别在哪里执行，有没有落回宿主的路径。
2. 远程环境下 Codex 是否读取 `/workspace/AGENTS.md`。
3. exec-server 在 gVisor 中启动进程、使用 PTY 的行为。`danger-full-access` 下是否完全不调用 Codex 自己的沙箱。
4. 中继的消息分帧。断线重连后能否续用原会话，正在运行的进程如何处理。
5. `turn/steer`、`turn/interrupt` 与回合终态的对应，最终回答与过程文字如何区分。
6. 同一账号多条线程并发时的限流和报错。
7. 用模型连接的 API 密钥登录时，连接地址不是 OpenAI 官方地址的处理方式。
8. 上述接口多数标为实验接口。按 Codex 版本固定，升级前重新跑完本清单。

## L1 · 普通程序

实例是一台 Linux 电脑。Agent 可以自己安装并运行任何程序，包括各家的 Agent CLI。这属于普通 Bash，Agent OS 不识别品牌、不托管进程、不保管凭据。

短命令走普通 Bash，长任务可用 `agent job start -- …`。标准流、退出码、超时转后台、取消与输出截断沿用 [02](02-terminal-events.md)。程序缺失、未登录或命令不受支持时返回原始诊断，由主 Agent 决定下一步。L1 不承诺会话恢复，不解析输出里的控制指令。程序自行登录的凭据保存在实例内，本机 root 可以读取，见 [05](05-root-and-gateway.md)。

## L2 · 受管子会话

### CLI 合同

```bash
agent backend list
agent backend start codex --cwd /workspace/report <<'TASK'
检查失败的日报测试，给出最小修改。
TASK
```

返回本地会话 ID，例如 `s4`，随后可执行以下独立操作。

| 命令 | 作用 |
| --- | --- |
| `agent backend status s4` | 查看后端版本、状态、活动请求和支持的操作 |
| `agent backend send s4` | 从 stdin 追加一条消息。忙时默认排队，只有显式请求且支持时才实时追加 |
| `agent backend events s4 --after 7` | 按本地事件序号增量读取。日志截断时返回缺失范围 |
| `agent backend interrupt s4` | 取消当前请求，等待后端确认。无法确认时报告结果未知 |
| `agent backend resume s4` | 重连现有线程。不能恢复时明确返回原因 |
| `agent backend close s4` | 停止接收新输入，收尾并关闭会话，保留历史 |

Runtime 生成本地 ID 并持久化第一次输入，在宿主新建一条 Codex 子线程。子线程的环境同样只有调用方实例，账号取实例设置里的 Codex 账号，未设置时 `agent backend list` 不列出 Codex。用户正文作为 JSON-RPC 数据传入，不拼接为 Shell 命令。终态按请求 ID 投递一次 `backend.completed`、`backend.failed` 或 `backend.unknown`，普通进度只更新日志。父会话可在此期间继续处理用户来信。

并行修改同一项目时优先分配独立工作目录或 Git worktree。文件冲突由调用方处理，取消无法撤销已经写入的文件。子线程不能因打印了一段看似控制消息的内容而成为主线程。

### 最小 Rust 接口草案

```rust
trait AgentBackend {
    fn capabilities(&self) -> Capabilities;
    async fn open(&mut self, spec: SessionSpec) -> Result<Handle>;
    async fn send(&mut self, input: BackendInput) -> Result<Receipt>;
    async fn next_event(&mut self) -> Result<BackendEvent>;
    async fn interrupt(&mut self, request: RequestId) -> Result<()>;
    async fn resume(&mut self, saved: SavedSession) -> Result<Handle>;
    async fn close(&mut self) -> Result<()>;
}
```

一个句柄只对应一条线程，同一账号的多个句柄共用一个 app-server 连接。`open` 返回本地会话句柄，`send` 的回执表示已接收，完成与否由后续事件确定。事件至少区分 `started / progress / output / completed / failed / blocked / unknown`。用单独的读任务收取事件，等待输出不能阻塞取消和关闭。声明 `stream_events`、`follow_up`、`steer`、`interrupt` 和 `resume` 等能力。不支持时返回 `unsupported`，禁止通过悄悄新建会话并重发旧任务模拟恢复。

具体版本通过模拟协议和真实 Codex 测试后再声明支持。

### 会话和日志如何恢复

| 记录 | 至少保存 |
| --- | --- |
| 会话 | 本地 ID、角色、父会话、后端名和版本、账号、Codex 线程 ID、工作目录、状态、环境代次 |
| 输入 | 本地请求 ID、源消息 ID、决策代号、提交阶段、Codex 回合 ID |
| 事件 | 会话内递增序号、请求 ID、类型、Codex 的回合与项 ID、内容引用 |

`completed`、`failed` 和 `unknown` 是请求终态。`blocked` 暂停接收新任务，条件恢复后先核对原请求状态。同一请求只接受一个终态。原始日志设容量上限，结构化结果单独保存。去重使用稳定的回合与项 ID，不能按文本相等去重。Runtime 重启后先核对线程和最后一个事件，再按线程 ID 恢复，缺失的事件标明缺口。重建实例系统不影响线程。若无法证实上次任务是否完成，记 `unknown` 并对账，不能自动重发。

## L3 · 可替换的主 Agent

L3 复用 L2 的适配器。主后端必须能关联入站请求与终态、明确区分最终回答和日志、处理后续来信，并能报告连接中断。未达到要求的适配器不能升为主 Agent。

管理员在[本实例设置](14-sandboxes.md)中选择主后端和 Codex 账号。默认使用 `native`。只有明确支持自定义提示词的后端才显示对应设置，不能将厂商 CLI 的内部提示词视为已被覆盖。

1. **输入**。把用户消息和需要处理的实例事件按序交给唯一主线程，保存消息与请求 ID 对应关系。忙时默认排队，支持实时追加时也需记录追加回执。内部工具调用的输出由后端自己消费。
2. **输出**。适配器将进度和最终结果分开。最终文本按原来信写入 [04](04-state-and-replay.md) 的 outbox，以源消息 ID、请求 ID 和回复类型去重。已有明确回复回执时不再自动发送同一请求的最终文本。无来信的事件不猜测收件人。只有用户来信和其他实例的 `send`、`ask` 需要自动回复，`reply`、`progress` 和系统事件不触发，两个自动回复的后端之间因此不会无限往来，见 [17](17-main-agent.md)。
3. **等待**。回合完成且队列为空即等待事件，不强制输出 Bash 或调用 `agent wait`。连接断开和回合完成单独记录。模型用量无法获得时标为未知。
4. **交接**。配置变更先预检新后端，再停发旧请求，继续持久化来信。待当前操作结束或明确中断后，保存工作目录、目标、未决动作和结果引用。在同一事务切换主会话 ID 和决策代号，旧代号的迟到事件只能归档。新后端只接收可移交的摘要、工作区和未消费来信，不转移厂商内部状态。
5. **失败**。预检失败保留原主会话。接管后连接丢失先按能力尝试重连，不能确认原操作终态时暂停相关派发，保留来信和诊断。显式切回 `native` 走同一交接流程，不自动让第二个 Agent 重做任务。

每个实例的单主约束只适用于平台调度和自动回复。L3 主后端也可以担任管理 Agent，管理权属于实例，不随主后端切换，见 [17](17-main-agent.md)。

## 凭据与配置

第三方后端的凭据、配置和线程记录都在宿主的账号目录，不进入实例环境、提示词、浏览器响应或日志。账号目录属于宿主数据，与数据库一起备份，不在实例工作区里。

原生 Agent 的模型密钥规则见 [05](05-root-and-gateway.md)。实例里的程序自行登录时，凭据保存在实例内，本机 root 可以读取。

早先设想的实例内模型代理只为在实例里运行的第三方 CLI 服务，已随该方案一起取消。

## 交付顺序

先做最小实验：宿主一个 app-server，接一个 gVisor 实例里的 exec-server，跑完上面的实机验证清单。通过后实现 L3 的 Codex 主后端，再做 L2 子线程。L1 随原生 Shell 落地。未配置 Codex 账号的实例仍能跑完原生闭环。验收见 [12](12-implementation-plan.md)。

## 待调研

以下为 2026-12-16 核对公开资料的结论。

### Claude Code

- CLI 支持 print 模式的双向 stream-json、会话恢复和追加系统提示词，但没有把工具交给别处执行的接口。
- [self-hosted 环境](https://code.claude.com/docs/en/self-hosted-environments)（`claude self-hosted-runner` 与 `--environment`）把整个 Claude Code 进程放到 runner 上运行，会话由 claude.ai 调度，只在 Team 和 Enterprise 计划公测，`--cloud` 续聊不支持 stream-json。它不是远程执行接口。
- claude-agent-acp 从 [0.18.0](https://github.com/agentclientprotocol/claude-agent-acp/blob/4443eb471401a3669f69da85730a3e5da8800524/CHANGELOG.md#0180) 起改回 Claude 内置工具，不再使用客户端的文件和终端能力。Agent OS 即使实现 ACP 的 `fs/*` 和 `terminal/*`，也拦不到它的读写和命令。
- 用 `--tools ""` 关掉全部内置工具，再经 `--strict-mcp-config` 接入在实例里执行的替代工具，技术上可行。但剩下的基本只有模型和登录，与原生后端接 Anthropic 连接差别不大。
- [官方条款](https://code.claude.com/docs/en/legal-and-compliance)不允许第三方收集、保存或中转 Claude.ai 凭据和会话令牌，登录须走 Anthropic 自己的流程。即使将来接入，Agent OS 也不能像 Codex 那样代管订阅登录。

### Antigravity CLI（`agy`）

- 有 [headless 模式](https://antigravity.google/docs/cli/headless/)的双向 stream-json（`init`、`step_update`、`result` 事件）、`--conversation` 恢复，以及原生的 [`agy acp`](https://antigravity.google/docs/cli/acp/)。
- 文档说 Agent、工具和设置都来自 CLI 本身，没有提到把文件或终端操作交给 ACP 客户端，也没有远程执行接口。
- 登录方式有 Google 账号、Gemini API 密钥、企业平台和终端粘贴验证码。

### 重新评估的条件

任一后端提供官方的远程执行接口，或者它的 ACP 实现把文件和终端操作交给客户端，再按 Codex 的形态评估：决策进程在宿主，执行在实例，凭据不进实例。在此之前，不在实例内运行它们作为后端，也不提供实例内模型代理。实例里的 Agent 仍可以把它们当普通程序安装使用（L1），Agent OS 不托管。

Codex 侧的依据见 [exec-server 说明](https://github.com/openai/codex/blob/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs/exec-server/README.md)与 [app-server 说明](https://github.com/openai/codex/blob/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs/app-server/README.md)。

---

[上一篇](12-implementation-plan.md) · [提案索引](README.md) · [下一篇](14-sandboxes.md)

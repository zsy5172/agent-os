---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-18
---

# 13 · 第三方 Agent 后端

本文是设计提案，已实现的部分和限制见[实现文档](../implementation/agent-backends.md)。下文以 [Codex `45b87b45`](https://github.com/openai/codex/tree/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs) 为协议参考，实机验收见 [12](12-implementation-plan.md)。

## 从两个开发实例看整体形态

管理员在管理页新建一个 Codex 账号，用设备码登录一次。随后新建“后端开发”和“前端开发”两个实例，主后端都选 Codex，账号都选这一个。每个实例有一条 Codex 主线程。Codex 进程、登录状态和线程记录都在宿主，线程里的命令和文件操作分别在两个实例里执行。

用户给“后端开发”发消息，Runtime 把来信交给它的主线程，通过投递检查的最终回答按原路发回。管理员重建“后端开发”的系统后，线程仍在宿主，Codex 连上新的执行服务后继续工作。

## 决定

- L2、L3 的决策进程在宿主侧运行，实例只负责执行。凭据、后端配置和线程记录留在宿主，实例 root 读不到。
- L2、L3 只接入提供官方远程执行接口的后端。宿主不翻译、不劫持它们的工具调用。首个候选是 Codex，宿主运行 app-server，实例内运行 exec-server。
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

`ModelProvider` 完成一次推理。原生 Agent 负责上下文、循环、`bash -n` 和脚本执行。[01](01-shell-protocol.md) 的单一 `bash` 工具、直接回复和文本模式都属于这条路径。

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
    Y[执行中继，按实例代次绑定]
    R <-->|JSON-RPC 标准流| A
    A <-->|环境连接| Y
  end
  subgraph V[实例]
    E[codex-exec-server]
    W["/workspace 与 Shell"]
    C[agent CLI]
    E --> W
    W --> C
  end
  Y <-->|执行通道| E
  C -->|bridge| R
```

### 账号与宿主权限

每个账号独立运行一个 app-server。Runtime 通过标准流初始化，开启 `experimentalApi`。账号可供多个实例使用，登录状态变化和上游限流可能影响这些实例。实例只能引用已配置的账号 ID。开始登录、重新登录和退出只对网页管理员开放。

- **ChatGPT**。通过 `account/login/start` 发起设备码登录，验证地址和一次性代码只返回发起登录的管理员。等待登录完成后通过 `account/read` 核对状态。
- **API Key**。首版只接受直连 OpenAI 官方服务的密钥引用。Runtime 读取该引用，通过标准流交给 `account/login/start`。此调用只传密钥，不能据此设置自定义源站。连接指向其他地址时，在读取密钥前拒绝，不能把第三方密钥交给默认源站。
- **失效**。退出、过期或账号进程异常时将关联会话标为 `blocked`，暂停新派发，保留来信。恢复后逐线程核对未决回合。重新登录改变账号或工作区身份时，按后端交接处理，不把原线程直接交给新身份。

每个账号使用独立的低权限系统身份或等效的进程隔离。仅授予运行所需的系统文件、自己的私有目录和通信通道。不继承 Runtime 的凭据、额外文件描述符、个人配置或管理沙箱的权限。数据库、实例目录和其他账号目录均不可见。`CODEX_HOME`、临时目录和凭据存储按账号隔离。

首次启动前准备两份配置。`environments.toml` 设置 `include_local = false`，不设默认远程环境。`config.toml` 采用以下设置关闭跨线程记忆。

```toml
[features]
memories = false

[memories]
generate_memories = false
use_memories = false
```

启动和重载时核对生效配置。`thread/memoryMode/set` 可补充禁用单条线程的记忆，不能等到线程建立后才关闭记忆。长期约定放在各实例自己的 `/workspace/AGENTS.md`，见 [15](15-memory.md)。

`include_local = false` 只控制可选执行环境。Codex 仍有[宿主文件接口](https://github.com/openai/codex/blob/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs/exec-server/src/environment.rs#L425-L442)。账号目录不配置共享的全局说明文件。宿主禁用 hooks、MCP 服务、插件和技能，不加载实例提供的配置，不向模型开放宿主工具。任何无法确认执行位置的能力先关闭，无法关闭时该版本不启用受管后端。

### 执行环境与中继

[多节点部署](18-execution-nodes.md)时，账号、app-server、线程和回环中继都留在 Main。所属节点按实例和代次在沙箱内启动配套的执行服务，在 [19](19-node-connection.md) 的节点会话里单独开流转发标准流。重连按原规则核对线程和环境，不向节点下发账号目录、模型密钥或回环令牌。

| 标识 | 作用与有效期 |
| --- | --- |
| 实例 ID、工作区 ID | 停启、重建后保留 |
| 账号 ID、线程 ID | 账号可共享，线程只属于一个实例的一条会话。重建系统时保留 |
| 环境 ID | 取 `<实例 ID>-e<epoch>`，例如 `inst-news-e6`。同代重连沿用，启动新一代时更换 |
| 中继令牌、执行会话 ID | 令牌仅对当前绑定有效。执行会话只能由仍持有它的执行服务恢复 |

首版先验证图中的 WebSocket 中继。Runtime 为当前账号、环境 ID、沙箱 ID 和代次建立回环监听及随机令牌。用 `environment/add` 注册 `environmentId`、`execServerUrl` 和 `authBearerToken`。中继只接受回环连接，建连时再次核对令牌和存活代次。同代断线优先复用原登记。停止或替换绑定时撤销令牌并关闭已有通道，旧地址不能转接到新实例。

中继在实例里启动 `codex-exec-server --listen stdio`，虚拟机经 vsock，容器用 `runc exec`，见 [25](25-instance-isolation.md#命令怎样进入实例)。只转换消息边界，每条完整 WebSocket 数据消息对应一行 JSON-RPC，双向限制消息长度、缓冲和等待时间。stderr 单独处理，断流丢弃残帧。Runtime 不解释或重放工具调用。执行通道不经过实例网络。exec-server 以实例 root 运行，使用[只读工具目录](03-rust-runtime.md#工具目录的版本)中与 app-server 配套的版本。接回旧实例时先核对版本，不能确认兼容时暂停该实例的后端。

另测 [`environments.toml` 的 `program` 与 `args`](https://github.com/openai/codex/blob/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs/exec-server/src/environment_toml.rs#L39-L57)，让固定的 stdio 辅助程序向 Runtime 请求已授权的执行通道。辅助程序不能指定宿主命令或直接操作沙箱。当前 [`environment/add`](https://github.com/openai/codex/blob/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs/app-server-protocol/src/protocol/v2/environment.rs#L38-L56) 接受 URL。另测 `stdio-mux` 的连接复用，不能假定它能恢复已经退出的进程。只有验证动态增删、换代和其他线程不中断后，才考虑用 stdio 替换中继。

### 线程绑定与恢复

新建和恢复都遵循以下顺序，L2 与 L3 共用。每个实例只允许一个 L3 主线程。

1. **注册**。核对沙箱身份后注册环境，用 `environment/info` 检查可达性。注册成功只表示已登记。工作目录使用实例内绝对路径，主线程默认 `/workspace`。
2. **选定**。新线程在 `thread/start` 指定唯一环境及工作目录。恢复时先核对账号和线程归属，确认旧回合状态，必要时用 `thread/resume` 载入。该版本的 [`thread/resume`](https://github.com/openai/codex/blob/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs/app-server-protocol/src/protocol/v2/thread.rs#L411-L499) 没有 `environments` 参数。[重新载入的线程可能使用新默认值](https://github.com/openai/codex/blob/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs/app-server/tests/suite/v2/thread_environments.rs#L102-L123)。确认没有旧回合在执行后，用 `thread/settings/update` 显式选回本代的唯一环境。
3. **核对**。通过 `thread/read` 检查已加载线程的 `thread.environments` 及其中的工作目录。列表缺失、为空、多于一项或与登记不符时暂停派发。连接状态单独核对。不使用 `thread/environment/attach` 给运行中的线程追加另一个环境。只在宿主隔离及 A25 验证通过的组合中使用 `sandbox = danger-full-access` 和 `approvalPolicy = never`，不向实例开放修改这些设置的接口。
4. **派发**。每次 `turn/start` 都显式指定本代唯一的 `environments`。派发前核对会话归属、角色、`epoch` 和 `decision`。旧代或已交接线程的迟到事件只归档，不能触发回复或切换环境。

| 发生的事 | Runtime 如何处理 |
| --- | --- |
| 中继单独断线 | 保持实例代次，暂停新派发。只有原执行服务确认接回原会话时才续读。新进程无法继承旧执行会话，未核实的命令结果记为 `unknown` |
| 停机、重启、重建 | 先停止派发、隔离旧回合并撤销本代通道，按 [14](14-sandboxes.md) 完成停机。下次启动分配新环境，保留线程，重新执行上述步骤。旧代命令不在新环境重发 |
| Runtime 或 app-server 重启 | 核对仍存活的沙箱，重建账号连接和环境登记。逐线程核对已提交的事件与终态，补记缺口。仅 Runtime 重启不增加沙箱代次 |
| 归档与恢复 | 归档时撤销执行通道并归档线程。恢复时先核对账号、路由和线程归属，再解除线程归档并按新代次绑定 |

`thread/environment/disconnected` 是断线通知，不能当作命令的退出回执。普通 [stdio 服务](https://github.com/openai/codex/blob/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs/exec-server/src/server/transport.rs#L156-L175) 结束时会关闭处理器。即使线程历史恢复，执行会话和命令也可能已丢失。无法确认回合结果时记录 `unknown`，保留输入关联并暂停相关派发，后续对账只补记证据，不能自动重发。需要再次执行时使用新请求。

### 实例说明

原生后端使用 [01](01-shell-protocol.md) 的 Bash 约定。Codex 使用自己的工具，Runtime 通过 `developerInstructions` 追加以下环境说明，再附上当前适用的[管理说明](17-main-agent.md)和管理员为 Codex 编写的补充要求。切换后端不沿用另一后端的默认文本。

```text
这是一台 Linux 电脑，你是 root。工作目录是 /workspace，重建系统会还原 /workspace 以外的系统目录，对话保留。
来信标明发送方、来源和消息 ID。回合中标有自动回复目标时，最终回答会发给该目标。
没有自动回复目标时，最终回答仅留在记录里。需要单独回复或提问时，使用 agent reply 或 agent ask。
要等别的事情时就结束这一回合，不要循环等：来信、其他实例的回复和 agent schedule 的提醒都会开始新的回合。
后台程序用 setsid nohup 启动，要一直运行的做成 systemd 服务：命令会话在断线或宿主服务重启时会被结束。后台程序要叫醒你时，让它执行 agent notify。
要让用户在浏览器里打开你做的网页，用 agent port open 申请网址，再把网址发给用户。
执行环境断开导致命令失败或结果不明时，先查看命令是否已经生效，不要直接重跑。
运行 agent help 查看本机命令。
```

提示词或管理权变化后，下一回合开始前刷新开发者说明，预览显示待使用的文本。线程和它的上下文保留，不因说明变化而更换。宿主按每个请求的实际权限判断，收回管理权立即生效，见 [17](17-main-agent.md)。

## L1 · 普通程序

实例是一台 Linux 电脑。Agent 可以自己安装并运行任何程序，包括各家的 Agent CLI。这属于普通 Bash，Agent OS 不识别品牌、不托管进程、不保管凭据。

程序按普通 Bash 运行，标准流、退出码、超时转后台、取消与输出截断沿用 [02](02-terminal-events.md)。程序缺失、未登录或命令不受支持时返回原始诊断，由主 Agent 决定下一步。L1 不承诺会话恢复，不解析输出里的控制指令。程序自行登录的凭据保存在实例内，本机 root 可以读取，见 [05](05-root-and-gateway.md)。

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

Runtime 生成本地 ID 并持久化第一次输入，在宿主新建一条独立的 Codex 线程。这里的父子关系由 Runtime 记录，不依赖 Codex 内置子 Agent。每次操作按调用方实例、账号、会话和代次校验，L2 命令不能操作 L3 主线程。子线程的环境同样只有调用方实例，账号取实例设置里的 Codex 账号，未设置时 `agent backend list` 不列出 Codex。用户正文作为 JSON-RPC 数据传入，不拼接为 Shell 命令。终态按请求 ID 投递一次 `backend.completed`、`backend.interrupted`、`backend.failed` 或 `backend.unknown`，普通进度只更新日志。父会话可在此期间继续处理用户来信。

并行修改同一项目时优先分配独立工作目录或 Git worktree。文件冲突由调用方处理，取消无法撤销已经写入的文件。子线程不能因打印了一段看似控制消息的内容而成为主线程。

### 最小 Rust 接口草案

```rust
trait AgentBackend {
    fn capabilities(&self) -> Capabilities;
    async fn open(&self, spec: SessionSpec) -> Result<Handle>;
    async fn resume(&self, saved: SavedSession) -> Result<Handle>;
}

trait Session {
    async fn send(&self, input: BackendInput) -> Result<Receipt>;
    async fn interrupt(&self, request: RequestId) -> Result<()>;
    async fn close(&self) -> Result<()>;
    fn take_events(&self) -> Result<EventReceiver>;
}
```

`Handle` 实现 `Session`。一个句柄只对应一条线程，同一账号的多个句柄共用一个 app-server 连接。`open` 返回本地会话句柄，`send` 的回执表示已接收，完成与否由后续事件确定。事件至少区分 `started / progress / output / completed / interrupted / failed / blocked / unknown`。用单独的读任务收取事件，等待输出不能阻塞取消和关闭。声明 `stream_events`、`follow_up`、`steer`、`interrupt` 和 `resume` 等能力。不支持时返回 `unsupported`，禁止通过悄悄新建会话并重发旧任务模拟恢复。

具体版本通过模拟协议和真实 Codex 测试后再声明支持。

### 会话和日志如何恢复

| 记录 | 至少保存 |
| --- | --- |
| 会话 | 本地 ID、角色、父会话、后端名和版本、账号、Codex 线程 ID、工作目录、状态、环境代次 |
| 输入 | 本地请求 ID、源消息 ID、决策代号、提交阶段、Codex 回合 ID |
| 事件 | 会话内递增序号、请求 ID、类型、Codex 的回合与项 ID、内容引用 |

`completed`、`interrupted`、`failed` 和 `unknown` 是请求终态。`blocked` 暂停接收新任务，条件恢复后先核对原请求状态。同一请求只接受一个终态。原始日志设容量上限，结构化结果单独保存。完整项按线程、回合和项 ID 合并。同一项可有多段增量，不能用项 ID 或正文给增量去重。没有稳定游标时用完整项校正显示，不猜测缺失的片段。Runtime 重启后先核对线程和最后一个事件，再按线程 ID 恢复，缺失的事件标明缺口。重建实例系统不影响线程。若无法证实上次任务是否完成，记 `unknown` 并对账，不能自动重发。

## L3 · 可替换的主 Agent

管理员在[实例设置](14-sandboxes.md)选择主后端，默认 `native`。L3 与 L2 共用适配器。只有主会话可以触发自动回复。管理权属于实例，切换后端不改变管理权。

### 一回合只绑定一个自动回复目标

1. **收件**。沿用 [17](17-main-agent.md) 的 `auto_reply_allowed` 规则。用户来信、实例的 `send` 和 `ask` 有资格，`reply`、`progress` 和系统事件没有。来源和路由取自宿主记录。
2. **分批**。按入站顺序选取消息，遇到第二条有资格的来信就留到下一回合。派发前持久化本批消息 ID、本地请求 ID、`epoch`、`decision`、`auto_reply_to` 及原路由。在输入信头中标明目标消息 ID 或 `none`。没有目标或批次无法唯一归属时只记日志，需要回复时显式用 `agent reply --to ID`。
3. **派发**。按 [02](02-terminal-events.md) 渲染来信，用 `turn/start` 提交，把本地请求与账号、线程、回合 ID 关联。回合中不根据最新来信或回答正文改写目标。队列为空且回合结束时直接等待事件，无须调用 `agent wait`。

例如依次收到实例 A 的 `send m12`、实例 B 的 `progress m13` 和控制台的 `m14`。第一回合交付 `m12`、`m13`，自动回复只指向 `m12`。第二回合处理 `m14`。若只收到 `m13`，本回合没有自动回复目标。

### 追加和取消

- 默认排队。只有同一用户、入口和会话的实时补充，且当前目标属于该用户时，才允许 `turn/steer`。其他实例的来信始终排队。追加前保存消息 ID 和目标回合，用 [`expectedTurnId` 和 `clientUserMessageId`](https://github.com/openai/codex/blob/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs/app-server-protocol/src/protocol/v2/turn.rs#L333-L371) 关联。回执匹配才并入原回合，沿用原回复目标。明确被拒时回队，回执丢失时先核对。终态先到时暂存，待追加归属明确后再决定投递。
- `turn/interrupt` 的请求回执只表示请求已提交。按匹配的 `turn/completed` 状态结算。取消与自然结束竞争时，以实际终态为准。无法核实时按 `unknown` 处理。取消不会撤销已经发生的文件修改或显式发信。

### 最终回答和投递

只有当前主会话、代次、决策代号和回合都匹配，且 `turn/completed` 的 `status` 为 `completed`，才检查完整的 `agentMessage`。首版只自动投递唯一、非空、可展示的 `final_answer`。适配器须能区分最终回答和过程文字才能启用 L3。`commentary`、`partial_answer`、异步通知和流式片段不触发投递。[`phase` 可能缺失](https://github.com/openai/codex/blob/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs/protocol/src/models.rs#L1060-L1075)。无法确认最终回答时保留记录并显示诊断，不用最后一段文字猜测。

在同一事务中结算请求、检查目标来信已有的显式出站记录、决定是否写入 [04](04-state-and-replay.md) 的 outbox。已受理的 `agent reply` 或 `agent ask` 指向本回合目标时，抑制自动回复，含 `held`。`progress`、给别人的回复、给回合中并入的补充消息的回复都不抑制：真实 Codex 会把补充消息单独回复，再用最终回答答复目标，抑制就丢了这一份（2026-12-26 改，原来补充消息的回复也抑制）。自动回复以实例、目标消息 ID、请求 ID 和类型唯一，重复终态和重启对账只认同一条。按原路由投递，实例间沿用 [17](17-main-agent.md) 的暂停与补投规则。

### 交接

更换主后端或账号时先预检新配置。预检失败保留原主会话。通过后停止新派发，继续持久化来信。待旧回合结束或确认中断后，保存工作目录、目标、未决动作和结果引用。无法确认时暂停交接，不让另一个后端重做任务。

在同一事务切换主会话 ID、配置修订和决策代号。新会话只接收交接摘要、工作区和未消费来信，旧会话迟到的事件只归档。接管失败时保留来信和诊断，显式切回 `native` 走同一流程。更换账号时一并处理该实例绑定旧账号的 L2 会话，不能跨账号恢复线程。

## 凭据与备份

账号表只存账号元数据、密钥引用和登录状态。长期密钥、令牌和设备码不写入会话、审计或诊断。宿主私有账号目录和线程记录与数据库配套备份，按敏感数据保护，不能放进实例工作区。恢复后若系统凭据存储不可用，等待管理员重新登录并核对身份。原生密钥和 L1 自行登录见 [05](05-root-and-gateway.md)。

## 交付顺序

L1 随原生 Shell 提供。先用固定版本验证宿主 app-server 和实例 exec-server，再交付 L3 主线程，最后开放 L2 子会话。按 [12](12-implementation-plan.md) 的 A18、A25、A53 和 A60–A68 分阶段验收。实验协议升级后重新验证才标记支持。未配置账号时原生闭环不依赖 Codex。

## 待调研

以下两项暂按 L1 使用。接入 L2、L3 前须验证工具的实际执行位置和登录方式。

### Claude Code

[自托管环境](https://code.claude.com/docs/en/self-hosted-environments)将 Claude Code 进程放到 runner 上。需另行验证宿主进程能否把命令和文件操作全部交给实例。仅有双向 stream-json 或会话恢复不足以确认这一点。[claude-agent-acp 0.18.0](https://github.com/agentclientprotocol/claude-agent-acp/blob/4443eb471401a3669f69da85730a3e5da8800524/CHANGELOG.md#0180) 改用内置工具，不能依赖 ACP 客户端接管所有读写。登录沿用[厂商允许的流程](https://code.claude.com/docs/en/legal-and-compliance)，Agent OS 不收集或中转 Claude.ai 令牌。

### Antigravity CLI（`agy`）

[Headless 模式](https://antigravity.google/docs/cli/headless/)和 [`agy acp`](https://antigravity.google/docs/cli/acp/) 可用于程序化交互。仍需确认文件与终端操作能否全部交给实例，尤其要验证客户端断开时的行为。

### 重新评估的条件

任一后端提供官方的远程执行接口，或者它的 ACP 实现把文件和终端操作交给客户端，再按 Codex 的形态评估：决策进程在宿主，执行在实例，凭据不进实例。在此之前，不在实例内运行它们作为后端，也不提供实例内模型代理。实例里的 Agent 仍可以把它们当普通程序安装使用（L1），Agent OS 不托管。

Codex 侧的依据见 [exec-server 说明](https://github.com/openai/codex/blob/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs/exec-server/README.md)与 [app-server 说明](https://github.com/openai/codex/blob/45b87b451a4770c15f586c16b14eadedf3765913/codex-rs/app-server/README.md)。

---

[上一篇](12-implementation-plan.md) · [提案索引](README.md) · [下一篇](14-sandboxes.md)

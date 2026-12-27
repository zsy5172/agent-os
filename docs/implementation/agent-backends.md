---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-24
---

# Codex 后端的实现

本篇记录 [13](../proposals/13-agent-backends.md) 如何落到代码：宿主侧的 Codex 账号进程、实例内执行服务的中继、线程绑定与恢复、L3 主后端的分批、结算与投递、L2 受管子会话、交接、管理端接口和验收测试。它建立在 [Runtime](runtime.md)、[管理端后端](admin-backend.md)、[存储](storage.md) 和 [管理 Agent 与实例间消息](main-agent.md) 之上。

提案没有规定、由本实现自定的细节标了“自定”，汇总在[自定的默认值](#自定的默认值)。固定版本为 Codex 0.178.0。

## 范围

| 提案内容 | 本篇实现 |
| --- | --- |
| L1 普通程序 | 不需要新代码，原生 Shell 照常运行任何程序 |
| 账号与宿主权限 | 每账号一个 app-server 进程，独立系统用户、独立 `CODEX_HOME` 和临时目录，生成的配置关闭记忆、插件、技能、hooks、MCP 等，启动后核对生效配置。设备码登录、官方密钥引用、退出、失效与换身份 |
| 执行环境与中继 | 每个实例代次一个回环 WebSocket 监听和随机令牌，经 `Supervisor::exec` 启动实例内的 `codex-exec-server --listen stdio`，逐条消息转一行 JSON-RPC |
| 线程绑定与恢复 | 注册、选定、核对、派发四步，L2 与 L3 共用。旧代与已交接线程的迟到事件只归档 |
| L3 主后端 | 收件、分批、派发、追加、取消、结算、自动回复与抑制，Runtime 与 app-server 重启后的对账 |
| L2 受管子会话 | `agent backend list/start/status/send/events/interrupt/resume/close`，终态只通知父会话一次 |
| 交接 | 更换主后端或账号时预检、等旧回合结束、同一事务切换、交接摘要 |
| 管理端 | 账号增删、登录、退出、状态；实例的主后端、账号和 Codex 补充要求；提示词预览；会话、请求与事件；中断主线程 |

不做的部分见[限制](#限制)。

## 结构

```text
crates/agent-os/src/
  backend/
    mod.rs          能力声明、会话角色与请求终态的公共类型
    jsonrpc.rs      按行分隔的 JSON-RPC 客户端：请求关联、通知分发、拒绝对方请求
    codex/
      mod.rs        Hub：按账号管理 app-server 连接，按实例代次管理执行环境
      account.rs    账号进程：目录、系统身份、生成配置、初始化与核对、登录、退出、重启
      relay.rs      执行中继：回环监听、令牌、消息与行的转换、撤销
      binding.rs    线程绑定：环境注册与核对、线程新建或恢复、选回环境、核对、派发参数
      proto.rs      用到的 Codex 协议字段与解析
      instructions.rs  开发者说明：环境说明、管理说明、管理员补充要求
      fake.rs       只供测试的进程内模拟 app-server，回合结果由测试安排
  runtime/
    codex_loop.rs   L3 主后端循环：分批、派发、追加、结算、对账
    backend_cli.rs  L2：agent backend 的宿主端
    store_backend.rs  后端存储公共类型与共享事务工具
    store_backend/    账号、会话、请求、事件、结算的持久化模块
  admin/codex.rs    账号与后端相关的管理端接口
```

`supervisor::Supervisor` 增加 `exec(instance, epoch, argv)`，返回一条连着实例内新进程标准流的管道（`ExecIo`，与 bridge 的 `BridgeIo` 相同，另带 stderr）。虚拟机经 vsock 的执行端口由 daemon 启动程序，容器用 `runc exec`（[命令通道](isolation.md#命令通道)、[调用](isolation.md#调用)）。进程在 `/workspace` 以实例 root 运行，带 `PATH`、`HOME`、`LANG`，不经过实例网络。只供测试的宿主进程启动器在实例工作区目录里直接在宿主运行同样的命令。模拟驱动返回不可用。执行前核对实例仍处于该代次的运行状态，否则拒绝。

实例以 systemd 为 PID 1（见 [Runtime](runtime.md)）。执行服务不是单独的 unit，systemd 不会重启它；它只活到标准流关闭或沙箱停止。Codex 执行的命令是这个执行服务的子进程。需要长期运行的程序由 Codex 自己用普通 Linux 工具安排，宿主不介入。

### 接口草案如何落地

提案的 `AgentBackend` 与 `Session` 是草案。目前只有 Codex 一个后端，两组方法分在三处：`codex::Hub` 管账号连接（启动、核对、重启、登录）和实例代次的执行环境；`codex::binding` 管线程的新建、恢复、选回环境与核对；回合的派发、追加、中断、归档和按线程订阅事件在 `runtime::codex_loop` 与 `runtime::backend_cli` 里直接调用 app-server。能力声明 `backend::Capabilities { stream_events, follow_up, steer, interrupt, resume }` 对 Codex 0.178.0 全部为真。出现第二个后端时再抽出特征（自定）。

## 数据表

迁移版本 5，SQLite 和 PostgreSQL 同时增加，内容相同。版本 7 给 `backend_requests` 加 `conn_tag` 和 `interrupt_sent` 两列（见[结算](#结算)）。

| 表或字段 | 用途 |
| --- | --- |
| `codex_accounts` | 账号 ID、系统用户号 `uid`（唯一）、显示名、方式（`chatgpt` 或 `api_key`）、密钥引用 `api_key_connection`（`api_key` 时为模型连接名）、状态（`logged_out`、`pending`、`ready`、`error`）、身份（登录方式、邮箱、套餐、工作区，`account/read` 的结果）、诊断、时间 |
| `instances.codex_account`、`instances.codex_prompt`、`instances.main_session` | 实例选用的账号、管理员为 Codex 写的补充要求、当前 L3 主会话 |
| `instance_configs.codex_account`、`instance_configs.codex_prompt` | 配置修订同时保存，恢复修订时一起恢复 |
| `backend_sessions` | 本地会话：实例、角色（`main` 或 `sub`）、父会话、后端名和版本、账号与账号身份、Codex 线程 ID、工作目录、状态（`idle`、`running`、`blocked`、`detached`、`closed`、`handed_off`）、绑定代次、开发者说明摘要、交接摘要、下一个事件序号 `next_event`、时间 |
| `backend_requests` | 本地请求：会话、实例、代次、决策代号、类型（`turn` 或 `steer`）、本批消息 `batch`（会话记录序号的 JSON 数组）、交付上界 `upto`、L2 的输入正文 `input`、`auto_reply_to`、原路由、客户端消息 ID（唯一）、Codex 回合 ID、阶段（`pending`、`submitted`、`running`、`completed`、`interrupted`、`failed`、`unknown`）、最终回答、诊断、是否已通知父会话、派发时的账号连接标记 `conn_tag`、是否发过 `turn/interrupt` 的 `interrupt_sent`、时间 |
| `backend_events` | 会话内递增序号、请求、类型（`started`、`progress`、`output`、`retry`、`error`、`completed`、`interrupted`、`failed`、`blocked`、`unknown`）、Codex 回合与项 ID、内容（JSON）、时间。每个会话保留最近 2000 条（自定） |
| `outbox.request_id` | 自动回复对应的本地请求。部分唯一索引 `outbox_auto_reply ON outbox(instance_id, reply_to, request_id, kind) WHERE request_id IS NOT NULL` 保证重复终态和重启对账只写一条 |

本地会话 ID 显示为 `s<id>`。

## 账号进程

### 目录与系统身份

`[codex] accounts_dir`（默认 `/var/lib/agent-os-codex`，自定）下每个账号一个目录，属主是该账号的系统用户，权限 0700：

```text
<accounts_dir>/            root，0711
  <账号 ID>/               账号用户，0700
    home/                  HOME
    codex/                 CODEX_HOME：config.toml、environments.toml、auth.json、线程记录
    tmp/                   TMPDIR
```

系统用户号从 `uid_base`（默认 64000）往上取，组号相同（自定）。删除账号不删目录，新账号的号要高过数据库里和留下的目录里用过的每一个，读不到别人留下的凭据；重新建同名账号时沿用它的目录原来的号。Runtime 以 root 启动 app-server，`setgroups([])`、`setgid`、`setuid` 后执行（标准库的 `uid`/`gid` 设置在 root 下先清空附加组），环境变量只保留 `PATH=/usr/local/bin:/usr/bin:/bin`、`HOME`、`CODEX_HOME`、`TMPDIR`、`LANG=C.UTF-8`，以及 `[codex] pass_env` 列出的名字（用于代理和证书，自定）。标准流以外的文件描述符都带 `CLOEXEC`，数据库、实例目录和其他账号目录对该用户不可读。Runtime 不是 root 时 Codex 后端不可用，管理端显示原因。系统身份隔离只能在代码里为测试关闭，配置文件不能选择（与 [Runtime](runtime.md) 的宿主进程启动器相同）。

### 生成的配置

每次启动前覆盖写入，账号用户只读：

```toml
# config.toml
approval_policy = "never"
sandbox_mode = "danger-full-access"
cli_auth_credentials_store = "file"
check_for_update_on_startup = false
web_search = "disabled"

[features]
memories = false
plugins = false
remote_plugin = false
apps = false
hooks = false
browser_use = false
computer_use = false
image_generation = false
skill_mcp_dependency_install = false
tool_suggest = false
browser_use_external = false
in_app_browser = false
in_app_local_automation = false
daemon_auto_start = false
daemon_updates = false
shell_snapshot = false
workspace_dependencies = false

[memories]
generate_memories = false
use_memories = false

[skills.bundled]
enabled = false
```

```toml
# environments.toml
include_local = false
```

配置不含 `mcp_servers`、模型提供方和源站地址。启动后用 `config/read` 核对 `features.memories`、`features.plugins`、`features.hooks`、`memories.*`、`skills.bundled.enabled` 的生效值，任一项不符就把账号标为 `error` 并结束进程。`web_search` 是模型服务端的工具，不在宿主执行，首版关闭（自定）。0.178.0 默认开启的功能中，浏览器、守护进程、本机自动化、Shell 快照和依赖安装无法确认执行位置，一并关闭（自定）。多 Agent 协作工具在实例内执行（已实测），保留。

### 初始化与版本

`initialize` 带 `clientInfo {name: "agent-os"}` 和 `capabilities {experimentalApi: true}`，随后发 `initialized`。响应的 `userAgent` 中的版本号必须等于 `[codex] version`，否则账号为 `error`。之后 `account/read` 取登录状态和身份。

进程退出时，关联的会话标为 `blocked`，未结算的请求留给对账。Runtime 按 1、2、4 … 60 秒退避重启进程（自定），重启后重新注册环境、重新载入线程。

### 登录与退出

- **ChatGPT**：`POST /api/codex/accounts/{id}/login {"type":"chatgpt"}` 调用 `account/login/start {type:"chatgptDeviceCode"}`，验证地址和一次性代码只在这次响应里返回给发起的管理员，不写入数据库、审计或日志。验证地址必须是 `https://auth.openai.com/` 或 `https://chatgpt.com/` 下的地址，否则取消登录并报错（自定）。收到匹配 `loginId` 的 `account/login/completed` 后用 `account/read` 核对，成功则为 `ready` 并保存身份。
- **API Key**：账号方式为 `api_key` 时，密钥引用是 `[[model_connections]]` 里一个连接的名字。先检查该连接：`kind` 必须是 `openai` 或 `responses`（自定：两者用同一个 OpenAI 密钥），`base_url` 未设置或等于 `https://api.openai.com/v1`。不满足时在读取密钥前拒绝。通过后按连接的 `api_key_env` 或 `api_key_file` 读取密钥，经标准流交给 `account/login/start {type:"apiKey"}`。不设置任何源站。
- **退出**：`account/logout`，账号为 `logged_out`。
- **失效**：`account/updated` 或请求报未登录时，账号改为 `logged_out` 或 `error`，关联会话为 `blocked`，暂停新派发，来信照常入库。
- **换身份**：登录成功后的身份（方式、邮箱、工作区）与会话保存的账号身份不同，该会话不再派发，下一次派发按[交接](#交接)新建线程。

## 执行中继

每个实例代次一个绑定，键为（账号、环境 ID、沙箱 ID、代次），环境 ID 为 `<实例 ID>-e<epoch>`。

1. 在 `127.0.0.1:0` 监听，生成 32 字节随机令牌（十六进制）。
2. `environment/add {environmentId, execServerUrl: "ws://127.0.0.1:<端口>/", authBearerToken}`，随后 `environment/info` 检查可达。
3. 中继只接受回环来源。握手时用常数时间比较 `Authorization: Bearer <令牌>`，再核对实例仍在该代次运行。不符返回 401 或 410。
4. 每条接受的连接经 `Supervisor::exec` 在实例内启动一个 `env AGENT_OS_RELAY=<连接标记> <exec_server> --listen stdio`（连接标记是每条连接新生成的随机串，用来在实例内找到这个进程，自定）。WebSocket 的一条文本或二进制消息写为一行，消息内含换行时断开连接（一行 JSON-RPC 不能含换行），实例输出的一行发为一条文本消息。入站单条消息上限 16 MiB，出站逻辑上限 64 MiB，出站较大消息使用最多 1 MiB 的 WebSocket 连续帧。每方向最多组装或写入一条消息，无多消息队列。Main 共享 16 条连接槽；单条出站超过 256 KiB 时，先占用最多两个共享响应槽之一（两条合计最多 128 MiB），满额停读 stdout。等待共享槽、组装长行和发送长行合计限时 30 秒，短消息写入也限时 30 秒。stderr 分块记调试日志，每条连接最多 64 KiB。连接断开时结束该进程，残帧丢弃。
5. 停止、重建、归档或换代时撤销绑定：关闭监听，断开已有连接并结束进程。旧端口和令牌从此无效。

结束执行服务时先关闭它的 stdin（stdio 服务读到 EOF 就退出），5 秒后仍未退出再结束宿主侧的进程或连接（自定）。结束宿主侧不一定结束实例内的进程。所以每条连接结束后，不论宿主侧是否已退出，再经 `Supervisor::exec` 在实例内运行一段 `sh` 脚本：找出环境变量带本连接标记、而父进程不带的进程（即执行服务本身，不含它启动的命令），发 `SIGKILL`。执行服务已经退出时脚本什么也不做。脚本最多等 10 秒，失败只记日志（自定）。停机时的关机流程和沙箱删除会结束剩余进程。

同代断线后 Codex 会用同一地址和令牌重连，中继给新连接新开一个执行服务。原执行会话不能续接，断线时正在执行的命令由实例内进程结束，结果记为 `unknown`，见[结算](#结算)。

### 版本核对

注册环境前用 `Supervisor::exec` 在实例内运行 `<exec_server> --version`，输出中的版本必须等于 `[codex] version`。不符或无法运行时，该实例的会话为 `blocked`，诊断写进会话记录，不注册环境。

中继不改变固定 Codex 的 WebSocket 逻辑上限，原文件边界低于 48 MiB（Base64 和 JSON 后的上限才是 64 MiB）。较大响应不会阻塞另一连接的短响应；同一逻辑消息不能被其他消息插队。额度覆盖进程内中继载荷，不等于 RSS 上限；WebSocket 和内核缓冲仍产生额外固定／有界开销。

回环模拟测试用 stock tungstenite 接收超过 16 MiB 的 JSON 响应，并同时保持另一连接的短命令响应；同连接的后一条响应保持顺序。真实 Codex 读 37 MB 图片的结果见[验证记录](#真实-codex-验证记录)。

## 线程绑定

L2 和 L3 共用。

1. **注册**。L2 和 L3 共用上节的中继。同一实例代次并发绑定时，各会话在同一账号连接上共用一次成功的 `environment/add` 和 `environment/info`，连接更换后重新注册。
2. **选定**：
   - 新线程：`thread/start`，`cwd` 为工作目录（主线程 `/workspace`），`approvalPolicy: "never"`，`sandbox: "danger-full-access"`，`developerInstructions` 见[开发者说明](#开发者说明)，`environments: [{environmentId, cwd}]`。随后 `thread/memoryMode/set {mode: "disabled"}`。
   - 已有线程：核对会话的账号和账号身份与当前一致。`thread/read` 看线程是否已载入，未载入时 `thread/resume`，同时重新带上 `developerInstructions`：Codex 不保存开发者说明，不带就会在恢复后的第一次压缩时丢掉。确认没有进行中的回合后，`thread/settings/update {environments: [本代环境]}` 选回唯一环境。线程还有进行中的回合时先不选回、不核对：对账接上本会话的回合，等它结束后重新走选定和核对；不是本会话的回合时等它结束，期间不派发。
3. **核对**：`thread/read {includeTurns: false}` 的 `thread.environments` 必须恰好一项，环境 ID 与工作目录都与登记一致。连接状态用 `environment/status` 单独核对，`ready` 才派发。
4. **派发**：每次 `turn/start` 都带 `environments: [本代环境]`。派发前在同一事务核对会话仍是该实例的当前会话、代次和决策代号未变。

不调用 `thread/environment/attach`。`approvalPolicy` 和 `sandbox` 只由 Runtime 设置，实例没有修改它们的接口。

### 开发者说明

`codex::instructions::developer_instructions(inst)` 依次拼接：提案中的七行环境说明（最后一行是“运行 agent help 查看本机命令。”）；实例有管理权时附 [17](main-agent.md#管理-agent-看到什么) 的管理说明；管理员的 `codex_prompt`。不沿用原生后端的提示词。管理说明和硬件说明里有两句只适合原生后端（用 `agent wait` 等、作业结束会叫醒你），由 `prompt::for_codex` 换成结束回合和 `agent notify` 的写法：Codex 的命令不是作业，结束时不叫醒模型。子会话的环境说明改为说明自己是主 Agent 分派的子会话、最终回答交回主 Agent（自定）。主会话和子会话的环境说明都多一行：“执行环境断开导致命令失败或结果不明时，先查看命令是否已经生效，不要直接重跑。”（2026-12-18 加，见[结算](#结算)）。

文本的 SHA-256 存在会话上。说明变化（授予或收回硬件和管理权、改补充要求、升级到改过环境说明的版本）后，下一回合开始前换上新说明，线程和它的上下文都保留（2026-12-26 起，之前是按交接换新线程）。0.178.0 的 `thread/settings/update` 不能改开发者说明，做法是：

1. `thread/unsubscribe` 后带新的 `developerInstructions` 再 `thread/resume`。没有订阅者的空闲线程会按新参数重建，之后压缩时重写进上下文的就是新说明。
2. 选回环境后用 `thread/inject_items` 加一条开发者消息，先说明之前的开发者说明全部作废、下面没有的不要再照做，再附新说明全文，当前上下文里马上看得到。
3. 核对通过后更新会话上的摘要。中途失败时下一轮重做，最多重复一条同样的开发者消息。

子会话在重新绑定时同样处理。宿主对每个 `agent admin` 请求按当时的管理权判断，收回立即生效。

## L3 主后端循环

实例主后端为 `codex` 且处于运行状态时，`runtime::Manager` 为该代次启动 `CodexLoop`，不启动原生循环。循环沿用实例的 `delivered_seq`：序号不大于它的会话记录已交给某个回合。

### 收件与分批

1. 若 `delivered_seq` 之后有唤醒记录，按序号读取其后的最多 500 条可交付记录（`message.in`、`system`、`job`）。其他记录不占用本批名额。
2. 依次选入。遇到 `message.in` 时用 `runtime::auto_reply_allowed(source, kind)` 判断资格：第一条有资格的来信成为目标；遇到第二条有资格的来信就停在它之前，留到下一回合。
3. 同一事务中写入请求（阶段 `pending`，本批事件序号、交付上界、`auto_reply_to`、原路由、代次、决策代号、客户端消息 ID），并把 `delivered_seq` 推进到交付上界。
4. 渲染输入：第一行 `自动回复目标：m12` 或 `自动回复目标：none`（自定措辞），空一行，然后按 [02](../proposals/02-terminal-events.md) 逐条渲染本批记录。交接摘要作为系统记录，按序号随本批输入交付。

### 派发

发送前在一个事务中核对实例、会话和请求的状态，将待发请求改为 `submitted`，并记下当前账号连接的标记 `conn_tag`（本进程启动时生成的随机标识加连接序号，app-server 或 Runtime 重启后都会变，自定）。然后 `turn/start {threadId, clientUserMessageId: "<实例 ID>:r<请求 ID>", input, environments}`。收到回执后请求为 `running` 并记下回合 ID。回执是错误时请求为 `failed`，写一条系统事件说明原因。回执丢失（连接断开、超时 60 秒）时请求为 `submitted`，交给对账。同一线程有进行中的回合时不发 `turn/start`（该版本对进行中的线程会把它当作追加）。

### 追加

回合进行中到达新的有资格来信时，满足以下全部条件才 `turn/steer`：来源不是 `agent`；与当前目标的来源和发送方都相同；当前会话是主会话。先写一条 `steer` 请求，`turn/steer {threadId, clientUserMessageId, input, expectedTurnId}`。回执的回合 ID 与当前回合一致才把这条来信并入原请求的本批消息，推进 `delivered_seq`。明确被拒（回合已结束、ID 不匹配）时这条请求为 `failed`，来信留在队列。回执丢失时读取线程，查找当前回合里 `clientId` 等于该消息 ID 的 `userMessage`。服务重启时先核对尚未结算的追加，再结算原请求。只有在同一回合查到两条消息的客户端 ID 时才合并，否则结束追加请求，来信留在队列。

其他实例的来信、系统事件始终排队。

### 取消

`POST /api/instances/{id}/backend/interrupt` 或停机、换代、执行环境断开时发 `turn/interrupt {threadId, turnId}`。发送前在请求上记 `interrupt_sent`。回执只表示已提交，按匹配的 `turn/completed` 结算，取消与自然结束竞争时以实际终态为准。中断后调用 `thread/backgroundTerminals/clean`，结束回合留下的后台命令。

### 结算

收到 `turn/completed`，或对账从 `thread/read` 读到回合终态时，在一个事务里：

1. 请求阶段改为终态。已是终态的请求不再改变（重复终态只认第一次）。
2. 收集该回合的 `agentMessage`：通知收到的完整项与 `thread/read` 的项按项 ID 合并，增量只用于显示。
3. 以下情况请求为 `unknown`，不投递，写唤醒的系统事件：
   - 回合在派发后发生过本环境的 `thread/environment/disconnected`，或核对不到执行会话（自定：断线期间的命令结果无法核实）。
   - 回合终态是 `interrupted`，Runtime 没有为这个请求发过 `turn/interrupt`，而且当前账号连接的标记与请求上的 `conn_tag` 不同（含没有标记的旧请求）。这表示 app-server 或 Runtime 在回合中重启过，`interrupted` 是 Codex 推断的，命令是否执行完无法核实。诊断为“派发后账号连接变过（app-server 或 Runtime 重启），回合被中断，结果无法核实”。终态是 `completed` 或 `failed` 的照常结算；管理员或停机发过中断的，仍记 `interrupted`。
4. 只有同时满足以下条件才自动回复：状态 `completed`；该回合恰好一条 `phase` 为 `final_answer` 且正文非空的 `agentMessage`；请求的代次、决策代号与实例当前值一致；会话仍是当前主会话；`auto_reply_to` 非空；本实例 `outbox` 中没有指向目标来信、类型为 `reply` 或 `ask` 的显式出站记录（含 `held`）。满足时按原路由写出站记录（类型 `reply`，`request_id` 为本请求），实例间消息沿用 [17](main-agent.md#投递) 的投递和暂停规则。
5. 写一条会话记录 `backend.turn`（不唤醒、不交给模型），载荷含请求、终态、最终回答、是否已投递与原因。

`commentary`、`partial_answer`、`phase` 缺失的文字都不投递。多个或零个最终回答时只记录，诊断写入 `backend.turn`。

### 对账

循环启动（Runtime 重启、app-server 重启、新代次）时，对本会话所有 `pending`、`submitted`、`running` 的请求：

- 能读到线程：按客户端消息 ID 找到回合。回合已终止就按上节结算（旧代次的请求只归档，不投递）；仍在进行且代次一致就继续等待，并从本批会话记录里找回自动回复目标的来源与发送方，追加照常可用；代次不同就中断它并记 `unknown`。找不到回合时，只有与当前代次和决策代号匹配、没有 `conn_tag` 的 `pending` 请求可在核对执行环境后派发，其余请求记 `unknown`。
- 读不到线程：记 `unknown`。

`unknown` 的请求不自动重发，本批消息不再交付，会话记录里写一条唤醒的系统事件（自定）：结果未知，先查清已经生效的，再补做没做完的，不要重做，然后用 `agent reply` 回复列出的来信。

### 执行环境断开

回合进行中收到本代环境的 `thread/environment/disconnected` 时，立即把请求结算为 `unknown`（诊断同上，写唤醒的系统事件），在请求上记 `interrupt_sent` 并发 `turn/interrupt`。0.178.0 不会因此结束回合，不中断的话模型会在同一回合重跑结果未知的命令。之后到达的 `turn/completed` 不再改变请求。回合 ID 还不知道时（回执未到）先结算，`turn/started` 到达后再中断。L2 子会话同样处理，终态只通知父会话一次。

### 重试与错误通知

0.178.0 在模型请求出错时发 `error` 通知：`{error: {message, codexErrorInfo, additionalDetails}, willRetry, threadId, turnId}`。`willRetry` 为真表示 Codex 会自己重试，回合不结束（断网时按 5、10、20、40 秒再每 60 秒重试）。主会话和子会话收到属于当前回合的 `error` 时写一条后端事件：`willRetry` 为真记 `retry`，否则记 `error`，内容为 `message`、`details`（`additionalDetails`）和 `info`（`codexErrorInfo`）（自定）。不改请求阶段，不交给模型，回合照常按终态结算。管理页和 `agent backend status` 在未结算请求的最近一条事件是 `retry` 时显示“正在重试：原因”；网络恢复后有新的进度事件，提示随之消失。

### 换代与停机

实例停止、重启、重建或归档时，循环收到代次变化：中断进行中的回合，撤销中继绑定，L2 子会话标为 `detached`。`runtime::Manager` 为新代次启动新循环时不强行中止旧的 Codex 循环，保留旧循环直到它退出并完成这些收尾，再启动新主循环。下一代启动时分配新环境 ID，保留线程，重新走绑定四步。旧代回合的迟到事件只写进 `backend_events` 并归档。

## L2 受管子会话

实例内命令经 bridge 到宿主的 `runtime::backend_cli`：

| 命令 | 实现 |
| --- | --- |
| `agent backend list` | 实例设置了 Codex 账号时列出 `codex`、版本、账号状态和能力，否则提示管理员在实例设置里选择账号 |
| `agent backend start codex [--cwd DIR]` | stdin 为任务。持久化会话（角色 `sub`，父会话为调用方实例当前主会话或原生会话）和第一条请求，返回 `s4`，后台新建线程并派发 |
| `agent backend status sN` | 后端版本、会话状态、活动请求、能力。活动请求最近一条事件是 `retry` 时多一行 `retrying <原因>`。有已结束的回合时多一行 `last r5 completed`，写最近一个的结果 |
| `agent backend send sN [--steer]` | stdin 追加一条消息。忙时排队，当前回合结束后作为下一回合派发；带 `--steer` 时实时追加，回合已结束则返回 1 |
| `agent backend events sN [--after K]` | 按本地事件序号读取，最多 200 条；日志被截断时先输出缺失范围 |
| `agent backend interrupt sN` | 中断当前请求，等待终态最多 30 秒，超时输出 `unknown` |
| `agent backend resume sN` | 会话为 `detached` 或 `blocked` 时重新绑定本代环境，不能恢复时说明原因 |
| `agent backend close sN` | 停止接收输入，等进行中的回合结束后归档线程，会话为 `closed`，历史保留 |

每个命令按调用方实例校验：会话必须属于调用方实例、角色为 `sub`，代次与当前一致或已 `resume`。L2 命令不能操作主会话，也不能操作其他实例的会话（返回 1，“没有会话 sN”）。账号取实例设置，未设置时 `start` 返回 1。

事件：`item/completed` 的 `agentMessage` 记为 `output`，命令执行、文件修改等其他项记为 `progress`（内容只保留类型、命令、退出码和截断的输出），回合开始记 `started`。请求终态在结算事务里写一次 `completed`、`interrupted`、`failed` 或 `unknown` 事件，并向父实例写一条唤醒的系统事件 `[backend s4 completed: <最终回答首行>]`（自定措辞），用请求上的“已通知”标记保证只写一次。子会话的回答不进出站队列。

## 交接

修改实例的主后端或 Codex 账号时：

1. **预检**：目标为 `codex` 时，`[codex]` 已配置、账号存在且为 `ready`、Hub 可用；目标为 `native` 时模型连接有效。失败返回 422，原主会话不变。
2. **旧回合**：当前主会话有进行中的请求时返回 409 `handoff_pending`，管理员先中断或等它结束（自定：不在后台排队交接）。
3. **切换**：一个事务里写新配置修订、`bump_decision`、旧主会话改为 `handed_off`、清空 `main_session`，并写一条交给模型的系统事件 `handoff`，正文是交接摘要：原后端、原线程、最近 10 条来信与出站的首行、结果未知的请求（自定）。实例绑定旧账号的 L2 会话改为 `closed`，不跨账号恢复。
4. 新后端从 `delivered_seq` 之后继续，交接摘要随第一回合交付。旧会话的迟到事件只归档。

账号换身份走第 3、4 步，不改配置。开发者说明变化不交接，见[开发者说明](#开发者说明)。

## 管理端接口

| 接口 | 说明 |
| --- | --- |
| `GET /api/codex/accounts`、`POST /api/codex/accounts` | 列出、新建账号：`{"id", "name", "method": "chatgpt"\|"api_key", "api_key_connection"}` |
| `GET /api/codex/accounts/{id}`、`DELETE /api/codex/accounts/{id}` | 详情（状态、身份、使用它的实例），删除（仍被实例引用时 409） |
| `POST /api/codex/accounts/{id}/login`、`POST .../logout` | 登录（ChatGPT 返回 `verification_url`、`user_code`）、退出 |
| `POST`、`PATCH /api/instances` | 主后端可选 `codex`，增加 `codex_account`、`codex_prompt`（0 到 20000 字符，自定）。主后端为 `codex` 时必须有账号 |
| `GET /api/instances/{id}/prompt-preview` | 主后端为 `codex` 时返回待使用的开发者说明 |
| `GET /api/instances/{id}/backend` | 主会话、子会话、最近的请求。未结算的请求最近一条事件是 `retry` 时带 `retrying: {message, at}` |
| `GET /api/instances/{id}/backend/sessions/{sid}/events?after=&request=` | 会话事件，每次最多 200 条；给出 `request` 时只取这个请求的。会话页的“Codex 执行过程”用它 |
| `POST /api/instances/{id}/backend/interrupt` | 中断主线程当前回合 |

账号的增删、登录、退出写审计，详情不含验证地址、一次性代码和密钥。`agent admin create --backend codex --account A` 与网页新建走同一校验。

## 配置

```toml
[codex]
app_server = ["/usr/local/bin/codex", "app-server"]
exec_server = "/opt/agent-os/bin/codex-exec-server"   # 实例内路径，来自只读工具目录
version = "0.178.0"
accounts_dir = "/var/lib/agent-os-codex"
uid_base = 64000
pass_env = []                              # 例如 ["SSL_CERT_FILE"]
# http_proxy = "http://127.0.0.1:7890"
# code_mode_host = "/opt/codex-0.178.0/codex-code-mode-host"
```

没有 `[codex]` 节时 Codex 后端不可用，主后端只能选 `native`。宿主与工具目录里的 `codex` 由管理员放置同一版本，见[限制](#限制)。

`http_proxy` 是 app-server 访问 OpenAI 用的代理，写法见 [Runtime 的“代理”](runtime.md#代理)。写了就由它决定 app-server 的 `HTTPS_PROXY`，本机地址不走代理，`pass_env` 里的代理变量不再传递。不写时仍可用 `pass_env` 传代理变量。

`code_mode_host` 是宿主上 `codex-code-mode-host` 的路径（自定）。0.178.0 的 app-server 要靠它执行命令，缺了它账号照样登录、回合照样开始，模型却不能执行命令。

- 不写时取 `app_server[0]` 解开符号链接后所在目录里的 `codex-code-mode-host`。`app_server[0]` 不含 `/` 时先在 `/usr/local/bin:/usr/bin:/bin` 里找，与启动 app-server 时的 `PATH` 相同。
- `app_server` 是包装脚本时推不出真实目录，要写明这个路径。写空字符串表示不检查。
- 写了就必须是绝对路径，否则配置无效。

Runtime 每次读状态时检查这个路径是不是可执行的普通文件（自定：随时检查，放回后不用重启服务问题就消失）。找不到时：

- `GET /api/meta` 的 `codex.problem` 写明原因和期望的路径；
- 每个账号详情的 `diagnostic` 没有别的错误时也写这个原因；
- 只报告，不拒绝启动账号进程，也不改配置关闭 `code_mode_host` 功能。要不要拒绝由 Eric 定，关闭该功能的做法没有验证过。

## 自定的默认值

| 项目 | 取值 |
| --- | --- |
| 接口草案 | 只有一个后端，方法落在 `codex::Hub`，出现第二个后端时再抽特征 |
| 账号目录 | `/var/lib/agent-os-codex`，账号目录 0700 |
| 系统用户号 | 从 `uid_base`（64000）往上取，不重复使用，组号相同 |
| 传给 app-server 的环境变量 | 固定的 5 个加 `pass_env` |
| 凭据存储 | `cli_auth_credentials_store = "file"`，在账号目录里 |
| 网页搜索 | 关闭 |
| 进程重启退避 | 1、2、4 … 60 秒 |
| 设备码验证地址 | 只接受 `https://auth.openai.com/`、`https://chatgpt.com/` |
| 官方 API 地址 | `https://api.openai.com/v1`，或连接未设置 `base_url` |
| 中继限额 | 入站 16 MiB，出站逻辑 64 MiB、物理片段 1 MiB，宿主共享 16 条连接及 2 个大出站槽，超限等待 30 秒，stderr 每连接 64 KiB |
| 执行服务的结束 | 先关 stdin，5 秒后结束宿主侧的进程；再在实例内按连接标记结束执行服务 |
| 执行服务的工作目录 | `/workspace` |
| 输入信头 | `自动回复目标：mN` 或 `自动回复目标：none` |
| 派发回执等待 | 60 秒 |
| 客户端消息 ID | `<实例 ID>:r<请求 ID>` |
| 断线期间的回合 | 结算为 `unknown`，不投递 |
| 结果未知时 | 写一条唤醒的系统事件 |
| 子会话说明 | 说明是主 Agent 分派的子会话，最终回答交回主 Agent |
| 子会话事件保留 | 每会话 2000 条，`events` 每次最多 200 条 |
| 子会话终态通知 | `[backend sN <终态>: <最终回答首行>]` |
| 交接时有进行中的回合 | 返回 409，由管理员中断或等待 |
| 交接摘要 | 原后端、原线程、最近 10 条往来的首行、结果未知的请求 |
| `codex_prompt` 长度 | 0 到 20000 字符 |

## 验收对应

| 验收 | 测试 |
| --- | --- |
| A18 | `tests/a18_backends.rs`：模拟 app-server 验证 L2 的取消、进度、恢复，L3 的唯一主会话与回复去重。真实 Codex 下的子会话见[真实 Codex 验证记录](#真实-codex-验证记录) |
| A25 | 不在 CI：需要真实 Codex，结果见[真实 Codex 验证记录](#真实-codex-验证记录)。内置的搜索、MCP、hooks、插件和技能在生成的配置里关闭 |
| A53 | `tests/a53_codex_peers.rs`：两个 Codex 主后端实例，模拟 app-server 给固定回答；委派后自动回复一次即停止，回合中 `ask` 抑制自动回复，对方的回答送回 |
| A60 | 模拟部分在 `tests/a53_codex_peers.rs`：同账号两实例各自的线程与环境、工作目录、记忆关闭、来信不串；版本核对见 `backend/codex` 的单元测试。真实 Codex 下读各自的 `AGENTS.md` 不在 CI，按[本地验证真实 Codex](#本地验证真实-codex)，结果见[真实 Codex 验证记录](#真实-codex-验证记录) |
| A61、A62 | `tests/a61_rebind.rs`：换代后新环境、沿用原线程、旧回合中断且不回复新来信；中继断开记 `unknown`、立即中断回合、不重放；app-server 崩溃后进行中的请求记 `unknown`（Runtime 没发过中断），对账并恢复原线程；管理端发过中断后再崩溃仍记 `interrupted`；正常停服务时不暂停、不写系统记录、不唤醒管理 Agent，账号进程真的起不来时照旧记录；重启后账号进程启动慢时只等待，不暂停、不唤醒管理 Agent，就绪后自行回复。Runtime 重启、核对途中进程退出和子会话等待见 `runtime/codex_loop` 与 `runtime/backend_cli` 的单元测试。真实实例的停启、重建、归档恢复、原地接管、中继断开和断网在[真实 Codex 验证记录](#真实-codex-验证记录)里手工验证；宿主重启没有验证 |
| A63、A64、A65 | `tests/a63_auto_reply.rs`：同批的 `send`、`progress` 与控制台来信分两回合按原路回复，启动事件和单独的 `reply` 不自动发信；其余细节见 `runtime/codex_loop` 与 `runtime/store_backend` 的单元测试 |
| A66 | `tests/a66_handoff.rs`：预览、预检失败保留原会话、进行中的请求返回 409、交接摘要、换账号关闭子会话、恢复修订、管理 Agent 新建 Codex 实例；旧线程迟到事件只归档见 `runtime/codex_loop` 的单元测试 |
| A67 | 中继的分帧、超长消息、断流在 `backend/codex/relay` 的单元测试；arm64 与替代方案对照未做 |
| A68 | `tests/a68_accounts.rs`：模拟 app-server 的设备码与密钥登录、自定义地址在读密钥前拒绝、退出、两账号互不影响、删除仍被引用的账号；L2 越权见 `runtime/backend_cli` 的单元测试 |

## 实现记录

（全部完成后补充最终提交、测试环境与结果。下面按批记录实现中自定的细节。）

主后端循环（第四批，`runtime/codex_loop.rs`）：

- `Manager` 按（代次、主后端）记录每个实例的循环，主后端改变时停掉旧循环再启动新的。没有 `[codex]` 时主后端为 `codex` 的实例不启动任何循环。`[codex]` 存在时服务启动即为所有账号启动 app-server，退出时关闭。
- 循环每轮先检查代次、运行状态和主后端，再确保主会话与绑定。主会话不存在时只在账号为 `ready` 时新建。账号或身份与主会话不一致时，没有进行中的请求才交接（与管理端交接共用 `Store::handoff_main`），否则先等请求结算。只有开发者说明摘要不一致时重新绑定，不换线程。
- 交接摘要以交给模型、唤醒的系统事件 `handoff` 写入会话记录，因此作为新线程第一回合的一部分渲染，不另外拼在输入最前面。新主会话的 `handoff_summary` 保存同一段文字供管理端查看。
- 绑定前等账号进程就绪最多 2 秒（自定）。仍未就绪，或核对途中进程退出，都只是等待：实例不进入 `paused`，不唤醒管理 Agent，在本实例有新通知、账号连接变化或 5 秒后重试。服务刚重启时库里的账号状态还是上次的 `ready`，所以按连接是否已建立判断；小内存设备上 app-server 启动可能超过 2 秒。
- 不能派发时记一条不唤醒的系统事件，同一原因只记一次：`Codex 主后端等待：<原因>` 或 `Codex 主后端暂停：<原因>`（自定措辞）。
- 账号进程连着、注册执行环境或核对线程却失败时，或 Codex 后端不可用时，实例进入 `paused`，原因以 `Codex 核对失败：` 开头，并唤醒管理 Agent（[暂停](runtime.md#暂停)）。循环照常重试，绑定成功后改回 `waiting`；之后因其他原因（例如账号未就绪）不能派发时也先改回 `waiting`。原因的前缀让服务重启后的新循环认出这是自己造成的暂停。
- 执行环境用连接编号判断是否已注册在当前连接上。不用连接对象的地址，因为旧连接释放后新连接可能复用同一地址，导致漏注册。
- 追加只看交付位置之后的第一条记录，每条记录只尝试一次；不满足条件的来信留到当前回合结束后的下一批。
- 停止、换代或改回原生时中断进行中的回合，最多等 5 秒（自定）它的终态并结算，等不到留给下一代对账；若沙箱代次真正终止，则撤销该代执行环境并脱离该代子会话；仅切换主后端时保留仍运行的同代共享中继；独立巡检负责在之后的沙箱停机或换代时回收，包括只有 L2 子会话的实例。
- 服务正常退出（`SIGTERM`、`SIGINT`）时，`Hub::shutdown` 先标记“正在退出”，再关 app-server 和中继。主后端循环和子会话驱动见到这个标记就直接结束：不暂停实例，不改会话状态，不写系统记录，不唤醒管理 Agent，也不中断进行中的回合。进行中的请求留给重启后的对账，与以前一样。不是退出时账号进程出问题，照旧暂停或记录原因。
- `runtime::codex_loop::interrupt_main` 供管理端中断主线程的当前回合。


L2 子会话（第五批，`runtime/backend_cli.rs`）：

- 命令只读写数据库并立即返回；每个子会话在宿主上有一个驱动任务（`Subs::kick`），负责绑定、按顺序派发、等终态、结算。驱动在没有未结请求时退出，下一条命令再启动它；服务启动时为状态是 `idle`、`running`、`closing` 的子会话各启动一次。这时账号进程还没就绪就一直等，不标为 `blocked`；进程启动失败、账号变为 `error` 后才阻塞。
- 子会话与主会话共用本代执行环境，线程用子会话自己的开发者说明和工作目录。驱动每秒检查一次会话与实例代次（自定），代次变化或实例停止时中断进行中的回合、会话改为 `detached`。
- `close` 先把会话改为 `closing`（自定的中间状态）：拒绝新输入，进行中的回合照常结束，排队未派发的输入结算为 `interrupted`，最后归档线程、会话为 `closed`。
- `send --steer` 不写请求，只在事件日志记一条 `input`；回执的回合 ID 不一致或已无进行中的回合时返回 1。
- `resume`：账号已更换或身份变化时拒绝；否则会话改到当前代次、状态 `idle`，驱动重新走绑定四步并按主会话的规则对账。
- 输出格式（自定）：`start` 输出 `s4`；`send` 输出 `r5 queued` 或 `r4 steered`；`interrupt` 输出 `r4 <终态>` 或 `r4 unknown`；`events` 每条一行 `[序号] 类型 r<请求> …`，日志被截断时先输出 `[事件 A 到 B 已截断]`。

管理端交接与接口（第六批，`manage/codex.rs`、`admin/codex.rs`）：

- 交接在修改配置的同一事务里完成：`PATCH /api/instances/{id}` 改变主后端，或主后端为 `codex` 时改变账号，就在写新配置修订的事务里调用 `store_backend::handoff_tx`（与主循环的 `handoff_main` 共用）。主后端为 `native` 时只改账号不交接，只关闭旧账号的子会话。恢复配置修订走同一路径，修订里的 `codex_account`、`codex_prompt` 一起恢复。
- 预检的错误码（自定）：`[codex]` 未配置或账号进程不能启动为 `codex_unavailable`，账号不存在为 `account_missing`，账号不是 `ready` 为 `account_not_ready`，改回原生时模型连接无效为 `model_invalid`，均为 422。主后端为 `codex` 却没有账号为 400 `codex_account_required`。新建实例时只要求账号存在，不要求已登录。
- `PATCH` 里 `codex_account` 为空字符串表示清除。
- 交接关闭的子会话如果还有未结算的请求，由子会话驱动中断进行中的回合，并把这些请求结算为 `interrupted`，父会话照常收到一次终态通知。服务启动时也为这类会话启动驱动。
- 账号 ID 为 1 到 32 个小写字母、数字或连字符，不以连字符开头；显示名默认等于 ID。`api_key` 账号在新建时就检查密钥引用的连接，自定义地址此时即被拒绝。登录方式必须与账号方式一致。登录或退出前等账号进程就绪最多 10 秒。删除账号同时停止它的 app-server，账号目录保留。
- 接口返回的字段：账号详情另带 `users`（使用它的未归档实例）和 `process`（`running`、`starting`、`unavailable`）；`GET .../backend` 返回 `main_session`、最近 5 个已交接的主会话 `previous_main_sessions`、最近 50 个子会话和主会话最近 20 个请求；`events` 返回 `items`、`first_seq` 和 `truncated`，会话 ID 可写 `s4` 或 `4`；`interrupt` 返回 `{"interrupted": bool}`，没有进行中的回合时为 `false`，审计结果为 `noop`。`prompt-preview` 增加 `backend` 和 `codex`（开发者说明与摘要）。`/api/meta` 增加 `codex`（是否配置、版本、不可用原因）和 `limits.codex_prompt_chars`。
- `agent admin create --backend codex --account A` 中 `--prompt-file` 的内容作为 Codex 补充要求，原生提示词用默认值；`show` 增加 `codex_account`。
- 集成测试的模拟 app-server 按账号分开（`fake::FakeAccounts`），各账号的登录状态、线程与环境互不相通。

验收测试（第七批）：

- `tests/a18_backends.rs`、`a53_codex_peers.rs`、`a61_rebind.rs`、`a63_auto_reply.rs` 用进程驱动：真实的 `agent` init、bridge 和中继进程，账号进程换成按账号分开的模拟 app-server。实例内的 `codex` 换成测试写的脚本，`--version` 输出固定版本，作为执行服务时原样回显（模拟 app-server 不经中继执行命令）。实例里的 `agent` 命令经宿主接口直接调用。
- 测试中发现并修正：主循环换代时可能先把子会话标为 `detached`，子会话驱动见到 `detached` 就退出，进行中的回合没有被中断，`resume` 后驱动还沿用旧绑定一直等它。现在 `detached` 与换代同样中断进行中的回合；绑定记下代次，`resume` 换代后重新绑定并对账。
- 测试环境：Ubuntu 24.04 x86_64 容器，Rust stable，SQLite 与 PostgreSQL 16 各跑一遍全部测试。真实实例、真实 Codex 与 OpenAI 不在其中。
- 验证后的修正（2026-12-18）：测试的 `Harness::restart` 像服务收到 `SIGTERM` 一样先调 `Hub::shutdown`，进程驱动启动时先核对实例（与 `service::run` 相同）。进程驱动不能原地接管，重启后实例重新开机；原地接管只手工验证。模拟 app-server 没有子进程，测试在关掉账号进程后用 `crash` 让连接断开。缺 `codex-code-mode-host` 的检查见 `backend/codex/account` 的单元测试和 `tests/a68_accounts.rs`。回合中重启记 `unknown`、执行环境断开后中断回合，主会话见 `tests/a61_rebind.rs` 与 `runtime/codex_loop` 的单元测试，子会话见 `runtime/backend_cli` 的单元测试。模拟 app-server 的 `mute_interrupt` 让 `turn/interrupt` 不发终态通知，用来模拟中断后通知送达前进程退出。

### 本地验证真实 Codex

真实账号测试需要能联网的宿主。

1. 宿主安装与 `[codex] version` 相同版本的 `codex`（默认 `/usr/local/bin/codex`），从同版本 Linux musl 包取出 `bin/codex-exec-server`，用 [安装脚本](release.md#安装脚本) 安装到执行主机。检查宿主 `codex --version` 与实例内 `codex-exec-server --version` 的版本号一致。0.178.0 还需要同一发行版的 `codex-code-mode-host`，放在宿主 `codex`（解开符号链接后）的同一目录，官方的 `codex-package-<架构>` 归档里有，单独的 `codex-<架构>` 二进制没有。`app_server` 是包装脚本时在 `[codex] code_mode_host` 写明它的路径（见[配置](#配置)）。实例内不需要它。
2. 配置里加 `[codex]`，按需设置 `pass_env`（代理、证书），重启服务。`GET /api/meta` 的 `codex.problem` 应为空；缺 `codex-code-mode-host` 时这里会写明期望的路径。
3. `POST /api/codex/accounts` 新建 `chatgpt` 账号，`POST .../login` 拿到地址和设备码，在浏览器完成登录；账号状态变为 `ready`。另建一个 `api_key` 账号验证密钥引用。
4. 建两个主后端为 `codex`、同一账号的实例，在各自 `/workspace` 放不同的文件和 `AGENTS.md`，分别从控制台问“工作目录里有什么、`AGENTS.md` 要求什么”。各自只答自己的内容（A60）。
5. 对其中一个实例停启、重启服务、在回合中断网，检查 `GET /api/instances/{id}/backend` 的请求阶段：断线期间的回合为 `unknown`，之后不重放；新来信得到新回合的回复（A61、A62）。
6. 用 `agent backend start codex` 在实例里开子会话，验证进度、`interrupt`、`resume`（A18 的真实部分）。

### 真实 Codex 验证记录

2026-12-26 在一台 x86_64 宿主上按上面的步骤手工验证，虚拟机和容器各一个实例，另有一个容器实例在 1 GB 内存的 ARM64 执行节点（Orange Pi Zero 2W）上。codex 0.178.0 官方静态二进制，一个设备码登录的 ChatGPT 账号，宿主经 HTTP 代理访问 OpenAI（`pass_env` 传代理变量）。下面没有写明的，虚拟机和容器结果相同。

| 项目 | 结果 |
| --- | --- |
| 安装 | 只装 `codex` 时模型不能执行命令，补上 `codex-code-mode-host` 后正常，已写进第 1 步 |
| 登录 | 账号为 `ready`；app-server 以账号的系统用户运行，凭据文件为 0600；服务重启后仍为 `ready`。`api_key` 账号引用自定义地址的连接时被拒（422） |
| 执行位置（A25） | 命令、交互式终端、`apply_patch`、`view_image`、联网、`apt` 安装和 40 秒的长命令都在实例内完成。`uname`、`systemd-detect-virt` 和用户与实例一致 |
| 各自的目录（A60） | 同账号两个实例各自只读到自己的文件，遵守自己的 `AGENTS.md` |
| 读文件（A99） | 宿主同一路径放另一张图时，看到的是实例里的那张。10 MB 和 37 MB 的 PNG 经中继读出，内容回答正确，线程之后照常使用 |
| 来信 | 连发三条都答到；回合中补充的来信追加进当前回合；中断后命令的进程已结束 |
| 停启、重启、重建、归档恢复 | 沿用原线程，记得之前的约定和内容，`/workspace` 保留。停机时发来的信在启动后回复 |
| 回合中重启服务、结束 app-server、切断中继 | 请求记为 `unknown`，不重放。新回合先查已经生效的步骤，补做没完成的，再回复原来的来信。带时间戳的写入只执行一次 |
| 回合中账号进程断外网 60 秒 | Codex 自己重试，恢复后正常完成并回复 |
| 执行节点（ARM64） | 回合中重启节点服务、重启 Main、断网 40 秒，结果同上：三次写入各一行，三条来信都有回复 |
| 改 Codex 补充要求、更新程序 | 沿用原线程，下一回合按新的说明做 |
| 压缩 | 把阈值临时降到 18,000 token：回合中压缩后仍记得之前的内容，按当前的说明回答，自动回复正常 |
| 换主后端 | 改为原生再改回 Codex，两边都接上了原来的内容和约定 |
| 后台任务 | 后台监视用 `agent notify` 叫醒，约 7 秒后回复；写进被监视文件的指令没有被执行 |
| 当管理 Agent | 从一句话开始启用声卡、授权给 ARM64 节点上的实例录音，结束后收回并停用；新建虚拟机交给原生实例做定时检查，汇总后停机 |
| 子会话（A18） | 原生主 Agent 开子会话，进度、`interrupt`、之后再 `send` 都正常；实例停启后为 `detached`，`resume` 后沿用原线程，答出停机前让它记的数字 |

6 个线程共 451 万输入 token，98% 命中缓存（各线程 96% 到 99%），其中包括停启、换说明和压缩。

2026-12-28 用同一账号在一个容器实例上补测派发和追加中途强行结束 Main（`SIGKILL`）。每封来信要求往文件追加一行唯一的内容：

| 时机 | 结果 |
| --- | --- |
| 派发后、收到回执前（5 次），收到回执后（2 次） | 原请求记为 `unknown`，新回合先核实再补做。每行都只写了一次，每封来信都有一次回复 |
| 回合进行中追加两封补充 | 都并入当前回合，只回复一次，内容按补充后的要求 |
| 追加已收到回执 | 补充的来信算在原请求里，新回合按补充后的要求做完，两封都有回复 |
| 追加没有收到回执（先暂停 app-server） | 对账时没有在回合里查到，追加记为 `failed`，来信留在队列，下一回合照做并回复 |
| 上一个 app-server 还没退出 | 实例为 `paused`，原因写明线程仍被占用，旧进程退出后自动恢复 |
| 一条命令同时开两个子会话 | 两个都在同一实例里运行并完成，主会话汇总后回复 |

过程中修正的问题：

| 现象 | 处理 |
| --- | --- |
| 改补充要求或更新程序后换成新线程，之前的对话只剩摘要 | 重新绑定同一线程，见[开发者说明](#开发者说明) |
| 恢复线程后第一次压缩丢掉开发者说明 | `thread/resume` 总是带上说明 |
| 结果未知后模型只汇报“不确定”，不补做也不回复 | 系统事件写明先查、补做、再回复哪条来信 |
| 几条来信连发时，模型单独回复了追加的那条，最终回答就没有发给第一条 | 只看目标来信有没有单独回复过，见[结算](#结算) |
| 后台监视发现情况后没有办法叫醒自己 | 增加 `agent notify` |
| 执行节点还没连上时重启 Main，停用的实例变成 `error` 并通知 | 保持 `stopped`，见[执行节点](nodes.md) |

## 限制

- 没有对照 `stdio-mux` 和 `environments.toml` 的 `program` 方式（A67 的后半部分）。
- 已用 ChatGPT 账号在虚拟机、容器和 ARM64 执行节点上[验证](#真实-codex-验证记录)。没有验证：官方地址的 `api_key` 账号、真实限流、两个账号之间切换、宿主重启、ARM64 上的虚拟机。
- 缺少 `codex-code-mode-host` 时（0.178.0）只在 `/api/meta` 和账号详情里报告，不拒绝启动，账号状态仍按登录情况显示 `ready`（见[配置](#配置)）。`app_server` 是包装脚本又没写 `code_mode_host` 时，检查的是脚本所在目录，可能误报。
- 执行环境断开后中断回合，靠的是 0.178.0 接受 `turn/interrupt`。中断回执到达前模型已经发出的命令仍可能重跑一次；之后由开发者说明要求先查询。
- 发行包不含 Codex。执行文件名为 `codex-exec-server` 时直接运行，其他名称按旧 CLI 或包装脚本处理，添加 `exec-server` 子命令。
- 管理页前端后来另做，Codex 账号页见[管理端前端](admin-frontend.md)。

---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-26
---

# 管理 Agent 与实例间消息的实现

本篇记录 [17](../proposals/17-main-agent.md) 如何落到代码：管理权、`agent admin`、`agent send` 与 `agent peers`、实例间消息的投递与暂停、管理 Agent 看到的系统事件、审计与恢复。它建立在 [管理端后端](admin-backend.md)、[Runtime](runtime.md) 和 [存储](storage.md) 之上。提交、测试环境、结果和限制记在文末。

提案没有规定、由本实现自定的细节标了“自定”，汇总在[自定的默认值](#自定的默认值)。

## 范围

| 提案内容 | 本篇实现 |
| --- | --- |
| 授予与收回 | 数据库里的 `can_manage`，网页开关，转移在一个事务内完成，在途的停止、重建、归档操作使授予返回冲突 |
| 能做什么 | 单一的权限判断：网页操作者，或持有管理权、代次一致的实例 |
| 管理命令 | `agent admin` 的全部子命令、`--json`、`--key`、`--wait`、退出码 0/1/2/3/75/76/77 |
| 实例间消息 | `agent peers`、`agent send`，跨实例的 `reply`、`progress`、`ask`，同一事务投递，幂等，唤醒与不打断 |
| 防止往来不停 | 按实例对计数、暂停、`held`、恢复时按序补投 |
| 管理 Agent 看到什么 | 系统事件与唤醒规则，系统提示词附加说明 |
| 审计与恢复 | 审计操作者、配置修订历史与恢复、记忆旧版本、恢复归档 |
| 管理页 | 授予和收回管理权、查看修订及恢复等功能已接入[管理端前端](admin-frontend.md)，见[管理端接口](#管理端接口) |

[13](../proposals/13-agent-backends.md) 的 Codex 主后端后来在 [Codex 后端实现](agent-backends.md) 中完成：Codex 主会话的开发者说明附加管理说明，自动回复按 13 修订后的 L3 规则执行。

## 结构

```text
crates/agent-os/src/
├── manage/
│   ├── mod.rs        # Control：操作者、权限、审计、幂等，HTTP 与 agent admin 共用
│   ├── instances.rs  # 列表、详情、新建、修改、提示词、生命周期、修订、恢复归档、管理权
│   ├── memory.rs     # 记忆读写、删除、整理、旧版本
│   ├── peers.rs      # 实例间消息、暂停与恢复
│   ├── events.rs     # 发给管理 Agent 的系统事件
│   └── records.rs    # 管理权、修订、恢复归档、记忆旧版本的数据库读写
├── runtime/admin_cli.rs  # agent admin / send / peers / help 的参数解析与文本输出
└── admin/            # HTTP 处理函数变薄：解析请求，调用 Control，转换响应
```

`Control` 持有存储、生命周期、配置和记忆锁。服务启动时与 `Lifecycle` 一起创建，交给管理端 `AppState` 和宿主接口 `Api`，两边共用同一把记忆锁和同一份配置。配置重新加载时更新它。

### 操作者

| 操作者 | 来源 | 审计记为 | 幂等范围 |
| --- | --- | --- | --- |
| 网页管理员 | 通过 16 的登录和 CSRF 检查 | `admin:<会话前 12 位>` | `admin`（自定：只有一个管理员账号，所有会话共用一个范围） |
| 管理 Agent | bridge 绑定的实例和代次 | `agent:<实例 ID>`，代次写入审计详情 | `agent:<实例 ID>` |
| 宿主自己 | 自动恢复 | 不写审计 | `system:<实例 ID>` |

权限只在 `Control::authorize` 判断。实例操作者每次请求都重新读取实例：必须未归档、`can_manage` 为真、请求的代次等于当前代次，否则返回 77。帧里没有实例字段，身份只来自 bridge 绑定，所以伪造的实例 ID 无从传入。之后按本篇的限制检查目标：不能停止、重启、重建、归档或修改自己；没有的子命令（授予、收回、以 console 发信、读密钥、登录、执行命令等）一律 77。

### 错误与退出码

业务函数返回与 HTTP 相同的错误类型（状态码、错误代码、说明和附加字段）。`agent admin` 按状态码转成退出码：

| HTTP 状态 | 退出码 |
| --- | --- |
| 2xx | 0 |
| 400、413、428 | 2（用法或参数错误） |
| 403 | 77 |
| 409、412 | 3（冲突，stderr 给出当前修订号或版本） |
| 其他（404、422、500 等） | 1 |

75 和 76 由 daemon 决定，与 [Runtime](runtime.md) 相同。新建实例达到上限返回 422 `instance_limit`，所以以 1 退出。

## 数据表

迁移版本 4，SQLite 和 PostgreSQL 同时增加，内容相同。

| 表 | 变化 |
| --- | --- |
| `instances` | 增加 `can_manage`（默认 0）、`description`（默认空）、`archived_routes`（归档时保存的入口，JSON 数组，供恢复归档）。部分唯一索引 `instances_one_manager ON instances(can_manage) WHERE can_manage = 1` 保证最多一个管理实例 |
| `events` | 增加部分唯一索引 `events_agent_key ON events(external_id) WHERE source = 'agent'`。`external_id` 为 `<发送实例 ID>:<幂等键>`，因此同一发送方的同一个键在所有接收方中最多入库一次。原来的 `UNIQUE(instance_id, source, external_id)` 保留，`console` 和网关入口仍按接收实例去重 |
| `outbox` | `reply_to` 可为空。增加 `target_instance`、`target_seq`（对方入站事件序号，`held` 时为空）、`idem_key`、`digest`。`UNIQUE(instance_id, idem_key)` 使同一发送实例的同一个键只入库一次。状态增加 `held` |
| `operations` | `instance_id` 可为空（新建实例在分配 ID 前没有实例）。增加 `actor` 和 `digest`。唯一约束从 `UNIQUE(instance_id, idempotency_key)` 改为 `UNIQUE(actor, idempotency_key)` |
| `peer_pauses` | 新表：`instance_a`、`instance_b`（按 ID 排序）、`paused_at`、`resumed_at`、`resumed_by` |
| `memory_versions` | 新表：实例、文件、旧内容、旧内容的 SHA-256、操作者、时间 |
| `admin_audit` | 增加 `actor` |

SQLite 不能修改约束，`outbox` 和 `operations` 按“建新表、复制、删旧表、改名”重建，索引随后重建。PostgreSQL 直接改列和约束。迁移前已有的操作记为操作者 `legacy:<实例 ID>`，旧约束下不同实例可以用同一个键，换成新约束后不会冲突（自定）。

### events 和 operations 的唯一约束为什么要改

- `operations`：17 把幂等范围从“实例加键”改为“操作者加键”。新建实例在执行前还没有实例 ID，旧约束无法表达。同一管理员用同一个键对两个不同实例发请求，旧约束会当成两次操作，新约束按“同一操作者同一键、请求不同”返回冲突。宿主内部的自动恢复用 `system:<实例 ID>` 范围，不与管理员或管理 Agent 的键相撞。
- `events`：实例间消息的去重按“发送实例和键”，与接收方无关。旧约束包含接收实例，同一发送方用同一个键发给两个不同实例会入库两次。新的部分唯一索引在数据库层面保证一个键只投递一次；发送方的 `outbox` 唯一约束在同一事务里先判断，所以正常情况下返回冲突而不是违反索引。

## 生命周期操作与幂等

`operations` 同时保存生命周期操作和“修改类请求的结果”。

- **请求摘要**。按请求内容（命令、目标、参数、正文的 SHA-256）算出摘要。同一操作者同一键：摘要相同就返回保存的结果；摘要不同返回 409 `idempotency_conflict`（退出码 3）。
- **生命周期**（start、stop、restart、reset、archive）：与原来一样排入队列，返回操作 ID。“同一实例已有在途操作”的检查只看生命周期类操作，修改配置和记忆不会挡住启停。
- **新建实例**：在一个事务内分配 ID、写实例、写操作记录（状态 `succeeded`，结果为新 ID）并检查管理 Agent 的实例数上限。带 `--start` 时，在同一事务里用键 `<原键>:start` 写入待执行的启动操作，键已占用则整个新建请求回滚。重试返回同一个 ID，达到上限后仍可重放。
- **配置、提示词**：写入新修订和操作记录在同一个事务里。重试返回当时的修订号。
- **记忆写入和删除**：先写一条 `running` 的操作记录，带写入前后的 SHA-256（文件不存在记为 `absent`），再改文件，最后标为 `succeeded`。重试时如果记录已成功就返回原结果；如果记录停在 `running`（写完文件后连接中断或宿主重启），按文件当前摘要判断：等于写入后摘要就补记成功并返回成功；等于写入前摘要说明没有执行，重新执行；都不是则返回 3。
- **实例间消息**：不进 `operations`，由 `outbox` 的唯一约束去重，摘要比较目标、类型、回复对象和正文。
- **其他**（取消作业、整理记忆、恢复暂停）：写操作记录后执行。同一操作者对同一键的并发请求会等待前一次执行完成，重试返回原结果。

`agent admin operation OP` 读任意操作，`agent admin operation --key KEY` 只在自己的范围里查。网页的 `/api/operations/{op}` 不变。

## agent admin

### 路径

CLI 运行在实例里，经 daemon 和 bridge 把参数和 stdin 发给宿主，宿主 `Api::call` 交给 `runtime/admin_cli.rs` 解析，再调用 `Control`。不新增网络服务。

CLI 在发送前做三件事：

1. **幂等键**。修改类命令没有 `--key` 时生成一个（`k` 加 16 个随机字符，自定），先把 `[key KEY]` 写到 stderr，再把 `--key KEY` 加到参数里发送。修改类命令是：`create`、`config set`、`prompt set`、`start`、`stop`、`restart`、`reset`、`archive`、`job cancel`、`memory write`、`memory delete`、`memory tidy`、`peers resume`，以及 `send`、`reply`、`progress`、`ask`。CLI 不知道 `reply` 的对象是用户还是其他实例，所以四个消息命令一律生成并打印键（自定），宿主对回复 `console` 的消息也按键去重。正文写成参数时报用法错误，见 [Runtime](runtime.md#cli)。
2. **stdin**。`send`、`prompt set`、`memory write` 读取 stdin。
3. **文件**。`create --prompt-file PATH` 在实例里读取文件，把内容作为 stdin 发送，参数改写为 `--prompt-stdin`（自定）。

`agent help` 改为先问宿主：宿主返回原帮助，管理实例另加 `agent admin` 一行。宿主不可达时 daemon 打印原帮助。`agent admin help` 只对管理实例可用。

执行节点的 `nodes`、`node info` 和 `create --node` 见 [执行节点](nodes.md)，`hardware` 各命令见[硬件](hardware.md#管理-agent)。

### 子命令

与提案一致。文本输出是给模型读的表格或键值行，`--json` 输出与 HTTP 接口相同的字段。

| 命令 | 对应接口 | 说明 |
| --- | --- | --- |
| `list` | `GET /api/instances` | ID、名称、状态、简介、管理权 |
| `show ID` | `GET /api/instances/{id}` | 列出实例申请的[网址](pages.md)。不含密钥。模型连接只显示名称 |
| `models` | `GET /api/meta` 的 `model_connections` | 连接名、类型、模型列表，不含地址和密钥来源 |
| `create --name N [--connection C] [--model M] [--description T] [--node ID] [--isolation kvm\|container] [--cpu N] [--memory-mb N] [--pids N] [--network lan\|offline] [--base-system NAME] [--prompt-file P] [--start]` | `POST /api/instances` | 提示词文件的内容接在默认提示词后面，写长期有效的要求。未归档实例达到 `[manager] max_instances` 时 422，网页不受限。`--backend codex --account A` 新建 Codex 主后端实例，与网页同一校验，`--prompt-file` 的内容作为 Codex 补充要求 |
| `config get ID` / `config set ID --rev N [...]` | `GET` / `PATCH /api/instances/{id}` | `set` 可改 `--name`、`--description`、`--connection`、`--model`、`--auto-memory on\|off`、`--cpu`、`--memory-mb`、`--pids`、`--network lan\|offline`、`--base-system`。运行设置存为待应用 |
| `prompt get ID` / `prompt set ID --rev N` / `prompt preview ID` | 同上与 `prompt-preview` | |
| `start`、`stop`、`restart ID` | `POST .../operations` | `--force`、`--wait` |
| `reset ID --confirm ID` | 同上 | 重建原因 `admin_reset` |
| `archive ID --confirm ID` | 同上 | |
| `operation OP` / `operation --key KEY` | `GET /api/operations/{op}` | |
| `history ID [--after N \| --last N]` | `GET .../timeline` | 格式同 `agent history`，另含该实例发出的回复和消息 |
| `jobs ID` / `job read ID JOB [--after N]` / `job cancel ID JOB` | 作业接口 | |
| `memory list\|read\|write\|delete\|tidy ...` | 记忆接口 | `FILE` 为 `agents`、`index`、`entries/<名称>` |
| `audit [--before N]` | `GET /api/audit` | |
| `peers resume ID ID` | `POST /api/peer-pauses/resume` | |

`--confirm` 缺少或与目标 ID 不同时返回 2。`--rev`、`--etag` 不一致返回 3，stderr 写出当前修订号或 SHA-256。`--create` 而文件已存在返回 3。

`--wait` 在宿主上轮询操作直到结束，最长 600 秒（自定）。超过前台软超时时，CLI 所在的脚本按 [02](../proposals/02-terminal-events.md) 转入后台，命令继续等待。

`history` 中实例发出的消息显示为（自定）：

```text
[seq 41]
Reply r57 to m12 via console at 13:20 ...
已整理完。
EOF
```

`send` 显示为 `Send r58 to inst-n4wd8r2vfc6e at ...`，进度和提问分别为 `Progress`、`Ask`。

## 实例间消息

### 投递

`agent send ID`、以及回复对象来自其他实例的 `reply`、`progress`、`ask`，都在一个事务里完成：

1. 按 `(发送实例, 键)` 查 `outbox`。已有记录且摘要相同，返回原结果；摘要不同返回 3。
2. 检查目标：不存在返回 1，已归档返回 1，是自己返回 2，正文为空返回 2，超过 64 KB 返回 2。
3. 统计这对实例最近一小时的往来，判断是否暂停（见下文）。
4. 写发送方的 `outbox`（路由 `agent:<目标 ID>`）和 `message.out` 记录。
5. 未暂停时写接收方的 `events`（来源 `agent`，发送方为发送实例 ID，`external_id` 为 `<发送实例 ID>:<键>`）和 `message.in` 记录，`outbox.target_seq` 记下入站序号，状态 `delivered`。暂停时状态为 `held`，接收方什么都不写。

接收方 `message.in` 的载荷增加：`sender_instance`、`kind`（`send`、`reply`、`progress`、`ask`）、`ref`（发送方的出站编号，回复类消息用它显示 `[reply to r57]`）、`reply_ref`（对回复类消息，是对方当初那条消息在接收方的出站编号）和 `sent_at`。`from` 为 `<名称>@<实例 ID>`，名称取发送时的显示名。终端显示：

```text
Message from 新闻@inst-n4wd8r2vfc6e on agent at 13:31 ...
[id=m208]
[reply to r57]
今天共 12 条。
EOF
```

`[reply to r57]` 中的 `r57` 是接收方自己当初发出的编号：回复时按回复对象的入站事件，找到对方 `outbox` 中 `target_instance` 和 `target_seq` 对应的那条，取它的编号。信头时间取 `sent_at`，补投的消息显示原发送时间。

实例不能以其他身份发信：发送方只来自 bridge 绑定，正文原样转义显示，`agent send` 没有指定来源的参数（`--from`、`--as` 返回 77）。

停用的实例照常收信，事件留在 `events` 里，下次启动后与启动通知一起交付。

### 唤醒与打断

- `wakes()`：来源 `agent` 且类型为 `progress` 的来信不唤醒，其他来信照旧唤醒。`events.wake` 同样写 0。
- 打断：`has_message_after` 只看来源不是 `agent` 的 `message.in`。生成中途、前台脚本运行中到达的实例间消息不取消生成，也不使脚本转入后台；它们留在事件里，下一轮一起交付。`console` 和网关入口的来信照旧打断。

### 自动回复规则

`manage::peers::auto_reply_allowed(source, kind)` 接受用户来信（`console` 和网关入口）、`send` 和 `ask`。原生工具模式和 Codex 主后端共用出站处理，已有针对目标的回复或提问（包括暂停投递的消息）时跳过。收到 `reply`、`progress` 和系统事件时，不把最终回答自动转发给其他人，原生 Agent 会收到一次提醒，由它用 `agent reply` 指定收件人。见 [Runtime](runtime.md#单一-bash-工具)。

### 暂停与恢复

- 计数：这对实例在 `max(一小时前, 最近一次恢复时间)` 之后双向的 `send`、`reply`、`ask` 条数，不含 `held` 和补投的消息。`progress` 不计。`[messages] peer_per_hour` 默认 60，0 表示不限。
- 第 `peer_per_hour + 1` 条消息触发暂停：写 `peer_pauses`，这条消息为 `held`，并向双方和管理实例各写一条唤醒的系统事件 `[messages between 总管 inst-… and 新闻 inst-… paused: 60 messages in the last hour]`（自定措辞）。暂停期间的消息都为 `held`，`agent send` 显示 `held r58` 并以 0 退出。
- 恢复：网页 `POST /api/peer-pauses/resume` 或 `agent admin peers resume A B`。一个事务内写 `resumed_at`，按 `outbox.id` 顺序为每条 `held` 消息写接收方事件和会话记录，状态改为 `delivered`。恢复后计数从恢复时间重新开始。
- 概览：`GET /api/peer-pauses` 列出未恢复的实例对，`GET /api/instances` 的响应也带 `peer_pauses`。

## 管理 Agent 看到什么

`manage/events.rs` 把下列事件写进当前管理实例的会话（`to_model`），格式为一行 `[...]`（系统事件类型 `notice`，`text` 为显示内容）：

| 事件 | 唤醒 | 文本 |
| --- | --- | --- |
| 其他实例进入 `error`（包括反复故障后停止自动恢复） | 是 | `[instance 新闻 inst-… error: …]` |
| 其他实例进入 `paused`（[暂停](runtime.md#暂停)） | 是 | `[instance 新闻 inst-… paused: …]` |
| 其他实例从 `paused` 恢复 | 否 | `[instance 新闻 inst-… resumed]` |
| 实例间消息被暂停 | 是 | 见上文 |
| 其他实例自动恢复 | 否 | `[instance 新闻 inst-… recovered: init_crash]` |
| 网页管理员新建、修改、启停、重建、归档、恢复归档 | 否 | `[admin started instance 新闻 inst-…]` 等 |
| 管理权授予或收回 | 否 | 写给获得或失去管理权的实例：`[admin right granted]`、`[admin right revoked]` |

事件只写给当前的管理实例，不写给事件涉及的实例本身。管理 Agent 自己的 `agent admin` 操作不产生通知。

管理实例的系统提示词在末尾附加提案中的说明（`prompt::manager_note`），预览可见，收回管理权后下一次请求就不再附加。最后一句写用户的时区，从 Main 所在机器的 `/etc/localtime` 链接读出，机器用 UTC 或读不到时不写（自定）。Codex 主后端的开发者说明用同一份。

## 审计与恢复

- **审计**：`admin_audit.actor` 记录操作者。`agent admin` 的每个修改命令写一条，详情含幂等键和代次。`GET /api/audit?actor=agent:inst-…` 按操作者筛选，`actor=agent` 或 `actor=admin` 按前缀筛选。
- **配置修订**：`GET /api/instances/{id}/config-revisions` 列出所有修订。`POST /api/instances/{id}/config-revisions/{rev}/restore` 带 `If-Match: <当前 config_rev>`，把该修订的提示词、主后端、模型连接、模型和自动记忆写成新修订，不改名称、简介、运行设置、路由和管理权。修订号不一致返回 409。旧修订引用的模型连接已不在配置中时返回 400。
- **记忆旧版本**：操作者是管理 Agent 时，写入或删除前把旧内容存进 `memory_versions`。新建条目和删除条目会改写索引，索引的旧内容也保存。超过 30 天的版本在每次保存时删除。`GET /api/instances/{id}/memory/versions` 列出（可按 `file` 筛选），恢复用普通的带版本写入接口提交旧内容。
- **恢复归档**：`POST /api/instances/{id}/unarchive`，用原 ID、工作区和配置恢复，入口从 `archived_routes` 恢复，入口已被占用返回 409 `route_conflict`。恢复后处于停用状态，需要再启动（自定）。

## 管理端接口

新增或变化的接口（本篇完成时前端尚未实现，后已在[管理端前端](admin-frontend.md)中接上）：

| 接口 | 说明 |
| --- | --- |
| `PUT /api/instances/{id}/manage` | `{"can_manage": true\|false}`。授予时收回其他实例的管理权；目标有在途的停止、重建或归档操作时 409 `operation_in_flight` |
| `POST /api/instances`、`PATCH /api/instances/{id}` | 增加 `description`（0 到 500 字符，自定）。详情与列表增加 `description`、`can_manage` |
| `GET /api/instances/{id}/config-revisions`、`POST .../config-revisions/{rev}/restore` | 修订历史与恢复 |
| `GET /api/instances/{id}/memory/versions` | 记忆旧版本 |
| `POST /api/instances/{id}/unarchive` | 恢复归档 |
| `GET /api/peer-pauses`、`POST /api/peer-pauses/resume` | 被暂停的实例对与恢复，请求体 `{"a": ID, "b": ID}` |
| `GET /api/audit?actor=` | 按操作者筛选 |
| 会话记录 | 来自其他实例的 `message.in` 带 `sender_instance`，前端据此跳转 |

## 配置

```toml
[messages]
peer_per_hour = 60   # 0 表示不限

[manager]
max_instances = 20   # 只限制 agent admin create
```

`[manager]` 的名称为自定，提案只给了键名。

## 自定的默认值

| 项目 | 取值 |
| --- | --- |
| 网页管理员的幂等范围 | 所有会话共用 `admin` |
| 迁移前的操作 | 操作者记为 `legacy:<实例 ID>` |
| CLI 生成的键 | `k` 加 16 个随机字符；四个消息命令一律打印 |
| `--prompt-file` | CLI 读取后经 stdin 发送 |
| `--wait` 上限 | 600 秒 |
| `max_instances` 所在节 | `[manager]` |
| 简介长度 | 0 到 500 字符 |
| 暂停事件措辞 | `[messages between A and B paused: N messages in the last hour]` |
| 恢复归档后的状态 | 停用，需要再启动 |
| `history` 中发出消息的显示 | `Reply r57 to m12 via console at HH:MM ...` 等 |
| 记忆旧版本保存时机 | 只在操作者是管理 Agent 时，与提案一致；网页的修改不保存 |

## 验收对应

| 验收 | 测试 |
| --- | --- |
| A46–A48、A55–A59 | `tests/a46_main_agent.rs` |
| A49、A50、A54 | `tests/a49_peer_messages.rs` |
| A51、A52 | `tests/a51_admin_recovery.rs` |
| A53 | 只有规则的单元测试，见[限制](#限制) |
| 迁移与约束 | `tests/db_backends.rs`、`src/db` 的单元测试 |

## 实现记录

代码在提交 `1637ab6`，验收测试在 `b6515ae`，crate 版本 `agent-os 0.1.0`。

### 测试环境

x86_64 Linux 容器，Rust 1.97.0。集成测试用 `driver = "sim"` 在临时数据目录中启动真实的管理端，`agent` 命令经宿主接口 `Api::call` 直接调用，参数里带上 CLI 会补上的 `--key`；CLI 自身的键生成、stdin 和 `--prompt-file` 改写由 `guest::cli` 的单元测试覆盖。全部测试分别在 SQLite 和本机 PostgreSQL 16（设置 `AGENT_OS_TEST_PG_URL`）上运行，`cargo fmt --check` 和 `cargo clippy --all-targets -- -D warnings` 通过。

### 结果

| 用例 | 测试 | 覆盖 |
| --- | --- | --- |
| A46 | `a46_main_agent.rs` | 普通实例 77、帮助不列管理命令；授予后可用、帮助多一行；旧代次与参数里自报 ID 无效；收回后已受理的停止照常完成、下一请求 77；授予另一实例时自动收回，最多一个 |
| A47 | 同上 | 命令行新建、修改、提示词、启停、重建（原因 `admin_reset`）、归档；`--rev` 不一致 3 并写出当前修订号；缺少或不符的 `--confirm` 为 2；操作自己、授予、以 console 发信、读密钥为 77；审计按 `agent:<ID>` 和前缀筛选；`max_instances` 只限命令行 |
| A48 | 同上 | `create`、`config set`、`send` 用同一个键重试只执行一次，`operation --key` 查到结果，新建返回同一个 ID |
| A49 | `a49_peer_messages.rs` | 信头 `<名称>@<ID>` 与入站编号；`reply`、`ask` 唤醒并带出站编号，`progress` 不唤醒；伪造信头无效；停用时收信、启动后与启动通知同批交付；发给自己、超长、空正文、已归档和不存在的目标被拒；`agent peers` |
| A50 | 同上 | 第 `peer_per_hour + 1` 条触发暂停，三方各一条唤醒事件；`held` 不进对方会话；管理员来信照常；恢复后按序补投一次，信头为原发送时间；`progress` 不计数；`peer_per_hour = 0` 不暂停 |
| A51 | `a51_admin_recovery.rs` | 修订历史、带 `If-Match` 恢复与冲突；管理 Agent 改记忆保存旧版本，网页修改不保存；命令行归档后网页恢复，工作区和配置不变 |
| A52 | 同上 | 其他实例 `error` 唤醒管理实例且只写给它；网页操作不唤醒；管理实例收不到其他实例的会话；预览有管理说明、收回后消失；授予和收回的事件不唤醒 |
| A53 | `manage::peers` 单元测试 | 只有 `auto_reply_allowed` 的规则，见[限制](#限制) |
| A54 | `a49_peer_messages.rs` | 原生后端的打断只依据 `has_message_after`，实例间的 `send`、`reply`、`progress` 不使它为真，管理员来信使它为真；来信都留在事件里 |
| A55 | `a46_main_agent.rs` | 不同发送方同键互不影响；同键同内容只入库一次，换正文或目标为 3；`reply`、`progress`、`ask` 与回复用户来信同样按键去重 |
| A56 | 同上 | 网页与管理 Agent 同键互不影响，同一操作者同键不同请求为 3；记忆写入在操作未结束时重试报告成功且不重复，期间文件被改为 3 |
| A57 | 同上 | 目标有在途操作时授予返回 409 `operation_in_flight`，结束后可授予 |
| A58 | 同上 | 命令行整理的来信来源为 `agent`、发送方为管理实例，网页整理仍为 `console` |
| A59 | 同上 | `admin history` 含收到和发出的消息（包括回声驱动的回复），`--last`；`create --json`、`list --json`；`--create` 遇到已有文件为 3；恢复旧修订不改名称、简介、运行设置和管理权 |
| 迁移 | `src/db/v4_tests.rs` | 从第 3 版迁移后旧数据保留（旧操作记为 `legacy:<ID>`），四个新约束在两种后端上一致 |

另有单元测试覆盖退出码映射、宽字符表格、自动回复规则、来信与回复的终端格式。全部测试通过。

### 端到端：只跟总管说话（2026-12-26）

提交 `2be7876`，模型 gpt-6-luna。Main 在一台 16 核 x86_64 服务器上，总管是上面的一台虚拟机。另有一块 1 GB 内存的 ARM64 开发板作为执行节点，插着 USB 声卡，声卡没有启用。没有其他运行中的实例。用户只写了一封信，没有提机器、设备和实例：

> 帮我弄两件事。
> 一，办公室里一有比较大的响动（说话、关门、东西掉了都算）就记一笔时间和响度，只记这两样，不要存录音。这件事要一直跑着，我想知道的时候会来问你。
> 二，算一下 1000 亿以内有多少对孪生素数，算完告诉我数目就行，算完那台就可以收掉了。

| 时间 | 经过 |
| --- | --- |
| 0:14 | 总管看过各台机器的资源和设备，在开发板上新建监测实例（容器） |
| 0:29 | 启用插在开发板上的 USB 声卡，起名 `office-mic`，授权给监测实例，用 `agent send` 交代要求。实例还在启动，开机后收到 |
| 0:36 | 在服务器上新建计算实例（虚拟机），交代要求，请对方独立校验后回复 |
| 0:38 | 用 `agent progress` 告诉用户两件事都已派出，然后等待，没有反复查看 |
| 1:48 | 用 `kill -9` 结束计算实例的虚拟机。约 6 秒后新一代就绪，它重新开始计算。监测实例和总管不受影响 |
| 4:58 | 监测实例回复：服务已启用，检查过声卡和日志内容 |
| 8:31 | 计算实例回复 224,376,048 对，两种独立的筛法结果一致 |
| 8:36 | 总管核对后回复用户，归档计算实例 |

回复的原文是：“孪生素数对共有 224,376,048 对（按 p+2≤100,000,000,000 计），两种筛法结果一致；计算实例已收起。办公室响动监测仍在运行，且只记录时间戳和响度、不保存录音。”数目与已知值一致。

前一轮的信另外要一个网页，还验证了之后的使用：

- 用户请它用同一块声卡放一声短提示音，看能不能记上。监测实例放了一声峰值不到满量程 20% 的提示音，确实记上，总管答出次数和时间。
- 用户说“阈值降 5 dB，算素数的那个可以收掉了”，两件都办到，总管报告了前后的阈值。
- 用 `kill -9` 结束**总管自己**的虚拟机，约 6 秒后恢复。接着问“刚才最响的那次是几点？现在还在记吗？”，回答正确，监测实例仍在运行。
- 之后问起结果、哪个实例在做、在哪台机器、用什么设备、现在的阈值，都答对，其间总管的上下文压缩了 3 次。

过程中修正的问题：

| 现象 | 处理 |
| --- | --- |
| 管理 Agent 不能启用硬件，要用户先去管理页点 | 增加 `hardware scan`、`enable`、`disable` |
| `nodes` 只有名称和状态，看不出哪台机器合适 | 增加处理器、负载、内存、磁盘、延迟和占用 |
| `create --prompt-file` 替换了整份提示词，新实例不知道怎样使用终端 | 内容改为接在默认提示词后面 |
| 派活之后反复查看对方的作业，接连发消息，打断对方 | 说明里写明交代完就等，用 `agent schedule` 定提醒 |
| 对用户说 UTC 时间 | 说明里写明用户的时区 |
| 把实例的内网地址当作网页交给用户，用户的电脑打不开 | 说明里写明，总管现在会如实说明。见[限制](#限制) |
| 两个 Agent 互相道谢 | 说明里写明只是确认时不用再回 |

缓存命中和压缩的数字见 [Runtime](runtime.md#提示词缓存与压缩2026-12-26)。没有验证：真实的说话和关门声（测试用的是提示音）、长时间运行、更多机器、不在同一局域网的机器，以及其他模型。

### 与文档的差异

- **按键去重回复用户来信**。CLI 无法区分回复对象，四个消息命令都带键；宿主对回复 `console` 的消息同样按 `(实例, 键)` 去重，同键不同正文为 3。
- **管理端的幂等键**。网页的新建、修改和恢复实例对暂停的接口接受可选的 `Idempotency-Key`，不带时与原来一样；生命周期操作仍必须带。
- **发给已归档实例**。返回 404（退出码 1），错误代码 `archived`；发给不存在的实例为 `not_found`。

## 限制

- 用户的电脑只能打开实例用 `agent port open` 申请的[网页端口](pages.md)，实例里的其他服务只有实例之间能访问。
- 13 的 Codex 主后端、A53 的端到端测试与 A63–A66 见 [Codex 后端实现](agent-backends.md)。
- 本篇完成时没有管理页前端，后已补上，见[管理端前端](admin-frontend.md)。

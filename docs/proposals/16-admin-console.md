---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-27
---

# 16 · 管理端：登录、实例、会话、记忆与通知

管理员在服务器上编辑配置文件，写入管理员账号和密码哈希，启动服务。在自己的电脑上用浏览器打开 `https://<服务器地址>:7700`，核对证书指纹后用密码登录，新建一个名为“日报”的实例，选好模型后启用。

实例启动后，页面的会话视图出现一条启动通知。管理员在底部输入框写下“把 /workspace/data 里的 CSV 汇总成日报”。Agent 在终端里看到一封来信，写了几段脚本，最后用 `agent reply` 回复。管理员在同一个视图里看到来信、每段脚本和它的输出，以及最终回复。随后打开记忆页，把 Agent 记下的时区条目改成 UTC+8，保存后 Agent 在下一批事件中收到变更通知。

管理员在手机上把同一个管理页添加到主屏幕，并在通知页开启通知。之后关掉页面，“日报”回复时手机收到一条只写实例名和事件的通知，点开直接进入日报的会话页。

本篇定义这条路径上的管理端行为、接口、前端技术和界面。实例的生命周期见 [14](14-sandboxes.md)，记忆文件的格式见 [15](15-memory.md)，权限边界见 [05](05-root-and-gateway.md)。

## 范围

| 能力 | 本篇的做法 |
| --- | --- |
| 登录 | 配置文件里的一个管理员账号，密码只存 Argon2id 哈希。服务端会话加 Cookie |
| 实例 | 新建、列表、详情、修改配置、启动、停止、重启、重建系统、归档。取消单个作业 |
| 会话 | 按事件序号显示来信、脚本、终端输出、作业、回复和系统事件。有“对话”和“终端”两种视图，实时更新 |
| 发消息 | 管理页是每个实例自带的一个消息入口 `console`。消息按 [02](02-terminal-events.md) 的来信格式交给 Agent，原生 Agent 用 `agent reply` 回复，L3 可按 [13](13-agent-backends.md) 自动回复 |
| 记忆 | 查看和编辑 `AGENTS.md`、`MEMORY.md` 和记忆条目，新建与删除条目，发送整理请求，开关自动记忆 |
| 管理 Agent | 授予或收回管理权，查看配置修订和记忆的历史版本并恢复，恢复归档实例，见 [17](17-main-agent.md) |
| 第三方账号 | 新建 Codex 账号，用设备码或直连 OpenAI 官方服务的密钥引用登录，查看登录状态和关联实例，退出登录，见 [13](13-agent-backends.md) |
| 硬件 | 查看节点识别到的硬件，启用并授权给实例，见 [24](24-hardware-devices.md) |
| 安装与通知 | 管理页是可安装的网页应用（PWA），电脑和手机共用一套页面，窄屏和触屏完整可用。按设备开启 Web Push 通知，页面关着也能收到回复、提问和故障提醒，见[安装与推送通知](#安装与推送通知) |

首版不做多用户和角色、单点登录、管理员直接进入实例 Shell、通用的工作区文件浏览器和移动端原生应用。手机和电脑用安装到主屏或桌面的管理页代替原生应用。离线时只能打开页面外壳，不能查看或操作数据。通知只走 Web Push，不另发到聊天软件、邮件或短信。

## 配置文件与密码验证

### 配置

服务默认读取 `/etc/agent-os/agent-os.toml`，可用 `agent-os --config PATH` 指定。管理端只读取 `[admin]` 一节。下面的值都是示例，哈希为占位符。

```toml
[admin]
listen = ["0.0.0.0:7700", "[::]:7700"]
# 浏览器访问用的地址，可写多个。留空时只接受以 IP 地址访问
# public_origin = ["https://admin.example.test:7700"]
# self-signed（默认）、files 或 off
tls = "self-signed"
# tls = "files" 时使用
# tls_cert = "/etc/agent-os/admin.crt"
# tls_key = "/etc/agent-os/admin.key"
username = "admin"
# 用 agent-os admin hash-password 生成，从标准输入读取密码
password_hash = "$argon2id$v=19$m=19456,t=2,p=1$<salt>$<hash>"
session_idle_minutes = 720
session_max_hours = 168
# 经反向代理访问时，写入代理的来源地址
# trusted_proxies = ["127.0.0.1/32"]
```

- **只存哈希**。配置不接受明文密码字段。`agent-os admin hash-password` 关闭回显读入两次密码，输出 PHC 格式的 Argon2id 字符串，参数取 [OWASP 建议](https://cheatsheetseries.owasp.org/cheatsheets/Password_Storage_Cheat_Sheet.html)的 m=19 MiB、t=2、p=1。密码不出现在命令行参数、环境变量、日志和数据库中。
- **文件权限**。配置文件属于 root，模式不宽于 `0640`。权限过宽时服务记录警告，照常启动。
- **没有默认密码**。`username` 或 `password_hash` 缺失、哈希无法解析时，服务照常运行实例，管理端只监听并返回“未配置管理员”页面，不接受登录。
- **默认远程可访问**。管理端默认监听所有地址的 7700 端口，装好后可以直接从其他电脑访问。只想本机使用时把 `listen` 改为 `127.0.0.1:7700`。[19](19-node-connection.md) 的节点连接也走这个端口。实例网络始终不能访问管理端，见 [05](05-root-and-gateway.md)。
- **默认启用 TLS**。`tls = "self-signed"` 时，服务首次启动在 `/var/lib/agent-os/admin-tls/` 生成私钥（`0600`）和自签名证书，证书包含本机主机名和各网卡地址，有效期一年，到期前 30 天自动更换。日志和 `agent-os admin tls-fingerprint` 输出证书的 SHA-256 指纹，管理员首次访问时在浏览器中核对。有域名和正式证书时用 `tls = "files"` 指定证书与私钥路径，重新加载配置时一并重新读取。
- **明文 HTTP 只在两种情况下允许**。`tls = "off"` 时，`listen` 必须全部是回环地址，或者设置了 `trusted_proxies`，由反向代理终止 TLS 并转交 `X-Forwarded-Proto: https`。这时节点经同一代理使用 [19](19-node-connection.md) 的 WSS 入口。其他组合下服务记录错误，不启动管理端，实例照常运行。
- **Host 与 Origin**。请求的 `Host` 和修改请求的 `Origin` 必须与 `public_origin` 中的某一项一致。`public_origin` 留空时，只接受以 IP 地址访问，`Origin` 必须等于本次请求的协议、IP 和端口。这样以域名发起的 DNS 重绑定请求会被拒绝。只有来自 `trusted_proxies` 的连接才采信转发头。[19](19-node-connection.md) 的节点 WSS 路径不用 Cookie，认证在内层 mTLS 完成，不做这两项检查。
- **生效时机**。修改配置后执行 `systemctl reload agent-os` 或发送 `SIGHUP`，服务重新读取 `[admin]`。`listen` 的变化需要重启服务。密码哈希变化后，所有已有会话立即失效。

### 登录与会话

1. 登录页提交用户名和密码。服务按固定时长比对用户名，再校验哈希。用户名错误时也计算一次哈希，失败信息统一为“用户名或密码错误”。
2. 成功后生成 32 字节随机令牌。数据库只存令牌的 SHA-256、创建时间、最近活动时间、密码哈希指纹和一个随机的 CSRF 令牌。
3. 经 HTTPS 访问时（包括反向代理转交的 HTTPS），Cookie 名为 `__Host-aos_session`，设置 `Secure`、`HttpOnly`、`SameSite=Strict`、`Path=/`。只有本机回环地址的明文访问使用不带 `Secure` 的 `aos_session`。
4. 每个修改请求必须带 `X-CSRF-Token` 头，值与会话中的 CSRF 令牌一致，`Origin` 按上文校验。只读请求不改变状态。
5. 会话空闲超过 `session_idle_minutes` 或总时长超过 `session_max_hours` 后失效。退出登录删除服务端记录。会话记录中的密码哈希指纹与当前配置不同时，该会话无效。

连续失败时限速，按来源地址和账号分别计数。同一来源地址 15 分钟内失败 10 次后，该地址 15 分钟内的登录请求直接拒绝。同一账号 15 分钟内失败 5 次后，每次失败的响应延迟翻倍，上限 30 秒，成功登录后清零，不锁定账号，避免别人靠猜密码把管理员挡在外面。服务重启不重置计数。来源地址取 TCP 对端地址，只有来自 `trusted_proxies` 的连接才采信 `X-Forwarded-For`。每次登录成功、失败和退出都写入审计记录，内容包括时间、来源地址和结果，不含密码。

## 节点管理

[18](18-execution-nodes.md) 的节点页列出节点 ID、名称、在线状态、版本、架构、资源、运行能力、最后心跳和所属实例。点击节点名称可查看机器资源与该节点的实例列表，管理员可修改显示名。管理员可填写直连地址和可选的 WSS 地址，调整优先顺序，查看各节点是否已同步当前列表，见 [19](19-node-connection.md)。

管理员点击“添加节点”可直接得到一次性邀请。管理 Agent 执行 `agent admin node invite` 后，节点页显示待领取的邀请、发起实例和剩余时间。管理员点击“领取”后，在页面上复制链接和加入命令。无需再次审批。两条路径都只显示一次明文，见 [19](19-node-connection.md)。列表、审计和事件流只显示非敏感元数据。撤销邀请或节点限登录管理员，撤销节点前列出受影响实例并说明远端进程可能仍在运行。

节点页同时显示 [20](20-instance-network.md) 的子网、当前跨节点连接数、冲突节点与网段、截获失败原因和已应用的网络配置版本。页面不接受自定义宿主路由或防火墙规则。

节点详情的“硬件”一栏列出 [24](24-hardware-devices.md) 识别到的硬件、状态和授权的实例。管理员从列表中启用，不填写设备路径。没有运行节点的机器可以按 USB/IP 地址添加。节点详情另显示本机支持的运行方式，没有 KVM 的 Main 显示 [25](25-instance-isolation.md#main-放在哪里) 的建议。

浏览器只访问 Main。节点离线时标明实例状态和统计的最后确认时间，保留历史查看、发消息和中心配置编辑。需要节点执行的按钮显示不可用原因，不能将失联显示为已停止。

## 实例管理

### 列表与详情

实例列表显示名称、启用状态、实际状态、当前在做的事、最近一次活动时间和最近错误。实际状态来自宿主记录，取值如下。

| 状态 | 含义 | 页面颜色 |
| --- | --- | --- |
| `stopped` | 已停用 | 灰 |
| `starting` | 正在启动新一代 | 蓝 |
| `waiting` | 运行中，等待事件，不调用模型 | 绿 |
| `thinking` | 运行中，正在请求模型 | 绿，带动画 |
| `executing` | 运行中，前台脚本在执行 | 绿，带动画 |
| `stopping`、`resetting` | 正在停止或重建 | 黄 |
| `paused` | 因协议无交集、重复故障或核对失败暂停派发 | 橙 |
| `error` | 启动失败或无法核对现场 | 红 |

颜色之外始终显示文字，不只靠颜色区分。

详情页显示实例 ID、当前代次、运行时长、实例地址、网络状态、主后端、模型、CPU 与内存用量、进程数、工作区用量、作业列表、最近的启动通知和诊断。待应用配置与实际配置不同时，按 [14](14-sandboxes.md) 列出差异。

### 新建与修改

新建表单分四组：基本信息（显示名、简介）、模型（主后端、原生模型连接、Codex 账号、模型名）、提示词（可恢复默认，可预览下一次请求）、运行设置（所属节点、基础系统版本、CPU、内存、进程上限、联网或离线）。原生提示词默认使用 [01](01-shell-protocol.md) 的草案。Codex 单独编辑补充要求，预览 [13](13-agent-backends.md) 的实例说明、适用的管理说明及补充要求，不展示厂商内部提示词。两套文本分别保存。模型连接只能从配置里已定义的连接中选择，页面不显示也不接受长期密钥。保存后实例处于停用状态，可勾选“创建后立即启用”。

新建请求用 `node_id` 选择节点，按其架构列出可用镜像。保存后所属节点只读，配置修订不能用于迁移。修改请求带上读取时的 `config_rev`。版本不一致时返回冲突，页面显示对方的修改并让管理员重新合并，不覆盖。

### 操作

| 操作 | 对应 [14](14-sandboxes.md) 的行为 | 需要确认 |
| --- | --- | --- |
| 启动 | 启用实例，启动新一代，原因 `first_start` 或 `admin_restart` | 否 |
| 停止 | 保存停机意图，停止派发，收齐回执后停用 | 否。超时后提供“强制停止” |
| 重启 | 停止后立即启动，原因 `admin_restart` | 否 |
| 重建系统 | 原因 `admin_reset` | 是。对话框列出会丢失的内容：运行中的进程、`/root` 和工作区外安装的软件 |
| 归档 | 停止实例并释放消息路由，保留数据 | 是。需要输入实例显示名 |
| 取消作业 | 经 bridge 请求 daemon 取消指定作业 | 是 |

操作是异步的。请求带 `Idempotency-Key`，服务返回操作 ID，重复提交同一个键返回同一操作。页面订阅操作进度，完成或失败后刷新状态。同一实例同时只有一个生命周期操作在途，第二个请求返回当前操作。

管理员取消作业时，Agent 在下一批事件中看到 `[job j4 cancelled by admin]`，这条系统事件不单独唤醒模型。

## 会话视图与发消息

### 数据来源

会话视图只读取宿主已提交的记录，按 [04](04-state-and-replay.md) 的事件序号排序。每一项是下列类型之一。

| 类型 | 来源 | 显示内容 |
| --- | --- | --- |
| `message.in` | `events`，任意消息入口 | 发送方、入口、时间、正文、消息 ID |
| `message.out` | 出站队列 | `reply`、`progress` 或 `ask`，回复的消息 ID，回执状态 `queued`、`delivered`、`unknown` |
| `generation` | 生成记录 | 生成中、已取消、失败及原因。生成中的文本标为“未执行” |
| `script` | `scripts` | 脚本原文、代次、决策代号、阶段 |
| `observation` | 观察记录 | stdout、stderr、退出码或终止原因、截断标记和查询句柄 |
| `job` | 作业记录 | 作业号、开始、结束、退出码、管理员取消 |
| `system` | 系统事件 | 启动通知、重置、记忆变更、压缩标记、等待、限额提示 |

“终端”视图用 Runtime 构造模型输入的同一个渲染器，按 [02](02-terminal-events.md) 输出连续文本，管理员看到的与模型看到的一致。压缩标记处可以展开当时的摘要。记忆快照单独折叠显示。

“对话”视图把来信和回复显示为气泡。两次来信或回复之间的脚本合并为一个可折叠的“执行过程”块，标题写明脚本数量和最后的退出码。展开后每段脚本显示为代码块，输出跟在下面。

### 显示安全

终端输出、来信和脚本都按纯文本显示。控制字符按 [02](02-terminal-events.md) 转义，ANSI 颜色序列首版不解析，转义后原样显示。来信和回复的 Markdown 仅在对话视图中渲染，关闭原始 HTML，链接加 `rel="noopener noreferrer"`，不加载外部图片。终端文字不能触发管理端的任何操作。单块输出超过 64 KB 时显示首尾片段和“加载全部”，全文按作业游标分页读取。

### 实时更新

页面先请求最近的 200 项，再用 Server-Sent Events 订阅新项。每条事件的 ID 是该项的序号，断线后浏览器带 `Last-Event-ID` 重连，服务从下一个序号续发，不重复、不跳过。向上滚动时按 `before` 分页加载更早的项。服务对每个连接设有界缓冲，客户端跟不上时关闭连接，客户端重连后按序号补读。

### 发消息

管理页是每个实例固定存在的消息入口 `console`，不占用 [14](14-sandboxes.md) 中可配置的消息路由。

1. 管理员在输入框写正文，客户端生成 `client_msg_id`。服务以 `source=console`、`external_id=client_msg_id` 写入 `events`，提交后返回消息 ID。网络重试使用同一个 `client_msg_id`，按 [04](04-state-and-replay.md) 的唯一约束只入库一次。
2. 原生后端等待中立即唤醒，生成中取消当前生成，执行前台脚本时在宽限期后打断。L3 忙时默认排队，仅对符合 [13](13-agent-backends.md) 条件的补充消息开放实时追加。输入框上方按实际行为提示。
3. Agent 在终端里看到如下来信。

```text
Message from admin@console on console at 09:12 ...
[id=m42]
把 /workspace/data 里的 CSV 汇总成日报。
EOF
```

4. Agent 用 `agent reply --to m42`、`agent progress --to m42` 或 `agent ask --to m42` 回复。出站记录按原消息路由回到 `console`。`console` 在宿主本地，出站记录提交后即为 `delivered`。
5. 实例停用时也可以发送。消息按原顺序保留，下一次启动后与启动通知一起交付。页面在气泡下注明“实例已停止，启动后送达”。

管理员只能以 `console` 身份发消息，不能冒用其他入口，不能向实例的 PTY 或作业 stdin 写入。其他入口的来信和回复照常出现在会话视图中，只读。来自其他实例的消息标出发送实例，可以跳转。

L3 主后端按 [13](13-agent-backends.md) 运行时，会话视图显示来信、主会话的进度、最终回答、实际投递目标和后端事件日志，区分仅记录、已投递、暂存与结果未知，没有脚本和观察两类项。

## 记忆文件

记忆页按 [15](15-memory.md) 列出三类文件：`AGENTS.md`、`MEMORY.md` 和 `/workspace/.agent/memory/` 下的条目。条目按 frontmatter 的 `type` 分组，读不出时归入“未分类”，按修改时间排序。实例停用时也能查看和编辑。

- **读取**。宿主按 [05](05-root-and-gateway.md) 从工作区目录句柄出发，用 `openat2` 打开，不跟随链接，不跨挂载点，只读普通文件。每次读取返回内容和 SHA-256 作为版本。不是普通文件时显示原因，不提供编辑。
- **保存**。请求带上读取时的版本。服务在同一目录写临时文件、刷盘、改名。当前文件的版本与请求不同时返回冲突和当前内容，页面并排显示两份，由管理员合并。保存成功后写入 `memory.changed`。
- **大小**。单个文件上限 256 KB。`AGENTS.md` 超过 32 KB、索引超过 200 行或 25 KB 时可以保存，页面提示快照中会被截断的位置。
- **新建条目**。名称只允许小写字母、数字和连字符，作为文件名和 frontmatter 的 `name`。页面填入 frontmatter 模板，并在索引末尾追加一行。
- **删除条目**。删除文件，同时删除索引中链接到该文件的行，两次写入后记录一次 `memory.changed`。索引中找不到对应行时只删除文件并提示。
- **整理记忆**。发送一条固定内容的来信，正文为“请整理记忆：合并重复条目，删除过期条目，精简 MEMORY.md 索引。”网页上操作时以 `console` 身份发送，管理 Agent 用 `agent admin memory tidy` 时以管理实例的身份发送，见 [17](17-main-agent.md)。
- **自动记忆开关**。写入实例配置，按 [15](15-memory.md) 从下一个窗口起生效。
- **对照快照**。页面可以显示当前窗口快照中的内容，与磁盘上的当前文件对比，便于看出 Agent 下一个窗口会读到什么。

## HTTP 接口草案

接口前缀 `/api`，请求和响应为 JSON，时间为 RFC 3339。修改请求需要会话 Cookie 和 `X-CSRF-Token`。

| 方法与路径 | 作用 |
| --- | --- |
| `GET /api/session` | 当前登录状态与 CSRF 令牌 |
| `POST /api/session`、`DELETE /api/session` | 登录、退出 |
| `GET /api/instances`、`POST /api/instances` | 列表、新建 |
| `GET /api/instances/{id}`、`PATCH /api/instances/{id}` | 详情、修改配置。修改用 `If-Match: <config_rev>` |
| `POST /api/instances/{id}/operations` | `start`、`stop`、`restart`、`reset`、`archive`，带 `Idempotency-Key` |
| `GET /api/operations/{op}` | 操作进度 |
| `GET /api/instances/{id}/timeline?before=SEQ&limit=N` | 会话历史分页 |
| `GET /api/instances/{id}/stream` | 会话与状态的 SSE 推送 |
| `POST /api/instances/{id}/messages` | 以 `console` 身份发消息 |
| `GET /api/instances/{id}/jobs`、`GET .../jobs/{job}/output?after=N` | 作业列表与输出 |
| `POST /api/instances/{id}/jobs/{job}/cancel` | 取消作业 |
| `DELETE /api/instances/{id}/ports/{target}` | 收回实例申请的[网页端口](../implementation/pages.md)，详情的 `ports` 列出它们 |
| `GET /api/instances/{id}/workspace/usage` | 工作区占用空间和文件数，见[管理端后端实现](../implementation/admin-backend.md#工作区用量) |
| `GET /api/instances/{id}/memory` | 文件清单、快照信息、自动记忆开关 |
| `GET`、`PUT /api/instances/{id}/memory/{file}` | `file` 为 `agents`、`index` 或 `entries/<name>`。改写用 `If-Match: <sha256>`，新建用 `If-None-Match: *` |
| `DELETE /api/instances/{id}/memory/entries/{name}` | 仅删除条目，使用 `If-Match: <sha256>`，同时更新索引 |
| `POST /api/instances/{id}/memory/tidy` | 发送整理请求 |
| `GET /api/accounts`、`POST /api/accounts` | Codex 账号列表、新建 |
| `POST /api/accounts/{id}/login`、`DELETE /api/accounts/{id}/login` | 发起登录（仅向发起者返回设备码，或使用已校验的 OpenAI 官方连接引用）、退出登录 |
| `GET /api/nodes`、`GET /api/nodes/{id}` | 节点列表和详情 |
| `GET /api/node-endpoints`、`PUT /api/node-endpoints` | 读取与更新有序地址列表 |
| `POST /api/node-invitations`、`GET /api/node-invitations` | 网页直接创建并交付一次、列出邀请状态。列表不返回明文 |
| `POST /api/node-invitations/{id}/claim` | 登录管理员一次性领取管理 Agent 发起的邀请，校验 CSRF。已交付返回冲突，已撤销或过期返回失效 |
| `DELETE /api/node-invitations/{id}` | 撤销邀请 |
| `PATCH /api/nodes/{id}`、`POST /api/nodes/{id}/revoke` | 修改名称、撤销节点。不向管理 Agent 开放 |
| `GET /api/audit?before=N` | 管理员操作审计 |
| `GET /api/push` | 推送是否可用及原因、VAPID 公钥与编号、事件清单、`detail` 设置 |
| `GET /api/push/subscriptions`、`POST /api/push/subscriptions` | 已开启通知的设备列表、提交或更新本设备的订阅 |
| `PATCH /api/push/subscriptions/{id}`、`DELETE /api/push/subscriptions/{id}` | 修改设备名和事件选择、移除设备 |
| `POST /api/push/subscriptions/{id}/test` | 发送测试通知 |
| `POST /api/push/presence` | 页面在前台时报告当前查看的实例 |

硬件的接口和记录见 [24](24-hardware-devices.md#接口与记录)。

接口不接受宿主路径、OCI 配置、启动参数或命令。`{file}` 只能取上表中的值，服务把它映射为工作区内的固定相对路径。

会话项的结构示例：

```json
{"seq": 1042, "type": "message.in", "at": "2026-12-15T09:12:03Z",
 "message_id": "m42", "source": "console", "from": "admin",
 "body": "把 /workspace/data 里的 CSV 汇总成日报。"}
```

```json
{"seq": 1044, "type": "observation", "script_id": "s88", "job_id": "j12",
 "exit": 0, "stdout": "3\n", "stderr": "", "truncated": false}
```

## 新增记录

在 [04](04-state-and-replay.md) 的数据库中增加以下表。

| 表 | 字段要点 |
| --- | --- |
| `admin_sessions` | 令牌哈希、CSRF 令牌、密码哈希指纹、创建与最近活动时间、来源地址 |
| `admin_login_failures` | 账号、失败次数、窗口起点、下次允许时间 |
| `admin_audit` | 时间、操作者（网页会话或管理实例）、来源地址、动作、目标实例、结果。不记录消息正文和文件内容。管理实例改写记忆前的旧内容另存，见 [17](17-main-agent.md) |
| `operations` | 操作 ID、操作者、实例（新建实例在分配 ID 前为空）、类型、幂等键、请求摘要、阶段、结果、开始与结束时间。按操作者和幂等键去重，见 [17](17-main-agent.md) |
| `backend_accounts` | 账号 ID、后端、名称、登录方式、引用的模型连接、最近状态、创建时间。不保存令牌 |
| `push_subscriptions` | 订阅 ID、管理员账号、加密的端点与 `p256dh`、`auth`，端点主机名、VAPID 公钥编号、设备名、事件选择、创建时间、最近送达与失败及原因 |
| `push_deliveries` | 事件、设备、去重键、合并数、状态、重试次数、下次尝试时间。送达或放弃 7 天后清理 |

`console` 消息直接写入现有的 `events` 和出站队列。

## 前端技术选型

| 部分 | 选择 | 理由 |
| --- | --- | --- |
| HTTP 服务 | Rust [axum](https://github.com/tokio-rs/axum) | 与 Runtime 共用 Tokio。原生支持 SSE、中间件和类型化提取 |
| 静态资源 | 构建产物用 [rust-embed](https://github.com/pyrossh/rust-embed) 嵌入 `agent-os` 二进制 | 发行包不另带网页目录，离线可用，版本与服务一致 |
| 密码哈希 | [argon2](https://github.com/RustCrypto/password-hashes) crate | 纯 Rust，输出 PHC 字符串 |
| TLS | rustls，自签名证书用 rcgen 生成 | 纯 Rust，不依赖系统 OpenSSL，便于静态构建 |
| 前端框架 | Vue 3 + TypeScript，组合式 API | 组件化够用，运行时体积小，单文件组件便于维护会话视图这类状态较多的页面 |
| 构建 | Vite，pnpm 锁文件 | 构建快，产物是纯静态文件。Node 只在构建时需要，运行时不需要 |
| 路由与状态 | vue-router（history 模式）、Pinia | 官方配套，概念少 |
| 编辑器 | [CodeMirror 6](https://codemirror.net/)，Markdown 与 Bash 高亮 | 按需加载，比 Monaco 小得多，支持只读和差异合并 |
| Markdown | markdown-it，关闭 HTML | 只用于来信和回复的对话视图 |
| 实时通道 | 浏览器原生 `EventSource` | 单向推送足够，自带断线重连与 `Last-Event-ID` |
| 安装与离线外壳 | Web 应用清单，手写 Service Worker，构建时写入资源清单 | 只缓存静态外壳，几十行代码足够，不引入 Workbox |
| 推送 | 标准 Web Push（Push API、VAPID），服务端用已有的 ring 与 reqwest 实现 RFC 8291、8292 | 各主流浏览器通用，不依赖厂商 SDK，不新增加密依赖 |
| 样式 | 自写 CSS 变量和少量组件，不引入组件库 | 页面数量少。避免组件库带来的体积和样式覆盖成本 |
| 测试 | Vitest 做组件测试，Playwright 做端到端 | 端到端测试连同一个 Rust 服务和模拟模型 |

考虑过的其他方案：

- **React**。生态同样成熟，但需要自行选择路由和状态方案，本项目没有依赖 React 生态的需求。
- **服务端渲染加 htmx**。依赖最少，但会话视图的增量渲染、折叠状态和编辑器冲突合并写起来更绕。
- **Rust WebAssembly 框架（Leptos、Yew）**。前后端同一种语言，但编辑器等组件仍要接 JavaScript，产物更大，贡献者门槛更高。

仓库新增 `web/` 目录。`scripts/build-web.sh` 执行 `pnpm install --frozen-lockfile` 和 `pnpm build`，输出 `web/dist`。发布构建要求该目录存在。开发时 Vite 开发服务器把 `/api` 代理到本机的 `agent-os`。CI 在 [09](09-build-and-release.md) 的检查中加入前端类型检查、单元测试和构建。

使用正式证书（`tls = "files"`）时响应带 `Strict-Transport-Security: max-age=31536000`。自签名证书不发送该头，以免更换证书后浏览器无法访问。页面的内容安全策略为 `default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; connect-src 'self'; worker-src 'self'; manifest-src 'self'; frame-ancestors 'none'`，不使用内联脚本，不加载外部字体或 CDN 资源。`/sw.js` 和 `/manifest.webmanifest` 带 `Cache-Control: no-cache`，图标与其他带哈希的资源一样长期缓存。

## 界面设计

### 布局

桌面宽度下，左侧是固定宽度的实例侧栏，右侧是当前实例的工作区。顶部一条细栏显示服务名、服务状态和退出按钮。宽度小于 768 像素时，侧栏收进抽屉，从左上角按钮打开，其余页面的窄屏做法见[窄屏与触屏](#窄屏与触屏)。

```text
┌─────────────────────────────────────────────────────────────────────┐
│ Agent OS                                     服务正常 · admin  退出 │
├──────────────────────┬──────────────────────────────────────────────┤
│ 实例         [+新建] │ 日报   ● 运行中 · 等待事件   第 3 代         │
│                      │ 会话   概览   作业   记忆   设置             │
│ ● 日报      等待事件 │──────────────────────────────────────────────│
│ ● 开发      执行中   │                                              │
│ ○ 归档测试  已停止   │              （当前标签页内容）              │
│ ▲ 抓取      已暂停   │                                              │
│                      │                                              │
│ 运行2  启用3  共4    │                                              │
└──────────────────────┴──────────────────────────────────────────────┘
```

侧栏每行显示状态圆点、名称和简短状态。`▲` 表示需要管理员处理的暂停或错误。标题栏右侧放主操作按钮：运行中显示“停止”，停用时显示“启动”，其余操作收在“更多”菜单。

### 会话

默认标签页。上方是时间线，下方是固定的输入框。右上角切换“对话”和“终端”。

```text
 会话                                                [对话 | 终端]
 ──────────────────────── 09:00 第 3 代启动 · 管理员重启 ────────────
                                         ┌──────────────────────────┐
                                         │ 把 /workspace/data 里的  │
                                         │ CSV 汇总成日报。         │
                                         └─────────── admin · 09:12 ┘
 ▸ 执行过程 · 3 段脚本 · 最后退出码 0                          09:12
 ┌──────────────────────────────────────┐
 │ 共 3 个文件，日报已写入              │
 │ /workspace/report/2026-12-15.md      │
 └ 日报 · 回复 m42 · 已送达 · 09:13 ────┘
 ─────────────────────────── 记忆已更新：report-timezone.md ──────────
 ┌──────────────────────────────────────────────────────────────────┐
 │ 等待事件 · 后台作业 j4 运行中                                    │
 │ 给日报发消息…                                            [发送]  │
 └──────────────────────────────────────────────────────────────────┘
```

- 管理员的消息靠右，Agent 的回复靠左。`progress` 用浅色小气泡，`ask` 加“提问”标记。其他入口的来信靠右并标出入口名。
- 展开“执行过程”后，每段脚本是带行号的等宽代码块，下方是输出。退出码非 0 时显示红色标签，截断时显示“已截断，查看全部”。
- 系统事件显示为居中的分隔线。生成中的回答显示为灰色占位块，带“生成中”和已用时间。
- 输入框上方的状态条显示当前状态、正在运行的作业和打断提示。`Ctrl+Enter` 或 `⌘+Enter` 发送，`Enter` 换行。
- 不在底部时，新内容到达显示“有新内容，跳到最新”按钮，不自动滚动。

“终端”视图用深色背景、等宽字体显示 [02](02-terminal-events.md) 格式的连续记录，提示符行高亮，可选中复制。

### 概览与作业

概览页上半部分是状态卡片：实际状态、运行时长、代次、实例地址、网络状态、CPU、内存、进程数、工作区用量。下半部分是最近的启动通知、诊断和操作历史。

作业页是表格，列为作业号、命令、状态、开始时间、退出码、操作。点击一行在右侧抽屉中显示增量输出，支持取消。

### 记忆

```text
 记忆                         自动记忆 [开]   [整理记忆]   [+新建条目]
┌────────────────────────┬──────────────────────────────────────────┐
│ AGENTS.md              │ report-timezone.md       已保存 · 09:20  │
│ MEMORY.md   18 行      │──────────────────────────────────────────│
│ ─ feedback ─           │ ---                                      │
│ report-timezone        │ name: report-timezone                    │
│ ─ reference ─          │ description: 日报按 UTC+8 统计自然日     │
│ orders-api             │ type: feedback                           │
│ ─ 未分类 ─             │ ---                                      │
│ draft-notes            │ 日报按 UTC+8 的自然日统计……              │
│                        │                                          │
│                        │ [对照快照]                [删除]  [保存] │
└────────────────────────┴──────────────────────────────────────────┘
```

左侧是文件列表，右侧是 CodeMirror 编辑器。有未保存的修改时，切换文件或离开页面前提示。保存冲突时编辑器上方出现黄色横幅，下方切换为左右对比，左侧是磁盘上的当前内容，右侧是管理员的修改。超出快照上限的部分用浅色背景标出。

### 设置与新建

设置页和新建表单使用同一组表单分节：基本信息、模型、系统提示词、运行设置。设置页另有“硬件”一节，勾选后立即保存，不进入配置修订，见 [24](24-hardware-devices.md)。系统提示词使用全宽编辑器，旁边有“恢复默认”和“预览下一次请求”。需要重建才生效的字段旁标注“重建后生效”，有待应用差异时页面顶部显示差异摘要和“重建系统”按钮。

### 登录页

页面居中一个卡片，包含服务名、用户名、密码和“登录”按钮。失败时在卡片内显示“用户名或密码错误”。限速期间按钮显示需要等待的秒数。未配置管理员时，卡片改为说明如何用 `agent-os admin hash-password` 生成哈希并写入配置文件。

### 通知页

顶栏菜单中的“通知”。上半部分是这台设备：是否支持、是否已安装、是否已开启，以及“安装”“开启通知”“发送测试通知”按钮或不能使用的原因。下半部分是所有已开启通知的设备列表和各自的事件选择，见[开启通知](#开启通知)。

### 视觉规范

| 项目 | 约定 |
| --- | --- |
| 主题 | 跟随系统的浅色和深色，也可以手动切换。颜色全部用 CSS 变量定义 |
| 字体 | 界面用系统字体栈，中文优先系统黑体。代码和终端用系统等宽字体栈。不加载网络字体 |
| 间距 | 4 像素网格，常用 8、12、16、24 |
| 状态色 | 绿表示运行，蓝表示启动中，黄表示正在变更，橙表示暂停，红表示错误，灰表示停用。总是同时显示文字 |
| 危险操作 | 红色次要按钮，点击后弹出确认对话框，说明影响范围 |
| 无障碍 | 所有操作可用键盘完成，焦点可见，对比度满足 WCAG 2.1 AA，时间线新内容通过 `aria-live="polite"` 通知 |
| 语言 | 首版界面为简体中文，所有文字集中在一个字符串表中，后续可加其他语言 |

## 安装与推送通知

管理页按渐进式网页应用（PWA）设计。电脑和手机用同一套页面和接口，可以装到桌面或主屏幕，以独立窗口打开。管理员在某台设备上开启通知后，即使页面关着，实例回复管理员、提问或出错时，这台设备也会收到一条系统通知。点开通知进入对应页面查看详情。

### 前提：浏览器信任的 HTTPS

Service Worker、安装和 Web Push 都只在安全上下文中可用。浏览器不信任证书时，Chrome 拒绝注册 Service Worker（报 “An SSL certificate error occurred when fetching the script”，见[这篇记录](https://deanhume.com/testing-service-workers-locally-with-self-signed-certificates/)），点过证书警告也一样。所以：

| 访问方式 | 安装与通知 |
| --- | --- |
| `tls = "files"`，用正式证书和 `public_origin` 中的域名访问 | 可用 |
| 反向代理终止 TLS，代理使用浏览器信任的证书 | 可用 |
| 本机 `http://127.0.0.1:7700` 或 `http://localhost:7700` | 可用，回环地址属于安全上下文。只覆盖 Main 所在的这台电脑 |
| `tls = "self-signed"`，在浏览器中点过证书警告 | 不可用。其余功能照常 |

自签名证书每年更换，且需要在每台设备上手动信任，首版不把它作为推送的支持路径。页面检测到 `isSecureContext` 为假或 Service Worker 注册失败时，在通知页说明原因和上表的做法，不反复重试，不弹出权限请求。

### Web 应用清单与图标

- 服务在 `/manifest.webmanifest` 提供清单，类型为 `application/manifest+json`，`index.html` 用 `<link rel="manifest">` 引用。
- 清单字段：`id` 和 `start_url` 为 `/`，`scope` 为 `/`，`name` 与 `short_name` 为 “Agent OS”，`display` 为 `standalone`，`lang` 为 `zh-CN`，背景色和主题色取浅色主题的值。`index.html` 另有两条按 `prefers-color-scheme` 区分的 `theme-color`。
- 图标放在 `web/public/icons/`：192 与 512 像素的 PNG、一张 512 像素的 `maskable` PNG、180 像素的 `apple-touch-icon` 和一个 SVG 网站图标。图标由项目自行绘制，随构建产物嵌入二进制。
- 这些字段满足 Chrome 的[安装条件](https://web.dev/articles/install-criteria)（HTTPS、名称、192 与 512 像素图标、`start_url`、`display`），也满足 iOS 把主屏图标作为[独立网页应用](https://webkit.org/blog/13878/web-push-for-web-apps-on-ios-and-ipados/)打开的条件（`display` 为 `standalone`）。

各平台的安装方式：

| 平台 | 方式 |
| --- | --- |
| Windows、macOS、Linux 上的 Chrome 和 Edge | 地址栏的安装按钮或菜单“安装 Agent OS”。页面捕获 `beforeinstallprompt`，在通知页显示“安装到这台电脑” |
| Android 上的 Chrome | 浏览器自带的安装提示，或通知页的“安装到主屏幕” |
| iPhone 和 iPad 上的 Safari | 没有安装事件。通知页按设备显示“分享 → 添加到主屏幕”的说明 |
| macOS 上的 Safari | “文件 → 添加到程序坞”。不安装也能接收通知 |
| Firefox | 按浏览器自身支持情况。不安装也能在浏览器中接收通知 |

iOS 主屏应用与 Safari 不共享 Cookie 和存储（WebKit 称这是[有意的设计](https://bugs.webkit.org/show_bug.cgi?id=181849)），装到主屏后要在里面重新登录一次。登录页的输入框带 `autocomplete="username"` 和 `autocomplete="current-password"`，便于密码管理器填写。

### Service Worker

- 脚本为同源的 `/sw.js`，作用域 `/`。响应带 `Cache-Control: no-cache`，内容里写入本次构建的 ID 和静态资源清单。手写，不引入 Workbox。
- **只缓存应用外壳**。安装时缓存 `index.html`、清单、图标和本次构建 `assets/` 下的全部文件。带内容哈希的资源按缓存优先返回。页面导航先走网络，网络失败时返回缓存的 `index.html`，页面据此显示“连不上 Main”和重试按钮。
- **不碰数据**。`/api/` 下的请求、会话 SSE、[21](21-gpt-live.md) 的通话 WebSocket 和 [19](19-node-connection.md) 的 `/node/` 路径都不经过 Service Worker 处理，直接走网络。接口数据不写入 Cache Storage 或 IndexedDB。退出登录后设备上只剩静态代码。
- **更新**。浏览器在导航时检查 `/sw.js`，页面重新可见时也调用一次 `registration.update()`。新版本装好后等待，不立即接管。页面顶部显示“管理页已更新，刷新后使用新版本”，管理员点击后才切换并刷新，避免丢掉记忆编辑器里未保存的修改。旧版本缓存在新版本接管后删除。
- **内容安全策略**。Service Worker 和清单都是同源文件。策略中显式加入 `worker-src 'self'` 和 `manifest-src 'self'`，见上文。

### 窄屏与触屏

现有页面在 768 像素以下只把侧栏收进抽屉。首版补齐以下几处，最窄支持 360 像素宽。

| 位置 | 窄屏做法 |
| --- | --- |
| 视口 | `viewport` 增加 `viewport-fit=cover` 和 `interactive-widget=resizes-content`。独立窗口中顶栏和输入框按 `env(safe-area-inset-*)` 留出刘海与底部手势区。iOS 不支持后者，用 `visualViewport` 让输入框保持在软键盘之上 |
| 顶栏 | “呼叫总管”、主题切换和退出收进一个菜单 |
| 实例标签页 | 会话、概览、作业、记忆、设置排成可横向滑动的一行 |
| 会话 | 气泡最宽占 85%。代码块和终端视图横向滚动，不撑宽页面。保留“发送”按钮，回车换行 |
| 表格 | 节点、账号、审计、已归档、配置修订、记忆旧版本等表格改为每行一张卡片，按“列名：值”排列 |
| 作业 | 输出抽屉改为全屏面板，带返回按钮 |
| 记忆 | 文件列表和编辑器分两屏，选中文件后进入编辑器，左上角返回。冲突对比改为“磁盘上的内容”和“我的修改”两个可切换的标签 |
| 对话框 | 全屏显示，仍把焦点限制在对话框内 |
| 表单 | 单列，提示词编辑器占满宽度 |
| 悬停信息 | 侧栏 `▲` 的错误原因不只靠悬停显示，点按实例后在概览中可见 |
| 触控目标 | 按钮和可点击行不小于 44×44 CSS 像素 |

电脑上的布局不变。安装后以独立窗口打开，内容与浏览器标签页相同。

### 开启通知

通知按设备开启。顶栏菜单进入“通知”页：

1. 页面显示这台设备是否支持、是否已安装、是否已开启，以及上文“前提”中的原因。iPhone 和 iPad 未从主屏打开时，只显示“先添加到主屏幕，再从主屏图标打开”。
2. 管理员点击“在这台设备上开启通知”。页面在这次点击的处理函数里调用 `Notification.requestPermission()` 和 `pushManager.subscribe()`，不在页面加载时自动请求。Apple 和 [MDN](https://developer.mozilla.org/docs/Web/API/PushManager/subscribe) 都要求由用户手势触发。
3. 订阅参数为 `userVisibleOnly: true` 和服务给出的 VAPID 公钥。Chrome 和 Edge 只接受 `userVisibleOnly: true`，Safari 不允许收到推送后不显示通知，否则收回权限，见 Apple 的[网页推送说明](https://developer.apple.com/documentation/usernotifications/sending-web-push-notifications-in-web-apps-and-browsers)。
4. 页面把订阅的端点、`p256dh`、`auth` 和设备名（按浏览器与系统自动生成，可修改）提交给服务，并选择这台设备接收哪些事件，默认全选下表中默认开启的项。
5. 页面提供“发送测试通知”。

同一页列出所有已开启通知的设备：设备名、开启时间、最近一次送达和最近一次失败的原因。可以改名、改事件选择、发送测试通知和移除。

### 推送哪些事件

只推送需要管理员知道或处理的事，不推送过程。

| 事件 | 来源 | 默认 |
| --- | --- | --- |
| 实例回复了管理员 | 路由到 `console` 的 `reply` 送达，包括 L3 的自动回复和[总管](17-main-agent.md)的回复 | 开 |
| 实例向管理员提问 | 路由到 `console` 的 `ask` | 开，紧急 |
| 实例的进度 | 路由到 `console` 的 `progress` | 关 |
| 通话结束后才到的回复 | [21](21-gpt-live.md) 中回复本通话来信、但通话已挂断的出站消息 | 开 |
| 实例需要处理 | 实例进入 `paused` 或 `error`，包括反复故障后停止自动恢复，即 [17](17-main-agent.md) 中会唤醒管理实例的那类事件。进入一次推送一次，离开后再进入才再推 | 开，紧急 |
| 实例间往来被暂停 | [17](17-main-agent.md) 的每小时上限触发暂停 | 开 |
| Codex 账号需要重新登录 | [13](13-agent-backends.md) 的账号退出、过期或进程异常，关联会话变为 `blocked` | 开，紧急 |
| 节点离线 | [18](18-execution-nodes.md) 的心跳超时。恢复在线不推送 | 开 |
| 有待领取的节点邀请 | 管理 Agent 执行 `agent admin node invite`，见 [19](19-node-connection.md) | 开 |
| 消息入口断开 | [22](22-im-entry.md) 的某个入口凭据错误或连续 5 分钟连不上平台 | 开 |

- 管理员在网页上自己发起的操作不推送。路由到即时消息会话、其他实例的回复不推送。
- **与 22 的关系**。即时消息入口的来信和回复都在聊天软件里，平台自己会提醒，Web Push 不再重复。绑定到管理实例的私聊也一样：总管回复的是那条私聊，不是 `console`，不会两头都响。22 不向聊天软件发送系统告警，实例出错等事件只走 Web Push。
- **正在看就不推**。页面在前台、获得焦点并停在某个实例时，每 30 秒向服务报告一次当前实例。45 秒内有报告时，该实例的事件不推送到任何设备。节点、账号和入口这类全局事件照常推送。

### 通知内容

推送内容按 [RFC 8291](https://www.rfc-editor.org/rfc/rfc8291) 加密，推送服务读不到。但通知会显示在锁屏上，所以只放最少的信息：

```json
{"v": 1, "kind": "ask", "instance_id": "inst-q7m2k9x4tz3a",
 "instance_name": "日报", "at": "2026-12-20T09:12:03Z", "count": 1, "attention": 2}
```

- Service Worker 按 `kind` 从本地文字表生成标题和正文，例如“日报 向你提问”“抓取 已暂停，需要处理”。`count` 大于 1 时写“日报 有 3 条新回复”。
- 不含消息正文、提问内容、错误详情、文件名、节点地址或任何密钥。看详情要点开通知、登录后在页面里看。
- `[admin.push]` 的 `detail = "none"` 时连实例名也不带，标题统一为“Agent OS 有新通知”。
- 通知的 `tag` 为“实例 + 事件类型”，同一实例的同类通知在设备上替换旧的。
- 点开通知时，Service Worker 只按 `kind` 和 `instance_id` 拼出站内路径，如 `/i/<实例 ID>`、`/nodes`、`/accounts`、`/notifications`，校验实例 ID 的格式，不使用推送内容里的任何网址。已有打开的窗口时聚焦并跳转，没有时新开一个。登录已过期时先到登录页，登录后回到该路径。
- `attention` 是处于 `paused` 或 `error` 的实例数，与侧栏的 `▲` 一致。支持 [Badging API](https://developer.apple.com/documentation/usernotifications/sending-web-push-notifications-in-web-apps-and-browsers) 的平台用 `navigator.setAppBadge()` 把它显示在应用图标上，为 0 时清除。页面打开时按实例列表刷新同一个数字。

### 服务端：订阅、密钥与发送

**配置**。服务端默认开启，无需额外配置；设备仍需管理员主动授权并订阅才能接收通知。

```toml
[admin.push]
# 默认 true；设为 false 时不提供推送，页面说明原因
enabled = true
# VAPID 的联系方式，必须是 https: 或 mailto: 网址。留空时取 public_origin 的第一项
# subject = "mailto:ops@example.test"
# name：通知带实例名（默认）。none：不带
detail = "name"
# 允许的推送服务端点主机后缀，默认值见下文
# allow_endpoint_hosts = []
```

**VAPID 密钥**。首次启用时生成 P-256 密钥对，私钥存于 `/var/lib/agent-os/admin-push/vapid.key`（`0600`），随 [备份](../implementation/backup.md) 一起保存。`agent-os admin push rotate-keys` 生成新密钥。公钥变化后旧订阅全部失效，页面下次打开时发现公钥不同，重新订阅并提交。订阅时浏览器已授权的，不必再次点击；浏览器要求重新授权时显示按钮。`subject` 和 `public_origin` 都为空时，用该订阅提交时页面的来源作为 `sub`。

**订阅记录**。按管理员账号和设备保存。首版只有一个管理员账号，记录仍写入账号名，便于以后支持多用户。

- 提交时校验：端点必须是 `https`，主机属于允许列表，解析结果不能是回环、私有或链路本地地址；`p256dh` 是 65 字节的未压缩 P-256 公钥，`auth` 是 16 字节。同一端点重复提交时更新原记录。
- 端点和 `auth` 能直接向设备发通知，按敏感数据处理：与 [22](22-im-entry.md) 的入口凭据一样，用 Main 本机的密钥文件加密后写入数据库。接口和日志只显示端点的主机名和设备名。
- 登录会话过期不影响订阅，否则手机每周都会断一次通知。在某台设备上“退出登录”时，同时移除这台设备的订阅。修改密码哈希使所有会话失效时，也删除全部订阅，各设备登录后需重新开启。
- 浏览器触发 `pushsubscriptionchange` 时，Service Worker 带 Cookie 提交新订阅。登录已过期而提交失败时，页面下次登录后按当前订阅重新同步。

**默认允许的端点**：`*.googleapis.com`（Chrome 和 Android 使用的 FCM）、`*.push.services.mozilla.com`（Firefox）、`*.notify.windows.com`（Windows 上的 Edge）、`*.push.apple.com`（Safari，Apple 要求放行这个范围）。除 Apple 外，其余主机按各浏览器当前的端点整理，需要逐个实测（A107）。管理员可以改这个列表。

**发送**。按 [RFC 8030](https://www.rfc-editor.org/rfc/rfc8030)、[RFC 8291](https://www.rfc-editor.org/rfc/rfc8291) 和 [RFC 8292](https://www.rfc-editor.org/rfc/rfc8292)：

1. 事件提交时，在同一事务中为每台选择了该事件的设备写一条待发记录，去重键为“事件 + 设备”。Main 重启后继续发送未完成的记录，已送达的不重发。
2. 同一实例的同类事件 60 秒内合并为一条，`count` 记合并数。每台设备每小时最多 30 条，超出后改为一条“还有 N 条通知，打开查看”。
3. 请求头：`Content-Encoding: aes128gcm`；`TTL` 默认 86400 秒，测试通知 60 秒；`Urgency` 为表中“紧急”的事件取 `high`，其余 `normal`；`Topic` 取“实例 + 事件类型”的哈希，32 个 Base64url 字符，推送服务据此替换尚未送达的旧通知。
4. VAPID JWT 的 `aud` 为端点的来源，`exp` 不超过 12 小时，同一 `aud` 的令牌复用到过期前 1 小时。Apple 要求 `exp` 不超过一天、不要每小时刷新多于一次，`sub` 必须是网址或 `mailto:`。
5. 加密和签名用已有的 ring（P-256 ECDH、HKDF、AES-128-GCM、ECDSA），发送用已有的 reqwest 和 rustls，不新增加密依赖。推送内容不超过 4 KB。
6. 处理结果：`201` 记为送达；`404`、`410` 删除该订阅；`403` 且原因为公钥不匹配时删除订阅，其他 `400`、`403`、`413` 记录原因不重试；`429` 按 `Retry-After` 重试；`5xx` 和网络错误指数退避，超过 TTL 后放弃。失败原因显示在通知页的设备列表中。

推送由 Main 进程发出，经宿主网络访问推送服务，与实例网络无关。Main 连不上推送服务（比如离线部署，或所在网络访问不了 FCM）时，只影响通知，实例和页面照常工作，设备列表显示最近的失败原因。审计记录开启、移除通知和密钥更换，不记录端点和推送内容。

### 已知限制

- iPhone 和 iPad 需要 iOS / iPadOS 16.4 及以上，并且从主屏图标打开后才能开启通知。
- Chrome 和 Android 的推送经 Google 的 FCM 送达，设备和 Main 都要能访问 Google 的服务。在访问不了的网络里，这部分通知收不到，Safari 走 Apple 的推送服务不受影响。这一点需要按实际网络验证。
- 通知的显示和送达时机由浏览器和系统决定，省电模式、勿扰模式和系统通知设置都可能让通知延迟或不显示。
- Safari 18.4 起的声明式推送（Declarative Web Push）可以不经 Service Worker 显示通知。首版统一用 Service Worker 处理，不用这一格式。
- 未在真实设备上验证。以上浏览器行为来自官方文档和公开记录，以 A107 的实测为准。

## 待确认

以下做法已按默认写入本篇，需要维护者确认。管理端默认远程可访问已于 2026-12-15 确认，前端技术选型已于 2026-12-17 确认，均写入上文。

1. 配置文件只接受密码哈希，不接受明文密码。
2. 首版只有一个管理员账号，不分角色。
3. 管理页作为每个实例固定的 `console` 消息入口，不占用可配置的消息路由。

以下是 PWA 与推送一节的默认做法（2026-12-20 加入）：

4. 安装与通知只支持浏览器信任的 HTTPS 和本机回环地址。自签名证书下不提供，页面说明原因。
5. Service Worker 只缓存静态外壳，接口数据不缓存。离线只显示“连不上 Main”。
6. 新版本不自动刷新，由管理员点击横幅后切换。
7. 推送的事件和默认开关按“推送哪些事件”一表。进度默认关，节点恢复在线不推送。
8. 通知只带实例名和事件类型，不带正文。`detail = "none"` 时连实例名也不带。
9. 页面在前台并停在某实例时，该实例的事件不推送到任何设备。
10. 同一实例的同类事件 60 秒内合并，每台设备每小时最多 30 条。
11. 登录过期不删除订阅；在设备上退出登录时移除该设备的订阅；修改密码时删除全部订阅。
12. 订阅的端点和密钥用本机密钥文件加密后入库，与 22 的入口凭据相同。
13. 推送端点只允许四家浏览器推送服务的主机，管理员可改。
14. 应用图标显示需要处理的实例数（`paused` 与 `error`）。
15. 即时消息入口的来信和回复不发 Web Push，系统告警也不发到聊天软件。

## 验收

见 [12](12-implementation-plan.md) 的 A38–A43、A69–A80、A101–A107 及 [20](20-instance-network.md) 的 A81–A85。

---

[上一篇](15-memory.md) · [提案索引](README.md) · [下一篇](17-main-agent.md)

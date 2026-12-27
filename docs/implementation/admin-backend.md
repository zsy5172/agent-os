---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-27
---

# 管理端后端实现

本篇记录 [16](../proposals/16-admin-console.md) 管理端后端的实现方式：代码位置、数据表、接口细节、与提案的差别，以及 Runtime 实现前暂用的替身。提交、测试环境、结果和限制记在文末。两个替身（未实现的沙箱驱动和缺失的模型循环）已由 [Runtime 实现](runtime.md) 替换，下文对应处已注明。前端不在本篇范围内。

## 范围

| 16 的能力 | 后端实现 |
| --- | --- |
| 配置文件密码验证 | `[admin]` 读取、Argon2id 校验、服务端会话、CSRF、Origin 与 Host 校验、按来源地址和账号限速、`SIGHUP` 重新加载、`agent-os admin hash-password` |
| 远程访问与 TLS | 默认监听 `0.0.0.0:7700` 与 `[::]:7700`，自签名证书的生成、更换与指纹，正式证书文件，明文 HTTP 的启动条件，`agent-os admin tls-fingerprint` |
| 实例管理 | 新建、列表、详情、修改（`If-Match: config_rev`）、启动、停止、强制停止、重启、重建系统、归档、取消作业，操作带幂等键 |
| 会话视图 | 统一的会话记录表、分页接口、SSE 推送与 `Last-Event-ID` 续传、终端渲染器 |
| 发消息 | `console` 入口写入 `events`，按 `client_msg_id` 去重，出站回复按原消息路由回 `console` 即为已送达 |
| 记忆 | 经 `openat2` 读写 `AGENTS.md`、`MEMORY.md` 和条目，版本冲突、新建、删除同步索引、整理请求、自动记忆开关、记忆快照 |
| 审计 | 登录、实例操作、配置修改、消息发送、作业取消和记忆修改，不记录密码、正文和文件内容 |

## 代码结构

```text
Cargo.toml                    工作区
rust-toolchain.toml
crates/agent-os/
  src/main.rs                 命令行：serve（默认）、admin hash-password、admin tls-fingerprint
  src/config.rs               配置文件与重新加载
  src/db/                     数据库：默认 SQLite，可选 PostgreSQL（见 storage）
  src/store.rs                Store 公共类型、连接与事务共享工具
  src/store/                  实例、节点、消息、会话记录、作业、操作、记忆的领域模块
  src/render.rs               终端渲染与控制字符转义
  src/memory.rs               工作区记忆文件与记忆快照
  src/prompt.rs               默认系统提示词与记忆说明
  src/supervisor/             实例驱动接口、模拟驱动、虚拟机和容器（见 runtime.md）
  src/lifecycle.rs            生命周期操作的执行与状态
  src/service.rs              serve：数据目录锁、监听、信号、重新加载、证书更换
  src/admin/                  axum 路由、认证、请求校验、各组接口、静态资源
  src/tls.rs                  自签名证书、证书文件、指纹
  tests/                      按 A38 到 A43 分文件的接口级测试，cli.rs 测命令行与 serve
configs/agent-os.example.toml 合成示例配置
.github/workflows/ci.yml      格式、静态检查、测试
```

全部代码在一个 crate 中。Runtime 的模型循环、bridge 与 init 实现后可再拆分。

## 配置

`[admin]` 按 16 读取，字段与默认值相同。`listen` 与 `public_origin` 可以写成一个字符串或字符串数组。`agent-os` 还需要两节最小的运行配置，正式形式留给 Runtime 的实现。

```toml
[runtime]
data_dir = "/var/lib/agent-os"
driver = "real"             # real 或 sim
base_systems = ["debian-13"]

[[model_connections]]
name = "default"
models = ["example-model"]
```

- 这里仅示意 `model_connections` 的名称和可选模型名。真实模型还需按 [Runtime 模型接口](runtime.md#模型接口) 配置接口类型、地址和密钥来源。长期密钥不在本文件，也不出现在任何接口响应中。
- 收到 `SIGHUP` 时重新读取整个文件，重新载入模型连接和管理端设置，`tls = "files"` 时重新读取证书。`listen`、`tls`、`[runtime]` 或 `[database]` 变化时保留原值，记录“需要重启服务”。
- `page_ports` 是实例的网页可以申请的端口范围，默认 `"1025-65535"`，见[网页端口](pages.md)。
- 配置文件不属于 root 或模式宽于 `0640` 时记录警告。

## 监听与 TLS

- **监听**。每个 `listen` 地址单独绑定。IPv6 套接字设置 `IPV6_V6ONLY`，使 `0.0.0.0:7700` 与 `[::]:7700` 可以同时绑定。主机没有 IPv6 时记录警告，其余地址照常监听。
- **自签名证书**。私钥和证书在 `<data_dir>/admin-tls/`，私钥 `0600`，到期时间另存在同目录的 `not-after` 文件中。证书主体备用名包含主机名、`localhost` 和启动时各网卡地址，有效期 365 天。每天检查一次，剩余不足 30 天时生成新证书并热替换，日志输出新指纹。`agent-os admin tls-fingerprint` 读取当前证书，输出 `SHA256:` 加冒号分隔的十六进制指纹。
- **证书文件**。`tls = "files"` 时读取 `tls_cert` 与 `tls_key`，`SIGHUP` 时重新读取，失败则保留旧证书并记录错误。只有这种模式发送 HSTS。
- **明文 HTTP**。`tls = "off"` 时，`listen` 全部为回环地址，或设置了 `trusted_proxies`，管理端才启动。否则记录错误，不监听，实例照常运行。
- **协议判断**。TLS 监听上的请求一律为 HTTPS。明文监听上，只有对端属于 `trusted_proxies` 时才采信 `X-Forwarded-Proto` 和 `X-Forwarded-For`。明文请求只接受回环地址（含 IPv4 映射的回环地址）或可信代理转交的 HTTPS，其余明文请求一律返回 400 `insecure_transport`。经可信代理时不比较 `Host` 端口与监听端口，因为代理对外端口通常不同。

## 数据表

在 [04](../proposals/04-state-and-replay.md) 的三张表上补充字段，并新增下列表。迁移版本记在 `PRAGMA user_version`。

| 表 | 用途 |
| --- | --- |
| `instances` | 04 的字段，加显示名、启用、归档、主后端、模型连接、模型名、自动记忆、已生效与待应用的运行设置、最近错误、时间戳 |
| `instance_configs` | 每个 `config_rev` 的提示词和模型配置，生成记录引用这里 |
| `instance_routes` | 可配置的消息入口，全局唯一。`console` 是保留名，不写入此表 |
| `events` | 04 的输入事件。加 `sender`、`at` 和 `wake`。`wake=0` 的系统事件不单独唤醒模型，随下一批事件交付 |
| `outbox` | 出站回复，记录原消息、路由和回执状态 |
| `jobs`、`job_output`、`job_output_gaps` | 作业状态与按块序号保存的输出及缺失区间 |
| `timeline` | 会话视图的统一记录。全局递增 `seq`，每行属于一个实例，类型为 16 列出的七种之一 |
| `memory_snapshots` | 每个上下文窗口的记忆快照内容与摘要 |
| `operations` | 生命周期操作，`(instance_id, idempotency_key)` 唯一 |
| `admin_sessions`、`admin_login_failures`、`admin_audit` | 按 16 |

`timeline.seq` 是会话视图、SSE 事件 ID 和分页游标。消息 ID 取 `events.seq`，显示为 `m42`。出站 ID 取 `outbox.id`，显示为 `r9`。

Runtime 写入会话的入口集中在 `store` 模块：入站消息、生成、脚本、观察、作业状态、出站回复、系统事件和状态变化。模型循环实现后调用同一组函数，管理端只读这些记录。

## 终端渲染

`render` 模块把每条会话记录转成 [02](../proposals/02-terminal-events.md) 的终端文字。每条记录的 JSON 带 `terminal` 字段，按 `seq` 依次拼接即为“终端”视图。Runtime 构造模型输入时使用同一个函数，A40 的逐字节一致由此保证。

| 类型 | 终端文字 |
| --- | --- |
| `message.in` | `Message from admin@console on console at 09:12 ...`、`[id=m42]`、正文、`EOF`。正文里有 `EOF` 行或像信头的行时换成 `EOF1` 等，正文前注明 `[body ends with EOF1]` |
| `script` | 提示符 `root@device:/workspace# ` 加脚本原文 |
| `observation` | stdout、stderr、`[exit N]` 或终止原因，截断时注明总字节数和查询命令。输出里像信头、系统通知或提示符的行前面加 `>` |
| `job` | `[job j4 started]`、`[job j4 done, exit 0]`、`[job j4 cancelled by admin]` |
| `system` | 启动通知、记忆变更、压缩标记等单行说明 |
| `message.out`、`generation` | 空。模型从 `agent reply` 的输出看到回执，生成过程本身不进入终端 |

C0 控制字符（换行和制表符除外）显示为 `^X`，DEL 显示为 `^?`，C1 控制字符显示为 `<U+0085>` 形式。ANSI 序列因此以 `^[` 开头原样显示。时间按 UTC 显示。

## 接口细节

接口按 16 的表格实现。以下是表格之外需要确定的细节。

- **未登录与未配置**。`GET /api/session` 总是返回 200，内容含 `configured` 与 `authenticated`。未配置管理员时其他接口返回 503 `admin_not_configured`。未登录返回 401。
- **请求校验**。每个请求只允许一个 `Host`。HTTP/2 的 `:authority` 与 `Host` 同时存在时必须相同。设置了 `public_origin` 时，`Host` 必须等于其中某一项的主机和端口，修改请求的 `Origin` 必须等于同一项。未设置时 `Host` 必须是 IP 地址，端口与监听端口一致，`Origin` 必须等于本次请求的协议、`Host`。登录以外的修改请求还要求 `X-CSRF-Token`。所有请求体拒绝未知字段，因此宿主路径、OCI 配置和运行程序的参数无法提交。
- **Cookie**。HTTPS（含可信代理转交的 HTTPS）用 `__Host-aos_session` 加 `Secure`，回环地址的明文访问用 `aos_session`。两者都带 `HttpOnly`、`SameSite=Strict`、`Path=/`。
- **限速**。来源地址和用户名分别计数，都在数据库中，服务重启不清零。同一来源 15 分钟内失败 10 次后，该来源 15 分钟内的登录直接返回 429。同一用户名 15 分钟内第 5 次及以后的失败，记录下次允许时间，间隔从 1 秒起翻倍，上限 30 秒，成功登录清零，不锁定账号。用户名的间隔未到时返回 429 和剩余秒数，不校验密码。
- **修改配置**。`PATCH` 缺少 `If-Match` 返回 428，修订号不一致返回 409 和当前配置。提示词与模型修改立即产生新的 `config_rev`。基础系统版本、资源和网络存为待应用设置，详情中列出差异，管理员执行“重建系统”时生效。
- **操作**。`POST .../operations` 需要 `Idempotency-Key`，返回 202 和操作。重复的键返回原操作。同一实例已有操作在途时返回 409 和在途操作。停止超时后操作以 `stop_timed_out` 结束，页面可提交带 `"force": true` 的停止。没有强制停止、沙箱稍后自己退出时，宿主把原来的操作接着做完（[启动与停止](runtime.md#启动与停止)）。`force` 只用于停止、重启、重建和归档。服务端也校验页面上的确认：重建系统要求 `"confirm": true`，归档要求 `confirm_name` 等于实例显示名，否则返回 400 `confirmation_required`。归档保留工作区和会话记录，列表默认不显示，`?archived=true` 可查。
- **新增的只读接口**。`GET /api/meta` 返回默认提示词、可选模型连接和基础系统，供新建表单使用。`GET /api/instances/{id}/prompt-preview` 返回下一次请求的系统提示词与记忆快照。`GET /api/instances/{id}/memory/snapshot` 返回当前窗口的快照与按磁盘现状生成的快照，供“对照快照”使用。
- **会话分页**。`timeline` 支持 `before`、`after` 和 `limit`（默认 200，上限 500）。不带分页游标的首屏以本次返回的最后一项序号作为 `latest_seq`（空页为 0），保证并发写入的下一项可以从 SSE 续读。单块输出超过 64 KB 时，条目只带首尾各 8 KB 与总长度，全文用作业输出接口按块读取。`terminal` 字段始终是完整渲染结果。
- **SSE**。`item` 事件带 `id: <seq>`。出站回执变化发 `update` 事件，实例状态变化发 `state` 事件，这两类不带 ID，不影响续传位置。没有 `Last-Event-ID` 时从当前最新序号之后开始。每个连接从进程内广播读取通知，落后时关闭连接，客户端重连后按序号补读。每 15 秒发送注释行保活。收到本实例的新通知时和每 60 秒核对登录会话，失效时关闭连接。被动接收不延长会话有效期。
- **记忆写入**。读取最多 1 MB，超过时只显示原因。写入上限 256 KB，超过返回 413。读取返回 `sha256` 作为版本。改写用 `If-Match`，新建条目用 `If-None-Match: *`。新建条目时按 frontmatter 的 `description` 在索引末尾追加一行。删除条目同时删去索引中链接到该文件的行。
- **安全响应头**。所有响应带 16 的内容安全策略、`X-Content-Type-Options: nosniff`、`Referrer-Policy: no-referrer` 和 `X-Frame-Options: DENY`。接口响应带 `Cache-Control: no-store`。

## 记忆文件访问

实例工作区在 `<data_dir>/workspaces/<workspace_id>`，新建实例时创建，模式 `0700`。

宿主以 `O_DIRECTORY | O_NOFOLLOW` 打开实例工作区，之后每次访问用 `openat2`，加 `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV`。读取时加 `O_NOFOLLOW | O_NONBLOCK`，用 `fstat` 确认是普通文件，FIFO 不会阻塞。写入时在同一目录以 `O_CREAT | O_EXCL` 创建临时文件，写入、`fsync`、`renameat` 覆盖，再对目录 `fsync`。`.agent/memory` 不存在时逐级 `mkdirat` 创建。

同一服务内对同一实例的记忆写入串行执行。版本比较与改名之间，实例内的进程仍可能写入同一文件。这个窗口无法用文件锁消除，因为实例内 root 不受宿主锁约束。下一次读取会显示实际内容。

## 工作区用量

16 的概览页要显示工作区用量。数值单独取，不放进实例详情，详情每 5 秒刷新一次，不能等一次目录统计。

- **接口**。`GET /api/instances/{id}/workspace/usage` 返回 `bytes`、`files`、`dirs`、`measured_at`、`partial` 和 `skipped_mounts`。工作区所在的节点离线时返回 409 `node_offline`。只需登录，与读取记忆文件相同。
- **在哪里算**。在工作区所在的机器上算：本机直接统计，远端节点经节点会话的 `workspace` 请求，动作为 `usage`。实例停止时也能统计。
- **怎么算**。从工作区目录句柄出发逐层打开子目录，与[记忆文件访问](#记忆文件访问)一样用 `openat2` 加 `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV`。每个条目用 `fstatat` 加 `AT_SYMLINK_NOFOLLOW` 取信息，按占用的块计（`st_blocks × 512`，与 `du` 相同），不按文件长度。符号链接只计它本身，不跟随。链接数大于 1 的文件按设备号和 inode 只计一次。遇到挂载点（`EXDEV`）不进入，计入 `skipped_mounts`。单个条目出错（例如统计途中被删除）时跳过，继续统计。
- **上限**。最多统计 200 万个条目、目录深度 256 层、耗时 20 秒，任一项到达即停止，`partial` 为 `true`，数值是已统计的部分。20 秒短于节点请求的 30 秒超时。
- **缓存**。结果按工作区目录的设备号和 inode 缓存在算的那台机器的进程内存里，60 秒内重复请求直接返回缓存，`measured_at` 是实际统计的时间。同一工作区同时只统计一次，后到的请求等待同一结果。节点服务重启后缓存清空。
- **不加锁**。统计只读，不占用记忆写入的串行锁和备份锁，统计期间记忆文件照常读写。实例内的进程同时在写，结果是那一刻的近似值。

## 实例驱动

Runtime 的沙箱启动、bridge 和 init 属于 [12](../proposals/12-implementation-plan.md) 的 P0 与 P2，记录在 [Runtime 实现](runtime.md)。管理端通过 `Supervisor` 接口操作实例。

| 驱动 | 行为 |
| --- | --- |
| `real` | 默认值。虚拟机或容器、init、bridge 与原生模型循环，见 [Runtime 实现](runtime.md)。宿主检查失败时启动类操作失败，实例进入 `error`，诊断显示在管理页，不执行任何脚本 |
| `sim` | 进程内模拟，用于开发和测试，不运行模型循环。启动即就绪，记录启动通知。可选回声模式：收到 `console` 消息后写一段 `agent reply` 脚本、观察和已送达的回复，便于前端开发 |

生命周期的持久化部分在管理端实现：启动原因按 [14](../proposals/14-sandboxes.md) 判定，每次新一代递增 `epoch` 并写一条 `system.booted`，重建时递增决策代号并应用待应用设置。服务启动时，对仍启用但驱动报告不存活的实例以 `host_reboot` 重新启动。

## 静态资源

带 `embed-web` 特性构建时，用 rust-embed 嵌入 `web/dist`，非 `/api` 路径回退到 `index.html`。默认构建不嵌入前端，访问页面时显示“前端未构建”的说明页，接口照常可用。

## 实现记录

代码在提交 `f1ef27a`，crate 版本 `agent-os 0.1.0`。

### 测试环境

x86_64 Linux 容器，Rust 1.97.0（`rust-toolchain.toml` 固定），`driver = "sim"`。测试在临时数据目录中启动真实的管理端，经回环地址的 HTTP 和自签名 HTTPS 访问。其他来源地址、可信代理和另一台机器的访问，通过把请求直接交给路由并注入对端地址来模拟。CI 在 GitHub Actions 的 `ubuntu-24.04` 上运行 `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` 和 `cargo test --locked`。

### 结果

| 用例 | 测试文件 | 覆盖 |
| --- | --- | --- |
| A38 | `a38_auth.rs`，`cli.rs` | 未配置与无法解析的哈希、明文密码字段、错误用户名与密码返回相同、账号延迟与重启后保留、来源地址封禁与其他地址仍可登录、重新加载后会话失效、两种 Cookie 属性、CSRF 与 Origin、`Host` 与 `public_origin`、`tls = "off"` 的启动条件、可信代理、自签名证书经 TLS 访问且指纹与 `agent-os admin tls-fingerprint` 一致、`serve` 启动与 `SIGTERM` 退出、数据目录锁 |
| A39 | `a39_instances.rs` | 新建默认值与字段校验、工作区权限、配置冲突与待应用设置、启动停止重启的启动原因、宿主重启后的 `host_reboot`、幂等键、在途冲突、停止超时与强制停止、重建与归档的确认、取消作业写入 `wake=0` 的系统事件 |
| A40 | `a40_timeline.rs` | ANSI 与控制字符转义、超大输出的首尾与总长度、双向分页、SSE 推送顺序、`Last-Event-ID` 续传不丢不重、退出登录后流关闭、作业输出的缺失区间 |
| A41 | `a41_messages.rs` | console 来信的终端格式、回声驱动的 `agent reply` 与已送达、重复 `client_msg_id`、停用实例收信、字段校验 |
| A42 | `a42_memory.rs` | 新建与改写的版本校验、条目新建与删除同步索引、符号链接、记忆目录被换成链接、目录与 FIFO、256 KB 上限、快照截断提示、整理请求 |
| A43 | `a43_hardening.rs` | 宿主路径、OCI 配置与运行程序的参数被拒、未列出的记忆文件名、内容安全策略、审计和数据库不含密码、令牌、正文和文件内容、空闲与最长会话 |

另有 11 个单元测试覆盖配置解析、终端渲染和记忆文件辅助函数。全部测试通过。

工作区用量（2026-12-24，Ubuntu 24.04 x86_64，Rust 1.97.0，SQLite）：`workspace_usage.rs` 的 3 个单元测试覆盖按块计、硬链接只计一次、不跟随文件和目录链接、条目数与深度上限、60 秒缓存。`a42_memory.rs` 经接口统计本机工作区且不跟随指向工作区外的链接，未知实例返回 404。`a74_remote_execution.rs` 经节点会话在远端节点上统计。前端 `workspaceUsage.test.ts` 覆盖卡片文字。`cargo test -p agent-os` 共 371 项通过，`cargo clippy --all-targets` 无警告。没有测试 PostgreSQL、挂载点跳过和 20 秒时间上限。

### 限制

- **沙箱驱动与模型循环**。本篇完成时两者尚未实现，后已在 [Runtime 实现](runtime.md) 中完成：沙箱驱动、init、bridge、作业输出写入、生成记录与记忆窗口快照都有了调用方。`driver = "sim"` 仍保留给开发和前端联调。
- **前端另见[管理端前端](admin-frontend.md)**。默认构建仍显示说明页，`embed-web` 特性需要先运行 `scripts/build-web.sh`；发行包带前端。
- **HTTP/2 的 `:authority`**。校验逻辑已实现，测试只覆盖了 HTTP/1.1。

---

[管理端设计](../proposals/16-admin-console.md) · [提案索引](../proposals/README.md)

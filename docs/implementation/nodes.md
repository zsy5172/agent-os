---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-27
---

# 执行节点（18、19、20）

本篇记录 [18](../proposals/18-execution-nodes.md) 和 [19](../proposals/19-node-connection.md) 如何实现：节点表、实例归属、本机节点、节点接口、邀请与反向连接。第 4、5 批涵盖[跨节点网络](../proposals/20-instance-network.md)。提交、测试环境、结果和限制记在文末。

提案只规定角色、归属、信任边界和断线规则，没有规定节点接口落在哪一层、配置项名称和数据列。以下凡标“（自定）”的都是实现时的选择。

## 分批

| 批次 | 内容 | 验收 |
| --- | --- | --- |
| 1 | 节点表、实例归属、本机节点开关、节点接口的路由层、查看节点和按节点新建 | A69，A74 中“管理页和 CLI 选节点建实例” |
| 2 | 节点身份、邀请、`node join`、mTLS + yamux 会话、WSS 入口、地址列表、撤销与退出 | A70–A73、A80 |
| 3 | 远端 Node 执行：生命周期、bridge、工作区、Codex 执行流、断线核对 | A74–A79 |
| 4 | [20](../proposals/20-instance-network.md) 的固定地址：节点子网、实例地址、static IPAM、子网冲突检查 | A81 |
| 5 | 20 的跨节点 TCP：截获、对接、目标连接、边界规则 | A82–A85 |

文末有[执行节点实测](#执行节点实测)，包括跨架构传输、实例恢复和限速测试。

## 节点接口落在启动器一层

[18](../proposals/18-execution-nodes.md) 要求保留模型循环、`SandboxSupervisor` 和作业协议，“在启动器前按归属选择本地调用或远程请求”。现有的 `Launcher` trait（`supervisor/launcher.rs`）正好是这一层：创建沙箱、打开 bridge、在实例内执行、查询状态、关机、清理、统计和接回。`SandboxSupervisor` 继续在 Main 上持有每代一条 daemon 连接，决定何时提交记录和确认输出。

新增 `NodeRouter`（`supervisor/nodes.rs`），它本身实现 `Launcher`，按实例所属节点把每次调用交给该节点的启动器：

- **找节点**。带实例 ID 的调用直接按 ID 查。只带沙箱 ID 的调用（状态、关机、清理、统计）从 `aos-<实例 ID>-e<代次>` 解出实例 ID（自定：沙箱 ID 的格式由 Main 生成，见 Runtime 实现）。实例归属创建后不变，查过的结果缓存在内存里。
- **本机**。`local` 节点的启动器是按运行方式分派的 `MultiLauncher`（测试为 `ProcessLauncher`）。本机执行关闭时没有本机启动器。
- **远端**。第 3 批由节点会话注册各节点的启动器。第 1 批没有远端启动器。
- **节点不可用**。节点没有启动器（本机执行关闭、远端未连接）时：创建、bridge、执行、关机返回 `node_offline`；状态返回新增的 `SandboxState::Unknown`；统计为空；清理不做任何事并记日志。

`SandboxState::Unknown` 表示“暂时无法判断”。[18](../proposals/18-execution-nodes.md) 要求连接失败不能折算成 `Missing`，所以凡是按“不在运行”下结论的地方都改为只认 `Stopped` 和 `Missing`：等待停机时 `Unknown` 不算已停，接回时 `Unknown` 报告 `node_offline`，启动核对保留实例当前状态并跳过，不当作沙箱已退出、不清理、不重启；停用实例的清理同样报告 `node_offline`。

### 宿主开机标识按节点取

[14](../proposals/14-sandboxes.md) 用宿主 Linux 的 `boot_id` 区分 `host_reboot` 和 `init_crash`，原来直接读本机 `/proc/sys/kernel/random/boot_id`。[18](../proposals/18-execution-nodes.md) 要求“只按所属节点的 Linux `boot_id` 判断宿主是否重启”。`Launcher` 增加 `boot_id(instance)`，默认读本机；`NodeRouter` 按实例所属节点转发，节点不可用时返回空。`Supervisor` 增加同名方法。启动时记录的和启动核对时比较的都改为所属节点的值。值为空时与原来一样，比较不上就记为 `host_reboot`。节点不可用时启动核对在接回一步就停下（见上），不会走到这里。

### 模拟驱动

`driver = "sim"` 只模拟本机节点，不经 `NodeRouter`，不支持远端节点（自定：模拟驱动只用于开发和前端联调）。

## 数据表

迁移 6，SQLite 和 PostgreSQL 同时增加：

```sql
CREATE TABLE nodes (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,          -- local | remote
  status TEXT NOT NULL,        -- active | revoked
  public_key TEXT UNIQUE,      -- 远端节点身份公钥（第 2 批）
  arch TEXT,
  version TEXT,
  report TEXT NOT NULL DEFAULT '{}',
  last_seen_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  revoked_at TEXT
);
INSERT INTO nodes (id, name, kind, status, created_at, updated_at)
  VALUES ('local', '本机', 'local', 'active', <迁移时间>, <迁移时间>);
ALTER TABLE instances ADD COLUMN node_id TEXT NOT NULL DEFAULT 'local' REFERENCES nodes(id);
```

- 按 [04](../proposals/04-state-and-replay.md) 先插入保留的 `local`，再给存量和归档实例回填（新列默认值即回填），设非空外键。原工作区 ID、代次、事件和路由不变。
- `report` 保存节点最后一次上报的能力、镜像和资源（JSON），第 1 批只有本机节点，`local` 的这些值运行时现算，不写库（自定）。
- 节点行不删除，撤销只改 `status`，所以外键不会级联删除实例。

## 配置

```toml
[nodes]
# 关闭后 Main 不在本机运行实例，无需 runc、虚拟机文件和 CNI，只管理远端节点。
local = true
```

（自定：节名和项名。）`local = false` 时：

- 不检查和创建本机启动器，`[runtime]` 里的 runc、虚拟机、工具、镜像和网络项不使用。
- 新建实例必须指定节点。未指定时返回 `node_required`。
- 已属于 `local` 的实例保留数据和历史。启动、重置等需要现场的操作返回 `node_offline`，页面显示原因。

## 新建时选择节点

管理页和 `agent admin create --node NODE_ID` 走同一入口（`Control::create`）：

1. 未指定节点时用 `local`；本机执行关闭时报 `node_required`。
2. 节点不存在报 `node_not_found`，已撤销报 `node_revoked`，当前不可用（本机执行关闭、远端离线）报 `node_offline`。
3. 基础系统须在该节点公布的镜像列表中，否则报 `invalid_field`。本机节点的镜像列表是 `[runtime] base_systems`。
4. 节点 ID 写进实例行，和幂等结果在同一事务提交。重试返回同一实例和同一节点。

修改请求没有 `node_id` 字段，带上会因未知字段被拒绝（`PatchReq` 拒绝未知字段）。配置修订、恢复旧修订、重建、归档和恢复都不改变所属节点。

## 查看节点

| 入口 | 内容 |
| --- | --- |
| `GET /api/nodes` | 节点列表：ID、名称、类型、状态、是否可用及原因、架构、版本、可用镜像、所属实例数、最后上报时间 |
| `GET /api/nodes/{id}` | 同上加所属实例的 ID 和名称。点击节点名时用 `?machine=true` 另取机器资源、往返延迟和已分配配额，字段与下行相同 |
| `PATCH /api/nodes/{id}` | 管理员提交 `{"name":"工作站"}` 修改显示名，去除首尾空白后为 1 到 64 个字符，不含控制字符。返回节点详情，记录 `node_rename` 审计。节点重新上报不覆盖名称，实例归属继续用 ID |
| `agent admin nodes` | 名称、架构、处理器、负载、内存、磁盘、延迟和运行中的实例占用的配额，供管理 Agent 选机器。`--json` 是数组，每项在接口字段之外加 `machine`、`latency_ms` 和 `allocated` |
| `agent admin node info NODE_ID` | 同详情 |

机器的资源在读取时现算，不保存（`machine.rs`）：处理器数、最近一分钟的平均负载、内存总量和可用量、数据目录所在磁盘的总量和余量。本机直接读 `/proc`，远端节点用节点会话的 `machine` 请求取，问两次，较短的一次往返就是显示的延迟，每次最多等 3 秒，各节点同时查询。节点离线、超时或版本太旧不认识这个请求时，这几项为空，其他功能不受影响。

本机节点的架构取当前程序的架构，按 [09](../proposals/09-build-and-release.md) 的写法记为 `x86_64` 或 `arm64`；版本为程序版本；可用表示本机执行已开启且驱动检查通过，否则附原因。普通实例执行这两个管理命令仍以 77 拒绝，和其他 `agent admin` 命令一致（[17](../proposals/17-main-agent.md)）。

实例列表和详情增加 `node_id`。管理页新建表单在“运行设置”里加“所属节点”下拉框，只列出可用节点，默认 `local`；实例列表和详情显示所属节点。节点页（列表、邀请、地址）见下文第 2 批。

## 备份

实例目录在哪台机器，就在哪台机器运行 `agent-os backup` 和 `restore`。操作前先从 Main 停用实例。详见[备份与恢复](backup.md#命令自定)。

## 节点接入（第 2 批）

第 2 批实现 [19](../proposals/19-node-connection.md) 的身份、邀请、注册、日常会话、两种入口、地址列表、撤销和退出。远端节点能加入、连接、上报能力并显示在节点页，但还不能运行实例：远端启动器、bridge 和第三方执行流属于第 3 批。第 2 批里远端节点在线时也显示为不可用，原因写明“这个版本还不能在远端节点上运行实例”，新建时按 `node_offline` 拒绝。

代码在新模块 `node/`：

| 文件 | 内容 |
| --- | --- |
| `node/identity.rs` | 身份密钥、证书、公钥和指纹 |
| `node/tls.rs` | 只认公钥的 TLS 配置 |
| `node/wire.rs` | 帧格式和消息 |
| `node/mux.rs` | yamux 连接的驱动 |
| `node/ws.rs` | WebSocket 与字节流的适配 |
| `node/endpoint.rs` | 地址的解析、校验和拨号 |
| `node/invite.rs` | 邀请的编码和解码 |
| `node/hub.rs` | Main 端：入口、注册、会话 |
| `node/agent.rs` | Node 端：`join`、`serve`、`leave`、`set-endpoint` 和本机检查 |

### 身份

- 两端的长期身份都是 Ed25519 密钥（自定：只支持这一种算法，校验时据此识别公钥）。Main 的私钥在 `<data_dir>/node-identity/key.pem`，Node 的在 `<data_dir>/node/key.pem`，目录 0700、文件 0600，首次需要时生成，以后不变。
- 每次进程启动用私钥现签一张自签名证书承载公钥，有效期、名称和扩展都不参与校验。
- 公钥的文本形式是 32 字节原始公钥的 base64url（无填充）。`main_id` 是 Main 原始公钥 SHA-256 的十六进制（自定）。`nodes.public_key` 存节点公钥的文本形式，唯一。

### 只认公钥的 TLS

节点连接只用 TLS 1.3，签名算法只用 Ed25519，ALPN 为 `agent-os-node/1`（自定）。

- **Node 校验 Main**：取证书的公钥，须为 Ed25519 且等于邀请固定的公钥；再用该公钥校验握手签名。不查有效期、名称、签发者。公钥不符时握手失败，Node 没有发出任何应用数据，令牌和 `hello` 都不会发送。
- **Main 校验 Node**：要求客户端证书，公钥须为 Ed25519，校验握手签名，不查有效期。握手只证明对端持有私钥，是否已注册由之后的 `join` 或 `hello` 按公钥查库决定。
- 两端都不检查证书时间，所以任一端时钟错误或证书“过期”都能连接。

### 一个端口上的两种入口

- **直连**（管理页启用 TLS 时）。管理页的 TLS 监听先读 ClientHello：ALPN 含 `agent-os-node/1` 的连接改用节点的 TLS 配置握手，交给节点会话，不进入 HTTP；其余连接照旧用管理页证书。浏览器看到的仍是管理页证书。`tls = "off"` 的监听不提供直连入口。
- **WSS**。每个监听（含 `tls = "off"`）都提供 `GET /node/v1/connect`，升级为 WebSocket 后把二进制消息按序拼成字节流，在其上做同样的节点 TLS 握手。这条路由在 16 的来源检查之外：不检查 `Host`、`Origin`、CSRF 和明文访问限制，不读 Cookie。单条消息和帧不超过 1 MiB（自定），文本消息视为违规并断开。
- **未认证连接的限制**（自定）：两种入口合计最多 64 条尚未完成 `join` 或 `hello` 的连接，超出的立即关闭（直连在读到 ClientHello、认出节点 ALPN 后计数，WSS 在升级前计数）；从接受 TCP（直连）或完成升级（WSS）起 15 秒内必须完成 TLS 和第一条请求的答复，否则关闭。
- 节点连接的套接字设置 `TCP_NODELAY` 和 `TCP_NOTSENT_LOWAT = 128 KiB`（自定）。经 WSS 时 Main 侧的套接字在 HTTP 层，不另设。

### 会话和帧

- TLS 之上用 yamux（`yamux` 0.13），Node 为客户端，Main 为服务端，最多 256 个流（自定）。
- 每个流上的消息是 4 字节大端长度加 UTF-8 JSON，单条不超过 1 MiB（自定）。超限、无法解析或类型不对时关闭连接。
- Node 打开的第一个流是控制流，第一条消息必须是 `join` 或 `hello`。认证前收到其他流、其他消息或超时都关闭连接。认证后 Node 再开的流被立即关闭。第 2 批 Main 不开流，第 3 批起 Main 为每次调用开流，见“Main 打开的流”。

| 方向 | 消息 | 字段 |
| --- | --- | --- |
| N→M | `join` | `protocol`（支持的版本列表）、`invite_id`、`token`、`version`、`arch`、`hostname` |
| M→N | `joined` | `node_id`、`main_id` |
| N→M | `hello` | `protocol`、`node_id`、`version`、`arch`、`boot_id`、`endpoints_digest` |
| M→N | `welcome` | `protocol`、`session_id`、`node_id`、`endpoints`、`endpoints_digest` |
| N→M | `report` | `version`、`arch`、`boot_id`、`base_systems`、`checks`、`instances` |
| 双向 | `heartbeat` | Node 发出时带 `endpoints_digest` |
| M→N | `endpoints` | `endpoints`、`endpoints_digest` |
| N→M | `leave` | 无 |
| M→N | `left` | 无 |
| M→N | `closing` | `code`：`revoked`、`replaced` 或 `left` |
| M→N | `error` | `code`、`message` |

### 协议版本

Main 和 Node 由各自的所有者更新，程序版本可以不同，能不能一起工作由节点协议决定（[09](../proposals/09-build-and-release.md)）：

| 版本 | 内容 |
| --- | --- |
| 1 | v0.3.0 起的消息和请求 |
| 2 | `report` 增加 `daemon_protocol`：节点的实例工具支持的宿主与 daemon 协议范围 `[最低, 最高]` |

- 本程序支持 1 和 2。Node 在 `join`、`hello` 里列出支持的全部版本，Main 选双方都有的最高版本，写进 `welcome`。会话按选定的版本收发，新增的字段只在选定的版本包含它时才写，因为旧程序遇到不认识的字段会断开。
- 以后修改消息、请求或它们的含义都要增加一个版本，并保留旧版本的行为，直到明确不再支持。版本 1 的消息由测试按原文固定。
- 没有共同版本时答复 `protocol_unsupported`，说明双方支持的范围和该更新哪一边。`join` 直接失败，邀请不消费。日常连接不算被拒绝：节点服务保留身份、实例和数据，按退避（最长约一分钟）继续重连，任何一边更新后自己接上；节点页在这台节点上写明原因。
- `daemon_protocol` 取自节点工具目录里的 `agent`：检查工具时在节点上执行 `agent protocol`，输出两个数字。旧的工具没有这个命令，读不出时不写，实例启动时照常由握手核对（[runtime.md](runtime.md) 的帧协议）。

### 注册

1. Main 按 `invite_id` 查邀请，用常数时间比较令牌摘要。不存在或不符答复 `invite_invalid`。
2. 邀请已用于同一公钥、且仍在令牌有效期内：答复原来的 `node_id`（回包丢失后的重试）。已用于其他公钥：`invite_used`。
3. 已撤销：`invite_revoked`；待领取或令牌已过期：`invite_expired`。
4. 公钥已绑定其他节点：`key_registered`。
5. 在一个事务里：把邀请从 `ready` 条件更新为 `used` 并记下公钥和节点 ID，插入节点行（`kind = remote`、`status = active`，名称取主机名，架构和版本取请求）。条件更新失败说明另一把公钥抢先，答复 `invite_used`。
6. 答复 `joined` 后关闭连接。注册连接不建立会话。

节点 ID 为 `node-` 加 12 位随机小写字母数字（自定）。

### 日常会话

1. Main 按握手中的公钥查节点。查不到答复 `node_unknown`，已撤销答复 `node_revoked`，已退出答复 `node_left`。`hello` 里的 `node_id` 须与查到的一致，否则 `node_unknown`。
2. 分配 `session_id`，原子替换该节点的当前会话：旧会话收到 `closing`（`replaced`）后关闭。旧会话之后到达的消息不再写库。
3. 答复 `welcome`，带当前地址列表。Node 原子保存非空的列表。
4. Node 随即发 `report`，之后每 60 秒一次；每 10 秒发 `heartbeat`。Main 每 10 秒也发 `heartbeat`。任一端 45 秒没有收到任何消息就关闭连接（自定）。关闭时最多再等 2 秒发完剩余数据，之后放弃连接，上面的流全部结束：网络已经不通时数据发不出去，不设上限会让占着的硬件和隧道十几分钟不释放。一次心跳延迟不判定离线。
5. `report` 和 `heartbeat` 更新 `last_seen_at`；`report` 还更新 `arch`、`version` 和 `report` 列。`report` 在会话循环里同步写库；`heartbeat` 只记进内存，由单独的线程合并写入，`last_seen_at` 只往后推，数据库卡住时不拖住会话循环和心跳（见 [storage](storage.md) 的“超时与断线探测”）。节点页的“在线”取 Main 内存里是否有当前会话。
6. 地址列表修改后，Main 向所有会话推送 `endpoints`。Node 心跳带上已保存列表的摘要，节点页据此显示是否已同步。

Node 在 `node_unknown`、`node_revoked`、`node_left`、`protocol_unsupported` 或收到 `closing`（`revoked`、`left`）时停止重连，以退出码 78 结束（自定）；节点服务的 systemd unit 设 `RestartPreventExitStatus=78`。其他失败（不可达、超时、公钥不符、连接中断）换下一个地址或退避重试。

### 地址列表

- 存在新表 `main_settings` 的 `node_endpoints` 项，值为 JSON 数组。摘要是数组紧凑 JSON 的 SHA-256 十六进制（自定）。
- 每项是 `host:port`（IPv4、`[IPv6]` 或域名，端口必填）或 `wss://host[:port]/path`（无查询、片段和用户信息）。最多 16 项，每项不超过 256 个字符，不能重复（自定）。
- 列表为空时不能创建或领取邀请，答复 `no_endpoints`。

Node 端拨号：

- 首次（`join`）按邀请里的顺序。之后每轮先试上次成功且仍在列表里的地址，再按顺序试其余。每个地址连接超时 5 秒，TLS 和第一条答复合计 15 秒（自定）。一轮全部失败后退避，从 1 秒加倍到 60 秒，加 ±25% 随机（自定）。每轮开始前重新读取本机保存的列表，所以 `set-endpoint` 不需要重启服务。
- `wss://` 地址的外层 TLS 用 webpki 根证书加系统的 `/etc/ssl/certs/ca-certificates.crt`（存在时）校验（自定），升级后再做内层节点 TLS。

### 邀请

迁移 8 增加：

```sql
CREATE TABLE node_invites (
  id TEXT PRIMARY KEY,
  status TEXT NOT NULL,       -- pending_claim | ready | used | revoked
  token_hash TEXT,            -- 令牌 SHA-256，领取或直接创建时写入
  created_by TEXT NOT NULL,   -- admin 或 agent:<实例 ID>
  claim_deadline TEXT,        -- 待领取的领取期限
  expires_at TEXT,            -- 令牌过期时间
  public_key TEXT,            -- 注册成功时的节点公钥
  node_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE main_settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
```

- 过期不单独存状态：待领取超过 `claim_deadline`、待用超过 `expires_at` 都显示为 `expired`，不能再领取或注册。
- 邀请 ID 为 `inv-` 加 12 位随机字符，令牌为 32 字节随机数的 base64url（自定）。
- 邀请文本：`agent-os://join/` 加 JSON 的 base64url，JSON 含 `v`（1）、`main_key`、`endpoints`、`invite_id`、`token`、`expires_at`。

| 入口 | 行为 |
| --- | --- |
| `GET /api/node-invites` | 邀请列表，不含令牌和邀请文本 |
| `POST /api/node-invites` | 网页直接创建：状态 `ready`，令牌 10 分钟有效。答复含邀请文本，只这一次 |
| `POST /api/node-invites/{id}/claim` | 领取：`pending_claim` 且未过领取期限时，条件更新为 `ready` 并生成令牌、开始 10 分钟计时，答复含邀请文本；否则 `invite_not_claimable` |
| `POST /api/node-invites/{id}/revoke` | 撤销 `pending_claim` 或 `ready` 的邀请；否则 `invite_not_revocable` |
| `agent admin node invite` | 管理 Agent 发起：状态 `pending_claim`，24 小时内领取。按 `--key` 幂等，重试返回原回执（邀请 ID、状态、领取期限） |

- 网页入口都要求登录和 CSRF（16 的规则不变）。领取和撤销只有网页入口，管理 Agent 没有对应命令，宿主接口也不提供。
- 含邀请文本的答复与其他 API 一样带 `Cache-Control: no-store`。直接创建没有幂等键，答复丢失时撤销后重新创建。
- 令牌和邀请文本不写日志、审计、操作记录或事件。审计只记邀请 ID 和动作：`node_invite_create`、`node_invite_claim`、`node_invite_revoke`。

### 节点撤销和退出

- `POST /api/nodes/{id}/revoke`（只有网页管理员）：`local` 不能撤销（`local_node`）；把 `status` 改为 `revoked`、记 `revoked_at`，关闭当前会话（先发 `closing`，`revoked`）。之后按该公钥的 `hello` 被拒。审计 `node_revoke`。
- Node 发 `leave` 时 Main 把节点改为 `left`、记 `revoked_at`，答复 `left` 后关闭会话。
- 节点行、实例归属和历史都保留。

### 地址列表接口

| 入口 | 行为 |
| --- | --- |
| `GET /api/node-endpoints` | `{"endpoints": [...], "digest": "..."}` |
| `PUT /api/node-endpoints` | 请求体 `{"endpoints": [...]}`，校验后保存并推送给在线节点。审计 `node_endpoints` |

### 节点视图的新字段

`GET /api/nodes` 的每项增加 `online`（Main 是否有它的当前会话；本机节点恒为真）、`endpoints_digest`（节点最后报告的摘要）、`endpoints_synced`、`checks`（最后一次上报的检查项）。远端节点的 `available` 在第 2 批恒为 `false`（第 3 批的条件见“可用性和版本”），`problem` 依次为“节点已撤销”“节点已退出”“节点未连接”“节点缺少：…”“虚拟机和容器都不能用（…）”“这个版本还不能在远端节点上运行实例”，与第 1 批一样以错误码开头（`node_revoked：`、`node_left：`，其余为 `node_offline：`），页面显示时去掉错误码。检查项的名称为 `isolation:kvm`、`isolation:container`、`tools`、`cni`、`data_dir` 和 `base_system:<名称>`（自定）。

### Node 端命令

首次安装可用[节点安装脚本](release.md#安装执行节点)。已安装的机器直接运行 `sudo agent-os node join`。

Node 机器使用同一个程序和同一种配置文件，只读取 `[runtime]`（数据目录、runc 和虚拟机文件、工具目录、镜像目录、基础系统、CNI 目录），其他节不使用（自定）。同一个数据目录不能同时用于 `agent-os serve`。

| 命令 | 行为 |
| --- | --- |
| `agent-os node join [--stdin] [--no-service]` | 默认以不回显的提示读取邀请；`--stdin` 读取标准输入第一行。不接受含邀请的位置参数。生成或读取身份密钥，按邀请的地址依次尝试，成功后在 `<data_dir>/node/binding.json` 原子保存 `main_key`、`main_id`、`node_id`、地址列表和上次成功的地址（0600）。之后以 root 运行且有 `systemctl` 时执行 `systemctl enable --now agent-os-node.service`，否则提示手动启动；`--no-service` 跳过这一步（自定） |
| `agent-os node serve` | 读取绑定，按上文拨号和保持会话。没有绑定时报错退出 |
| `agent-os node leave [--stop] [--no-service]` | 停用节点服务。指定 `--stop` 时，先按绑定逐个正常关闭仍在运行的受管沙箱（虚拟机和容器，见[运行方式](isolation.md#启动器分派)），超时保留绑定。随后最多用 5 秒通知 Main，删除本机绑定和身份，保留实例数据 |
| `agent-os node set-endpoint ENDPOINT` | 校验后把地址放到已保存列表的最前面（已存在则移到最前），沿用原身份 |

- 已有绑定时再执行 `join`：邀请的 Main 公钥相同则不重新注册，只继续启用服务；不同则拒绝，提示先 `leave`。
- 身份密钥在第一次连接前写盘，回包丢失后用同一邀请重试会取回同一个节点 ID。
- `report` 的检查项：虚拟机和容器能不能用（[运行方式](isolation.md#节点检查与上报)）；工具目录有可执行的 `bin/agent` 和 `bin/bash`；CNI 目录有 `bridge` 和 `host-local`（第 4 批起为 `bridge` 和 `static`）；数据目录可写；每个基础系统的归档存在。`base_systems` 只列归档存在的项。`instances` 在第 2 批为空。
- 发行包增加 `agent-os-node.service`（`ExecStart=/usr/local/bin/agent-os --config /etc/agent-os/agent-os.toml node serve`，`KillMode=process`，`Restart=on-failure`，`RestartPreventExitStatus=78`），`install.sh` 一并安装，不启用。

### 管理页

新增“节点”页（`/nodes`），导航里与“Codex 账号”并列：

- **Main 地址**：每行一个地址，保存时按上文校验，显示摘要前 12 位。
- **添加节点**：创建邀请后在对话框里显示邀请文本和 `sudo agent-os node join`，提示只显示一次、10 分钟内有效。关闭对话框后不再保留。
- **邀请**：列出未用的邀请，待领取的有“领取”，待领取和待用的有“撤销”。
- **节点**。显示名称、ID、在线状态、可用性及原因、架构、版本、地址同步情况、最后上报时间和检查项。管理员可改显示名，点击名称可查看该节点的实例并打开实例概览。撤销远端节点前重新列出所属实例，并提示远端进程可能仍在运行。

页面不把邀请文本写进本地存储或地址栏。

## 远端执行（第 3 批）

第 3 批让实例在远端节点上运行：生命周期、bridge、Codex 执行流和工作区都经节点会话转发，Main 的模型循环、作业协议、权限和审计不变。对应 [18](../proposals/18-execution-nodes.md) 的“Rust 实现边界”和“断线与恢复”、验收 A74–A79。[14](../proposals/14-sandboxes.md) 的系统目录标识后来在本机实现（见 runtime.md），节点用同一套代码写标识，并在上报里带上现场代次（`on_disk_epoch`）。

### 进程适配

`BridgeIo` 和 `ExecIo` 不再直接持有 Tokio 子进程：

- 标准流改为 `Box<dyn AsyncRead/AsyncWrite + Send + Unpin>`。
- 进程句柄改为 `Box<dyn Proc>`，提供 `kill`（结束并等待）、`start_kill`（只发出结束）和 `wait`（返回退出码，没有时为空）。
- 本机实现包装 `tokio::process::Child`。远端实现包装一个流，见下文。

`conn.rs`、Codex 中继和版本核对只用这些方法，行为不变。

### Main 打开的流

第 2 批里 Main 不开流。第 3 批起，Main 为每次调用打开一个 yamux 流，第一帧是请求，第二帧是答复。请求都带 `op`：

| `op` | 字段 | 答复 |
| --- | --- | --- |
| `launch` | `instance`、`epoch`、`runtime_id`、`workspace_id`、`runtime`、`reset_system` | `lan_address`、`tools` |
| `state` | `runtime_id` | `state`：`running`、`stopped` 或 `missing` |
| `kill` | `runtime_id`、`force` | 空 |
| `destroy` | `instance`、`runtime_id` | 空 |
| `stats` | `runtime_id` | 统计或空 |
| `adopt` | `instance`、`runtime_id` | `lan_address`、`tools`，或不能接回时为空 |
| `bridge` | `instance`、`runtime_id` | 空，之后转为进程流 |
| `exec` | `instance`、`runtime_id`、`purpose` 及其参数 | 空，之后转为进程流 |
| `workspace` | `instance`、`workspace_id`、`action` 及其参数 | 按动作 |

答复是 `{"ok": ...}` 或 `{"error": {"kind": "failed" | "unavailable" | "invalid", "message": ...}}`。`unavailable` 和 `failed` 对应 `DriverError` 的同名变体，`invalid` 是校验失败（按 `failed` 处理，消息以 `invalid_request` 开头）。

`state` 在会话不存在、流打不开或超时时由 Main 记为 `Unknown`（18：连接失败不能折算成 `Missing`）。其余调用在节点离线时返回 `node_offline`。开流、发送请求和读到答复共用一个期限。`launch` 为 10 分钟（首次解包可能较慢，自定），`machine` 每次为 3 秒，`workspace` 及其余调用为 30 秒（自定）。

### 进程流

`bridge` 和 `exec` 答复之后，同一个流改为进程流。每帧是 1 字节通道、4 字节大端长度和数据，单帧不超过 64 KiB（自定）：

| 通道 | 方向 | 含义 |
| --- | --- | --- |
| 0 | M→N | 标准输入的数据 |
| 1 | M→N | 关闭标准输入（无数据） |
| 2 | N→M | 标准输出的数据 |
| 3 | N→M | 标准错误的数据 |
| 4 | N→M | 进程已结束，数据为 JSON `{"code": 整数或空}`，之后节点关闭流 |
| 5 | M→N | 结束进程（无数据） |

- Main 端把进程流拆成本地的读写管道（`tokio::io::duplex`，每个 64 KiB），对上表现为 `BridgeIo` 或 `ExecIo`。Main 关闭流等同于通道 5。
- 有界：每个流的接收窗口是 yamux 的 256 KiB，节点只在流有空间时读子进程输出。Main 停止读一个 bridge 时只有这个流停住，控制流的心跳和其他流照常推进（A76）。daemon 一侧按 [03](../proposals/03-rust-runtime.md) 有界暂存。

### 节点的校验

节点把收到的每个请求当作不可信的：

- `instance` 须为 `inst-` 加 12 位小写字母数字，`workspace_id` 须为 `ws-` 加 12 位，`runtime_id` 须为 `aos-<instance>-e<epoch>` 且与请求里的 `instance` 一致（自定，与 Main 的生成规则相同）。
- 实例绑定：节点在 `<data_dir>/node/instances.json`（0600，原子写）保存每个实例的工作区 ID 和已用过的最大代次。第一次 `launch` 或 `workspace create` 记下工作区 ID，之后工作区 ID 不同的请求被拒绝。`launch` 的代次不能小于已记录的最大代次。
- `runtime` 只取基础系统名称、CPU、内存、进程数和网络模式。基础系统须是节点已安装的归档；CPU、内存、进程数须在 [06](../proposals/06-system-images.md) 的范围内；网络只能是 `lan` 或 `offline`。工作区路径由节点从工作区 ID 拼出，Main 不传路径、挂载、OCI、可执行文件或运行时参数。
- Main 与 Node 均需升级后再切换独立执行端。显式使用旧版 CLI 路径时，节点仍会加入 `exec-server` 子命令。
- `exec` 只接受三种用途，命令行由节点组装：`codex_version`（`<exec_server> --version`）、`codex_exec`（`env AGENT_OS_RELAY=<tag> <exec_server> --listen stdio`）和 `codex_reap`（结束带标记的执行服务）。`exec_server` 须为实例内的绝对路径，只含字母、数字和 `/._-`；`tag` 只含字母、数字、`-` 和 `_`。命令都在沙箱里运行，不在宿主运行。
- `bridge` 和 `exec` 只作用于正在运行的、与绑定一致的沙箱。

### 工作区

`Control::with_ws` 不再拿到本地路径，而是拿到一个 `WsOps` 对象，记忆的读写逻辑（版本比较、索引追加、幂等记录）不变：

- `WsOps` 提供 `list`、`read`、`write`（带 `IfMatch` 或 `IfNoneMatch`）、`delete`（带版本）和 `snapshot`。
- 本机实例用现有的 `Workspace`。远端实例的每次调用是一个 `workspace` 请求，节点在本机按实例串行执行，版本比较和文件替换都在节点本地完成。远端实现在阻塞线程里等待异步答复。
- 新建实例时工作区在所属节点创建（`workspace create`）。节点离线时新建本来就被拒绝。
- 上下文构造的记忆快照、提示词预览、记忆接口都走 `WsOps`。实例停机但节点在线时可以读写；节点离线时返回 `node_offline`，上下文构造沿用窗口快照，没有快照时记忆为空并在日志里写明，不写空文件（A75）。
- 远端实例在所属 Node 上备份和恢复。回放使用自己的临时数据库。

### 可用性和版本

远端节点可用的条件：未撤销、未退出、在线、本次会话已收到第一份上报、检查项全部通过、实例工具的协议范围与 Main 有交集（见[协议版本](#协议版本)）。程序版本不必相同，不同时节点页在版本下注明与 Main 不同和正在使用的节点协议。Codex 执行程序的版本在使用时核对（见 [Codex 后端](agent-backends.md)）。不满足时 `problem` 依次为“节点已撤销”“节点已退出”“节点未连接”（因协议不兼容而连不上时写明双方范围）“节点还没有上报检查结果”“节点缺少：…”“节点的实例工具支持协议 a–b，Main 支持 c–d”。已经在运行的实例不因此停止，能接回的照常接回，握手没有共同版本的单独暂停。会话刚建立时库里的检查结果可能是空的（刚加入）或上一次会话的，等本次会话的上报到了才判断。检查程序读取工具及归档内 bash 或 systemd 的 ELF 文件头核对架构，跳过架构不符的镜像。新建和修改运行设置共用所属节点的基础系统列表。归档通过检查后按设备号、inode 和 ctime 缓存。解压检查与心跳并行（A74）。

### 会话和启动器

- `NodeRouter` 在节点会话建立时登记一个 `RemoteLauncher`，会话结束时撤下。`RemoteLauncher` 实现 `Launcher`，把每个方法转成上表的请求；`boot_id` 取节点最后报告的值。
- 会话建立后，Main 对该节点上所有启用的实例跑一次与服务启动相同的核对（`Lifecycle::reconcile_node`）：能接回同代沙箱就接回，不递增代次、不发开机事件；确实不在了才按 `boot_id` 区分 `host_reboot` 和 `init_crash` 重新启动（A77）。核对期间节点离线就停下，等下一次会话。
- 节点断开时，正在进行的 bridge 断开，`conn.rs` 照常退避重连；重连期间 `state` 为 `Unknown`，不触发恢复，不换代。daemon 不因 bridge 断开退出，作业继续，重连后补读输出（A76）。

### 节点上报的实例

`report.instances` 列出节点绑定的每个实例：`instance`、`workspace_id`、`max_epoch`（绑定记录的最大代次）、`on_disk_epoch`（现场代次：节点上实例目录里系统目录标识和现存 bundle 的较大值，见 [runtime](runtime.md) 的“系统目录标识”）和 `running`（运行中的沙箱 ID，按绑定的最大代次、标识和现存 bundle 的代次逐个查询）。上报不可信，Main 只认属于该实例的沙箱 ID。

- 核对时，节点报告的代次（`max_epoch`、`on_disk_epoch` 和运行中沙箱的代次）高于该实例记录的代次时，按现场不明处理：实例标为暂停，原因写明节点上的代次，不接回、不清理、不启动（A78，Main 数据库恢复到较早备份的场景）。管理员停止、启动或重建时，先停掉节点上仍在运行的沙箱，见 [runtime](runtime.md#重连与恢复)。
- 节点离线时，如果它最后一次上报里还有这个实例运行中的沙箱，启动以 `node_offline` 失败，不占用新代次。节点回来后接回原来的沙箱，不会另起一代与它同时运行。
- 分配代次时取数据库记录与节点报告的较大值再加一，同一实例不重复使用代次。
- 节点上运行着不属于任何已知实例的沙箱时只记日志，不接管、不删除。

## 固定地址（第 4 批）

第 4 批实现 [20](../proposals/20-instance-network.md) 的“地址”一节：每个执行节点一个互不重叠的子网，每个联网实例一个固定地址，用 CNI static IPAM 落地。跨节点转发是第 5 批，本批里不同节点的实例还不能互访。

### 配置

```toml
[nodes]
# 节点子网的地址池（自定，默认值见下）。
address_pool = "10.90.0.0/16"
```

- `address_pool` 须为 RFC 1918 私网 IPv4 网段，前缀在 /8 到 /23 之间（自定）。每个节点分到其中一个 /24。
- `[runtime.network] subnet` 改为可选，不再有默认值。本机节点的子网按下面的顺序确定：
  1. 配置写了 `subnet`：用它（任意前缀，最长 /24），记入 `nodes.subnet`。
  2. 数据库已记录本机子网：沿用。
  3. 都没有：从地址池分配一个 /24（与远端节点相同的选择办法），记入数据库。
- 迁移 9 在已有实例的数据库上把本机子网记为 `10.88.0.0/16`，也就是以前程序里的默认值：升级安装的本机网段不变，新安装从地址池分配，不用 `10.88.0.0/16`。
- 配置的 `subnet` 和已记录的值不同时，用配置的值，日志里写明（管理员显式改址）。

### 数据

迁移 9：

```sql
ALTER TABLE nodes ADD COLUMN subnet TEXT;               -- 已确认的子网，唯一
ALTER TABLE nodes ADD COLUMN subnet_rejected TEXT NOT NULL DEFAULT '[]'; -- 节点报告冲突的候选
ALTER TABLE instances ADD COLUMN address TEXT;          -- 固定地址，唯一
CREATE UNIQUE INDEX nodes_subnet ON nodes(subnet) WHERE subnet IS NOT NULL;
CREATE UNIQUE INDEX instances_address ON instances(address) WHERE address IS NOT NULL;
CREATE TABLE used_addresses (address TEXT PRIMARY KEY, released_at TEXT NOT NULL);
```

`used_addresses` 记下曾经分配过、后来被回收的地址，分配时排在从未用过的地址之后（20：旧地址尽量晚复用）。

### 节点子网

- 候选：地址池里按顺序的 /24，排除已分配给其他节点的子网、与本机子网重叠的网段和该节点报告过冲突的候选。
- **本机**：服务启动时选候选，用下面的冲突检查核对本机，冲突时换下一个。配置或数据库已有的子网不换，冲突时只告警。
- **远端**：节点没有已确认的子网时，Main 在 `welcome` 之后发 `subnet_offer`（候选子网）。节点用冲突检查核对后答复 `subnet_result`（`subnet`、`ok`、`reason`）。成功时 Main 在一个条件更新里记入 `nodes.subnet`，再发 `subnet`（确认）；冲突时把候选记入 `subnet_rejected`，发下一个候选。没有候选时节点页显示原因，节点上的实例不能联网启动。
- 节点在 `binding.json` 保存确认的子网，以后的 `welcome` 都带上它。已确认的子网不自动更换。
- 节点每次上报都重新检查自己的子网，结果作为检查项 `subnet`。冲突时检查不通过，节点不可用，原因写明冲突的接口或路由，已有实例不改址（20：新发现冲突时停止受影响的网段，不改写宿主路由）。

### 冲突检查

纯函数，输入本机接口地址（`if-addrs`）、IPv4 路由表（`/proc/net/route`）和 Main 的连接地址，输出冲突和告警（自定的判定，按 20）：

- 接口地址所在网段与子网重叠：冲突。本项目网桥（配置的 `bridge`，默认 `aos0`）上的地址除外。
- 路由与子网重叠，且路由前缀不短于子网前缀：冲突。经本项目网桥的路由除外。
- 路由比子网宽（如默认路由、`10.0.0.0/8`）：只告警。
- Main 的连接地址落在子网里：冲突。

podman 的网桥（如 `10.88.0.0/16`）、公司 VPN 推送的同网段路由都按上面的规则发现。

### 实例地址

- 联网实例第一次启动前分配地址，此后停启、重置、更名、归档和恢复都保留。切为离线时保留绑定，启动时不使用。
- 分配：所属节点子网里除网络地址、网关（第一个可用地址）和广播地址外的地址，先取从未用过的（按顺序），没有时取 `used_addresses` 里回收最早的。在同一事务里检查和分配，数据库唯一约束排除重复分配。
- 用尽时回收：只回收已归档实例里归档最早的那个的地址（归档的实例已停止，沙箱和网络已撤下），在同一事务里直接转给新实例。没有可回收的地址时启动失败，原因为 `address_exhausted`。该实例恢复后下一次启动另行分配。
- 已有实例：升级后第一次启动服务时，本机实例最近一次开机记录里的 `lan_address` 在本机子网内且没有被占用时，作为它的固定地址（20：旧 IPAM 地址不被抢占）。其余实例下次启动时分配。升级后不再用 host-local 分配器。
- `StartRequest` 增加 `address`（地址）和 `subnet`。本机和节点都用 static IPAM：`{"type": "static", "addresses": [{"address": "<地址>/<前缀>", "gateway": "<网关>"}], "routes": [{"dst": "0.0.0.0/0"}]}`。DEL 只移除该代的接口。节点核对地址在自己确认的子网内，不是网络、网关或广播地址。
- 节点的 CNI 检查项改为 `bridge` 和 `static`。

### 显示

`agent peers`、实例详情和管理页显示固定地址（`address`）和所属节点，并注明跨节点只通 TCP。

## 跨节点 TCP（第 5 批）

第 5 批实现 [20](../proposals/20-instance-network.md) 的“一次跨节点连接”“边界”和“故障”：源节点截获发往其他节点子网的 TCP，经节点会话交给 Main，Main 按固定地址找到目标实例，再经目标节点的会话连到实例。同节点仍走网桥，不经过本批的代码。

### 角色和模块

- **截获端**（`relay/`，每个运行联网实例的机器一份，按数据目录取同一个对象）：受管子网表、宿主规则、截获端口的监听、来源核对、目标连接和本机的流登记。Node 和运行本机实例的 Main 都有；纯管理的 Main 不建立它的规则和监听。
- **对接端**（`node/relay.rs`，只在 Main）：核对来源和目标，打开到目标节点的流，在两条流之间搬运字节，按实例登记经过它的流。
- 本机实例（`local`）的截获和连接在 Main 进程里完成，走同一套核对，只是不经过节点会话（20）。

截获端按数据目录取同一个对象，`Network`（启动器里）、节点会话和服务启动都能拿到它，不用改启动器的构造（自定）。

### 受管子网表

- Main 列出状态为 `active`、已确认子网的节点（含本机执行开启时的 `local`），按子网排序，每项 `{node, subnet}`。修订号是这份列表规范 JSON 的 SHA-256 的前 16 个十六进制字符（自定：内容相同则修订号相同）。
- 节点会话建立后 Main 立即发 `subnets {revision, subnets}`，之后每个心跳周期（10 秒）重算一次，修订号变了就再发（自定：节点确认子网、撤销或退出后最多 10 秒生效）。Main 自己的截获端在服务里按同样的周期取表。
- 节点收到表后：除自己以外的子网都是“远端受管子网”。逐个用第 4 批的冲突检查核对（接口、路由、Main 地址），冲突的不截获，记下原因。表和结果写入 `<data_dir>/network/relay.json`，进程重启后宿主规则先按它恢复，Main 发来新表后再按新表重建（20：离线重连后核对最新表）。每次上报（60 秒）重新核对冲突。
- 节点上报增加 `relay`：`{revision, intercept, conflicts: [{subnet, reason}], problem}`。`problem` 是截获端口不能监听或规则建立失败的原因。它不影响节点可用（20：截获失败时同节点实例仍可互访），节点页单独显示“跨节点转发”。
- Main 只对接双方都已确认的绑定：目标子网须在来源节点最近一次上报的 `intercept` 里，且上报的修订号等于当前修订号（20：Main 只对接双方均已确认的有效绑定）。本机来源看本机截获端的状态。

### 宿主规则

截获端只维护自己的三条链，`Network` 的链里各加一条跳转：

| 表 | 链 | 内容 | 跳转位置 |
| --- | --- | --- | --- |
| filter | `AOS-RELAY-FORWARD` | 对每个远端受管子网 `-i <网桥> -d <远端子网> -j DROP` | `AOS-FORWARD` 里来源地址检查之后 |
| filter | `AOS-RELAY-INPUT` | 对每个截获的子网 `-i <网桥> -s <本机子网> -d <网关> -p tcp --dport <端口> -m conntrack --ctstate DNAT --ctorigdst <远端子网> -j ACCEPT` | `AOS-INPUT` 的最终拒绝规则之前 |
| nat | `AOS-RELAY-PRE` | 对每个截获的子网 `-i <网桥> -s <本机子网> -d <远端子网> -p tcp -j REDIRECT --to-ports <端口>` | `PREROUTING` 开头 |

- 截获端口：`[runtime.network] relay_port`，默认 `7790`（自定）。监听地址是本机子网的网关（网桥地址），用 `IP_FREEBIND` 在网桥建立之前就能绑定。REDIRECT 把连接改到入口网卡的主地址，也就是网关。
- 放行规则要求连接经过地址转换、原目的在截获的子网里、当前目的是网关的截获端口。实例直接连这个端口时连接状态不是 `DNAT`，落到 `AOS-INPUT` 的最终拒绝。规则不随实例增减（20）。
- 拒绝规则覆盖全部远端受管子网，包括冲突而不截获的：漏过截获的 TCP、UDP 和 ICMP 都不能经 `AOS-POSTROUTING` 转换后出物理网卡（20：防止误出网）。
- 每条链用 `iptables-restore --noflush` 整条原子替换，链里不会有规则缺失的间隙。`Network` 自己的三条链也改用同样的方式（自定：原来是清空后逐条添加）。
- 顺序：先起监听；新增截获时先换 filter（拒绝和放行一起）再换 nat；撤掉截获时先换 nat 再换 filter（20：先建立拒绝，再启用放行和截获；停用时先撤截获）。监听起不来时不加放行和截获，拒绝照常，`problem` 写明原因。
- 规则只在 `Network` 建立宿主边界之后生效。纯管理的 Main 和没有联网实例的本机不动 iptables（20：纯管理的 Main 不需要网络管理权限）。

### 一次连接

1. **截获**。截获端接受连接，用 `SO_ORIGINAL_DST` 取原目的。来源地址须在本机子网里，且是本机一个正在运行的联网实例的固定地址：Node 查 `instances.json` 里记下的地址（启动请求带的地址，随绑定保存），沙箱 `aos-<实例>-e<最大代次>` 的状态须为运行；Main 本机查实例记录和本机启动器的状态。原目的须在截获的子网里。不满足时重置连接。
2. **对接**。Node 在会话里开流，发 `dial {instance, epoch, address, port}`；本机来源直接调用对接端。Main 核对：来源实例属于这个会话的节点，启用、未归档、代次相同、联网；目标地址属于一个启用、未归档、联网、有当前沙箱的实例，所在节点的子网包含它，不是来源节点；目标子网在来源节点已确认的截获里。然后向目标节点开流，发 `connect {instance, epoch, address, port}`。
3. **连接**。目标节点核对：实例已绑定，沙箱 `aos-<实例>-e<代次>` 在运行，绑定里记下的地址就是请求的地址，地址在本机子网里且不是网关。然后从宿主连接 `地址:端口`（10 秒）。本机目标由 Main 进程做同样的核对和连接。
4. 目标答复成功后，Main 答复来源成功，之后两条流只传字节。任何一步失败或 10 秒内没有答复时关闭流，源端以 `SO_LINGER 0` 关闭实例的连接，实例看到连接被重置（20）。目标端口没有监听时，实例看到连接建立后立即被重置。
5. 搬运用 `copy_bidirectional`：一端读到结束就关闭另一端的写方向（yamux 的 FIN、TCP 的 FIN），半关闭在两端对应传递。出错时源端和目标端都以重置关闭 TCP 连接。

请求和答复沿用“Main 打开的流”的长度前缀 JSON。Node 打开的流上只接受 `dial`，Main 打开的流上节点增加 `connect`。

### 关闭和失效

- **节点会话中断、Main 或 Node 进程重启、撤销节点**：会话上的流随连接一起断开，两端重置实例的连接。地址、沙箱和代次不变，重连后新连接照常建立（A85）。
- **实例停止、换代、重置、归档**：Main 的启动器路由在 `launch`（新代）、`kill` 和 `destroy` 时关闭经过 Main 的、属于这个实例旧代的流。节点和本机的截获端在 `Network` 撤下这一代的网络时，关闭以该地址为一端的流。
- **目标实例停止或切为离线**：目标节点核对沙箱状态和绑定地址，新连接立即被重置。
- 目标节点只连接本机子网里正在运行的实例地址，不连宿主、Main、物理网段或云元数据（20）。实例看到的来源是目标节点的网关地址。
- 每个节点会话最多同时转发 192 条连接（自定：yamux 每条连接 256 条流，留出控制请求的余量）。超出时源端重置新连接。

### 显示

- 节点页增加“跨节点转发”：已截获的子网、冲突的子网和原因、`problem`。本机节点显示本机截获端的同样内容。
- `agent peers` 不变（第 4 批已注明跨节点只通 TCP）。

## 测试

- `tests/a69_nodes.rs`：
  - 版本 5 的数据库（含归档实例）升级后，`nodes` 只有 `local`，全部实例的 `node_id` 为 `local`，工作区 ID、代次和事件不变。
  - `local = false`：服务不检查运行方式，`/api/nodes` 显示本机不可用及原因；不带节点新建返回 `node_required`；指定 `local` 返回 `node_offline`；指定不存在的节点返回 `node_not_found`；已有的本机实例启动失败，状态和历史保留。
  - `local = true`：不指定和指定 `local` 都能新建并启动；基础系统不在列表中被拒绝；带幂等键重试返回同一实例；`PATCH` 带 `node_id` 被拒绝。
  - 管理 Agent 执行 `agent admin nodes`、`node info local` 和 `create --node local`；普通实例执行以 77 退出。
- `NodeRouter` 单元测试：从沙箱 ID 解出实例；节点不可用时状态为 `Unknown`、关机返回 `node_offline`。
- `tests/a70_node_connection.rs`（第 2 批）：
  - 邀请：没有地址时 `no_endpoints`；非法地址列表被拒；网页直接创建的答复带 `Cache-Control: no-store` 且只在这一次含邀请文本，列表不含令牌；管理 Agent 发起待领取的邀请，同一幂等键重试返回原回执，普通实例以 77 退出，没有领取和撤销命令，宿主接口以管理 Agent 身份领取或撤销返回 `admin_only`；网页领取只能一次；撤销后不能再撤销；领取期限已过的不能领取并显示为 `expired`；审计和操作记录里没有令牌和邀请文本；各审计动作都已记录。
  - 注册和会话（直连，管理页自签名 TLS）：地址列表依次为不可达地址、另一个 Main（公钥不符）和正确地址，`join` 落到正确地址并记为上次成功；两把公钥抢同一邀请，后到的 `invite_used`；删掉绑定后用同一身份重试取回同一个节点 ID；已加入同一个 Main 时不重新注册；未连接时显示“未连接”；`serve` 上线后上报检查项，显示“节点缺少：tools…”，地址已同步，新建实例返回 `node_offline`；同一端口的浏览器请求照常；修改地址列表后节点保存新列表、摘要同步；`set-endpoint` 放到最前面且上次成功的地址仍优先；撤销后会话以 `node_revoked` 结束，之后的 `hello` 被拒；本机节点不能撤销。
  - 未注册的节点用“已过期”的证书握手成功，`hello` 得到 `node_unknown`。
  - WSS：明文 Main 前加一个只终止 TLS 的反向代理（测试根证书），`join` 和 `serve` 都经 `wss://` 完成；停服务后 `leave` 被 Main 收到，节点记为 `left`，本机绑定和身份删除。
  - 未认证名额拿满时节点握手不能完成，释放后可以。
- `node/` 单元测试：证书承载公钥、身份持久化、帧的往返和上限、yamux 双向开流、地址解析、邀请编解码；TLS 只认固定公钥、两端证书都“已过期”仍能握手，公钥不符时失败。
- 前端单元测试：地址的拆分和校验、问题文字去掉错误码。
- `tests/a74_remote_execution.rs`（第 3 批）：Main 用进程启动器和假模型，节点在同一进程里运行，启动器也是进程启动器（不隔离），检查项用测试目录满足。
  - A74/A75：节点可用后只列出它的基础系统，别的基础系统被拒绝；在节点上新建、启动，控制台来信得到回复（脚本在节点上运行，回信经 Main 送达）；工作区在节点的数据目录里，Main 上没有；记忆的条件写入在节点上完成，读回的版本一致，版本不符返回 `version_conflict`；停机后仍能读写记忆；节点离线时记忆返回 `node_offline`、启动失败；节点回来后照常启动并收发消息。
  - A76/A77：节点进程重启（沙箱留在同一个启动器里）后同一代继续收发消息，代次和开机事件数不变；Main 重启后节点重连，同一代被接回，代次和开机事件数不变。
  - A78：Main 端拒绝不是 Codex 执行流的命令；节点拒绝格式不对的实例 ID、与实例不符的沙箱 ID 和带不符工作区的启动请求（`invalid_request`）；把实例的记录代次改回 0 后节点重连，实例暂停并写明节点上的代次，管理员启动后新代次高于节点上的代次；节点上只写了更高代次的系统目录标识（已写标识但未启动）时同样暂停，启动后新代次高于标识的代次。记录退回第 1 代而节点上更新的一代仍在运行时，核对不动它，停止后节点上没有运行中的沙箱，启动后只有新的一代在运行。Main 重启后节点还没回来时点启动，操作失败，节点回来后接回原来的沙箱，代次不变。
  - A79：同一 Codex 账号同时用于本机和远端实例，两个执行环境都按实例和代次注册（远端的执行服务经节点会话启动），两边都得到回复；节点目录里没有账号信息。
- `node/` 单元测试（第 3 批）：进程流的输入输出、标准错误、退出码和结束；Codex 命令行与用途互转，非法参数被拒；实例 ID 和沙箱 ID 的校验。
- 第 4 批（A81）：
  - `addresses` 单元测试：本机和两个远端节点分到互不重叠的子网，节点拒绝的候选会被跳过、仍可给其他节点；已确认的子网不被覆盖，与其他节点重叠的被拒绝；12 个线程并发分配地址不重复，不分配网络地址、网关和广播地址；`/29` 里归档的实例保留地址，用尽时只回收归档最早的，未归档实例不动，再用尽时报 `address_exhausted`；回收过的地址排在从未用过的之后；升级前开机记录里的地址被沿用，新实例不会分到它。
  - `db::v9_tests`：有实例的第 8 版数据库升级后本机网段为 `10.88.0.0/16`，空数据库不记。
  - `node::netcheck` 单元测试：本项目网桥的地址和路由不算冲突；默认路由和 `10.0.0.0/8` 只告警；VPN 推送的同网段路由、podman 网桥和落在子网里的 Main 地址都算冲突；`/proc/net/route` 的解析。
  - `node::hub` 单元测试：节点报告冲突后换下一个候选，确认后记入数据库，之后不再提出候选。
  - `tests/a74_remote_execution.rs`：新安装的本机网段不是 `10.88.0.0/16`；节点确认的网段与本机不重叠，检查项 `subnet` 通过，节点上写下网段记录；远端实例的固定地址在节点网段里，`agent peers` 显示它并注明跨节点只通 TCP；停启后地址不变。
- 第 5 批（A82–A85，本环境能覆盖的部分）：
  - `relay` 单元测试：受管子网表的修订号只随内容变化；三条链的 `iptables-restore` 内容（截获、放行只含不冲突的子网，拒绝含全部远端子网，监听失败时没有放行和截获）；有 root、`unshare` 和 `iptables` 时在新的网络命名空间里实际应用一遍，反复应用后规则不重复，撤掉截获后放行和截获都没有、拒绝还在（A84 的一部分）。
  - 在一对 yamux 流和 TCP 连接之间搬运：双向大数据、半关闭两端对应、一端出错时另一端被重置。
  - `tests/a82_relay.rs`：Main 和节点在同一进程里，进程启动器，实例的固定地址用测试里的连接替换映射到本机端口（没有真实网桥），截获后的连接直接交给截获端：本机实例连远端实例、远端实例连本机实例，收发大文件、半关闭和 8 条并发连接都正确；伪造来源、发往没有运行实例的地址、发往来源本节点、端口没有监听时都被重置；目标实例停止后已有连接被重置、新连接被重置，启动后新代可连；节点会话断开时已有连接被重置，重连后新连接可用，代次不变；撤销节点后它的连接中断。
- 现有测试照常通过，SQLite 和 PostgreSQL 都跑。

## 实现记录

### 第 1 批

- 代码：`supervisor/nodes.rs`（`NodeRouter`）、`manage/nodes.rs`（查看节点和新建检查）、`admin/nodes.rs`、迁移 6（`db/schema.rs`），`SandboxState::Unknown`、`Launcher::problem_for` 和 `boot_id` 在 `supervisor/launcher.rs`，启动核对在 `lifecycle.rs`。
- SQLite 迁移加带默认值的外键列时必须关闭外键检查，`apply_migration` 改为迁移期间关闭、提交前用 `PRAGMA foreign_key_check` 核对、之后重新开启（自定）。
- 新建时的基础系统默认值取所属节点列表的第一项；`merge_runtime_on` 按节点列表检查，修改时仍按 `[runtime] base_systems` 检查（只有本机节点时二者相同）。
- 模拟驱动和 `local = false` 同时配置时服务拒绝启动。
- 测试环境：Ubuntu 24.04 容器，Rust 1.97.0，PostgreSQL 16（本机，trust 认证）。
- 结果：`cargo test --locked` 在 SQLite 和 PostgreSQL 上全部通过，含 `tests/a69_nodes.rs` 3 项、`db::v6_tests` 和 `NodeRouter` 单元测试；`cargo fmt --check`、`cargo clippy -D warnings` 通过；前端类型检查、单元测试（含所属节点下拉框 2 项）和构建通过。

### 第 2 批

- 代码：`node/`（见上表）、`manage/node_invites.rs`（邀请、地址列表、撤销节点）、`manage/nodes.rs`（远端节点的问题和新字段）、`admin/nodes.rs`（接口和 WSS 入口）、`admin/split.rs`（ALPN 分流）、迁移 8、`main.rs` 的 `node` 子命令、`runtime/admin_cli.rs` 的 `node invite`、`scripts/agent-os-node.service`，前端 `views/NodesView.vue` 和 `lib/nodes.ts`。
- 依赖：`yamux` 0.13、`tokio-util`（compat）、`tokio-rustls`、`rustls-webpki`、`tokio-tungstenite`（客户端），都用 ring，不引入 aws-lc。
- 管理页 TLS 监听改用自己的 acceptor：用 `LazyConfigAcceptor` 先读 ClientHello，再选管理页或节点的 TLS 配置。节点连接交出后 acceptor 返回错误，axum-server 0.9 对此只关闭连接、不记日志。管理页握手期限仍为 10 秒。
- Main 和 Node 的控制流都拆成读写两半，读在单独任务里，写慢不阻塞读和心跳计时。
- 测试环境：Ubuntu 24.04 容器，Rust 1.97.0，PostgreSQL 16（本机，trust 认证），Node 22。
- 结果：`cargo test --locked` 在 SQLite 和 PostgreSQL 上全部通过，含 `tests/a70_node_connection.rs` 5 项和 `node/` 的单元测试；`cargo fmt --check`、`cargo clippy -D warnings` 通过；前端类型检查、单元测试和构建通过。

### 本地验证节点接入

在 Main（管理页启用 TLS）和另一台 Linux 机器上：

1. Main 上：节点页填写 Main 地址（如 `192.168.1.10:7700`，即管理页的监听地址），点“添加节点”，复制邀请。
2. 节点上：用发行包执行 `sudo ./install.sh`，再执行 `sudo agent-os node join`，粘贴邀请。应看到节点 ID，`systemctl status agent-os-node` 为运行中。
3. Main 的节点页：节点在线，“地址同步”为已同步，检查项与节点机器的实际情况一致；可用为“不可用”，原因写明这个版本还不能在远端节点上运行实例（或缺少的检查项）。
4. 在节点页修改 Main 地址：节点上的 `/var/lib/agent-os/node/binding.json` 随之更新，页面显示已同步。
5. 在节点页撤销节点：节点服务退出，`systemctl status agent-os-node` 显示以 78 退出且没有重启。
6. 另做一次加入，然后在节点上执行 `sudo agent-os node leave`：节点页显示“已退出”，节点上的绑定和身份被删除。
7. 可选：在 Main 前加一个转发 WebSocket 的 HTTPS 反向代理，地址填 `wss://<域名>/node/v1/connect`，重复第 2–3 步。

### 第 3 批

- 代码：`node/procstream.rs`（进程流）、`node/rpc.rs`（请求和校验）、`node/serve.rs`（节点端执行，`Executor`）、`node/remote.rs`（`RemoteLauncher` 和 `RemoteWs`）；`supervisor/launcher.rs` 的 `Proc`；`memory.rs` 的 `WsOps`、`WorkspaceOpener` 和可传输的错误；`store.rs` 的 `open_workspace`、`begin_boot_after`、`reported_epoch`；`lifecycle.rs` 的 `reconcile_one`、`reconcile_node`；`service.rs` 的 `NodeWiring` 和 `NodeWorkspaces`。
- 节点端用 `MultiLauncher`（或测试注入的启动器）执行 `launch` 等调用，本机和远端走同一套启动代码。节点在第一次绑定实例时建立工作区目录，之后工作区缺失时报错，不重建。
- 远端工作区的阻塞调用用 `block_in_place` 加 `Handle::block_on` 等待，需要多线程运行时（服务和集成测试都是）。
- 进程启动器的 `adopt` 改为：同一个启动器里 daemon 仍在运行时可以接回（只用于测试，模拟节点重连）。测试夹具的 `restart` 也像服务退出一样关闭节点会话。
- 结果：`cargo test --locked` 在 SQLite 和 PostgreSQL 上全部通过，含 `tests/a74_remote_execution.rs` 4 项；`cargo fmt --check`、`cargo clippy -D warnings` 通过。

### 本地验证远端执行

在“本地验证节点接入”之后（节点在线、检查项全部通过）：

1. 管理页新建实例，所属节点选远端节点，启动。节点上 `/var/lib/agent-os/workspaces/` 下出现工作区，Main 上没有。
2. 给实例发一条消息，确认回复；让它执行 `hostname`，输出是节点的主机名。
3. 在记忆页编辑一个条目，节点上对应文件随之改变；停止实例后再编辑一次。
4. 实例运行时在节点上 `systemctl restart agent-os-node`：实例不重启，代次不变，之后照常回复。
5. 在 Main 上 `systemctl restart agent-os`：节点重连后实例接回，代次不变。
6. 节点断网一分钟：节点页显示离线，需要现场的操作返回 `node_offline`；恢复网络后照常。
7. 如果有 Codex 账号：在节点上新建一个 Codex 主后端的实例，确认能回复；再在本机建一个用同一账号的实例。
8. 可选：在 ARM64 机器上重复 1–2。

### 第 4 批

- 代码：`addresses.rs`（子网和地址分配）、`node/netcheck.rs`（冲突检查）、迁移 9、`supervisor/network.rs`（static IPAM、网段记录文件 `<data_dir>/network/subnet`、按网段重建宿主规则）、`node/hub.rs` 的 `subnet_offer`/`subnet_result`、`node/agent.rs` 的网段保存和检查项 `subnet`、`service.rs` 的 `resolve_local_subnet`。
- 本机和节点的启动器都从网段记录文件读网段（配置写了 `subnet` 时用配置），所以 Main 确定本机网段、节点确认网段之后不用重建启动器。
- 删除升级前建立的接口时，没有地址记录的命名空间按旧的 host-local 配置执行 CNI `DEL`。
- 路由变化不是事件触发，而是随每次上报（60 秒）重新检查。
- 结果：`cargo test --locked` 在 SQLite 和 PostgreSQL 上全部通过；`cargo fmt --check`、`cargo clippy -D warnings` 通过。

### 本地验证固定地址

1. 新安装：不写 `subnet`，启动服务后日志里有“本机实例网段：10.90.x.0/24”。升级安装：日志里没有这一行，网段仍是 `10.88.0.0/16`，已有实例的地址不变（`agent peers` 对照升级前）。
2. 在两台机器上运行 `AGENT_OS_TEST_RUNC=… AGENT_OS_TEST_RUNC_CNI=… cargo test --test a122_container`，CNI 目录里要有 `static` 插件。
3. 新建两个联网实例，停启、重置、归档再恢复后，`agent peers` 显示的地址都不变。
4. 节点加入后，节点页的检查项 `subnet` 显示分到的网段。在节点上加一条与它重叠的路由（如 `ip route add 10.90.2.0/24 dev lo`），一分钟内检查项变为不通过、节点不可用；删掉路由后恢复。

### 第 5 批

- 代码：`relay/`（截获端、受管子网表、宿主规则、分帧搬运）、`node/relay.rs`（Main 的对接端、本机来源和本机目标）、`node/serve.rs` 的 `connect` 和实例地址记录、`node/agent.rs` 的 `subnets` 和拨号器、`node/hub.rs` 的表下发和节点开的流、`supervisor/nodes.rs` 的换代和停止时关闭流、`supervisor/network.rs` 的原子替换和跳转。
- 截获端之间的流分帧（4 字节长度加数据，长度 0 是正常关闭写方向）。yamux 连接断开时流读到的也是结束，分不出正常关闭，不分帧时实例会看到正常结束而不是重置。Main 只在两条流之间原样搬运，不解析帧。
- 本机目标在 Main 进程里用一对内存管道接到本机截获端，和节点上的目标走同一段代码。
- 节点会话的拨号器在会话结束（含任务被中止）时撤下，否则它持有的连接句柄会让会话连接不关闭。
- 节点被撤销、会话结束时，Main 关闭经过该节点的流。
- 节点能否截获：Main 发表后节点会立即回一份上报，Main 以上报里的修订号和截获列表为准。Main 本机的截获端每 10 秒取一次表，节点确认网段、撤销或退出时立即取。
- 结果：`cargo test --locked` 在 SQLite 和 PostgreSQL 上通过（`a18_backends` 在 PostgreSQL 全量运行时偶尔超时一次，单独连跑和不带本批改动时都通过，与本批无关）；`cargo fmt --check`、`cargo clippy -D warnings` 通过；前端类型检查、单元测试和构建通过。规则的两个测试在本环境以 root 在新的网络命名空间里实际跑过，没有权限的环境自动跳过。

### 本地验证跨节点 TCP

需要两台能用虚拟机或容器运行实例、装好 CNI 插件（`bridge`、`static`）的 Linux 机器，A 跑 Main 和本机实例，B 加入为节点；或者再加一台只跑 Main 的机器（`[nodes] local = false`）。

1. 两边都升级后，节点页的“跨节点转发”分别列出对方的网段（最多等 10 秒）。在 A 上 `iptables-save | grep AOS-RELAY`：`AOS-RELAY-FORWARD` 有对 B 网段的 DROP，`AOS-RELAY-INPUT` 有一条带 `--ctstate DNAT --ctorigdst` 的 ACCEPT，nat 表 `AOS-RELAY-PRE` 有一条 REDIRECT 到 7790。B 上对称。`ss -ltn | grep 7790` 看到监听在网桥地址上。
2. 在 B 的实例里 `python3 -m http.server 8080 --bind 0.0.0.0`，在 A 的实例里 `agent peers` 找到它的地址，`curl http://<地址>:8080/` 成功；反过来也一样。大文件：`dd if=/dev/urandom of=/tmp/big bs=1M count=200` 后用 `curl -o` 取回，比对 `sha256sum`。
3. 同节点的两个实例互访时 A 的 Main 日志和 `ss -tn | grep 7790` 没有新连接（同节点不经过 Main）。
4. 目标端口没有监听时，`curl` 报连接被重置（不是拒绝）。`ping` 和 UDP（如 `nc -u`）跨节点不通，抓包确认没有从物理网卡发出（`tcpdump -ni <物理网卡> net <对方网段>` 没有包）。
5. 在实例里直接连 `<网关>:7790`：连不上（被 `AOS-INPUT` 拒绝）。
6. 停止 B 上的实例：A 上正在进行的 `curl` 立即失败；启动后地址不变、可以再连。`systemctl restart agent-os-node` 或断网再恢复：已有连接被重置，节点重新上线后新连接可用，实例代次不变。撤销 B：A 上的连接立即中断。
7. 停掉 B 的截获端口（如先占用 7790 再重启节点）：节点页显示“跨节点转发不可用”及原因，B 上同节点实例互访正常，发往 A 网段的流量仍被 `AOS-RELAY-FORWARD` 拒绝。
8. 在 B 上加一条与 A 网段重叠的路由（如 `ip route add <A 网段> dev lo`），一分钟内节点页显示该网段冲突、不转发；删掉后恢复。

## 执行节点实测

2026-12-19，基于 `b12cf70` 的工作区改动。Main 关闭本机执行，Linux 虚拟机各用独立的用户态 NAT 和 systemd。三台 x86_64 虚拟机使用 KVM，另一台使用 QEMU TCG 模拟 ARM64。实例内是 Debian 13 和 systemd，当时用的沙箱启动器后来已移除，虚拟机和容器上的跨节点结果见[运行方式](isolation.md#真机验证记录)和[硬件](hardware.md#真机验证记录)。跨节点测试使用不同网桥，两个节点不能直接访问彼此的实例地址。最初的双向传输在 Main 进程能力集为空时完成。随后给 Main 加上启动独立 Codex 用户需要的权限，全程未授予网络管理权限。

`cargo test --locked` 在 SQLite 和 PostgreSQL 上各通过 286 项。第 5 批记录的 A18 偶发失败在本次回归中重现。测试现在等待主线程消费上一条通知，并在子线程收到指定请求的回合 ID 后再中断或重启。PostgreSQL 上连续运行 `a18_backends` 25 轮通过。

| 项目 | 观察结果 |
| --- | --- |
| 安装与退出 | 本地发行目录中的校验清单损坏时，安装前退出。恢复清单后安装成功，节点自动加入并由 systemd 拉起。`leave --stop` 后没有运行中的沙箱，节点服务停用，Main 记录 `left`，工作区保留 |
| 远端工作区 | 运行中备份被拒。停止后备份并恢复系统和工作区共 14,503 项、349,862,271 字节。再次启动，两个标记文件与原 IP 均保留 |
| 固定地址 | 归档地址为 `10.90.0.3` 的实例后，新建实例分到 `10.90.0.4`。恢复归档后原实例仍用 `10.90.0.3` |
| 进程和系统重启 | 分别重启 Main 和 Node 服务，原连接重置，新连接可以重建，实例代次不变。重启 Node 所在的 Linux，代次由 3 变成 4，启动原因 `host_reboot`。同一 boot ID 下 daemon 退出为 `init_crash`（`a122_container`） |
| 重置和撤销 | 重置时长连接断开，工作区文件保留，系统内旧文件消失，原地址恢复可访问。撤销时长连接断开，服务以 78 退出，用原身份重试仍以 78 退出，沙箱仍在运行 |
| Codex | Main 以单独的系统用户启动 Codex 0.178.0。真实账号在远端实例内创建并读回文件。断开 Node 后投递另一封来信，断线时文件不变，重连后追加一次，并收到对应回复。节点数据目录没有账号凭据和 Main 数据库。本机与远端共用同一账号另有 `a74_remote_execution` 模拟后端测试 |
| 跨架构 | x86_64 与 ARM64 双向 HTTP 和 24 MiB 文件 SHA-256 一致。每个方向 12 次请求、并发 6，客户端半关闭写端后仍能收到完整回答。模拟 ARM64 的一次重启耗时 94 秒，Main 设置 `[runtime] ready_timeout_secs = 180`。默认值仍为 30 秒 |
| 网络规则 | 关闭 Node 服务后同节点 HTTP 可用。两种 FORWARD 策略（ACCEPT、DROP）下跨节点 HTTP 可用，直连网关截获端口失败，未监听端口与非活动目标返回连接重置。删除重定向后分别发送 TCP、UDP、ICMP，出口 eth0 上匹配目标网段的计数均为零，转发拒绝链各命中 3 包 |
| 路由和恢复 | 清空测试机防火墙后，AOS 规则由 0 恢复到 23 行，重新访问成功。添加同前缀冲突路由时仅保留转发拒绝，删除后恢复。仅有 `10.0.0.0/8` 宽路由时仍然可用 |
| 端口占用 | 抢占网桥的 7790 端口后，节点上报监听失败，同节点 HTTP 在两种 FORWARD 策略下均正常。释放端口 13 秒后复查，监听和跨节点重定向均已恢复 |

### 限速与延迟

从 x86_64 实例 A 向 B 取 24 MiB 文件，接收端 `curl --limit-rate 700k`。B 的外网接口用 `tc netem` 加入 30 ± 5 毫秒延迟、0.15% 丢包和 8 Mbit/s 限速。ARM64 实例同时对 B 发起短 HTTP 请求，Main 循环调用 B 的记忆列表接口。每条路径连续采样约 38 秒，文件校验全部一致。

| 节点连接 | 控制请求 P95 | 最大心跳间隔 | Main 缓冲峰值 | A 和 B 中较大缓冲峰值 |
| --- | ---: | ---: | ---: | ---: |
| 直连 | 311.47 ms | 10.316 s | 213,340 B | 204,796 B |
| 四层透传 | 312.21 ms | 10.149 s | 180,332 B | 204,796 B |
| WSS 代理 | 308.22 ms | 10.193 s | 131,432 B | 204,796 B |

心跳间隔由节点的连续 `last_seen_at` 变更计算。离线期限为 45 秒。缓冲指标在测试副本的 yamux 0.13.10 `Chunks` 入队、出队和释放时累计每个进程排队的数据字节，包含部分读走但尚未出队的块。Main 聚合所有会话的峰值也小于单连接 64 MiB 的接收窗口上限。该指标不含 TLS、内核套接字或进程其他内存，测量代码不进发行包。测试环境为同一物理机内的虚拟机，未覆盖物理 ARM64 硬件或公网链路。

## 不同版本一起工作（2026-12-27）

`tests/a74_remote_execution.rs` 的 `a74_node_of_another_version`：扮演只会协议 1、版本为 0.3.0 的节点，能注册、新建并启动实例、收发来信；没有共同版本时注册失败且邀请仍可用，节点服务持续重连，节点页写明双方范围，换回后自己接上并改用协议 2；工具范围没有交集时不能新建。协议 1 的消息原文由 `node/wire.rs` 的单元测试固定。
同一天在 ARM64 开发板上用真实的 v0.3.0 发行包连接新版本的 Main：协商为协议 1，新建容器实例、收发来信、后台作业和 `agent peers` 都正常，实例里的 `agent version` 是 0.3.0。脚本运行中把节点换成新版本，协议变为 2，脚本不中断、只执行一次，实例继续用原来的 0.3.0 daemon。随后重启开发板：约一分钟后节点重新连上，实例以 `host_reboot` 启动，被打断的脚本记为中断、没有再执行，此后用新版本的 daemon。

## 限制

- 只有相邻版本的节点协议经过测试，跨多个版本更新时先看发布说明。
- 跨节点只通 TCP（20）。每个节点会话最多同时转发 192 条连接。跨节点流量都经过 Main，吞吐受 Main 带宽限制。
- 受管子网表靠心跳周期（10 秒）和节点确认、撤销时的即时通知更新；宿主路由变化随上报（60 秒）复查。
- 截获端口固定一个（`relay_port`），被占用时该节点不截获，只保留拒绝规则。
- 冲突检查只看 IPv4 接口和路由表，不看策略路由和其他路由表。

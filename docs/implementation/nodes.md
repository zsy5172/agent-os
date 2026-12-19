---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-18
---

# 执行节点（18、19）

本篇记录 [18](../proposals/18-execution-nodes.md) 和 [19](../proposals/19-node-connection.md) 如何实现：节点表、实例归属、本机节点、节点接口、邀请与反向连接。跨节点网络（[20](../proposals/20-instance-network.md)）另起一篇。提交、测试环境、结果和限制记在文末。

提案只规定角色、归属、信任边界和断线规则，没有规定节点接口落在哪一层、配置项名称和数据列。以下凡标“（自定）”的都是实现时的选择。

## 分批

| 批次 | 内容 | 验收 |
| --- | --- | --- |
| 1 | 节点表、实例归属、本机节点开关、节点接口的路由层、查看节点和按节点新建 | A69，A74 中“管理页和 CLI 选节点建实例” |
| 2 | 节点身份、邀请、`node join`、mTLS + yamux 会话、WSS 入口、地址列表、撤销与退出 | A70–A73、A80 |
| 3 | 远端 Node 执行：生命周期、bridge、工作区、Codex 执行流、断线核对 | A74–A79 |

本篇写到第 2 批。第 3 批开工前补写对应章节。

## 节点接口落在启动器一层

[18](../proposals/18-execution-nodes.md) 要求保留模型循环、`SandboxSupervisor` 和作业协议，“在启动器前按归属选择本地调用或远程请求”。现有的 `Launcher` trait（`supervisor/launcher.rs`）正好是这一层：创建沙箱、打开 bridge、在实例内执行、查询状态、关机、清理、统计和接回。`SandboxSupervisor` 继续在 Main 上持有每代一条 daemon 连接，决定何时提交记录和确认输出。

新增 `NodeRouter`（`supervisor/nodes.rs`），它本身实现 `Launcher`，按实例所属节点把每次调用交给该节点的启动器：

- **找节点**。带实例 ID 的调用直接按 ID 查。只带 runsc ID 的调用（状态、关机、清理、统计）从 `aos-<实例 ID>-e<代次>` 解出实例 ID（自定：runsc ID 的格式由 Main 生成，见 Runtime 实现）。实例归属创建后不变，查过的结果缓存在内存里。
- **本机**。`local` 节点的启动器就是原来的 `RunscLauncher`（测试为 `ProcessLauncher`）。本机执行关闭时没有本机启动器。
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
# 关闭后 Main 不在本机运行实例，无需 runsc 和 CNI，只管理远端节点。
local = true
```

（自定：节名和项名。）`local = false` 时：

- 不检查和创建本机 runsc 启动器，`[runtime]` 里的 runsc、工具、镜像和网络项不使用。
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
| `GET /api/nodes/{id}` | 同上加所属实例的 ID 和名称 |
| `agent admin nodes` | 同列表，`--json` 输出原样 JSON |
| `agent admin node info NODE_ID` | 同详情 |

本机节点的架构取当前程序的架构，按 [09](../proposals/09-build-and-release.md) 的写法记为 `x86_64` 或 `arm64`；版本为程序版本；可用表示本机执行已开启且驱动检查通过，否则附原因。普通实例执行这两个管理命令仍以 77 拒绝，和其他 `agent admin` 命令一致（[17](../proposals/17-main-agent.md)）。

实例列表和详情增加 `node_id`。管理页新建表单在“运行设置”里加“所属节点”下拉框，只列出可用节点，默认 `local`；实例列表和详情显示所属节点。节点页（列表、邀请、地址）见下文第 2 批。

## 备份

`agent-os backup` 和 `restore` 只处理属于 `local` 的实例，其他节点的实例报错（自定：[18](../proposals/18-execution-nodes.md) 要求备份按归属分别进行，远端节点的备份随第 3 批提供）。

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
- Node 打开的第一个流是控制流，第一条消息必须是 `join` 或 `hello`。认证前收到其他流、其他消息或超时都关闭连接。第 2 批没有其他用途的流：认证后 Node 再开的流被立即关闭，Main 不开流。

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

协议版本只有 1。`protocol` 与 Main 没有交集时答复 `protocol_unsupported`。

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
4. Node 随即发 `report`，之后每 60 秒一次；每 15 秒发 `heartbeat`。Main 每 15 秒也发 `heartbeat`。任一端 45 秒没有收到任何消息就关闭连接（自定）。一次心跳延迟不判定离线。
5. `report` 和 `heartbeat` 更新 `last_seen_at`；`report` 还更新 `arch`、`version` 和 `report` 列。节点页的“在线”取 Main 内存里是否有当前会话。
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

`GET /api/nodes` 的每项增加 `online`（Main 是否有它的当前会话；本机节点恒为真）、`endpoints_digest`（节点最后报告的摘要）、`endpoints_synced`、`checks`（最后一次上报的检查项）。远端节点的 `available` 在第 2 批恒为 `false`，`problem` 依次为“节点已撤销”“节点已退出”“节点未连接”“节点缺少：…”“这个版本还不能在远端节点上运行实例”，与第 1 批一样以错误码开头（`node_revoked：`、`node_left：`，其余为 `node_offline：`），页面显示时去掉错误码。检查项的名称为 `runsc`、`tools`、`cni`、`data_dir` 和 `base_system:<名称>`（自定）。

### Node 端命令

Node 机器使用同一个程序和同一种配置文件，只读取 `[runtime]`（数据目录、runsc、工具目录、镜像目录、基础系统、CNI 目录），其他节不使用（自定）。同一个数据目录不能同时用于 `agent-os serve`。

| 命令 | 行为 |
| --- | --- |
| `agent-os node join [--stdin] [--no-service]` | 默认以不回显的提示读取邀请；`--stdin` 读取标准输入第一行。不接受含邀请的位置参数。生成或读取身份密钥，按邀请的地址依次尝试，成功后在 `<data_dir>/node/binding.json` 原子保存 `main_key`、`main_id`、`node_id`、地址列表和上次成功的地址（0600）。之后以 root 运行且有 `systemctl` 时执行 `systemctl enable --now agent-os-node.service`，否则提示手动启动；`--no-service` 跳过这一步（自定） |
| `agent-os node serve` | 读取绑定，按上文拨号和保持会话。没有绑定时报错退出 |
| `agent-os node leave [--stop] [--no-service]` | 停用并停止 `agent-os-node.service`（同上条件），尽力连接 Main 发送 `leave`（5 秒内），删除绑定和身份密钥。第 2 批节点上没有受管实例，`--stop` 只提示这一点 |
| `agent-os node set-endpoint ENDPOINT` | 校验后把地址放到已保存列表的最前面（已存在则移到最前），沿用原身份 |

- 已有绑定时再执行 `join`：邀请的 Main 公钥相同则不重新注册，只继续启用服务；不同则拒绝，提示先 `leave`。
- 身份密钥在第一次连接前写盘，回包丢失后用同一邀请重试会取回同一个节点 ID。
- `report` 的检查项：runsc 能报告版本；工具目录有可执行的 `bin/agent` 和 `bin/bash`；CNI 目录有 `bridge` 和 `host-local`；数据目录可写；每个基础系统的归档存在。`base_systems` 只列归档存在的项。`instances` 在第 2 批为空。
- 发行包增加 `agent-os-node.service`（`ExecStart=/usr/local/bin/agent-os --config /etc/agent-os/agent-os.toml node serve`，`KillMode=process`，`Restart=on-failure`，`RestartPreventExitStatus=78`），`install.sh` 一并安装，不启用。

### 管理页

新增“节点”页（`/nodes`），导航里与“Codex 账号”并列：

- **Main 地址**：每行一个地址，保存时按上文校验，显示摘要前 12 位。
- **添加节点**：创建邀请后在对话框里显示邀请文本和 `sudo agent-os node join`，提示只显示一次、10 分钟内有效。关闭对话框后不再保留。
- **邀请**：列出未用的邀请，待领取的有“领取”，待领取和待用的有“撤销”。
- **节点**：名称、ID、在线、可用及原因、架构、版本、地址是否同步、最后上报时间、检查项；远端节点有“撤销”（确认后执行）。

页面不把邀请文本写进本地存储或地址栏。

## 测试

- `tests/a69_nodes.rs`：
  - 版本 5 的数据库（含归档实例）升级后，`nodes` 只有 `local`，全部实例的 `node_id` 为 `local`，工作区 ID、代次和事件不变。
  - `local = false`：服务不检查 runsc，`/api/nodes` 显示本机不可用及原因；不带节点新建返回 `node_required`；指定 `local` 返回 `node_offline`；指定不存在的节点返回 `node_not_found`；已有的本机实例启动失败，状态和历史保留。
  - `local = true`：不指定和指定 `local` 都能新建并启动；基础系统不在列表中被拒绝；带幂等键重试返回同一实例；`PATCH` 带 `node_id` 被拒绝。
  - 管理 Agent 执行 `agent admin nodes`、`node info local` 和 `create --node local`；普通实例执行以 77 退出。
- `NodeRouter` 单元测试：从 runsc ID 解出实例；节点不可用时状态为 `Unknown`、关机返回 `node_offline`。
- `tests/a70_node_connection.rs`（第 2 批）：
  - 邀请：没有地址时 `no_endpoints`；非法地址列表被拒；网页直接创建的答复带 `Cache-Control: no-store` 且只在这一次含邀请文本，列表不含令牌；管理 Agent 发起待领取的邀请，同一幂等键重试返回原回执，普通实例以 77 退出，没有领取和撤销命令，宿主接口以管理 Agent 身份领取或撤销返回 `admin_only`；网页领取只能一次；撤销后不能再撤销；领取期限已过的不能领取并显示为 `expired`；审计和操作记录里没有令牌和邀请文本；各审计动作都已记录。
  - 注册和会话（直连，管理页自签名 TLS）：地址列表依次为不可达地址、另一个 Main（公钥不符）和正确地址，`join` 落到正确地址并记为上次成功；两把公钥抢同一邀请，后到的 `invite_used`；删掉绑定后用同一身份重试取回同一个节点 ID；已加入同一个 Main 时不重新注册；未连接时显示“未连接”；`serve` 上线后上报检查项，显示“节点缺少：runsc…”，地址已同步，新建实例返回 `node_offline`；同一端口的浏览器请求照常；修改地址列表后节点保存新列表、摘要同步；`set-endpoint` 放到最前面且上次成功的地址仍优先；撤销后会话以 `node_revoked` 结束，之后的 `hello` 被拒；本机节点不能撤销。
  - 未注册的节点用“已过期”的证书握手成功，`hello` 得到 `node_unknown`。
  - WSS：明文 Main 前加一个只终止 TLS 的反向代理（测试根证书），`join` 和 `serve` 都经 `wss://` 完成；停服务后 `leave` 被 Main 收到，节点记为 `left`，本机绑定和身份删除。
  - 未认证名额拿满时节点握手不能完成，释放后可以。
- `node/` 单元测试：证书承载公钥、身份持久化、帧的往返和上限、yamux 双向开流、地址解析、邀请编解码；TLS 只认固定公钥、两端证书都“已过期”仍能握手，公钥不符时失败。
- 前端单元测试：地址的拆分和校验、问题文字去掉错误码。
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
- 没有在真实的两台机器上验证，`systemctl enable --now` 和 `RestartPreventExitStatus=78` 也只在单元文件里写出、没有在 systemd 下运行过。验证步骤见下文。

### 本地验证节点接入

在 Main（管理页启用 TLS）和另一台 Linux 机器上：

1. Main 上：节点页填写 Main 地址（如 `192.168.1.10:7700`，即管理页的监听地址），点“添加节点”，复制邀请。
2. 节点上：用发行包执行 `sudo ./install.sh`，再执行 `sudo agent-os node join`，粘贴邀请。应看到节点 ID，`systemctl status agent-os-node` 为运行中。
3. Main 的节点页：节点在线，“地址同步”为已同步，检查项与节点机器的实际情况一致；可用为“不可用”，原因写明这个版本还不能在远端节点上运行实例（或缺少的检查项）。
4. 在节点页修改 Main 地址：节点上的 `/var/lib/agent-os/node/binding.json` 随之更新，页面显示已同步。
5. 在节点页撤销节点：节点服务退出，`systemctl status agent-os-node` 显示以 78 退出且没有重启。
6. 另做一次加入，然后在节点上执行 `sudo agent-os node leave`：节点页显示“已退出”，节点上的绑定和身份被删除。
7. 可选：在 Main 前加一个转发 WebSocket 的 HTTPS 反向代理，地址填 `wss://<域名>/node/v1/connect`，重复第 2–3 步。

## 限制

- 第 2 批远端节点能加入、连接和上报，但不能运行实例；远端执行见第 3 批。
- WSS 入口的“文本消息视为违规”和 15 秒认证期限没有专门的测试。

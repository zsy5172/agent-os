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

本篇先写到第 1 批。后续批次开工前补写对应章节。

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

实例列表和详情增加 `node_id`。管理页新建表单在“运行设置”里加“所属节点”下拉框，只列出可用节点，默认 `local`；实例列表和详情显示所属节点。节点页（列表、邀请、地址）随第 2 批加入。

## 备份

`agent-os backup` 和 `restore` 只处理属于 `local` 的实例，其他节点的实例报错（自定：[18](../proposals/18-execution-nodes.md) 要求备份按归属分别进行，远端节点的备份随第 3 批提供）。

## 测试

- `tests/a69_nodes.rs`：
  - 版本 5 的数据库（含归档实例）升级后，`nodes` 只有 `local`，全部实例的 `node_id` 为 `local`，工作区 ID、代次和事件不变。
  - `local = false`：服务不检查 runsc，`/api/nodes` 显示本机不可用及原因；不带节点新建返回 `node_required`；指定 `local` 返回 `node_offline`；指定不存在的节点返回 `node_not_found`；已有的本机实例启动失败，状态和历史保留。
  - `local = true`：不指定和指定 `local` 都能新建并启动；基础系统不在列表中被拒绝；带幂等键重试返回同一实例；`PATCH` 带 `node_id` 被拒绝。
  - 管理 Agent 执行 `agent admin nodes`、`node info local` 和 `create --node local`；普通实例执行以 77 退出。
- `NodeRouter` 单元测试：从 runsc ID 解出实例；节点不可用时状态为 `Unknown`、关机返回 `node_offline`。
- 现有测试照常通过，SQLite 和 PostgreSQL 都跑。

## 实现记录

### 第 1 批

- 代码：`supervisor/nodes.rs`（`NodeRouter`）、`manage/nodes.rs`（查看节点和新建检查）、`admin/nodes.rs`、迁移 6（`db/schema.rs`），`SandboxState::Unknown`、`Launcher::problem_for` 和 `boot_id` 在 `supervisor/launcher.rs`，启动核对在 `lifecycle.rs`。
- SQLite 迁移加带默认值的外键列时必须关闭外键检查，`apply_migration` 改为迁移期间关闭、提交前用 `PRAGMA foreign_key_check` 核对、之后重新开启（自定）。
- 新建时的基础系统默认值取所属节点列表的第一项；`merge_runtime_on` 按节点列表检查，修改时仍按 `[runtime] base_systems` 检查（只有本机节点时二者相同）。
- 模拟驱动和 `local = false` 同时配置时服务拒绝启动。
- 测试环境：Ubuntu 24.04 容器，Rust 1.97.0，PostgreSQL 16（本机，trust 认证）。
- 结果：`cargo test --locked` 在 SQLite 和 PostgreSQL 上全部通过，含 `tests/a69_nodes.rs` 3 项、`db::v6_tests` 和 `NodeRouter` 单元测试；`cargo fmt --check`、`cargo clippy -D warnings` 通过；前端类型检查、单元测试（含所属节点下拉框 2 项）和构建通过。

## 限制

- 第 1 批只有本机节点，远端节点的注册、连接和执行见后续批次。

---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 04 · SQLite、上下文与崩溃恢复

## 选择本机 SQLite

只有一台设备需要独立恢复时，无需额外部署数据库服务。Runtime 使用 `/state/runtime/history.sqlite` 保存事件和调度状态。Executor 保存自己的作业登记，Supervisor 独占升级记录，Recovery 读取单独的启动记录。启动决策不解析会话正文。

模型通过 `agent history` 查询。需要离线分析时使用 SQLite Online Backup 产生一致性副本，交给工作区后允许丢弃。禁止只复制活动数据库主文件而漏掉 WAL。沙箱不挂载宿主数据库、WAL 或 STATE。CLI 只提供受会话范围约束的查询。

## 第一批表及约束

以下 DDL 是最小可演练子集。时间使用 UTC 毫秒，排序以 `seq` 为准。大块数据以摘要引用，写入时先落内容再提交引用。

```sql
PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
CREATE TABLE events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  source TEXT NOT NULL, external_id TEXT NOT NULL,
  kind TEXT NOT NULL, payload TEXT NOT NULL, at_ms INTEGER NOT NULL,
  UNIQUE(source, external_id)
);
CREATE TABLE sandboxes (
  sandbox_id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE,
  epoch INTEGER NOT NULL, desired TEXT NOT NULL, observed TEXT NOT NULL,
  workspace_id TEXT NOT NULL UNIQUE, image_digest TEXT NOT NULL,
  runsc_id TEXT UNIQUE, host_boot_id TEXT NOT NULL
);
CREATE TABLE scripts (
  sandbox_id TEXT NOT NULL REFERENCES sandboxes(sandbox_id),
  sandbox_epoch INTEGER NOT NULL,
  script_id TEXT PRIMARY KEY, decision INTEGER NOT NULL,
  request_id TEXT NOT NULL UNIQUE, digest TEXT NOT NULL,
  body BLOB NOT NULL, phase TEXT NOT NULL,
  job_id TEXT UNIQUE, boot_id TEXT, output_cursor INTEGER NOT NULL DEFAULT 0,
  result_seq INTEGER REFERENCES events(seq)
);
CREATE TABLE outbox (
  id TEXT PRIMARY KEY, reply_to TEXT NOT NULL,
  body TEXT NOT NULL, status TEXT NOT NULL, receipt TEXT
);
CREATE TABLE checkpoints (
  epoch INTEGER PRIMARY KEY, consumed_seq INTEGER NOT NULL,
  mode TEXT NOT NULL, context_ref TEXT NOT NULL,
  pending TEXT NOT NULL, created_ms INTEGER NOT NULL
);
CREATE TABLE scheduler (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  generation INTEGER NOT NULL, decision INTEGER NOT NULL,
  instance_id TEXT NOT NULL, boot_id TEXT NOT NULL
);
```

每个连接设置外键，写入连接确认同步模式。`external_id` 对同一来源稳定，定时唤醒可由计划 ID 与到期时刻组成。相同 ID、不同正文视为冲突，不能静默覆盖。出站回执、事件和任务推进在同库内尽量合并为一次事务。

### 环境代次与调度代号

`sandboxes.epoch` 标识一次环境启动。重建 A 不改变 B 的代次。Runtime 重启只变更调度代号，不改变现有沙箱代次。环境表记录期望状态及最近观察，实际存活需与独立 Executor 核对。实例删除后保留历史身份，名字释放时将旧记录改为归档名。工作区另行保留。

事件来源包含环境 ID 与代次，作业 ID 在宿主全局唯一。脚本行固定目标，按 [14](14-sandboxes.md) 防止同名环境接收旧作业。调度器仍只有一行，调度代号用于拒绝过期写入，不参与脚本去重键。

- **调度代号**（`scheduler.generation`）决定哪个 Runtime 实例有权推进调度。新实例接管时在一个事务里递增它，[03](03-rust-runtime.md) 的握手和 [10](10-background-update.md) 的交接都用它。
- **决策代号**（`scheduler.decision`、`scripts.decision`）标识一次前台决策。取消生成时递增，旧代号的脚本只能进入 `cancelled`。
- **检查点序号**（`checkpoints.epoch`）只表示上下文进度，不用来阻止旧实例派发。

### 脚本阶段

`scripts.phase` 只按下表前进，`done`、`cancelled` 和 `unknown` 是终态。处于 `dispatching` 的脚本若能证明从未启动，保持原阶段，用同一 `script_id` 重新提交。

| 阶段 | 含义 | 可转到 |
| --- | --- | --- |
| `prepared` | 完整正文与检查点已提交，尚未取得派发权 | `dispatching`、`cancelled` |
| `cancelled` | 决策代号已失效，脚本从未派发 | — |
| `dispatching` | 已取得派发权，等待 Executor 回执 | `running`、`unknown` |
| `running` | Executor 已登记作业，前台序列等待它结束 | `done`、`detached`、`unknown` |
| `detached` | 被用户来信或前台软超时打断，脚本转为后台作业继续运行，前台序列已继续，见 [02](02-terminal-events.md) | `done`、`unknown` |
| `done` | 终态与观察已提交，包括语法检查失败 | — |
| `unknown` | 无法确定是否产生了副作用，例如进程随整机重启消失 | — |

### 消息和命令的提交顺序

先持久化入站消息，再向网关确认接收。发起模型请求时取固定的事件高水位 `H`。完整正文落入 `scripts` 的 `prepared` 状态时，同时提交覆盖到 `H` 的新检查点。执行结果与调度阶段变更再次同事务写入。恢复时先处理检查点引用的未决脚本，不能只按 `consumed_seq` 推测任务已完成。

新实例接管时先取得调度代号：

```sql
BEGIN IMMEDIATE;
UPDATE scheduler
SET generation = generation + 1, instance_id = :instance_id, boot_id = :boot_id
WHERE id = 1
RETURNING generation;
COMMIT;
```

之后用带旧状态条件的更新取得派发权。只有返回一行且事务已成功提交时才发送 IPC，不能让两个调度循环分别先读后写。接管发生后，旧实例执行同一语句只会得到零行。推进消费游标、写检查点等其他调度写入也带同样的 `generation` 条件。

```sql
BEGIN IMMEDIATE;
UPDATE scripts
SET phase = 'dispatching'
WHERE script_id = :script_id AND phase = 'prepared'
  AND EXISTS (SELECT 1 FROM sandboxes b
              WHERE b.sandbox_id = scripts.sandbox_id
                AND b.epoch = scripts.sandbox_epoch
                AND b.desired = 'running' AND b.observed = 'running')
  AND decision = (SELECT decision FROM scheduler WHERE id = 1)
  AND :generation = (SELECT generation FROM scheduler WHERE id = 1)
RETURNING script_id, digest;
COMMIT;
```

## 崩溃窗口

| 最后可证实的状态 | 重启后的处理 |
| --- | --- |
| 入站事件已持久化，网关未收到确认 | 允许同 ID 重投，只交付一次 |
| 模型只返回半段文本 | 记录中断，不执行片段。从已提交输入重新生成 |
| `prepared`，尚未记录派发意图 | 核对当前决策、调度权与目标代次后首次派发。目标已重建时取消旧脚本，向主会话报告中断 |
| `dispatching`，Executor 回执未到 | 按原 ID 查登记。只有能证明从未启动时才允许继续首次执行 |
| `running`，Executor 仍在 | 按输出游标重新接管，去重键为作业 ID 和块序号 |
| 启动意图已登记，但无法确定进程是否已经产生副作用 | 置 `unknown`，作为观察交给模型核对外部结果，禁止无条件重跑 |
| 终态已经提交，尚未生成下一条回答 | 复用已保存观察，不重复派发 |

SQLite 事务无法涵盖外部系统的提交。脚本提交前先记录 `dispatching`，Executor 在启动进程前独立持久化意图。崩溃导致证据不足时宁可报告未知。不同进程数据库之间只按稳定 ID 对账。

受管第三方会话有单独的调用与事件记录，见 [13](13-agent-backends.md)。`scripts` 只存原生模式下准备执行的脚本。第三方事件不能进入 `prepared`。

## 上下文如何恢复

一次请求保存提供方、模型标识、提示词版本、输入事件范围、实际使用的消息项及输出摘要。服务端响应 ID 仅用于加速续接。失效或更换模型时，使用本地可见记录重新构造请求，避免把某家专用的内部字段发送给其他提供方。

上下文达到预算的一定比例（首版建议 80%）时触发压缩。压缩时保留当前用户目标、未处理来信、进行中的作业及其游标、未决外部动作和最近的脚本与结果。较早历史以带来源序号的摘要替换，原始片段可经 CLI 查询。摘要不能把未知动作升级为成功，也不能抹掉后到的用户纠正。

摘要由一次单独的模型请求生成，输出是纯文本，不作为脚本执行。摘要请求失败时退回确定性截断：保留上述必保项，较早部分只留序号范围。压缩后在终端记录插入一行 `[seq 1–N 已压缩，原文: agent history --after M]`，让模型知道去哪里找原文。

## 模型请求失败

| 情况 | 处理 |
| --- | --- |
| 连接失败、超时、5xx、429 | 按服务提示或指数退避重试（首版建议 5 秒起、上限 10 分钟）。重试期间到达的来信并入下一次请求 |
| 上下文超长 | 不原样重试：先压缩，再用新上下文重试一次。仍超长时只保留必保项 |
| 其他 4xx、响应无法映射 | 记录请求失败，不重发相同请求，等待新事件或配置变化。单次上游错误不判定为版本故障 |
| 上游明确拒绝服务，例如额度用尽 | 进入等待，直到新来信或服务提示的恢复时间 |

模型可以连续工作，不必每轮都等待。连续若干轮（首版建议 50 轮）既没有调用 `agent wait`、也没有新的外部事件时，Runtime 在观察末尾追加一行提示。达到上限（首版建议 200 轮）后不再发起新请求，进入等待并在观察中注明原因，新事件到来时照常唤醒。

## 两种回放

- **确定性回放**。固定输入、模型可见输出、时钟、网关与作业回执，不访问真实网络。比较下一次上下文、脚本字节、事件顺序、等待状态和出站内容。测试必须断言真实模型调用次数为零。
- **执行回放**。仅对人工构造的无害样本，在一次性环境运行真实 Bash，验证脚本检查、stdin、输出、退出和重连。禁止把生产记录当作可执行脚本集。

数据保留周期由部署配置决定。清理前保留未决记录和有效检查点的依赖。迁移采用新旧版本均可读的增量变更，细节见 [11](11-activation-and-rollback.md)。

---

[上一篇](03-rust-runtime.md) · [提案索引](README.md) · [下一篇](05-root-and-gateway.md)

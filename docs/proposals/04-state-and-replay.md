---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-27
---

# 04 · 数据库、上下文与崩溃恢复

## 一份数据库，两种后端

一个 Runtime 使用一份数据库。默认是数据目录里的本地 SQLite，不需要任何配置。管理员也可以在配置的 `[database]` 中给出连接地址，改用远端 PostgreSQL。两种后端存同样的表，提供同样的保证：外键、短事务、写入串行化。配置、消息、脚本回执和重置进度都按实例归属。

| 保证 | 本地 SQLite（默认） | 远端 PostgreSQL |
| --- | --- | --- |
| 选择方式 | 不写 `[database]`，或 `url` 以 `sqlite:` 开头 | `url` 以 `postgres://` 或 `postgresql://` 开头 |
| 位置 | 数据目录中的 `agent-os.db`，与 WAL 一起保存在宿主私有目录，不挂入实例 | 远端服务器的一个数据库和 schema。凭据只在宿主，实例网络不能访问该服务器，见 [05](05-root-and-gateway.md) |
| 日志与持久性 | WAL 模式，读不阻塞写 | 数据库自身的 WAL 与 MVCC，读不阻塞写 |
| 写入串行化 | 进程内一条连接，所有读写排队使用 | 同样只用一条连接排队使用。另在数据库中持有咨询锁，同一 schema 只允许一个 Runtime |
| 事务 | 短事务，等待模型时不持有 | 相同。读已提交隔离级别即可，因为没有并发写入者 |
| 外键 | 每条连接打开 `foreign_keys` | 始终生效 |
| 表结构版本 | `user_version` | 专用的版本表。两种后端的版本号一致，启动时遇到更新的版本拒绝运行 |
| 传输安全 | 不涉及 | 默认要求 TLS 并校验证书与主机名，可指定自签名 CA。只有本机 Unix socket 或显式 `sslmode=disable` 才不加密 |
| 密码 | 不涉及 | 不写进配置文件和连接地址，只写环境变量名或 0600 文件路径 |
| 连接中断 | 不涉及 | 事务外的下一条语句自动重连。事务内中断按写入失败处理：不确认、不推进游标，见下文 |

自增序号（会话记录、事件、出站）在两种后端都只增不减。PostgreSQL 回滚的事务会留下空号，程序不能假定序号连续。

模型通过 `agent history` 和 `agent inbox` 查询自己的记录。大输出按实例限量留存，工作文件保存在实例专属工作区。

更换后端不会自动迁移数据。改用 PostgreSQL 等于从空库开始。

以下是能直接演练派发条件的最小表结构，用 SQLite 写法。PostgreSQL 使用对应的类型（`BIGINT`、`BYTEA`、自增列），表和约束相同，类型对照见[存储层实现](../implementation/storage.md)。其余业务字段按需补充。

```sql
PRAGMA foreign_keys = ON;
CREATE TABLE instances (
  id TEXT PRIMARY KEY, epoch INTEGER NOT NULL, decision INTEGER NOT NULL,
  state TEXT NOT NULL, runtime_id TEXT UNIQUE, workspace_id TEXT NOT NULL UNIQUE,
  prompt TEXT NOT NULL, config_rev INTEGER NOT NULL
);
CREATE TABLE events (
  seq INTEGER PRIMARY KEY, instance_id TEXT NOT NULL REFERENCES instances(id),
  source TEXT NOT NULL, external_id TEXT NOT NULL, body TEXT NOT NULL,
  UNIQUE(instance_id, source, external_id)
);
CREATE TABLE scripts (
  instance_id TEXT NOT NULL REFERENCES instances(id), id TEXT NOT NULL,
  epoch INTEGER NOT NULL, decision INTEGER NOT NULL, body BLOB NOT NULL,
  phase TEXT NOT NULL, job_id TEXT, PRIMARY KEY(instance_id, id),
  UNIQUE(instance_id, job_id)
);
```

`epoch` 在每次启动沙箱时递增。重新连接仍在运行的沙箱不改变代次。数据库从备份恢复后不重复使用节点上已出现的代次，见 [18](18-execution-nodes.md)。`decision` 在取消生成、切换主后端或重置时递增，阻止迟到的生成结果被执行。`config_rev` 标记生成时引用的实例配置，保存对应的提示词版本。三者均属于单个实例。

## 多节点记录

[18](18-execution-nodes.md) 的所有实例共用 Main 的数据库。引入 `nodes` 后，先插入保留的 `local` 节点，再给存量和归档实例回填 `instances.node_id`，设非空外键。保留原工作区 ID、代次、事件和路由。撤销节点保留记录，不能级联删除实例。Node 不持有数据库连接。

节点表保存节点公钥、启用状态、[20](20-instance-network.md) 的子网和最后上报信息。实例地址设唯一约束，归档保留绑定。中心重启后所有远端会话重新认证，不能凭持久化的最后在线时间恢复派发。

[19](19-node-connection.md) 的邀请表保存邀请 ID、创建者、领取期限、令牌期限、状态和绑定的节点公钥。待领取时令牌摘要和令牌期限为空，交付时才写入。消费邀请与创建节点在同一事务内完成。操作结果只保存非敏感回执，令牌和完整链接不落库。

## 消息和脚本

1. 入站先按实例、来源和外部 ID 去重，提交后才确认接收。每次生成固定本次可见的事件上界和配置版本。完整脚本、生成记录与已消费位置一起提交。断流不推进消费位置。
2. 宿主分配作业 ID，在同一事务记录目标和派发意图。下列语句返回一行且提交成功后，才可交给该代实例内的 daemon（见 [03](03-rust-runtime.md)）。派发、停机和重置由同一实例循环串行决定。
3. 顶层退出状态、截至观察游标的输出引用与下一条观察一起提交。处于 `prepared` 的记录恢复时重查条件。决策或代次已变化则取消。处于 `dispatching` 的先按作业 ID 向 daemon 查询。一代只有一个 daemon，它不认识该作业就说明没有收到，用原作业号重新派发。沙箱已停止时按已保存的回执判断，无法证明结果时记为 `unknown`。不能只凭本地超时重发。

```sql
UPDATE scripts SET phase='dispatching', job_id=:job
WHERE instance_id=:instance AND id=:script AND phase='prepared'
  AND EXISTS (SELECT 1 FROM instances i
              WHERE i.id=scripts.instance_id AND i.epoch=scripts.epoch
                AND i.decision=scripts.decision AND i.state='running'
                AND i.runtime_id=:runtime_id)
RETURNING id;
```

| 记录 | 持久化规则 |
| --- | --- |
| 收件箱、检查点与定时器 | 每实例独立游标。按计划 ID 和到期时刻去重，休眠前再检查未消费事件 |
| 出站队列 | 先记录回复 ID 和原消息路由，再发送。下游支持幂等时复用该 ID，无法确认时查询或标记未知 |
| 实例间消息 | 出站记录与对方的入站事件在同一事务写入，按发送实例和幂等键去重，提交即送达。实例对被暂停时只写出站记录，恢复后按原顺序补投并分配新的入站序号，见 [17](17-main-agent.md) |
| 重置请求 | 保存实例 ID、原代次、请求 ID、旧沙箱 ID、目标代次和阶段。每个实例最多一个进行中的请求，见 [14](14-sandboxes.md) |
| 后端会话 | 按实例、后端、账号和会话角色关联线程与执行代次。派发前保存本批来信、请求 ID、决策代号、自动回复目标和原路由。回执关联厂商回合，终态与自动回复决定同事务提交，见 [13](13-agent-backends.md) |

## 输出确认与断线续读

每个作业记录已提交的连续游标。按实例、代次、作业 ID 和块序号去重。每次在同一事务中写入输出或明确的缺失区间并推进游标，提交成功后才给 daemon 发送确认。确认丢失时重复的块不再次交付。缺失区间只覆盖尚未入库的部分。

收到顶层退出通知后，处理到本次观察游标即提交退出状态和观察，作业结束。之后的输出 daemon 不再发送，见 [01](01-shell-protocol.md#前台什么时候结束)。退出通知总在该作业的最后，此前仍缺的块不会再来，记为缺失。输出缺失不改变已知退出码。数据库写入失败时不确认、不推进游标，存储恢复后继续核对。

## 启动通知去重

首次分配目标代次时，持久化启动原因、系统目录处理方式和目标沙箱 ID。重试沿用原记录。先结算旧代作业，新一代完成握手后，在同一事务更新就绪状态并写入 `events`。启动事件使用固定的 `source=system.booted` 和代次作为 `external_id`，复用表中按实例的唯一约束。

若提交前断线，重连后再提交。若提交后丢失确认，重读已有事件，不重复唤醒模型。旧代的迟到回执只能补记旧作业。事件字段和原因见 [14](14-sandboxes.md)。

## 上下文如何恢复

一次请求保存提供方、模型标识、提示词版本、记忆快照引用、输入事件范围、实际使用的消息项及输出摘要。服务端响应 ID 仅用于加速续接。失效或更换模型时，使用本地可见记录重新构造请求，避免把某家专用的内部字段发送给其他提供方。

上下文达到模型窗口的一定比例（首版建议 80%）时触发压缩。压缩时保留当前用户目标、未处理来信、进行中的作业及其游标、未决外部动作和最近的脚本与结果。较早历史以带来源序号的摘要替换，原始片段可经 CLI 查询。摘要不能把未知动作升级为成功，也不能抹掉后到的用户纠正。记忆快照不参与摘要，压缩后的新窗口按 [15](15-memory.md) 重新读取工作约定和记忆索引。

摘要由一次额外的模型请求生成，输出是纯文本，不作为脚本执行。它沿用刚构造好的那次请求：系统提示词、工具和全部消息都不变，只在末尾加上写摘要的要求。这样提供方缓存的前缀照样命中，一次压缩只多付末尾这一段的输入。模型没有按要求写摘要时，再发一次只含待压缩记录的单独请求。

提供方暂时不可用时退避后重试，这时不能截断：等几分钟就能得到摘要，截断的内容补不回来。其他失败才退回确定性截断，保留上述必保项，较早部分只留序号范围。还没有回复的来信原文附在摘要后面，正在处理的要求不能只剩转述。压缩后在终端记录插入一行 `[seq 1–N 已压缩，原文: agent history --after M]`，让模型知道去哪里找原文。

## 模型请求失败

| 情况 | 处理 |
| --- | --- |
| 连接失败、超时、5xx、429 | 按服务提示或指数退避重试（首版建议 5 秒起、上限 10 分钟）。重试期间到达的来信并入下一次请求 |
| 上下文超长 | 先压缩，再用新上下文重试一次。仍超长时只保留必保项 |
| 其他 4xx、响应无法映射 | 记录请求失败，不重发相同请求，等待新事件或配置变化 |
| 上游明确拒绝服务，例如额度用尽 | 进入等待，直到新来信或服务提示的恢复时间 |

模型可以连续工作，不必每轮都等待。连续若干轮（首版建议 50 轮）既没有调用 `agent wait`、也没有新的外部事件时，Runtime 在观察末尾追加一行提示。达到上限（首版建议 200 轮）后不再发起新请求，进入等待并在观察中注明原因，新事件到来时照常唤醒。

## 两种回放

- **确定性回放**。固定输入、记忆快照、模型可见输出、时钟、网关与作业回执，不访问真实网络。比较下一次上下文、脚本字节、事件顺序、等待状态和出站内容。测试必须断言真实模型调用次数为零。
- **执行回放**。仅对人工构造的无害样本，在一次性环境运行真实 Bash，验证脚本检查、stdin、输出、退出和断连处理。禁止把生产记录当作可执行脚本集。

只清理已过保留期且不再被检查点或未决操作引用的记录。大输出默认限量、限期留存，会话记录默认一直保留，管理员写明天数才清理，见[实现记录](../implementation/retention.md)。

---

[上一篇](03-rust-runtime.md) · [提案索引](README.md) · [下一篇](05-root-and-gateway.md)

---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 03 · Rust 运行时与进程边界

## 进程与所有权

所有项目自研系统程序使用 Rust。首版按 Cargo workspace 组织，提交 `Cargo.lock`、固定工具链和发行构建参数。Linux、Bash、systemd 和镜像制作工具使用上游实现。

| crate | 产物与边界 |
| --- | --- |
| `protocol` | 事件、IPC 信封、版本清单与兼容版本。无网络、无数据库依赖 |
| `providers` | 各家模型的请求映射、流式收集与终止原因。只产出观察或正文 |
| `database` | SQLite 事务、迁移、检查点及恢复查询 |
| `runtime` | `agent-runtime`。接收事件，组装上下文，管理主会话，原生模式下提交脚本 |
| `shell` | `agent-executor`。独立进程持有作业、PTY、输出缓冲和终态 |
| `cli` | `agent`。参数、标准输入输出及 IPC 客户端 |
| `updater` | `agent-updater`。检查指定仓库的正式 Release、规划组件和下载，清单校验代码也供 Supervisor 复核。随系统镜像发布，不依赖 Runtime 或模型服务 |
| `supervisor` | `agent-supervisor`。启动、写入备用槽和候选启动项、切换、独立健康检查、回退。与 Runtime 分开发布 |
| `vault` | `agent-vault`。可选的静态凭据服务，由 Recovery 启动。负责源站绑定、额度检查、认证和 TLS 代发 |
| `recovery` | 早期启动时校验并选择系统组合，装载 `agent-vault` 与内核安全策略。常规更新不写系统槽，只在救援时从救援副本恢复。静态构建，不依赖 Runtime 数据库可用 |
| `xtask` | 在开发机与 CI 共用的构建、制镜与验证命令 |

首版使用 Tokio 调度异步任务，HTTP 客户端可选 reqwest + rustls（`vault` 和 Supervisor 的发布核验客户端编译内置 `webpki-roots` 或固定根锚点，不读系统证书目录），结构化数据使用 serde，SQLite 使用 rusqlite 独立写入线程。禁止在异步任务里持有事务等待模型响应。

## 模型与完整 Agent 的边界

`ModelProvider` 负责一次生成，原生 Agent 自己决定下一步。`AgentBackend` 负责一次完整的会话交互，允许后端自己执行多轮工具操作。L1 直接复用 Shell 和作业接口。L2、L3 共享 [13](13-agent-backends.md) 的进程适配器，按能力逐步实现。Runtime 始终持有设备收件箱、前台调度权和出站队列。

## 运行方式

Recovery 在策略生效后按配置启动 `agent-vault`，把 `/run` 连同套接字移交给正式系统。Vault 的生命周期与 Runtime 分离，失联时按 [07](07-recovery-and-boot.md) 降级。正式系统由 systemd 管理 Supervisor、Executor 与 Updater 的独立服务单元。Supervisor 从受保护的入口进入维护域，按当前版本在开放域启动 Runtime，持有其进程句柄和试运行计时器。只有 Supervisor 决定何时重启 Runtime。

```mermaid
sequenceDiagram
  participant R as Runtime
  participant D as SQLite
  participant X as Executor
  participant B as Bash
  R->>D: 写入 script_id 和已派发意图
  R->>X: submit(script_id, digest, body)
  X->>X: 登记作业和启动意图
  X->>B: 检查并执行同一份脚本
  X-->>R: job_id 和输出游标
  B-->>X: 输出与退出状态
  R->>X: 重新连接，查询 job_id
  X-->>R: 续传输出和终态
  R->>D: 提交观察和消费位置
```

Runtime 自身重启不停止独立 Executor 或其作业。版本组合要求替换 Executor 时，先排空它持有的作业，不能宣称已把 PTY 自动迁移到新进程。

## IPC v1

本地使用 Unix domain stream socket。每帧为 4 字节大端长度加 UTF-8 JSON，首版单帧上限 1 MiB。大输出拆块，二进制块按显式编码转交。这个协议只在本地进程间使用，模型看不到 JSON 包装。

```json
{"v":1,"id":"req-42","op":"job.read","args":{"job_id":"j4","after":7}}
```

```json
{"v":1,"id":"req-42","ok":true,"result":{"state":"running","cursor":8,"chunks":[{"seq":8,"stream":"stdout","text":"12\n"}]}}
```

- `/run/agent-os/cli.sock` 由 Runtime 接收普通 CLI 请求。接管期对写入请求明确返回暂时不可用或由持久队列接收。不能对未落盘的请求报成功。
- `/run/agent-os/jobs.sock` 由 Executor 接收 `submit / inspect / read / input / cancel`。同一 `script_id` 与同一摘要重投返回已知状态，摘要不同返回冲突。
- `/run/agent-os/control.sock` 由 Supervisor 接收更新准备、Updater 的候选就绪通知、状态查询和 Runtime 的健康信号。普通 CLI 没有批准、指定任意安装地址或标记健康的接口。
- `/run/agent-os/vault.sock` 接收本机程序提交的提供方标识和请求负载。Vault 按固定源站注入认证头并流式返回响应，不提供读密钥、改配额或覆盖目标的接口。可选 HTTP 兼容入口复用同一处理逻辑。
- 调度相关连接握手交换协议范围、启动 ID 和调度代号（见 [04](04-state-and-replay.md)）。旧代号的变更请求失效。Vault 的调用权独立于调度代号，按提供方配置授予本机程序。协议不兼容时保持稳定版本并记录原因。权限边界见 [05](05-root-and-gateway.md)。

## 生命周期与限额

1. 恢复状态，递增调度代号以取得唯一前台调度权，先向 Executor 核对未完成作业，再接收新决策。
2. 每个 Bash 有自己的进程组和记录。非交互模式并发读取两条输出流，避免子进程因管道写满挂起。后台作业必须在 Executor 中登记才承诺重连。
3. 每作业设置输出空间预算，超额保留首尾和删除区间。PTY 按终端语义返回，不能声称能分辨两条原始流。
4. Runtime 收到排空请求时停发新的生成与脚本，保存游标和未确认动作，输出接管清单。启用新实例后只允许当前调度代号认领未派发任务。

---

[上一篇](02-terminal-events.md) · [提案索引](README.md) · [下一篇](04-state-and-replay.md)

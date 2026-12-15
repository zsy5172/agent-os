---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 03 · Rust 运行时与进程边界

## 进程与所有权

所有项目自研系统程序使用 Rust。首版按 Cargo workspace 组织，提交 `Cargo.lock`、固定工具链和发行构建参数。Linux、gVisor（runsc）、Bash、systemd 和镜像制作工具使用上游实现。

| crate | 产物与边界 |
| --- | --- |
| `protocol` | 事件、IPC 信封、版本清单与兼容版本。无网络、无数据库依赖 |
| `providers` | 各家模型的请求映射、流式收集与终止原因。只产出观察或正文 |
| `database` | SQLite 事务、迁移、检查点及恢复查询 |
| `runtime` | `agent-runtime`。在宿主接收事件，组装上下文，管理主会话和多个环境，原生模式下提交脚本 |
| `shell` | `agent-executor`。宿主独立服务管理 runsc、作业、PTY、输出缓冲和终态。绝不在宿主 Bash 执行模型正文 |
| `cli` | `agent`。沙箱内的参数、标准输入输出及 IPC 客户端 |
| `updater` | `agent-updater`。检查指定仓库的正式 Release、规划组件和下载，清单校验代码也供 Supervisor 复核。随系统镜像发布，不依赖 Runtime 或模型服务 |
| `supervisor` | `agent-supervisor`。启动、写入备用槽和候选启动项、切换、独立健康检查、回退。与 Runtime 分开发布 |
| `vault` | `agent-vault`。可选的静态凭据服务，由宿主 systemd 启动。负责源站绑定、额度检查、认证和 TLS 代发 |
| `recovery` | 早期启动时校验并选择系统组合，核验宿主启动策略。常规更新不写系统槽，只在救援时从救援副本恢复。静态构建，不依赖 Runtime 数据库可用 |
| `xtask` | 在开发机与 CI 共用的构建、制镜与验证命令 |

首版使用 Tokio 调度异步任务，HTTP 客户端可选 reqwest + rustls（`vault` 和 Supervisor 的发布核验客户端编译内置 `webpki-roots` 或固定根锚点，不读系统证书目录），结构化数据使用 serde，SQLite 使用 rusqlite 独立写入线程。禁止在异步任务里持有事务等待模型响应。

## 模型与完整 Agent 的边界

`ModelProvider` 负责一次生成，原生 Agent 自己决定下一步。`AgentBackend` 负责一次完整的会话交互，允许后端自己执行多轮工具操作。L1 直接复用 Shell 和作业接口。L2、L3 共享 [13](13-agent-backends.md) 的进程适配器，按能力逐步实现。Runtime 始终持有设备收件箱、前台调度权和出站队列。

## 一个 Runtime，多份执行环境

Runtime 在宿主决定把作业发往哪个环境，独立的 Executor 持有进程和终端。二者通过宿主私有 IPC 交接，Runtime 更新不重建沙箱。每个环境是单独创建的 runsc 根容器，有独立的 Sentry、挂载和网络。内层 Docker 的子容器属于同一个环境。

```mermaid
flowchart TD
  S[宿主 Supervisor] --> R[Rust Runtime]
  R --> D[SQLite 与收发队列]
  R --> X[宿主 Executor]
  X --> A[runsc 实例 main]
  X --> B[runsc 实例 lab]
  A --> W1[工作区 main]
  B --> W2[工作区 lab]
  R --> V[可选 Vault 或上游网关]
```

1. Supervisor 启动唯一 Runtime，systemd 独立管理 Executor、Updater 和可选 Vault。Runtime 恢复调度代号，向 Executor 对账。环境名只用于展示，派发携带稳定 ID 与本次启动代次。
2. Executor 据 [14](14-sandboxes.md) 分配目录、资源和独立的 runsc ID。使用绝对 bundle 路径和参数数组调用固定版本的 runsc。后台启动使用独立日志句柄，避免长寿命进程继承等待 EOF 的管道。
3. 原生正文按 [01](01-shell-protocol.md) 在目标环境内检查和执行。宿主只保存原文和摘要，透过同一代次的沙箱进程交付原始字节。检查后目标被重建时，旧派发失效。没有宿主执行的降级路径。
4. 每个沙箱内的 CLI 连接本环境专属的转发进程。Executor 通过该沙箱独占的长连接（以 runsc exec 启动桥接进程，使用双向标准流）关联身份。连接中断时重新握手并按回执对账。沙箱内 root 可控制本环境的进程与输出，不能据其自报身份切换环境或确认更新。

## IPC v1

宿主进程之间使用 Unix domain stream socket，跨沙箱的专属桥接流复用同一帧协议。每帧为 4 字节大端长度加 UTF-8 JSON，首版单帧上限 1 MiB。大输出拆块，二进制块按显式编码转交。这个协议只在本地进程间使用，模型看不到 JSON 包装。

```json
{"v":1,"id":"req-42","op":"job.read","args":{"job_id":"j4","after":7}}
```

```json
{"v":1,"id":"req-42","ok":true,"result":{"state":"running","cursor":8,"chunks":[{"seq":8,"stream":"stdout","text":"12\n"}]}}
```

- 沙箱内 `/run/agent-os/cli.sock` 只连接本地转发进程。宿主根据连接附加身份并限制可用操作。默认只允许主环境回复、等待和管理其子环境。子环境可以报告作业结果，不能操纵其他会话。
- 宿主 `jobs.sock` 由 Executor 接收 `submit / inspect / read / input / cancel` 及环境生命周期请求。以调度代号、环境 ID、环境代次和脚本 ID 校验请求，旧代号不能修改状态。同一脚本重投复用原回执，目标或摘要改变时报冲突。
- 宿主 `control.sock` 由 Supervisor 接收升级提示和健康证据。`vault.sock` 只接收提供方与请求负载。两者和 runsc 控制目录均不挂入沙箱。授权的模型请求经独立通道转发，见 [05](05-root-and-gateway.md)。
- 每次握手交换协议范围、宿主启动 ID 和调度代号。脚本与日志按帧传输，大对象分片后验证总长度和摘要。协议不兼容时保持稳定版本。

## 生命周期与限额

1. 恢复状态，递增调度代号以取得唯一前台调度权，先向 Executor 核对未完成作业，再接收新决策。
2. 每个 Bash 有自己的进程组和记录。非交互模式并发读取两条输出流，避免子进程因管道写满挂起。后台作业必须在 Executor 中登记才承诺重连。
3. 每作业设置输出空间预算，超额保留首尾和删除区间。PTY 按终端语义返回，不能声称能分辨两条原始流。
4. Runtime 收到全局排空请求时停发新的生成与脚本，保存游标和未确认动作，输出接管清单。启用新实例后只允许当前调度代号认领未派发任务。

---

[上一篇](02-terminal-events.md) · [提案索引](README.md) · [下一篇](04-state-and-replay.md)

---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 03 · 一个 Rust 服务管理多个独立实例

## 一个服务，两种入口

宿主只运行一个自研服务 `agent-os`，内嵌管理页、SQLite、模型适配和实例调度。每个启用的实例对应一个 Tokio 任务，独立处理来信、决策和作业。等待模型时不持有数据库事务或全局锁。

每台电脑内只有一个项目提供的程序 `agent`，同时承担 CLI、脚本执行和消息转发。每个实例由单独的 gVisor Sentry 隔离。宿主通过 Rust 进程 API 调用本机 `runsc`，固定可执行文件和参数格式。

```mermaid
flowchart TD
  M[管理员浏览器] --> R[Rust Runtime]
  R --> DB[本地 SQLite]
  R --> P[模型接口]
  R -->|runsc| A[实例 A]
  R -->|runsc| B[实例 B]
  A --> WA[工作区 A]
  B --> WB[工作区 B]
```

## 最小生命周期

实例 ID 代表长期身份，`epoch` 标识该实例的某一次启动。每次启动都分配新的完整 runsc ID。只重启管理服务时沿用仍存活的那一代。工作区和系统目录的保留规则见 [06](06-system-images.md)。

| 目的 | 宿主调用及约束 |
| --- | --- |
| 启动 | 用固定 [OCI 模板](https://gvisor.dev/docs/user_guide/quick_start/oci/) 生成独立 bundle，先记录启动意图，再执行 `runsc run --detach --bundle <绝对路径> <ID>` |
| 核对 | 用 `runsc state <ID>` 比对运行状态、完整 ID、bundle 路径与本地记录，探测 CLI 就绪后才开始派发 |
| 运行命令 | `runsc exec --cwd /workspace <ID> /usr/bin/agent run-script`。并发消费两条输出流，等待命令退出 |
| 停止 | 停止派发，使用 `runsc kill <ID> TERM` 请求退出。超时再强制停止，确认退出后用 `runsc delete <ID>` 清理运行状态 |

表中省略全局参数。每次调用都在子命令前明确传入同一宿主私有 `--root` 和 `--platform=systrap`，网络与文件系统模式由模板固定。管理命令的工作目录、环境变量和日志句柄由宿主设置。分离启动的长寿命进程不得继承等待完成的输出管道。宿主始终按参数数组启动 runsc，模型正文不进入宿主 Shell。

## 脚本与控制请求分流

- **脚本**。每次用新的非交互 `runsc exec`。经 stdin 发送字节长度和原始脚本，写完关闭输入。未收齐声明长度就断流时放弃该次执行，避免把残缺脚本交给 Bash。执行入口按 [01](01-shell-protocol.md) 对同一份内容检查和执行，Bash 的 stdin 默认为空。脚本转后台时继续读取同一个进程。取消时按作业号请求本机执行入口停止进程组，断开输出流不代表作业已停止。
- **CLI**。另用一个双向 `runsc exec` 启动 `agent bridge`，在实例内监听本地 Unix socket。转发程序通过标准流交换有长度限制和请求 ID 的帧。宿主从连接取得实例和代次，按本实例查找消息、作业和会话。普通命令打印任何内容都不能触发回复或重置。重连时作废旧连接。

## 服务重启

同一数据目录只允许一个 Runtime 持有进程锁。宿主服务管理器应把每个沙箱及其辅助进程置于独立的生命周期范围，避免停止 Runtime 时一并清理。重启后先核对存活实例并恢复 CLI 连接。状态异常时暂停该实例，不能仅凭一次查询失败再开一个写入者。

`runsc state` 只能帮助判断环境是否存活。已断开的作业输出流不保证可以重接。缺少可靠终态时按 [04](04-state-and-replay.md) 记录 `unknown`，不重新执行原脚本。

---

[上一篇](02-terminal-events.md) · [提案索引](README.md) · [下一篇](04-state-and-replay.md)

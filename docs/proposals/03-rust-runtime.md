---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 03 · 一个 Rust 服务管理多个独立实例

## 一个服务，两种入口

宿主只运行一个自研服务 `agent-os`，内嵌管理页、SQLite、模型适配和实例调度。每个启用的实例对应一个 Tokio 任务，独立处理来信、决策和作业。等待模型时不持有数据库事务或全局锁。

每台电脑内只有一个项目提供的程序 `agent`。它随宿主软件包发布，只读挂到 `/opt/agent-os`。实例启动时它以 `agent init` 作为 PID 1 托管脚本和作业，模型调用它时它是 CLI。每个实例由单独的 gVisor Sentry 隔离。宿主通过 Rust 进程 API 调用本机 `runsc`，固定可执行文件和参数格式。

```mermaid
flowchart TD
  M[管理员浏览器] --> R[Rust Runtime]
  R --> DB[本地 SQLite]
  R --> P[模型接口]
  R -->|runsc| A[实例 A 的 agent init]
  R -->|runsc| B[实例 B 的 agent init]
  A -->|实例专属 socket| R
  B -->|实例专属 socket| R
  A --> WA[工作区 A]
  B --> WB[工作区 B]
```

## 最小生命周期

实例 ID 代表长期身份，`epoch` 标识该实例的某一次启动。每次启动都分配新的完整 runsc ID。只重启管理服务时沿用仍存活的那一代。工作区和系统目录的保留规则见 [06](06-system-images.md)。

| 目的 | 宿主调用及约束 |
| --- | --- |
| 启动 | 用固定 [OCI 模板](https://gvisor.dev/docs/user_guide/quick_start/oci/) 生成独立 bundle，进程为 `/opt/agent-os/bin/agent init`，把该实例专属的 socket 目录挂到 `/run/agent-os/host`。先记录启动意图，再执行 `runsc run --detach --bundle <绝对路径> <ID>` |
| 核对 | 用 `runsc state <ID>` 比对运行状态、完整 ID、bundle 路径与本地记录。init 连上宿主并完成握手后才开始派发 |
| 连接 | 宿主为每个实例在 `<data>/sockets/<实例 ID>/` 下监听一个 Unix socket。挂进沙箱的是目录而不是 socket 文件，宿主重建 socket 后沙箱仍能连上。宿主按接受连接的 socket 判定实例，不信任连接方自报的实例 ID。握手交换代次和协议版本，拒绝旧代次 |
| 停止 | 停止派发，`runsc kill <ID> TERM` 请 init 结束全部作业后退出。超时再强制停止，确认退出后用 `runsc delete <ID>` 清理运行状态 |

表中省略全局参数。每次调用都在子命令前明确传入同一宿主私有 `--root` 和 `--platform=systrap`，启动时另加 `--host-uds=open`，网络与文件系统模式由模板固定。管理命令的工作目录、环境变量和日志句柄由宿主设置。分离启动的长寿命进程不得继承等待完成的输出管道。宿主始终按参数数组启动 runsc，模型正文不进入宿主 Shell。

若所用 runsc 版本或平台上宿主 socket 未通过验证，改用 `runsc exec <ID> /opt/agent-os/bin/agent bridge` 在宿主与 init 之间转发同样的帧。桥接本身不保存状态，断开后由宿主重建，协议不变。

## 实例内的 init

`agent init` 是实例内所有脚本和作业的父进程。它不依赖宿主进程存活，Runtime 重启时作业照常运行。宿主与 init 之间交换有长度限制和请求 ID 的帧。

- **脚本**。Runtime 发送作业 ID、代次、决策代号、字节长度和原始脚本。未收齐声明长度就断流时丢弃该帧，不把残缺脚本交给 Bash。init 按 [01](01-shell-protocol.md) 检查和执行，工作目录为 `/workspace`，Bash 的 stdin 默认为空。同一作业 ID 重发时返回已知状态，内容不同则返回冲突。
- **输出**。stdout 和 stderr 按块写入实例内限量的 tmpfs 暂存区，每块带序号。Runtime 按游标读取，入库后确认，init 才回收这些块。暂存区满时丢弃最早的未确认块，读取时标出缺口。
- **作业**。脚本转后台后仍由 init 托管。取消时按作业号停止进程组，断开连接不代表作业已停止。用 `--restart` 启动的作业退出后由 init 按退避重启。init 同时回收孤儿进程。
- **CLI**。`agent` 命令直接连接挂进来的宿主 socket。宿主按代次查找本实例的消息、作业和会话，确认持久化之前不报成功。宿主暂时不可用时短暂等待，仍不可用就返回明确的暂时性错误。普通命令打印任何内容都不能触发回复或重置。

init 和它报告的内容属于实例自己的信任范围。实例内 root 可以杀掉作业或改写暂存区，影响只限于本实例的记录。init 退出会使沙箱停止。Runtime 把未结束的作业记为 `unknown`，用原系统目录启动新一代，投递一次注明原因的 `system.booted`。反复发生时退避并暂停该实例。

## 服务重启

同一数据目录只允许一个 Runtime 持有进程锁。每个沙箱放在独立的 cgroup 范围内，例如使用 systemd cgroup 驱动时各自的 scope，停止 Runtime 时不会一并清理。重启后重新监听各实例的 socket，逐个核对存活实例。init 按退避重连，Runtime 按已派发作业查询状态和最后游标，补齐输出与终态。

`runsc state` 只能判断环境是否存活。沙箱已停止、init 不认识该作业或暂存区出现缺口时，按 [04](04-state-and-replay.md) 记录 `unknown` 或标出缺口，不重新执行原脚本。状态异常时暂停该实例，不能仅凭一次查询失败再开一个写入者。

## 工具目录的版本

宿主把软件包里的工具目录按版本复制到数据目录，例如 `<data>/tools/<version>/`。实例启动时绑定当时的版本，运行中的实例一直使用它，直到停启或重置。仍被引用的版本不删除。init 协议带版本号，新 Runtime 至少兼容上一版本的 init，见 [09](09-build-and-release.md)。

---

[上一篇](02-terminal-events.md) · [提案索引](README.md) · [下一篇](04-state-and-replay.md)

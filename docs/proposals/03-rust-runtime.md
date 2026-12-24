---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-24
---

# 03 · 一个 Rust 服务管理多个独立实例

> 本篇描述现行的 gVisor 做法。[25](25-instance-isolation.md) 提议改用 KVM 虚拟机或容器，实现并验收后再更新本篇。

## 一个服务，两种入口

Main 运行唯一的 Runtime（`agent-os serve`），内嵌管理页、数据库访问、模型适配和实例调度。数据库默认是数据目录里的一份本地 SQLite，也可以在配置里改用远端 PostgreSQL，见 [04](04-state-and-replay.md)。每个启用的实例对应一个 Tokio 任务，独立处理来信、决策和作业。等待模型时不持有数据库事务或全局锁。

下图为单机路径。按 [18](18-execution-nodes.md) 扩展时，Main 保留模型循环和数据库，实例启动器、工作区访问及标准流由所属节点提供。内置 `local` 直接调用，远端 Node 通过 [19](19-node-connection.md) 主动连接 Main。本文的宿主启动操作发生在实例所在的 Linux 上。

每个 gVisor 实例启动 Debian 13，systemd 是唯一的 PID 1。它管理系统服务和日志，收养孤儿进程。`agent.service` 运行只读工具目录中的 `agent daemon`，负责宿主派发的脚本和本机 CLI。这个 unit 不自动重启，daemon 一旦退出，systemd 就关机，宿主按沙箱意外停止处理，所以每一代只有一个 daemon。实例里的程序在后台还是作为服务运行，由 Agent 用普通 Linux 工具自己安排，与宿主无关。宿主通过固定参数调用 `runsc`。

```mermaid
flowchart TD
  M[管理员浏览器] --> R[Rust Runtime]
  R --> DB[(本地 SQLite 或远端 PostgreSQL)]
  R --> P[模型接口]
  R <-->|bridge A| A[实例 A 的 daemon]
  R <-->|bridge B| B[实例 B 的 daemon]
  A --> X[A 的脚本和作业]
  B --> Y[B 的脚本和作业]
```

## 最小生命周期

实例 ID 代表长期身份，`epoch` 标识该实例的某一次启动。每次启动都分配新的完整 runsc ID。只重启管理服务时沿用仍存活的那一代。工作区和系统目录的保留规则见 [06](06-system-images.md)。

| 目的 | 宿主调用及约束 |
| --- | --- |
| 启动 | 记录启动意图，用 [OCI 模板](https://gvisor.dev/docs/user_guide/quick_start/oci/) 指定 `/sbin/init`，执行 `runsc run --detach --bundle <绝对路径> <ID>` |
| 核对 | 用 `runsc state <ID>` 比对运行状态、完整 ID、bundle 路径和本地记录。查询失败时暂停该实例，不另开写入者 |
| 连接 | 宿主启动 `runsc exec <ID> /opt/agent-os/bin/agent bridge`，以非 TTY 标准流和 daemon 双向通信，握手成功后才派发 |
| 停止 | 先记录停机意图并停止派发，再用 `runsc exec <ID> /usr/bin/systemctl --no-block poweroff` 请求 systemd 关机。`runsc kill` 不接受 SIGRTMIN+4 这类实时信号，所以不用信号。超时后用 `runsc kill <ID> KILL` 强制停止。确认退出后清理沙箱 |

宿主使用私有 `--root`、`--platform=systrap` 和 `--in-sandbox-cgroup=v2`，以参数数组调用 runsc。模型正文不进入宿主 Shell。

## 每个实例一条双向连接

`agent daemon` 在实例内监听 Unix socket。CLI 和 bridge 通过各自的本机 socket 连接 daemon，权限见 [05](05-root-and-gateway.md)。bridge 在专用 socket 与标准流之间转发帧，诊断写入 stderr。宿主无需挂入 socket 目录。每个实例独立建立连接，协作服务走普通网络，不能通过网络访问控制协议。

- **身份**。Runtime 按自己请求建立的 bridge 及所属节点的当前会话绑定实例 ID、完整 runsc ID 和代次。握手核对代次及协议版本。每次重连使用新的连接标识，只保留新连接，拒绝旧连接迟到的控制请求。实例自报的标识不能冒充其他实例。只有被授予管理权的实例能在管理命令里指定其他实例，见 [17](17-main-agent.md)。
- **传输**。帧带类型、请求 ID 和受限的字节长度。脚本、输出和 CLI 回执共用连接。Codex 后端的执行通道另用 `runsc exec` 建立，见 [13](13-agent-backends.md)。脚本未收齐就断开时丢弃残片。普通作业输出永远只作数据。
- **可用性**。daemon 在本机处理作业状态、取消和暂存输出。查看已归档的输出时向宿主补读，按序号合并。断线时明确标出暂不可读的范围。依赖宿主的操作经 bridge 发送，宿主持久化后才确认。未发出时返回暂时不可用，已发出但未收到回执时用原请求 ID 查询，无法确认则报 `unknown`。

### 避免慢消费者拖住作业控制

两端各自并发读写。按控制消息、脚本、作业输出分设有界队列。写端只在帧边界切换，优先发送取消、确认和心跳，其他流轮流发送有大小上限的数据块。调度时保留普通流的发送机会。

读端只解析和分发帧，不在读循环中等待慢消费者。作业输出积压时保留在暂存区，按游标补读。只有一处例外：宿主等待入库的作业事件占满队列时，暂停读取这条连接，有空位再继续，不因此断开，否则重连会重发全部未确认的输出。反方向的派发、取消和确认照常发送。无法接收完整脚本时明确失败，禁止执行片段。若控制队列耗尽或底层连接持续无法写入，关闭该连接并按下文重连，不静默丢弃控制帧。

## 实例内的作业

daemon 只运行宿主派发的脚本，负责检查、执行、进程组和输出。作业就是这些脚本，作业号由宿主分配，实例内不能另建作业。

- **派发**。Runtime 发送作业 ID、代次、决策代号和脚本原文。daemon 按 [01](01-shell-protocol.md) 在 `/workspace` 执行。重复的作业 ID 返回已知状态，内容不同则报冲突。daemon 在宿主确认终态前不会丢弃作业记录。一代只有一个 daemon，它不认识的作业就是没有收到过的作业，宿主可以用原作业号再发，见下文。
- **退出与输出**。stdout 和 stderr 共用递增块序号。顶层 Bash 退出后做一次有界补读，随即结算观察，作业到此结束。仍持有管道的后台进程只被排空，输出不保存，见 [01](01-shell-protocol.md#前台什么时候结束)。
- **取消**。向作业的进程组发送 TERM，宽限期后组内仍有进程就发送 KILL。顶层进程先退出不影响补发。
- **断线暂存**。未确认块暂存在 daemon 内存中。超过上限时丢弃最早的块并记录缺失范围。退出记录单独保留至确认。

## 断线、重启与恢复

同一数据目录只允许一个 Runtime 持有进程锁。使用 PostgreSQL 时，Runtime 还在数据库中持有咨询锁，同一数据库的同一 schema 只允许一个 Runtime 写入。每个沙箱及其辅助进程放在独立于 Runtime 服务的 cgroup 中。停止服务时允许 bridge 退出，保留 daemon 和作业。

远端节点暂不可达时，保持原代次和在途作业，先按 [18](18-execution-nodes.md) 核对节点与实例。网络超时不能判定进程退出或作业未收到。

1. **仅连接中断**。Runtime 退避重建 bridge。核对实例和协议后，查询派发中的脚本，从已提交游标继续读取。daemon 不认识的脚本没有收到过，用原作业号重新派发。断线期间新生成的脚本等重连后再发。只重连时不改变代次。
2. **Runtime 重启**。先按本地记录核对各实例，再走同一重连流程。按 [04](04-state-and-replay.md) 提交输出、缺口和终态后确认。`runsc state` 只能说明实例状态，不能证明脚本成功。握手失败时保留沙箱，暂停派发并在管理页显示原因，之后握手成功即恢复派发。
3. **daemon 或 PID 1 退出**。daemon 退出会让实例关机，两种情况都表现为沙箱停止。确认旧沙箱停止并核对停机意图后，按 [14](14-sandboxes.md) 结算旧作业。仍启用且无在途操作时，用原系统目录启动新一代。

daemon 的报告属于实例自己的信任范围。本机 root 可以干预本机作业与暂存内容。宿主始终按绑定实例限制请求范围。

## 工具目录的版本

宿主按版本保存工具目录。每次启动绑定当时的版本，引用中的目录不能删除。bridge 与 daemon 使用同一目录。Runtime 与 daemon 独立声明支持的 IPC 协议版本范围，选择双方共同支持的最高版本。即使软件相隔多个发行版，只要协议兼容就能接回。无交集时保留实例和作业，暂停新派发，管理页提示管理员安排停启，见 [09](09-build-and-release.md)。

---

[上一篇](02-terminal-events.md) · [提案索引](README.md) · [下一篇](04-state-and-replay.md)

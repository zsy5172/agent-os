---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# Runtime 实现：init、bridge、runsc 驱动与模型循环

本篇记录 [12](../proposals/12-implementation-plan.md) 中 P0 到 P2 的 Runtime 部分如何实现：实例内的 `agent`（init、bridge 与 CLI）、宿主与 init 之间的帧协议、gVisor runsc 驱动、联网、原生模型循环和提醒。它替换 [管理端后端](admin-backend.md) 中的两个替身：未实现的 runsc 驱动和缺失的模型循环。提交、测试环境、结果和限制记在文末。

提案没有规定、由本实现自定的细节都标了“自定”，汇总在[自定的默认值](#自定的默认值)。

## 范围

| 提案 | 本篇实现 |
| --- | --- |
| [01](../proposals/01-shell-protocol.md) | 回答正文即脚本，只做 `bash -n` 检查，静态 Bash 执行，stdin 接空设备，顶层退出即结算前台 |
| [02](../proposals/02-terminal-events.md) | 收件箱、等待、打断与转后台、作业、提醒、回执，`agent` CLI 的非扩展命令 |
| [03](../proposals/03-rust-runtime.md) | `agent init` 作为 PID 1、`agent bridge`、帧协议与版本协商、分级队列、断线暂存与续读、重连 |
| [04](../proposals/04-state-and-replay.md) | 生成记录、派发条件、输出确认、启动通知去重、上下文构造、压缩、请求失败处理、轮数上限 |
| [05](../proposals/05-root-and-gateway.md) | 本机控制 socket 与 `SO_PEERCRED`、runsc 参数、实例网络与宿主访问边界 |
| [06](../proposals/06-system-images.md) | 宿主检查、基础系统归档解包、三类目录、OCI 模板、启动脚本、CNI 联网、cgroup 限额 |
| [14](../proposals/14-sandboxes.md) | 六种启动原因、`agent reset`、init 退出后恢复 |
| [15](../proposals/15-memory.md) | 窗口开头的记忆快照、压缩前提醒、`memory.changed` 随下一批事件交付 |

不在本篇：[13](../proposals/13-agent-backends.md) 的 L2、L3（`agent backend`）、交互终端作业（`--pty`、`agent job input`）、可选的单一 `bash` 工具通道、Responses 接口的消息阶段、模型代理、发布流水线。见[限制](#限制)。

## 代码结构

```text
crates/agent-os/
  src/bin/agent.rs            实例内程序 agent：init、bridge 与 CLI 的入口
  src/protocol.rs             宿主与 init 之间的帧和消息
  src/guest/                  实例内的实现
    init.rs                   PID 1：socket、连接、派发、信号、启动脚本
    jobs.rs                   作业：脚本检查与执行、进程组、输出块、暂存、常驻作业的退避重启
    reaper.rs                 收尸：SIGCHLD 后 waitpid，待领表
    bridge.rs                 agent bridge：标准流与 bridge socket 之间转发字节
    cli.rs                    agent 的用户命令
  src/supervisor/
    mod.rs                    驱动接口
    conn.rs                   宿主侧的 init 连接：握手、读写任务、确认、CLI 调用
    runsc.rs                  runsc 驱动
    oci.rs                    OCI 模板
    rootfs.rs                 基础系统归档与系统目录
    network.rs                网络命名空间、CNI 与宿主访问边界
    launcher.rs               沙箱启动器：runsc，以及只供测试的宿主进程启动器
    sandbox.rs                真实驱动：启动、接回、停止、用量、init 退出事件
    sim.rs                    进程内模拟驱动（开发和前端联调）
  src/runtime/
    mod.rs                    每实例一个循环任务的管理
    agent_loop.rs             原生模型循环：唤醒、推理、派发、打断、等待
    context.rs                请求构造、窗口、记忆快照、压缩
    provider.rs               模型接口适配：openai、anthropic
    host_api.rs               处理实例内 CLI 经 bridge 发来的请求
    schedule.rs               提醒
    store_ext.rs              循环、作业与提醒用到的数据库操作
scripts/
  build-tools.sh              构建工具目录（静态 agent 与静态 Bash）
  build-rootfs.sh             用 mmdebstrap 构建 Debian 13 基础系统归档
  build-test-rootfs.sh        用 busybox 构建测试用的最小基础系统归档
```

`agent` 与宿主服务在同一个包里，是第二个二进制（自定）。两者共用协议代码，集成测试可以直接取得 `agent` 的路径。发布时 `agent` 以 musl 静态链接构建，见[工具目录](#工具目录与基础系统)。

## 帧协议

bridge 连接是一条字节流，init 与宿主在上面交换帧（[03](../proposals/03-rust-runtime.md)）。

```text
u32 总长度（大端，不含自身） | u32 头长度 | 头：JSON | 负载：原始字节
```

- 总长度上限 1 MiB（自定）。超长或无法解析的帧视为协议错误，关闭连接，不跳过。
- 头是带 `t` 字段的 JSON 对象，`t` 是消息类型。请求带 `req`，作业相关消息带 `job`。脚本原文和输出数据放在负载里，不经 JSON 转义。
- 协议版本是整数，当前为 1。握手时宿主发送自己支持的范围，init 选择双方共同的最高版本；无交集时 init 回复错误并说明自己的范围，宿主暂停该实例的新派发，管理页显示原因。

| 方向 | 消息 | 用途 |
| --- | --- | --- |
| 宿主 → init | `hello` | 实例 ID、代次、完整 runsc ID、连接编号、协议范围 |
| init → 宿主 | `hello_ok`、`hello_err` | 选定版本、init 的代次、启动脚本状态 |
| 宿主 → init | `dispatch` | 作业 ID、代次、决策代号，负载为脚本原文 |
| init → 宿主 | `dispatched` | 已接收或已知作业的当前状态，内容不同时报冲突 |
| init → 宿主 | `job_started` | 本机 CLI 或启动脚本创建的作业 |
| init → 宿主 | `output` | 作业 ID、块序号、流，负载为数据 |
| init → 宿主 | `gap` | 暂存满时丢弃的块区间 |
| init → 宿主 | `top_exit` | 顶层进程退出：退出码或信号、观察游标 |
| init → 宿主 | `run_exit` | 常驻作业某一次运行退出及运行序号 |
| init → 宿主 | `job_end` | 所有写端关闭，最终块序号 |
| 宿主 → init | `ack` | 某作业已提交到某块序号；或已提交顶层退出、流结束 |
| 宿主 → init | `cancel`、`query` | 取消作业、查询作业状态 |
| init → 宿主 | `call` | 实例内 CLI 需要宿主处理的命令 |
| 宿主 → init | `result` | `call` 的结果 |
| 双向 | `ping`、`pong` | 心跳 |

### 队列与优先级

两端各有一个写任务，从两个有界队列取帧：控制队列（握手、确认、取消、心跳、CLI 调用与结果、退出与结束）和数据队列（脚本、输出、缺失区间）。写任务优先取控制帧，每发送一个数据帧就重新检查控制队列。输出按最多 64 KiB 切块，所以控制帧最多等一个数据块。读任务只解析和分发，处理函数要么很快，要么交给单独的任务。控制队列满或底层写入 30 秒无进展时关闭连接，按[重连](#重连与恢复)处理（自定的时间）。

## 实例内：agent

`agent` 按调用方式区分角色：`agent init` 是 PID 1，`agent bridge` 是宿主经 `runsc exec` 启动的转发器，其余子命令是 CLI。

### init

- **目录与 socket**。在新的 `/run` 下创建 `/run/agent-os/`（`0700`），监听 `bridge.sock` 和 `cli.sock`（均 `0600`）。接受连接后用 `SO_PEERCRED` 核对 UID 0，无法确认时拒绝。两个 socket 分开：CLI 入口只接受 CLI 请求，宿主派发帧只从 bridge 入口接受（[05](../proposals/05-root-and-gateway.md)、A32）。监听描述符和连接都带 `CLOEXEC`，子进程不继承。
- **收尸**。init 自己用 `fork`/`exec` 启动所有子进程，不用 Tokio 的子进程管理，收到 `SIGCHLD` 后循环 `waitpid(-1, WNOHANG)`。属于作业的进程把状态交给作业，其余是被收养的孤儿，直接回收。子进程在登记前就退出时，状态先存入待领表，登记时取回。
- **停止**。收到 `SIGTERM`（`runsc kill <ID> TERM`）后，对所有作业按取消顺序停止：置为停止、撤销重启定时器、向进程组发 `SIGTERM`，5 秒后发 `SIGKILL`（自定），全部退出后 init 退出。
- **连接**。一个时刻只有一条有效的宿主连接。新连接握手成功后，旧连接被关闭，旧连接迟到的请求不再处理。握手时核对宿主声明的代次与 init 启动参数中的代次，不一致时拒绝。

### 脚本执行

按 [01](../proposals/01-shell-protocol.md) 的执行算法。

1. 脚本原文写入 `/run/agent-os/scripts/<作业 ID>`（`0400`，tmpfs，随代次清空）。检查和执行时各自重新打开这个文件，作为描述符 3 交给 Bash，参数是 `/dev/fd/3`，因此两次读取都从头开始（提案允许 memfd 或继承的描述符，本实现用 tmpfs 文件加描述符，自定）。
2. 检查：`/opt/agent-os/bin/bash --noprofile --norc -n /dev/fd/3`。非零时只返回检查的输出和退出码，不执行。
3. 执行：同一路径去掉 `-n`。工作目录 `/workspace`，环境只有固定的几项：`PATH`、`HOME=/root`、`LANG=C.UTF-8`、`TERM=dumb`、`USER=root`、`AGENT_JOB=<作业 ID>`。不继承 init 的环境，因此没有 `BASH_ENV` 和导出的函数。stdin 接 `/dev/null`。进程以 `setsid` 成为新的会话和进程组首进程。
4. stdout 和 stderr 各一条管道。init 持续读取，按到达顺序编块，两条流共用递增的块序号。
5. 顶层 Bash 退出时（`waitpid` 收到），对两条管道做最多 50 毫秒的非阻塞补读（自定），以最后一块的序号作为观察游标，发送 `top_exit`。继续读取，直到两条管道都到 EOF，发送 `job_end`。后台子进程的退出不影响顶层退出码。

`AGENT_JOB` 让 CLI 知道自己由哪一个作业调用，`agent wait` 用它把等待意向关联到当前脚本。本机 root 可以伪造这个变量，影响只在本实例内。

### 作业与输出暂存

- **作业号**。宿主派发的脚本用 `j<N>`，`N` 在实例内递增，由宿主分配。本机 CLI 创建的作业用 `c<代次>.<n>`，启动脚本用 `b<代次>`（自定）。前缀不同，断线时本机创建也不会撞号（[03](../proposals/03-rust-runtime.md)）。
- **重复派发**。同一作业 ID、同样的脚本返回已知状态；脚本不同返回冲突。init 只记得本代的作业，宿主据此在恢复时只查询不重做。
- **暂存**。未确认的输出块保存在 init 内存中（init 位于 `/run` 所在的 tmpfs 之外，内存同样受实例的内存上限约束），总上限 16 MiB（自定）。超出时丢弃最早的未确认块，记录缺失区间。退出状态、观察游标和流结束单独保留，直到宿主确认。未确认的作业终态超过 1024 个时拒绝新作业（自定），已有进程的输出照常排空。
- **确认**。宿主在同一事务中写入块或缺失区间并推进游标，提交后发送 `ack`，init 释放这些块。新连接握手后，init 按作业重发所有未确认的块、区间和终态，宿主按 `(实例, 作业, 块序号)` 去重。
- **常驻作业**。`agent job start --restart` 的进程退出后，init 等待退避时间再拉起，从 1 秒起翻倍，上限 60 秒，运行超过 60 秒后退避复位（自定）。沿用作业号和输出块序号，运行序号加一。取消时先置为停止、撤销定时器，再停止进程组；重启回调先核对期望状态（A24）。
- **取消**。向进程组发 `SIGTERM`，5 秒后 `SIGKILL`。重复取消返回当前状态。

### 启动脚本

init 启动时，若 `/workspace/.agent/boot` 存在且可执行，且启动参数没有 `--skip-boot-script`，就以作业 `b<代次>` 运行一次。它按普通作业执行，不经过 `bash -n`（它是可执行文件，不一定是 Bash）。init 记住结果。重连握手时 `hello_ok` 带回启动脚本状态：`none`、`skipped`、`running`、或退出码与信号，因此重复的启动请求和重连都不会再次运行它（[06](../proposals/06-system-images.md)）。

### bridge

`agent bridge` 连接 `/run/agent-os/bridge.sock`，在 socket 与自己的 stdin、stdout 之间双向复制字节，诊断写入 stderr。socket 尚不存在时每 100 毫秒重试，最多 10 秒（自定）。它不解析帧，任何一端关闭即退出。

### CLI

CLI 连接 `/run/agent-os/cli.sock`，发送一帧请求，读取一帧结果，把结果的 stdout 和 stderr 原样写出，以结果的退出码退出。init 本地处理作业命令，其余命令经 bridge 交给宿主（`call`）。

| 命令 | 处理 |
| --- | --- |
| `agent help`、`agent version` | 本地。`version` 显示 CLI 版本和支持的协议范围 |
| `agent job start [--restart] -- PROGRAM ARG...` | 本地。直接用 argv 启动，不经 Shell，返回 `[job c3.1 started]` |
| `agent job list` | 本地，列出本代作业 |
| `agent job read ID [--after N]` | 宿主已确认的块从宿主补读，未确认的块从暂存读取，按序号合并。断线时只显示暂存部分，并注明暂不可读的范围 |
| `agent job cancel ID` | 本地 |
| `agent reply/progress/ask --to ID` | 宿主。从 stdin 读正文，返回 `[queued r9]` 或 `[delivered r9]` |
| `agent wait` | 宿主。登记本脚本的等待意向，CLI 立即退出 |
| `agent inbox` | 宿主。显示本实例最近 20 条来信（自定），不推进消费位置 |
| `agent history --after N` | 宿主。逐条显示序号大于 N 的会话记录，每条前加一行 `[seq N]`，一次最多 200 条（自定） |
| `agent schedule add/list/remove` | 宿主，见[提醒](#提醒) |
| `agent reset` | 宿主，见 [14](../proposals/14-sandboxes.md)。拒绝任何参数 |

需要宿主的命令在 bridge 未连接时返回“暂时不可用”（退出码 75）；已发出但连接中断、没有收到结果时返回“结果未知”（退出码 76），不自动重试（自定的退出码）。

## 宿主：runsc 驱动

### 宿主检查

服务启动时检查 `runsc` 能否执行、版本能否读取，工具目录中是否有可执行的 `bin/agent` 和 `bin/bash`，以及数据目录能否创建私有子目录。任何一项失败时，驱动进入不可用状态：启动类操作失败，实例进入 `error`，诊断显示在管理页，不执行任何脚本，也不转到宿主执行（A01）。

### 目录

```text
<data_dir>/
  runsc/                          runsc 的 --root（0700）
  workspaces/<workspace_id>/      工作区，挂到 /workspace
  instances/<id>/system/          实例系统目录，挂为根目录
  instances/<id>/bundles/<runsc_id>/config.json
  instances/<id>/logs/            runsc 与 init 的诊断输出
  netns/                          每代实例的网络命名空间挂载点
```

- **系统目录**。首次启动和重建时，从 `images_dir` 中对应基础系统的归档（`<名称>.tar.zst` 或 `<名称>.tar`）解包到同级的临时目录，旧沙箱确认停止后改名替换，新一代就绪后删除旧目录。解包保留权限和属主，不跟随链接，不写出归档根目录之外。普通停启复用原目录。
- **启动前核对**。系统目录和工作区存在、是目录、属于 root；工作区身份不符或缺失时停止并报告（[06](../proposals/06-system-images.md)）。
- 每次启动前把宿主 `/etc/resolv.conf` 中非回环的名称服务器写入系统目录的 `/etc/resolv.conf`，主机名写为 `device`（自定）。

### OCI 模板

宿主按固定模板生成 `config.json`，管理页的任何输入都不能直接进入其中。

- 进程：`/opt/agent-os/bin/agent init --instance <ID> --epoch <N>`，按需加 `--skip-boot-script`，UID 0，工作目录 `/`，`noNewPrivileges` 为假。
- 能力集：Docker 默认的 14 项能力（自定，提案只要求默认关闭原始套接字）。
- 根目录：系统目录，可写。
- 挂载：`/proc`、`/dev`、`/dev/pts`、`/dev/shm`、`/sys`（只读）；`/run` 为 tmpfs（`0755`）；`/tmp` 为 tmpfs（`1777`）；`/workspace` 绑定工作区（`nosuid,nodev`）；`/opt/agent-os` 只读绑定工具目录（`nosuid,nodev`）。
- 命名空间：pid、ipc、uts、mount、network。联网实例的 network 指向本代的命名空间文件。
- 资源：`cgroupsPath` 为 `/agent-os/<runsc ID>`，CPU 配额按核数乘 100 毫秒周期，内存上限，进程数上限。

### runsc 调用

全局参数固定为：`--root <data_dir>/runsc --platform=systrap --overlay2=none --network=none|sandbox`，加上 `--net-raw=false`。所有调用都用参数数组，不经 Shell。

| 目的 | 调用 |
| --- | --- |
| 启动 | 先记录启动意图（`begin_boot`），准备系统目录、网络和 bundle，再 `runsc run --detach --bundle <绝对路径> <ID>`，标准流接到日志文件 |
| 核对 | `runsc state <ID>`，比对状态、完整 ID 和 bundle 路径 |
| 连接 | `runsc exec <ID> /opt/agent-os/bin/agent bridge`，非 TTY 标准流 |
| 停止 | `runsc kill <ID> TERM`，在停止超时内轮询状态；强制时 `runsc kill <ID> KILL`。确认停止后 `runsc delete --force <ID>`，再清理本代网络 |
| 用量 | `runsc events --stats <ID>`，取 CPU、内存和进程数 |

启动成功后等待握手，然后等待启动脚本：在前台软超时内退出则记录退出码，否则记为“转为后台作业 b<N>”，启动操作照常完成。

### 网络

`network = "lan"` 的实例每代有自己的网络命名空间。宿主在 `<data_dir>/netns/<runsc ID>` 创建命名空间（新线程 `unshare(CLONE_NEWNET)` 后把 `/proc/thread-self/ns/net` 绑定挂载到该文件），调用 CNI 插件 `bridge`（带 `host-local` 地址分配）把它接入网桥 `aos0`，runsc 用 `--network=sandbox`。停止后调用 CNI `DEL`，卸载并删除命名空间文件。初始化失败时启动失败，不退回宿主网络（[06](../proposals/06-system-images.md)、A19）。

宿主访问边界用 iptables 实现（[05](../proposals/05-root-and-gateway.md)）：

- 链 `AOS-INPUT`（挂在 `INPUT`）：来自实例网段、目的为本机的包，只放行已建立的连接、DHCP 与 DNS（UDP/TCP 53），其余丢弃。这同时挡住管理端口和宿主上其他服务。
- 链 `AOS-FORWARD`（挂在 `FORWARD`）：来自实例网段、目的为 `169.254.0.0/16` 的包丢弃；实例之间、实例到外部的转发放行。

规则在服务启动时按固定参数建立，只增删本项目的链，不改动其他规则（自定的实现方式；提案只要求结果）。`network = "offline"` 的实例用 `--network=none`，仍可经 bridge 使用 CLI。

### 重连与恢复

- **仅连接中断**。宿主退避重建 bridge（1 秒起，上限 30 秒），握手后按作业补读和续读，代次不变，不重跑启动脚本。
- **服务重启**。核对时对每个启用的实例查询 `runsc state`：仍在运行且 bundle 一致就接回（不写启动通知）；已停止或不存在则结算旧作业，按启动原因重新启动。
- **init 退出**。连接中断且 `runsc state` 显示已停止，又没有停机、重置意图和在途操作时，删除旧沙箱、结算旧作业，以 `init_crash` 启动新一代。30 分钟内连续 5 次（自定）后不再自动恢复，实例进入 `error`。
- **启动原因**。`host_reboot` 与 `init_crash` 按宿主的 `/proc/sys/kernel/random/boot_id` 区分：上一代启动时记录了 boot id，与当前不同就是宿主重启。

## 宿主：模型循环

每个运行中的实例一个 Tokio 任务。任务不持有数据库事务或全局锁等待模型。

### 唤醒与调度

会话记录新增 `wake` 标记。来信、后台作业的完成、提醒和启动通知会唤醒；`memory.changed`、管理员取消作业等不单独唤醒，随下一批事件交付。实例记录已交付给模型的会话序号上界 `delivered_seq`。

循环的状态是管理页已有的 `waiting`、`thinking`、`executing`：

1. **等待中**。存在序号大于 `delivered_seq` 的唤醒记录，或上一段脚本没有请求等待，就开始推理；否则休眠，直到新记录到达。不轮询模型。
2. **生成中**。新的来信到达时取消当前请求，递增决策代号，记录一条“已取消”的生成，然后基于新的记录重新请求。其他事件不打断生成。
3. **执行中**。来信到达且脚本已运行满 10 秒宽限期，或脚本运行满 120 秒前台软超时，就把脚本转为后台作业：以当时已收到的输出写一条观察，注明转后台的原因和作业号，然后继续推理。作业结束时写一条 `[job jN done, exit 0]`，它会唤醒模型。作业结束、定时器等其他事件在执行中只排队。
4. **脚本结束**。顶层退出后写观察。脚本调用了 `agent wait` 且退出码为 0：观察只写入记录，不触发推理，回到等待中（若已有新的唤醒记录则立即继续）。否则立即继续推理。

连续 50 轮（自定，用提案建议值）既没有请求等待也没有新的唤醒记录时，在观察末尾追加一行提示；达到 200 轮后停止发起请求，写一条系统记录说明原因，进入等待，新事件到来时照常唤醒（[04](../proposals/04-state-and-replay.md)）。

### 派发条件

一次生成完成后，宿主在一个事务里检查决策代号与代次未变，写入脚本（`prepared`）和生成记录，再按 [04](../proposals/04-state-and-replay.md) 的条件语句改为 `dispatching` 并分配作业号。语句没有返回行就不派发，脚本记为已取消。断流、长度截断、拒绝和没有正文的回答不执行（A07），写一条失败或截断的生成记录。

### 请求构造

一次请求由四段组成，顺序固定：

1. **系统提示词**：生成开始时的配置修订中的提示词，按自动记忆开关处理（[15](../proposals/15-memory.md)）。作为接口的 system 消息发送（自定）。
2. **记忆快照**：本窗口第一次请求前按磁盘生成并保存，窗口内不变。
3. **压缩摘要**：若本窗口由一次压缩开始，放上次压缩的摘要，前加一行 `[压缩摘要]`。
4. **终端记录**：窗口起点之后的会话记录，用管理端“终端”视图的同一个渲染函数逐条渲染。

记忆快照、压缩摘要与第一段终端记录合成第一条 user 消息。之后每条脚本是一条 assistant 消息，内容是脚本原文；两条脚本之间的其余记录渲染后拼接成一条 user 消息，末尾加提示符 `root@device:/workspace# `。因此把各段终端记录依次拼接，与管理端“终端”视图在同一范围内的文字逐字节相同（A40）。

### 压缩

估计的输入长度（字节数除以 3，自定的估计方法）超过模型窗口的 70% 时，在下一条观察的附注里追加一次“上下文即将压缩，以后仍需要的事实请写入记忆”，每窗口最多一次。超过 80% 时，在下一次请求前压缩：

- 发起一次单独的摘要请求，系统提示词要求保留当前用户目标、未处理来信、进行中的作业、未决外部动作和最近一段脚本与结果，输出纯文本。摘要不执行。
- 摘要请求失败时退回确定性截断：列出窗口内最近 10 条来信原文、本代未结束的作业和最后一段脚本与观察，较早部分只给序号范围。
- 写一条系统记录 `[seq A–B 已压缩，原文: agent history --after A-1]`，它成为新窗口的起点，摘要存在这条记录里。新窗口重新生成记忆快照。

模型窗口大小按模型连接配置，默认 128000 个 token（自定）。

### 请求失败

| 情况 | 处理 |
| --- | --- |
| 连接失败、超时、5xx、429 | 按 `retry-after` 或指数退避重试，5 秒起，上限 10 分钟。重试期间到达的来信并入下一次请求 |
| 上下文超长（4xx 且提供方指明长度问题） | 压缩后重试一次，仍失败则只保留必保项 |
| 其他 4xx、响应无法映射 | 写一条失败的生成记录，不重发，等待新事件或配置变化 |
| 额度用尽、拒绝服务 | 写失败记录，进入等待 |

### 模型接口

`[[model_connections]]` 增加接口类型、地址和密钥来源。密钥不写入配置文件，只写环境变量名或文件路径。

```toml
[[model_connections]]
name = "default"
kind = "openai"                      # openai 或 anthropic
base_url = "https://api.example.test/v1"
api_key_env = "AGENT_OS_DEFAULT_KEY"  # 或 api_key_file = "/etc/agent-os/keys/default"（0600）
models = ["example-model"]
context_tokens = 128000
max_output_tokens = 8192
```

- `openai`：`POST {base_url}/chat/completions`，消息为 system、user、assistant 文本。正文取 `choices[0].message.content`；`finish_reason` 为 `length` 时记为截断，不执行。
- `anthropic`：`POST {base_url}/messages`，带 `anthropic-version: 2023-06-01`，系统提示词放 `system`，正文按顺序拼接 `text` 块；`stop_reason` 为 `max_tokens` 时记为截断，`refusal` 时记为拒绝。
- 只请求一个候选，不使用流式。取消生成即放弃这次 HTTP 请求。
- 密钥只在发起请求时读取，不进入日志、会话记录、接口响应或实例环境（[05](../proposals/05-root-and-gateway.md)）。

生成记录（`generation`）保存提供方、模型、配置修订、记忆快照摘要、输入记录范围、用量和结果。

## 提醒

表 `schedules` 保存实例、一次或周期、时间或 cron 表达式与时区、文本和下一次触发时间。宿主的提醒任务在到期时写一条 `system.schedule` 事件，外部 ID 为 `<计划 ID>@<原定时刻>`，所以重启后不会重复触发（A09）。周期计划在停机期间错过的时刻，开机后只补发最近一次，事件注明原定时刻和跳过次数（[02](../proposals/02-terminal-events.md)）。

```bash
agent schedule add --at 2026-12-16T09:00:00+08:00 --message "生成日报"
agent schedule add --cron "0 9 * * *" --tz Asia/Shanghai --message "生成日报"
```

## 工具目录与基础系统

- `scripts/build-tools.sh` 以 `x86_64-unknown-linux-musl` 或 `aarch64-unknown-linux-musl` 构建静态 `agent`，与 Debian `bash-static` 软件包中的静态 Bash 一起放进 `<输出>/bin/`。宿主配置 `tools_dir` 指向这个目录，默认 `/opt/agent-os`。
- `scripts/build-rootfs.sh` 用 mmdebstrap 构建 Debian 13 根目录，包含 Bash、apt、证书、Git、Python 和常用工具，写入 `/usr/sbin/policy-rc.d`（返回 101）和 `/usr/bin/agent -> /opt/agent-os/bin/agent`，打包为 `debian-13.tar.zst`（[09](../proposals/09-build-and-release.md)）。

## 配置

`[runtime]` 增加下列字段：

```toml
[runtime]
driver = "runsc"
runsc = "/usr/local/bin/runsc"
tools_dir = "/opt/agent-os"
images_dir = "/var/lib/agent-os/images"
foreground_timeout_secs = 120
message_grace_secs = 10

[runtime.network]
bridge = "aos0"
subnet = "10.88.0.0/16"
cni_bin_dir = "/usr/lib/cni"
```

## 数据表

迁移版本 2 在 [管理端后端](admin-backend.md) 的表上增加：

| 表或字段 | 用途 |
| --- | --- |
| `timeline.wake` | 该记录是否唤醒模型 |
| `instances.delivered_seq` | 已交付给模型的会话序号上界 |
| `instances.window_start`、`instances.window_snapshot`、`instances.window_summary` | 当前窗口的起点、记忆快照和压缩摘要 |
| `instances.next_job`、`instances.boot_id`、`instances.compact_warn` | 作业号计数、上一代启动时的宿主 boot id、本窗口是否已提醒 |
| `instances.rounds`、`instances.crashes` | 连续未等待的轮数；最近 init 意外退出的时间（JSON 数组） |
| `jobs.kind`、`jobs.foreground`、`jobs.final_block`、`jobs.cursor` | 作业来源、是否仍在前台、最终块序号与观察游标 |
| `scripts.wait` | 该脚本调用过 `agent wait` |
| `schedules` | 提醒 |

## 自定的默认值

| 项目 | 取值 |
| --- | --- |
| 帧总长度上限 | 1 MiB |
| 输出块大小 | 最多 64 KiB |
| init 暂存上限 | 16 MiB 未确认输出，1024 个未确认终态 |
| 顶层退出后的补读 | 50 毫秒 |
| 取消与停止 | `SIGTERM` 后 5 秒 `SIGKILL` |
| 常驻作业退避 | 1 秒起翻倍，上限 60 秒，运行超过 60 秒复位 |
| bridge 等待 socket | 每 100 毫秒重试，最多 10 秒 |
| 重建 bridge | 1 秒起翻倍，上限 30 秒 |
| init 自动恢复上限 | 30 分钟内 5 次 |
| 作业号 | 宿主脚本 `j<N>`，本机 `c<代次>.<n>`，启动脚本 `b<代次>` |
| CLI 退出码 | 暂时不可用 75，结果未知 76 |
| 观察中的输出 | 每条流超过 16 KiB 时保留首尾各 8 KiB，注明总字节数和 `agent job read` |
| `agent inbox`、`agent history` | 最近 20 条来信；每次最多 200 条记录 |
| 上下文估计 | 字节数除以 3，默认窗口 128000 token |
| 能力集 | Docker 默认的 14 项 |
| 实例 DNS 与主机名 | 宿主非回环名称服务器，主机名 `device` |
| 系统提示词位置 | 接口的 system 消息 |
| 轮数提示与上限 | 50 轮提示，200 轮停止 |
| 请求重试退避 | 5 秒起翻倍，上限 10 分钟 |

## 实现记录

### 提交

| 提交 | 内容 |
| --- | --- |
| 672a088 | 帧协议、`agent init`、`agent bridge`、CLI、宿主侧连接与记录 |
| a50d283 | runsc 驱动、OCI 模板、系统目录、CNI 联网、生命周期恢复、宿主接口、模型循环、提醒 |
| 8c9dd87 | 模型循环端到端测试；修复 init 退出后 bridge 因阻塞读取 stdin 不退出 |
| 568408b | 真实 runsc 测试；修复 `runsc run --detach` 继承管道导致启动卡住；用量带回实例地址 |
| fc73e48 | 本篇文档、Debian 基础系统脚本、测试用 busybox 基础系统脚本 |
| 59be83f | 归档解包测试改用当前用户作属主，非 root 的 CI 也能通过 |
| f5f963e | 默认分支改名为 `main`，CI 在 `main` 上触发 |

### 测试环境

- x86_64 Linux 容器，以 root 运行。
- gVisor runsc release-20261207.4，`--platform=systrap`。
- CNI 插件 1.1.1（`bridge`、`host-local`），iptables。
- 工具目录由 `scripts/build-tools.sh` 构建：musl 静态 `agent`（release）与静态 Bash。
- 基础系统用 `scripts/build-test-rootfs.sh` 构建的 busybox 最小归档。
- 模型为测试内的假 OpenAI 接口，密钥是合成值。没有使用真实模型和真实密钥。

### 结果

`cargo fmt --check`、`cargo clippy --all-targets --locked -- -D warnings`、`cargo test --locked` 全部通过，以 root 和非 root 用户各跑过一遍；GitHub Actions 的 CI 同样通过。

| 测试 | 驱动 | 内容 | 结果 |
| --- | --- | --- | --- |
| 单元测试 | 无 | 帧编解码、渲染一致性、OCI 模板、归档解包安全、配置 | 通过 |
| `a44_model_loop` | 宿主进程启动器（真实 init 与 bridge） | 管理端来信得到模型回复；新来信把长脚本转后台；init 被杀后以 `init_crash` 恢复；`agent reset` 以新代次重建 | 4 项通过 |
| `a45_runsc` | 真实 runsc | 首次启动并取得局域网地址；来信得到回复；实例内是 gVisor 内核、UID 0；用量含内存和地址；停止后启动为 `admin_restart` 且工作区保留；归档后网络命名空间和沙箱都已清理 | 通过（需设置 `AGENT_OS_TEST_RUNSC` 与 `AGENT_OS_TEST_RUNSC_BIN`，否则跳过） |

另外用 `agent-os serve` 加真实 runsc 和假模型做了手工检查：

| 场景 | 结果 |
| --- | --- |
| 管理端来信 | 模型回复，`delivered` |
| 服务被 `kill -9` 后重启 | 接回运行中的沙箱，代次不变，新来信照常回复 |
| `runsc kill KILL` 杀掉沙箱 | 自动以 `init_crash` 启动第 2 代 |
| 模拟宿主重启（删除沙箱、改变 boot id） | 以 `host_reboot` 启动，旧网络命名空间被清理 |
| 正常停止 | 状态 `stopped`，命名空间与 CNI 地址释放 |
| 管理端重置 | `admin_reset`，系统目录重建 |
| `/workspace/.agent/boot` | 启动时运行一次，结果 `ok` |
| `offline` 实例 | 只有 `lo`，外连报网络不可达 |
| 局域网实例访问宿主端口 | 被 `AOS-INPUT` 丢弃，连接超时 |

## 限制

- 模型代理（[13](../proposals/13-agent-backends.md) 的本机模型代理）、L2 和 L3 后端、交互终端作业（`--pty`、`agent job input`）没有实现。
- `scripts/build-rootfs.sh`（Debian 13）没有在本环境跑通：测试环境无法访问 Debian 镜像源。真实测试用的是 busybox 归档。
- 只在 x86_64 上测过，没有测 ARM64。
- CI 没有 runsc 任务，`a45_runsc` 在 CI 中跳过；真实沙箱需要 root、runsc 和 CNI 插件。
- 只用假的 OpenAI 接口测过；`anthropic` 适配器没有对真实接口测试。
- 宿主进程启动器（`ProcessLauncher`）只供测试，脚本直接在宿主上以当前用户运行，没有隔离，不能用于部署；配置无法选到它。
- init 意外退出时提交的恢复操作在实例已有在途操作时会被跳过，由该操作结束后的核对处理。

---

[管理端后端实现](admin-backend.md) · [提案索引](../proposals/README.md)

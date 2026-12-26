---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-26
---

# Runtime 实现 · systemd、Agent 服务、沙箱驱动与模型循环

本篇记录 [12](../proposals/12-implementation-plan.md) 中 P0 到 P2 的 Runtime 部分如何实现：实例内的 `agent`（daemon、bridge 与 CLI）、宿主与 daemon 之间的帧协议、沙箱驱动、联网、原生模型循环和提醒。它替换 [管理端后端](admin-backend.md) 中的两个替身：未实现的沙箱驱动和缺失的模型循环。虚拟机和容器各自的启动、网络和权限见[实例运行方式](isolation.md)，本篇只写两者相同的部分。验证记录和限制记在文末。

提案没有规定、由本实现自定的细节都标了“自定”，汇总在[自定的默认值](#自定的默认值)。

## 范围

| 提案 | 本篇实现 |
| --- | --- |
| [01](../proposals/01-shell-protocol.md) | 回答正文即脚本，只做 `bash -n` 检查，静态 Bash 执行，stdin 接空设备，顶层退出即结算前台 |
| [02](../proposals/02-terminal-events.md) | 收件箱、等待、打断与转后台、作业、提醒、回执，`agent` CLI 的非扩展命令 |
| [03](../proposals/03-rust-runtime.md) | systemd 作为 PID 1，`agent daemon`、`agent bridge`、帧协议、断线暂存与续读 |
| [04](../proposals/04-state-and-replay.md) | 生成记录、派发条件、输出确认、启动通知去重、上下文构造、压缩、请求失败处理、轮数上限 |
| [05](../proposals/05-root-and-gateway.md) | 本机控制 socket 与 `SO_PEERCRED`、实例网络与宿主访问边界 |
| [06](../proposals/06-system-images.md) | 宿主检查、基础系统归档解包、三类目录、CNI 联网、cgroup 限额 |
| [14](../proposals/14-sandboxes.md) | 六种启动原因、`agent reset`、沙箱退出后恢复 |
| [15](../proposals/15-memory.md) | 窗口开头的记忆快照、压缩前提醒、`memory.changed` 随下一批事件交付 |

不在本篇：[13](../proposals/13-agent-backends.md) 的 L2、L3（`agent backend`，见[第三方后端](agent-backends.md)）、发布流水线。见[限制](#限制)。

## 代码结构

```text
crates/agent-os/
  src/bin/agent.rs            实例内程序 agent：daemon、bridge 与 CLI 的入口
  src/protocol.rs             宿主与 daemon 之间的帧和消息
  src/guest/                  实例内的实现
    daemon.rs                 agent.service 的主进程，负责本机 socket 与派发
    jobs.rs                   脚本检查与执行、进程组、输出块和暂存
    bridge.rs                 agent bridge：标准流与 bridge socket 之间转发字节
    cli.rs                    agent 的用户命令
  src/supervisor/
    mod.rs                    驱动接口
    conn.rs                   宿主侧的 daemon 连接：握手、读写任务、确认、CLI 调用
    multi.rs                  按实例的运行方式分派给下面两个启动器
    vm.rs                     虚拟机（Cloud Hypervisor）
    runc.rs                   容器（runc）
    oci.rs                    容器的 OCI 模板
    rootfs.rs                 基础系统归档与系统目录
    network.rs                网络命名空间、CNI 与宿主访问边界
    launcher.rs               启动器接口，以及只供测试的宿主进程启动器
    sandbox.rs                真实驱动，负责启动、接回、停止、用量和沙箱退出事件
    sim.rs                    进程内模拟驱动（开发和前端联调）
  src/runtime/
    mod.rs                    每实例一个循环任务的管理
    agent_loop.rs             原生模型循环：唤醒、推理、派发、打断、等待
    context.rs                请求构造、窗口、记忆快照、压缩
    provider.rs               模型接口适配：openai、anthropic、responses，可选的单一 bash 工具
    host_api.rs               处理实例内 CLI 经 bridge 发来的请求
    schedule.rs               提醒
    store_ext.rs              Runtime 存储公共类型与共享工具
    store_ext/                上下文窗口、派发、作业、记录、启动恢复、提醒
scripts/
  build-tools.sh              构建工具目录（静态 agent 与静态 Bash）
  build-rootfs.sh             用 mmdebstrap 构建 Debian 13 基础系统归档
  agent.service               Debian 沙箱内的 systemd unit
```

`agent` 与宿主服务在同一个包里，是第二个二进制（自定）。两者共用协议代码，集成测试可以直接取得 `agent` 的路径。发布时 `agent` 以 musl 静态链接构建，见[工具目录](#工具目录与基础系统)。

## 帧协议

bridge 连接是一条字节流，daemon 与宿主在上面交换帧（[03](../proposals/03-rust-runtime.md)）。

```text
u32 总长度（大端，不含自身） | u32 头长度 | 头：JSON | 负载：原始字节
```

- 总长度上限 1 MiB（自定）。超长或无法解析的帧视为协议错误，关闭连接，不跳过。
- 头是带 `t` 字段的 JSON 对象，`t` 是消息类型。请求带 `req`，作业相关消息带 `job`。脚本原文和输出数据放在负载里，不经 JSON 转义。
- 协议按版本范围协商（[03](../proposals/03-rust-runtime.md)、A23）。宿主在 `hello` 里给出自己支持的最低和最高版本，daemon 选双方共同支持的最高版本放进 `hello_ok`，没有交集时回 `hello_err` 并附上自己的范围。宿主核对选中的版本在自己的范围内，否则按协议错误断开；成功后按连接记下这个版本，协议以后改动时按它决定发送哪些帧。当前双方都只支持 v3。
- 每次启动沙箱，宿主把当时的工具目录固定为一个版本目录挂进实例（[工具版本](#工具版本)）。运行中的实例一直使用启动时的 daemon 和 bridge，宿主升级后靠协商接回，相隔多个发行版也一样；没有交集时实例暂停，见[暂停](#暂停)。
- 从协议 v3 之前的版本升级时，旧工具和基础镜像不能混用：先停用旧实例，备份系统、工作区和数据库，再构建新工具和镜像并重建实例系统。工作区启动脚本不再运行，它启动的程序需要改为 systemd unit，或由 Agent 收到 `system.booted` 后自行恢复。

| 方向 | 消息 | 用途 |
| --- | --- | --- |
| 宿主 → daemon | `hello` | 实例 ID、代次、沙箱 ID、连接编号、协议范围 |
| daemon → 宿主 | `hello_ok`、`hello_err` | 协议版本、实例代次 |
| 宿主 → daemon | `dispatch` | 作业 ID、代次、决策代号，负载为脚本原文 |
| daemon → 宿主 | `dispatched` | 已接收或已知作业的当前状态，内容不同时报冲突 |
| daemon → 宿主 | `output` | 作业 ID、块序号、流，负载为数据 |
| daemon → 宿主 | `gap` | 暂存满时丢弃的块区间 |
| daemon → 宿主 | `top_exit` | 顶层进程退出：退出码或信号、观察游标，是否仍有进程持有输出 |
| 宿主 → daemon | `ack` | 某作业已提交到某块序号；或已提交顶层退出 |
| 宿主 → daemon | `cancel`、`query` | 取消作业、查询作业状态 |
| daemon → 宿主 | `call` | 实例内 CLI 需要宿主处理的命令 |
| 宿主 → daemon | `result` | `call` 的结果 |
| 双向 | `ping`、`pong` | 心跳 |

### 队列与优先级

两端各有一个写任务，从两个有界队列取帧：控制队列（握手、确认、取消、心跳、CLI 调用与结果）和数据队列（脚本、输出、缺失区间、顶层退出）。写任务优先取控制帧，每发送一个数据帧就重新检查控制队列。输出按最多 64 KiB 切块，所以控制帧最多等一个数据块。读任务只解析和分发，处理函数要么很快，要么交给单独的任务。控制队列满或底层写入 30 秒无进展时关闭连接，按[重连](#重连与恢复)处理（自定的时间）。

宿主一侧：控制队列放派发与查询请求、确认、心跳和被拒绝的调用（1024 帧）；CLI 调用的结果可能带大段输出，放进单独的结果队列（32 帧），满了调用任务就等，不再无限堆积。每条连接同时处理的 CLI 调用最多 64 个，超出的立即返回退出码 1 和“宿主正忙”，不另起任务（自定）。作业事件（输出、缺失区间、顶层退出）按到达顺序进入 16 帧的队列（自定），由单独的任务逐条入库后确认。数据库慢、队列满时读任务暂停，有空位再继续，积压留在 daemon 的暂存区。这时不断开连接：重连后 daemon 会重发全部未确认的事件，更容易再次写满。暂停期间只有同一方向的回应跟着等，派发、取消和确认照常发出。2026-12-19 代码审查前宿主一侧是一个无界队列，调用不限并发。

## 实例内：agent

systemd 作为 PID 1 启动 [agent.service](../../scripts/agent.service)。这个 unit 不自动重启，带 `SuccessAction=poweroff` 和 `FailureAction=poweroff`：daemon 无论怎样退出，实例都会关机，宿主看到沙箱停止，按 `init_crash` 开始新一代。所以每一代只有一个 daemon，作业号和暂存都不必跨 daemon 延续。`agent daemon` 运行宿主派发的脚本。容器里的 `agent bridge` 由宿主经 `runc exec` 启动，虚拟机不需要它，宿主经 vsock 直接连 daemon。其他子命令是 CLI。

### daemon

- **目录与 socket**。在新的 `/run` 下创建 `/run/agent-os/`（`0700`），监听 `bridge.sock` 和 `cli.sock`（均 `0600`）。接受连接后用 `SO_PEERCRED` 核对 UID 0，无法确认时拒绝。两个 socket 分开：CLI 入口只接受 CLI 请求，宿主派发帧只从 bridge 入口接受（[05](../proposals/05-root-and-gateway.md)、A32）。监听描述符和连接都带 `CLOEXEC`，子进程不继承。
- **进程**。daemon 用 Tokio 等待直接子进程，两个任务分别收集 stdout 和 stderr。孤儿进程由 systemd 收养。
- **停止**。关机由 systemd 协调。daemon 收到 `SIGTERM` 后取消当前作业，由 unit 的控制组负责最终清理。
- **连接**。一个时刻只有一条有效的宿主连接。新连接握手成功后，旧连接被关闭，旧连接迟到的请求不再处理。握手时核对宿主声明的代次与 daemon 启动参数中的代次，不一致时拒绝。

### 脚本执行

按 [01](../proposals/01-shell-protocol.md) 的执行算法。

1. 脚本原文写入 `/run/agent-os/scripts/<作业 ID>`（`0400`，tmpfs，随代次清空）。检查和执行时各自重新打开这个文件，作为描述符 3 交给 Bash，参数是 `/dev/fd/3`，因此两次读取都从头开始（提案允许 memfd 或继承的描述符，本实现用 tmpfs 文件加描述符，自定）。
2. 检查：`/opt/agent-os/bin/bash --noprofile --norc -n /dev/fd/3`。非零时只返回检查的输出和退出码，不执行。
3. 执行：同一路径去掉 `-n`。工作目录 `/workspace`，环境只有固定的几项：`PATH`、`HOME=/root`、`LANG=C.UTF-8`、`TERM=dumb`、`USER=root`、`AGENT_JOB=<作业 ID>`。不继承 daemon 的环境，因此没有 `BASH_ENV` 和导出的函数。stdin 接 `/dev/null`。进程以 `setsid` 成为新的会话和进程组首进程。
4. stdout 和 stderr 各一条管道。daemon 持续读取，按到达顺序编块，两条流共用递增的块序号。
5. 顶层 Bash 退出时（`waitpid` 收到），对两条管道做最多 50 毫秒的非阻塞补读（自定），以最后一块的序号作为观察游标，发送 `top_exit`。补读后仍有后台进程持有管道时，`top_exit` 带 `late`，宿主在观察或完成记录里注明“之后的输出不保存”；daemon 继续读到 EOF，只排空不保存，以免写端阻塞。后台子进程的退出不影响顶层退出码。

`AGENT_JOB` 让 CLI 知道自己由哪一个作业调用，`agent wait` 用它把等待意向关联到当前脚本。本机 root 可以伪造这个变量，影响只在本实例内。

### 作业与输出暂存

- **作业号**。只由宿主分配，实例内递增的 `j<N>`。daemon 不自己创建作业。
- **派发**。daemon 识别同号脚本并校验内容摘要：相同就返回当前状态，不同报冲突，因此重复派发只执行一次。重连握手后，宿主逐个查询本代仍在运行的作业：daemon 认识的继续续读；不认识且脚本仍在派发中的，说明从未收到，用原作业号和原决策代号补发；不认识又无从补发的，记为结果未知（`signal=unknown`）。断线期间新生成的脚本派发失败后保持派发中，同样在重连时补发。
- **暂存**。未确认的输出块保存在 daemon 内存中（daemon 位于 `/run` 所在的 tmpfs 之外，内存同样受实例的内存上限约束），总上限 16 MiB（自定）。超出时丢弃最早的未确认块，记录缺失区间。退出状态、观察游标和流结束单独保留，直到宿主确认。未确认的作业终态超过 1024 个时拒绝新作业（自定），已有进程的输出照常排空。
- **确认**。宿主在同一事务中写入块或缺失区间并推进游标，提交后发送 `ack`，daemon 释放这些块。写入失败时不确认，并立即断开这条连接、按重连退避重建：确认按作业累计，如果继续确认同一作业后面的事件，daemon 会连同没写进去的那条一起释放。新连接握手后，daemon 按作业重发所有未确认的块、区间和终态，宿主按 `(实例, 作业, 块序号)` 去重；重复事件写入是幂等的，确认已经持久化后再次确认。
- **取消**。向进程组发 `SIGTERM`，5 秒后组内仍有进程就发 `SIGKILL`，即使顶层进程已经先退出。进程组在顶层退出且两条管道都关闭后才放弃。重复取消返回当前状态。

### bridge

`agent bridge` 连接 `/run/agent-os/bridge.sock`，在 socket 与自己的 stdin、stdout 之间双向复制字节，诊断写入 stderr。socket 尚不存在时每 100 毫秒重试，最多 10 秒（自定）。它不解析帧，任何一端关闭即退出。

### CLI

CLI 连接 `/run/agent-os/cli.sock`，发送一帧请求，读取一帧结果，把结果的 stdout 和 stderr 原样写出，以结果的退出码退出。daemon 本地处理作业命令，其余命令经 bridge 交给宿主（`call`）。

| 命令 | 处理 |
| --- | --- |
| `agent help`、`agent version` | 本地。`version` 显示 CLI 版本和支持的协议范围 |
| `agent job list` | 本地，列出本次开机的作业：转到后台的脚本 |
| `agent job read ID [--after N]` | 宿主已确认的块从宿主补读，未确认的块从暂存读取，按序号合并。断线时只显示暂存部分，并注明暂不可读的范围。作业还在运行时，末尾说明结束时会叫醒它，不用反复查看 |
| `agent job cancel ID` | 本地 |
| `agent reply/progress/ask --to ID` | 宿主。从 stdin 读正文，返回 `[queued r9]` 或 `[delivered r9]`。正文写成参数时以 2 退出，并给出 `<<'EOF'` 的写法：写在双引号里的反引号和 `$` 会先被 Shell 执行 |
| `agent wait` | 宿主。登记本脚本的等待意向，CLI 立即退出 |
| `agent inbox` | 宿主。显示本实例最近 20 条来信（自定），不推进消费位置 |
| `agent history --after N` | 宿主。逐条显示序号大于 N 的会话记录，每条前加一行 `[seq N]`，一次最多 200 条（自定） |
| `agent schedule add/list/remove` | 宿主，见[提醒](#提醒) |
| `agent reset` | 宿主，见 [14](../proposals/14-sandboxes.md)。拒绝任何参数 |

需要宿主的命令在 bridge 未连接时返回“暂时不可用”（退出码 75）；已发出但连接中断、没有收到结果时返回“结果未知”（退出码 76），不自动重试（自定的退出码）。

## 宿主：沙箱驱动

### 宿主检查

服务启动时检查两种运行方式各自需要的程序（[节点检查与上报](isolation.md#节点检查与上报)）、工具目录中是否有可执行的 `bin/agent` 和 `bin/bash`，以及数据目录能否创建私有子目录。虚拟机和容器都不能用时，驱动进入不可用状态：启动类操作失败，实例进入 `error`，诊断显示在管理页，不执行任何脚本，也不转到宿主执行（A01）。

### 目录

```text
<data_dir>/
  runc/                           runc 的 --root（0700）
  workspaces/<workspace_id>/      工作区，挂到 /workspace
  instances/<id>/system/          容器的系统目录，挂为根目录
  instances/<id>/disk/system.img  虚拟机的系统盘
  instances/<id>/bundles/<沙箱 ID>/ 本代的启动参数：isolation，容器的 config.json 或虚拟机的 vm.json
  tools.current                     最近一次固定的版本号
  tools/<工具版本>/                 启动时固定的工具目录副本，只读挂到 /opt/agent-os
  instances/<id>/logs/            runc、Cloud Hypervisor 和 virtiofsd 的诊断输出，实例服务日志见 journalctl
  instances/<id>/ops.lock         启动准备、备份与恢复互斥的锁
  netns/                          每代实例的网络命名空间挂载点
```

- **系统目录**。以下以容器为例，虚拟机的系统盘见[文件与配置](isolation.md#文件与配置)。首次启动和重建时，从 `images_dir` 中对应基础系统的归档（`<名称>.tar.zst` 或 `<名称>.tar`）解包到同级的临时目录，旧沙箱确认停止后改名替换，新一代就绪后删除旧目录。解包保留权限和属主，不跟随链接，不写出归档根目录之外。旧目录和失败的临时目录用 `safefs::remove_tree` 删除：不跟随链接，不进入挂载点（[backup](backup.md#删除)）。普通停启复用原目录。启动准备期间独占 `instances/<id>/ops.lock`，与备份、恢复互斥。
- **系统目录标识**（14）。新系统目录改名到位后、目标代次启动前，在实例目录（沙箱挂载范围之外）写 `instances/<id>/system.id`：目标代次、归档的 SHA-256 和基础系统名。写法是同目录临时文件、刷盘、原子改名，再刷盘实例目录；两次改名之后也刷盘实例目录。普通停启不改标识，旧实例没有标识按代次 0 处理。重建时标识已是目标代次就不再解包，目标可能已经启动过、改过系统目录。
- **启动前核对**。系统目录和工作区存在、是目录、属于 root；工作区身份不符或缺失时停止并报告（[06](../proposals/06-system-images.md)）。
- 每次启动前把宿主 `/etc/resolv.conf` 中非回环的名称服务器写入系统目录的 `/etc/resolv.conf`，主机名写为 `device`（自定）。

### 容器的 OCI 模板

宿主按固定模板生成 `config.json`，管理页的任何输入都不能直接进入其中。用户命名空间、能力集、seccomp 和设备规则见[容器](isolation.md#容器)。

- 进程为 `/sbin/init`，环境变量 `container=agent-os`、`AGENT_OS_INSTANCE`、`AGENT_OS_EPOCH`。unit 接收实例 ID 和代次，启动工具目录中的 `agent daemon`。
- 根目录：系统目录，可写。
- 挂载：`/proc`、`/dev`、`/dev/pts`、`/dev/shm`、`/sys`（只读）；`/run` 为 tmpfs（`0755`，上限 64 MiB）；`/run/lock` 为 tmpfs（上限 8 MiB）；`/tmp` 为 tmpfs（`1777`）；`/workspace` 绑定工作区（`nosuid,nodev`）；`/opt/agent-os` 只读绑定本次启动的工具版本目录（`nosuid,nodev`）。`/run` 写满会占用实例内存直到整个实例被 OOM，所以设上限（自定）；`/tmp` 不设，只受实例内存上限约束。
- 资源：`cgroupsPath` 为 `/agent-os/<沙箱 ID>`，CPU 配额按核数乘 100 毫秒周期，内存上限，进程数上限。

### 工具版本

[03](../proposals/03-rust-runtime.md) 要求宿主按版本保存工具目录，每次启动绑定当时的版本，被引用的目录不能删除。配置的 `tools_dir` 只是安装位置，不直接挂进实例。

- **版本号**。每次启动沙箱时，宿主按相对路径排序遍历 `tools_dir`，逐项把路径、类型、权限位和内容（符号链接为目标）写进 SHA-256，取前 16 个十六进制字符作为版本号（自定）。
- **固定**。`<data_dir>/tools/<版本号>/` 已存在就直接使用；不存在时先复制到同级的临时目录 `.tmp-<版本号>-<随机>`，再改名。只复制普通文件、目录和符号链接，遇到其他类型时启动失败。目录权限 0755，文件保留权限位。
- **同一版本**。版本目录只读挂到实例的 `/opt/agent-os`，daemon 和 bridge 都从这里运行，所以同一代的两者必然来自同一版本。
- **引用**。现存 bundle 里记下的版本目录就是引用：容器写在 `config.json` 的注解里，虚拟机写在 `vm.json` 里，都在放开版本锁之前写好。沙箱删除时 bundle 一起删除；服务重启后接回的沙箱 bundle 仍在，引用不断。
- **清理**。固定新版本时在锁内原子替换 `<data_dir>/tools.current`。切换版本、驱动初始化和删除沙箱时均保留标记指向的版本及所有 bundle 引用的版本，清理其余版本和临时目录。最后一个实例停止后仍占用一份快照。下次启动仍计算摘要，内容相同则复用原文件。
- **旧沙箱**。本功能之前启动的沙箱直接挂载 `tools_dir`，清理不会动它。安装脚本在这样的沙箱还存在时拒绝更新工具目录，避免删除它们仍在使用的 `/opt/agent-os.prev`（[发行与升级](release.md)）。
- 实例详情的 `stats` 带本代的工具版本 `tools` 和协商出的协议版本 `protocol`，管理页概览显示。

### 启动与停止

两种方式的具体调用见[容器](isolation.md#调用)和[虚拟机](isolation.md#进程与权限)，相同的部分是：

- **启动**。先记录启动意图（`begin_boot`），准备系统目录、网络和 bundle，再启动沙箱。标准流接到日志文件，失败时只读本次追加的日志，最多结尾 64 KiB，取最后一行作原因。启动成功后等待握手，握手成功即完成启动操作。
- **停止**。在实例内执行 `systemctl --no-block poweroff`，由 systemd 按顺序停止服务。超时后可以强制结束。确认停止后删除沙箱并清理本代网络。
- **用量**。每 5 秒取一次 CPU 和内存；取样期间实例停止或换代时丢弃这次结果。

### 网络

`network = "lan"` 的实例每代有自己的网络命名空间。宿主在 `<data_dir>/netns/<沙箱 ID>` 创建命名空间（新线程 `unshare(CLONE_NEWNET)` 后把 `/proc/thread-self/ns/net` 绑定挂载到该文件），调用 CNI 插件 `bridge`（带 `static` 地址分配，地址是实例的固定地址，见 [节点](nodes.md#固定地址第-4-批)；第 4 批之前用 `host-local`）把它接入网桥 `aos0`。容器直接使用里面的网卡，虚拟机经 tap 转接。停止后调用 CNI `DEL`，卸载并删除命名空间文件。初始化失败时启动失败，不退回宿主网络（[06](../proposals/06-system-images.md)、A19）。

插件的 `ipMasq` 关闭，出网地址转换由下面的 `AOS-POSTROUTING` 按网段做，每代不在宿主上留规则。

宿主访问边界和地址转换用 iptables 实现（[05](../proposals/05-root-and-gateway.md)）：

- 链 `AOS-INPUT`（挂在 `INPUT`）：来自实例网段、目的为本机的包，只放行已建立的连接、DHCP 与 DNS（UDP/TCP 53），其余丢弃。这同时挡住管理端口和宿主上其他服务。
- 链 `AOS-FORWARD`（挂在 `FORWARD` 开头）：先经跨节点的拒绝链，再丢弃去往 `169.254.0.0/16` 的包，然后放行三种：同一网桥上实例互访、实例主动访问外面、外面对这些连接的答复。外面主动连进实例的不放行，留给宿主原有规则。放行按网桥和网段匹配，不看宿主的默认策略，所以装了 Docker（默认 `DROP`）的机器上也能用。
  去往 Docker 网桥（`docker0`、`br-*`）的包不放行，返回给后面的规则：Docker 容器没有公开的端口靠默认拒绝挡着，不能因为这里放行就让实例连得上。公开的端口仍由 Docker 自己的规则放行。
- 链 `AOS-POSTROUTING`（挂在 nat 表的 `POSTROUTING`）：来自实例网段的包，目的在网段内的不转换，组播不转换，其余伪装成宿主地址，与插件的 `ipMasq` 相同。

规则在服务内第一次建立实例网络时按固定参数建立，只增删本项目的链，不改动其他规则（自定的实现方式；提案只要求结果）。`network = "offline"` 的实例没有网卡，仍可使用 CLI。

### 重连与恢复

- **重建中断**（14）。服务在重建途中退出时，启动核对不把这次重建标为失败，而是继续完成：目标沙箱已在运行就接回；否则清理残留沙箱，已分配目标代次（状态为 `starting`）就沿用这个代次再启动，按系统目录标识决定是否解包，还没分配就照常分配新代次并重建。现场比目标代次还新时（备份取自重建途中）按下一条暂停，这次重建记为失败。其他中断的操作仍记为失败。
- **现场比记录新**（14、18）。本机实例的系统目录标识或实例目录里现存 bundle 的代次高于数据库记录时（例如数据库从较早的备份恢复），启动核对暂停该实例，原因写明两个代次，不接回、不解包、不清理、不启动，等管理员确认后停止、启动或重建。停止和重建先把记录改为现场最新的一代，再强制停止并清理比原记录新的沙箱；停不掉时操作失败，实例进入 `error`，之后的核对继续清理。之后分配代次取数据库记录、节点上报和本机这两项的较大值再加一，不重复使用代次。
- **操作与核对轮流**。启动核对、节点会话建立时的核对和管理操作都会启动、停止沙箱，同一实例一次只进行一个：后到的等前一个结束，再按最新的记录判断还要不要做。节点刚连上就点启动时，要么核对先启动，操作返回 `already_running`；要么操作先启动，核对看到沙箱在运行就跳过。节点会话建立时，正在操作的实例放到最后核对，不耽误其他实例。
- **启动前清理现场**（18）。每次启动新一代之前，先强制停止并清理这个实例留在现场的其他沙箱：本机看实例目录里现存的 bundle，远端看节点最后一次上报。停不掉时启动失败，不占用新代次。
- **仅连接中断**。宿主退避重建 bridge（1 秒起，上限 30 秒），握手后按[派发](#作业与输出暂存)补发和续读，代次不变。
- **服务重启**。核对时对每个启用的实例查询沙箱状态：仍在运行且与 bundle 一致就接回（不写启动通知）；已停止或不存在则结算旧作业，按启动原因重新启动。停用的实例也要核对：停机先保存 `enabled = false` 再停止沙箱，服务若在两步之间退出，旧沙箱仍在运行。核对时它仍在运行就强制停止并删除，已停止就删除，不存在就不动；然后结算作业，状态记为 `stopped`。清理失败时实例进入 `error`，不会再被启动成两代共用一个工作区。各实例并行核对，最多同时 8 个（自定），一个实例握手超时不推迟其他实例。

  | 期望 | 实际 | 处理 |
  | --- | --- | --- |
  | 启用 | 运行中 | 接回 |
  | 启用 | 已停止或不存在 | 结算作业，重新启动 |
  | 停用 | 运行中 | 强制停止并删除，结算作业 |
  | 停用 | 已停止或不存在 | 删除残留（不存在时不动），结算作业 |
- **daemon 退出**。daemon 退出时实例关机，与 PID 1 退出一样表现为沙箱停止。宿主确认旧沙箱停止后结算旧作业，按 `init_crash` 用原系统目录启动新一代。30 分钟内超过 5 次时停止自动恢复，实例进入 `error`（[17](../proposals/17-main-agent.md) 的事件措辞）。
- **启动原因**。`host_reboot` 与 `init_crash` 按宿主的 `/proc/sys/kernel/random/boot_id` 区分：上一代启动时记录了 boot id，与当前不同就是宿主重启。

### 暂停

`paused` 是 [16](../proposals/16-admin-console.md) 列出的实例状态：实例仍启用，沙箱和作业保留，只是不派发新的脚本或回合。原因写在 `last_error`，管理页显示为最近错误。

| 进入 | 原因文字 | 离开 |
| --- | --- | --- |
| 服务重启后接回运行中的沙箱，握手在 10 秒内没有完成（[03](../proposals/03-rust-runtime.md)） | daemon 拒绝握手时为它给的原因和双方支持的协议范围，例如 `没有共同的协议版本（daemon 1–1，宿主 2–3），重启实例后换用当前工具`；否则为 `沙箱未完成握手` | 连接任务照常退避重试，之后握手成功即改回 `waiting` |
| Codex 主后端注册执行环境或核对线程失败（[13](../proposals/13-agent-backends.md) 的“核对”）。账号的 app-server 还没启动好或刚退出时只等待，不算失败 | `Codex 核对失败：…` | 主后端循环照常重试，下一次绑定成功即改回 `waiting` |

- 模型循环只在 `waiting`、`thinking`、`executing` 运行，所以原生循环在暂停期间不派发。Codex 主后端循环在自己造成的暂停期间继续运行并重试，服务重启后也为这样的实例启动循环；握手造成的暂停期间它的绑定同样失败，状态不变。
- 子会话把暂停的实例当作仍在运行，不因此脱离。
- 暂停的实例可以停止、重启、重建和归档。“启动”按重启处理：先停止旧沙箱再启动新一代，换用当前工具目录。
- 进入 `paused` 时唤醒管理 Agent：`[instance 新闻 inst-… paused: <原因>]`；改回 `waiting` 时写一条不唤醒的 `[instance 新闻 inst-… resumed]`（自定措辞）。
- 反复故障停止自动恢复按 17 记为 `error`，不用 `paused`。

## 宿主：模型循环

每个运行中的实例一个 Tokio 任务。任务不持有数据库事务或全局锁等待模型。

### 唤醒与调度

会话记录新增 `wake` 标记。来信、后台作业的完成、提醒和启动通知会唤醒；`memory.changed`、管理员取消作业等不单独唤醒，随下一批事件交付。实例记录已交付给模型的会话序号上界 `delivered_seq`。

循环的状态是管理页已有的 `waiting`、`thinking`、`executing`：

1. **等待中**。存在序号大于 `delivered_seq` 的唤醒记录，或上一段脚本没有请求等待，就开始推理；否则休眠，直到新记录到达。不轮询模型。
2. **生成中**。新的来信到达时取消当前请求，递增决策代号，记录一条“已取消”的生成，然后基于新的记录重新请求。其他事件不打断生成。
3. **执行中**。来信到达且脚本已运行满 10 秒宽限期，或脚本运行满 120 秒前台软超时，就把脚本转为后台作业：以当时已收到的输出写一条观察，注明转后台的原因和作业号，然后继续推理。作业结束时写一条 `[job jN done, exit 0]`，它会唤醒模型。作业结束、定时器等其他事件在执行中只排队。
4. **脚本结束**。顶层退出后写观察。脚本调用了 `agent wait` 且退出码为 0：观察只写入记录，不触发推理，回到等待中（若已有新的唤醒记录则立即继续）。否则立即继续推理。

### 等待与没有回复的来信

`agent wait` 之外，下面两种回答也当作等待，不派发，生成记录为 `not_executed` 并写明原因。刚交付了新的唤醒记录的那一轮不这样处理，照常执行。

| 回答 | 判断 |
| --- | --- |
| 空脚本 | 只有注释、`:`、`true`、`exit 0`、`set …` 和 `cd …` |
| 只打印文字 | 连续 3 个脚本（自定）都只有 `echo`、`printf` 和写到终端的 `cat <<EOF` |

模型有时把答复打印在终端里就去等待，对方什么也收不到。所以最近一封需要回复、已经交付的来信还没有任何 `reply`、`progress` 或 `ask` 指向它时，宿主提醒一次：“m12 还没有回复，对方看不到脚本的输出。先用 agent reply --to m12 回复，再 agent wait；还没有结果或不用回复，就再执行一次 agent wait”。同一封信只提醒一次，记在内存里，服务重启后可能再提醒一次。

- 需要回复的是用户来信和其他 Agent 的 `send`、`ask`。其他 Agent 的 `reply`、`progress` 和系统事件不算，规则与[自动回复](main-agent.md#自动回复规则)相同。
- `agent wait` 时，提醒写到 stderr 并以 1 退出，这次等待不生效，模型接着处理。
- 只打印文字的脚本照常执行，提醒和它的输出一起交给下一轮。
- 视为等待时，提醒作为会唤醒的系统记录写入。

连续 50 轮（自定，用提案建议值）既没有请求等待也没有新的唤醒记录时，在观察末尾追加一行提示；达到 200 轮后停止发起请求，写一条系统记录说明原因，进入等待，新事件到来时照常唤醒（[04](../proposals/04-state-and-replay.md)）。

### 派发条件

一次生成完成后，宿主在一个事务里按 [04](../proposals/04-state-and-replay.md) 的条件语句检查代次、决策代号、运行状态和沙箱 ID 未变，然后在同一事务里写生成记录和脚本（直接记为 `dispatching`）、分配作业号、建立作业记录，并把交付位置 `delivered_seq` 推进到本次请求包含的最后一条记录。事务提交后才经 bridge 派发；模型请求和沙箱执行都不持有事务。

- 条件不成立时什么也不写，交付位置不动，脚本不执行；循环按新的代次或决策代号重新判断，来信留给下一次生成。
- 任一写入失败时整个事务回滚：来信仍是未交付，没有半条生成或脚本。循环按请求重试的退避等待后重新生成。
- 断流、长度截断、拒绝和没有正文的回答不执行（A07）：生成记录与交付位置在同一事务写入。

### 请求构造

一次请求由四段组成，顺序固定：

1. **系统提示词**：生成开始时的配置修订中的提示词，按自动记忆开关处理（[15](../proposals/15-memory.md)）。作为接口的 system 消息发送（自定）。
2. **记忆快照**：本窗口第一次请求前按磁盘生成并保存，窗口内不变。
3. **压缩摘要**：若本窗口由一次压缩开始，放上次压缩的摘要，前加一行 `[压缩摘要]`。
4. **终端记录**：窗口起点之后的会话记录，用管理端“终端”视图的同一个渲染函数逐条渲染。

记忆快照、压缩摘要与第一段终端记录合成第一条 user 消息。之后每条脚本是一条 assistant 消息，内容是脚本原文；两条脚本之间的其余记录渲染后拼接成一条 user 消息，末尾加提示符 `root@device:/workspace# `。因此把各段终端记录依次拼接，与管理端“终端”视图在同一范围内的文字逐字节相同（A40）。

### 压缩

估计的输入长度（字节数除以 3，自定的估计方法）超过模型窗口的 70% 时，在下一条观察的附注里追加一次“上下文即将压缩，以后仍需要的事实请写入记忆”，每窗口最多一次。超过 80% 时，在下一次请求前压缩：

- 发出摘要请求前确定压缩范围：当前窗口起点之后到最新一条记录，记为 seq A–B。
- **先沿用主请求**。摘要请求就是刚构造好的那次请求，系统提示词、工具和全部消息逐字节不变，只在末尾加上写摘要的要求，列出未结束的作业和还没有回复的来信编号。提供方缓存的前缀因此照样命中，只有末尾新增的内容按未命中计费。文本模式把要求接在最后一条 user 消息后面；工具模式的最后一条是工具结果时，另起一条 user 消息。回答的第一行须为“摘要：”，包在 `cat <<'EOF'`、代码围栏里或每行带 `#` 的也能取出（自定）。
- **不行再单独请求**。回答不是摘要（例如又写了一段脚本）时，发一次单独的请求，内容依次是上一份压缩摘要（本窗口由压缩开始时）、seq A–B 的终端记录、未结束的作业和尚未回复的来信。因上下文超长触发的压缩跳过第一步，直接用这种请求。
- 两种请求都要求新摘要取代上一份，并入上一份里仍然有效的内容（尤其是用户目标与纠正），保留未处理来信、进行中的作业、未决外部动作和最近一段脚本与结果，输出纯文本。摘要不执行。连续多次压缩时，最初的用户目标因此不会只存在于被丢弃的旧摘要里。
- **来信附原文**。还没有用 `agent reply` 回复过的来信，最近 10 条的原文附在模型写的摘要后面，每条最多 4 KiB（自定）。
- **失败**。连接失败、超时、5xx 和 429 时不截断，按[请求失败](#请求失败)的退避等待后重新压缩：这时主请求同样发不出去。其他失败退回确定性截断：上一份摘要（超过 16 KiB 时保留首尾各 8 KiB，自定）、窗口内最近 10 条来信与最多 20 条尚未回复的来信原文、本代未结束的作业和最后一段脚本与观察，较早部分只给序号范围。
- 写一条系统记录 `[seq A–B 已压缩，原文: agent history --after A-1]`，摘要存在这条记录里，另记 `attempts`（每次请求的方式 `continued` 或 `separate`、用量和错误）和 `truncated`。新窗口从 B 之后开始：摘要请求在途期间写入的来信、作业结束等记录（序号在 B 与这条系统记录之间）仍在新窗口里交给模型，不会既不在摘要里、也不在窗口里。压缩不加锁，其他事件照常写入。这条系统记录和新窗口起点在一个事务里写入，并且只在实例仍是本代、仍用原生后端、窗口起点没变时写入；摘要请求期间实例停机、换代或改了后端时丢弃这次压缩。新窗口重新生成记忆快照。

模型窗口大小按模型连接配置，默认 128000 个 token（自定）。实测见[提示词缓存与压缩](#提示词缓存与压缩2026-12-26)。

### 请求失败

| 情况 | 处理 |
| --- | --- |
| 连接失败、超时、5xx、429 | 提供方给了 `Retry-After` 就按它等待，否则按指数退避（5 秒、10 秒、20 秒……），等待时长都限制在 5 秒到 10 分钟之间；一次请求成功后退避复位。重试期间到达的来信并入下一次请求 |
| 上下文超长（4xx 且提供方指明长度问题） | 压缩后重试一次，仍失败则只保留必保项 |
| 其他 4xx、响应无法映射 | 写一条失败的生成记录，不重发，等待新事件或配置变化 |
| 额度用尽、拒绝服务 | 写失败记录，进入等待 |

### 模型接口

`[[model_connections]]` 增加接口类型、地址和密钥来源。密钥不写入配置文件，只写环境变量名或文件路径。

```toml
[[model_connections]]
name = "default"
kind = "openai"                      # openai、anthropic 或 responses
base_url = "https://api.example.test/v1"
api_key_env = "AGENT_OS_DEFAULT_KEY"  # 或 api_key_file = "/etc/agent-os/keys/default"（0600）
models = ["example-model"]
context_tokens = 128000
max_output_tokens = 8192
```

- `openai`：`POST {base_url}/chat/completions`，消息为 system、user、assistant 文本。正文取 `choices[0].message.content`；`finish_reason` 为 `length` 时记为截断，不执行。
- `anthropic`：`POST {base_url}/messages`，带 `anthropic-version: 2023-06-01`，系统提示词放 `system`，正文按顺序拼接 `text` 块；系统提示词和最后一条消息各带一个 `cache_control` 标记，这种接口只缓存标记过的前缀；`stop_reason` 为 `max_tokens` 时记为截断，`refusal` 时记为拒绝。
- `responses`：`POST {base_url}/responses`，系统提示词放 `instructions`，对话放 `input`（user 为 `input_text`，assistant 为 `output_text`），带 `store: false`，见下文“Responses 与消息阶段”。
- 只请求一个候选，不使用流式。取消生成即放弃这次 HTTP 请求。
- 密钥只在发起请求时读取，不进入日志、会话记录、接口响应或实例环境（[05](../proposals/05-root-and-gateway.md)）。

生成记录（`generation`）保存提供方、模型、配置修订、记忆快照摘要、输入记录范围、估计的输入长度 `estimated_tokens`、用量和结果。用量的 `input_tokens` 是整个输入，`cached_tokens` 是其中命中提供方缓存的部分，接口没有返回时为空。Anthropic 的 `input_tokens` 不含命中和写入缓存的部分，记录时加回。

#### Responses 与消息阶段

按 [01](../proposals/01-shell-protocol.md#通道映射) 逐个读取 `output` 里的输出项，不用合并文本的 `output_text` 聚合字段：

- `message` 项内按顺序拼接 `output_text` 片段，不加换行；含 `refusal` 片段时记为拒绝。
- 有任何一项带 `phase` 时按阶段划分：`final_answer` 的文本是脚本；`commentary` 的文本只写进生成记录的 `commentary`，不执行，也不发给用户（自定：01 允许作为进度发出，但进度要指定回复的来信，模型需要时自己用 `agent progress`）。
- 没有任何阶段字段时，使用唯一一个 `message` 项的正文。
- 有多个 `final_answer` 项，或没有阶段时有多个 `message` 项，记为协议冲突，不执行，不拼接。
- `reasoning` 项不执行，也不带回后续请求（自定：`store: false` 且不请求加密推理内容，跨请求不保留推理）。没有注册工具时出现的工具调用项记为协议冲突。
- `status` 为 `incomplete` 时，`incomplete_details.reason` 为 `max_output_tokens` 记为截断，`content_filter` 记为拒绝，其他原因也不执行。
- 用量取 `usage.input_tokens` 和 `usage.output_tokens`。

脚本来自带 `phase` 的项时，脚本记录保存 `message_phase: "final_answer"`。后续请求重放这条脚本时，assistant 消息带上同样的 `phase`；当时没有阶段字段的脚本按原样不带。

#### 单一 bash 工具（可选）

按模型显式开启，默认关闭，不会因为格式错误在会话中自动切换（[01](../proposals/01-shell-protocol.md)）：

```toml
[[model_connections]]
name = "default"
models = ["example-model", "tool-model"]
bash_tool_models = ["tool-model"]   # 必须同时列在 models 里
```

开启后请求只注册一个工具 `bash`，参数为 `{"script": "<脚本文本>"}`，由模型自行决定是否调用（`auto`），并关闭并行调用（`openai` 和 `responses` 为 `parallel_tool_calls: false`，`anthropic` 为 `disable_parallel_tool_use`）。

| 回答 | 处理 |
| --- | --- |
| 恰好一次 `bash` 调用，参数是只含字符串 `script` 的对象 | 解码后的字符串就是脚本字节，检查和执行与正文相同 |
| 同一回答里的普通文本 | 写进生成记录的 `text`，不执行，不发给用户 |
| 没有工具调用 | 按空脚本处理：不执行，等待新事件 |
| 多次调用、工具名不是 `bash`、参数无法解析 | 协议冲突，不执行 |

脚本记录保存工具调用 ID（`tool_call`）。后续请求把这条脚本重放为一次 `bash` 调用，下一段终端记录（到下一个提示符为止）作为该次调用的结果：`openai` 为 assistant 的 `tool_calls` 加 `role: tool` 消息，`anthropic` 为 `tool_use` 块加 `tool_result` 块，`responses` 为 `function_call` 项加 `function_call_output` 项。没有调用 ID 的脚本（开启之前生成的）按普通文本重放；模型关闭工具后，带 ID 的脚本也按普通文本重放。

协议冲突和截断、拒绝一样写一条 `not_executed` 生成记录，`reason` 说明原因。

## 提醒

表 `schedules` 保存实例、一次或周期、时间或 cron 表达式与时区、文本和下一次触发时间。宿主的提醒任务在到期时写一条 `system.schedule` 事件，外部 ID 为 `<计划 ID>@<原定时刻>`，所以重启后不会重复触发（A09）。周期计划在停机期间错过的时刻，开机后只补发最近一次，事件注明原定时刻和跳过次数（[02](../proposals/02-terminal-events.md)）。

```bash
agent schedule add --at 2026-12-16T09:00:00+08:00 --message "生成日报"
agent schedule add --cron "0 9 * * *" --tz Asia/Shanghai --message "生成日报"
```

## 工具目录与基础系统

- `scripts/build-tools.sh` 以 `x86_64-unknown-linux-musl` 或 `aarch64-unknown-linux-musl` 构建静态 `agent`，与 Debian `bash-static` 软件包中的静态 Bash 一起放进 `<输出>/bin/`。宿主配置 `tools_dir` 指向这个目录，默认 `/opt/agent-os`。
- `scripts/build-rootfs.sh` 用 mmdebstrap 构建 Debian 13 和 systemd，启用 `agent.service`。镜像不保留构建时的 `policy-rc.d`，屏蔽对沙箱内核参数的批量写入（`systemd-sysctl.service`）。`udev` 和 `kmod` 供虚拟机使用，容器里 udevd 不启动（[运行方式](isolation.md#文件与配置)）。

## 配置

`[runtime] ready_timeout_secs` 控制 Main 等待实例内 agent.service 就绪的时间，启动和接回均使用此值，默认 30 秒。慢速虚拟机可调大。断线期间保留实例代次和已收到的来信，原生和 Codex 主循环等待执行环境重连后才开始新一轮推理。远端 Linux 重启导致旧连接退出时核对 boot ID，确认发生系统重启后按 `host_reboot` 恢复，不计入频繁崩溃次数。

数据库在 `[database]` 中选择，默认是数据目录中的 SQLite，见 [storage](storage.md)。

`[runtime]` 增加下列字段：

```toml
[runtime]
driver = "real"
tools_dir = "/opt/agent-os"
images_dir = "/var/lib/agent-os/images"
foreground_timeout_secs = 120
message_grace_secs = 10

[runtime.network]
bridge = "aos0"
# subnet 不写时由 Main 分配，见 nodes.md 的“固定地址”
cni_bin_dir = "/usr/lib/cni"
```

将 `cni_bin_dir` 设为宿主上实际安装 `bridge`、`static` 和 `host-local` 的目录（`host-local` 只用于删除升级前建立的接口）。Debian 或 Ubuntu 可用 `dpkg -L containernetworking-plugins` 查询。

## 数据表

迁移版本 2 在 [管理端后端](admin-backend.md) 的表上增加：

| 表或字段 | 用途 |
| --- | --- |
| `timeline.wake` | 该记录是否唤醒模型 |
| `instances.delivered_seq` | 已交付给模型的会话序号上界 |
| `instances.window_start`、`instances.window_snapshot`、`instances.window_summary` | 当前窗口的起点、记忆快照和压缩摘要 |
| `instances.next_job`、`instances.boot_id`、`instances.compact_warn` | 作业号计数、上一代启动时的宿主 boot id、本窗口是否已提醒 |
| `instances.rounds`、`instances.crashes` | 连续未等待的轮数和最近沙箱意外退出的时间 |
| `jobs.kind`、`jobs.foreground`、`jobs.cursor` | 作业来源、是否仍在前台与观察游标。`jobs.final_block` 不再写入，列保留以免迁移 |
| `scripts.wait` | 该脚本调用过 `agent wait` |
| `schedules` | 提醒 |

## 自定的默认值

| 项目 | 取值 |
| --- | --- |
| 帧总长度上限 | 1 MiB |
| 输出块大小 | 最多 64 KiB |
| daemon 暂存上限 | 16 MiB 未确认输出，1024 个未确认终态 |
| 顶层退出后的补读 | 50 毫秒 |
| 取消 | `SIGTERM` 后 5 秒，组内仍有进程就 `SIGKILL` |
| bridge 等待 socket | 每 100 毫秒重试，最多 10 秒 |
| 重建 bridge | 1 秒起翻倍，上限 30 秒 |
| 沙箱自动恢复上限 | 30 分钟内 5 次 |
| 作业号 | 宿主分配 `j<N>` |
| CLI 退出码 | 暂时不可用 75，结果未知 76 |
| 观察中的输出 | 每条流超过 16 KiB 时保留首尾各 8 KiB，注明总字节数和 `agent job read` |
| `agent inbox`、`agent history` | 最近 20 条来信；每次最多 200 条记录 |
| 上下文估计 | 字节数除以 3，默认窗口 128000 token |
| 能力集 | Docker 默认能力去掉 `CAP_NET_RAW`（13 项） |
| 实例 DNS 与主机名 | 宿主非回环名称服务器，主机名 `device` |
| 系统提示词位置 | 接口的 system 消息 |
| 轮数提示与上限 | 50 轮提示，200 轮停止 |
| 视为等待 | 空脚本，或连续 3 个只打印文字的脚本 |
| 没有回复的来信 | 每封提醒一次 |
| 摘要请求 | 先沿用主请求，回答第一行须为“摘要：”，否则单独请求一次 |
| 摘要后附的来信原文 | 最近 10 条，每条最多 4 KiB |
| 请求重试退避 | 5 秒起翻倍，上限 10 分钟 |
| 压缩的确定性截断 | 上一份摘要超过 16 KiB 时保留首尾各 8 KiB；最近 10 条来信加最多 20 条尚未回复的来信 |

## 验证

真实的虚拟机和容器由 `tests/a121_vm.rs` 和 `tests/a122_container.rs` 覆盖，CI 在每次推送时运行（x86_64 两种都测，ARM64 只测容器），环境和结果见[运行方式的真机验证记录](isolation.md#真机验证记录)。下面是与运行方式无关的部分。

- 单元测试：帧编解码、渲染一致性、OCI 模板、归档解包安全、配置。
- 故障回归（假驱动、假模型、临时目录里的真实 SQLite，故障用临时触发器注入）：摘要请求在途时到达的来信留在新窗口；第二次压缩的摘要请求含第一份摘要；确定性截断继承上一份摘要；脚本写入回滚时来信不被标为已交付、恢复后重新生成并派发；决策代号已变时不派发也不推进交付位置；输出与顶层退出写入回滚时不确认、恢复后确认；停用实例在核对时清理仍在运行的旧沙箱；退避序列与 `Retry-After`。
- `a44_model_loop`（宿主进程启动器，真实的 daemon 与 bridge）：管理端来信得到模型回复；新来信把长脚本转后台；daemon 被杀后以 `init_crash` 恢复；`agent reset` 以新代次重建。
- `a122_container` 里的 `a24_container_crash_host_reboot_and_archive`：强杀 daemon 后实例关机，宿主以 `init_crash` 启动第 2 代，被打断的脚本记为中断，工作区只有一次写入；停启后为 `admin_restart`；宿主 boot id 变化后为 `host_reboot`；固定地址一直不变；归档后不留沙箱、网络命名空间和每代的地址转换规则。

## 协议 v3 修正

按 [03](../proposals/03-rust-runtime.md) 的修订，每一代只有一个 daemon：

- `agent.service` 去掉 `Restart=always`，加上 `SuccessAction=poweroff` 和 `FailureAction=poweroff`。握手不再带存活作业和启动脚本状态，宿主不再对账，改为重连后逐个查询、按原作业号补发。
- 删除工作区启动脚本（含跳过参数和 `AGENT_OS_BOOT`）、本机作业号、`agent job start`、`job_started`、`job_end` 和最终块序号。
- 取消在宽限期后检查进程组，组内仍有进程就 `SIGKILL`，不再因为顶层先退出而跳过。

## 跨版本协商与工具版本（A23）

按 [03](../proposals/03-rust-runtime.md) 的“工具目录的版本”补齐 A23：

- 宿主按内容把工具目录固定成 `<data_dir>/tools/<版本号>/`，挂进实例的是这个副本，bundle 引用的版本不删除（`supervisor/tools.rs`，见[工具版本](#工具版本)）。
- 宿主核对 daemon 选的协议版本并按连接记下；daemon 选了宿主范围之外的版本时按协议错误断开。暂停原因末尾提示重启实例后换用当前工具。
- 实例详情的 `stats` 增加 `tools` 和 `protocol`，概览页显示。
- 安装脚本在仍有直接挂载 `/opt/agent-os` 的旧沙箱时拒绝更新（`--data-dir` 指定数据目录），`check-package.sh` 加了这一步。本环境装不了 `bash-static`，打不出发行包，所以只用模拟的发行包目录手工跑过安装脚本：首次安装、再次安装保留 `.prev`、有旧沙箱时拒绝、只有版本目录引用时照常更新。

测试：

- 单元测试：`supervisor::tools` 两个（同内容只复制一次、内容或权限位变化得到新版本、被引用的和非本库的目录保留、临时目录和未引用版本被清理、不支持的文件类型启动失败）；`protocol::negotiation` 补充相隔多个发行版的范围组合；`lifecycle` 新增 daemon 选了宿主不支持的版本时暂停，原有的拒绝握手测试检查协商版本记录和提示文字。
- `a44_model_loop` 检查详情里的协议版本。
- `a122_container` 里的 `a23_upgrade_keeps_pinned_tools_until_restart` 在真实容器上依次验证：运行中替换宿主工具目录后实例里仍是旧版本；断开 bridge 后重连照常派发，作业看到的仍是旧版本和系统目录里装的程序；停止后仍保留最近一次固定的版本；再启动后换用新版本并清理旧版本，系统目录里装的程序和工作区都在。
- 全部测试在 SQLite 与 PostgreSQL 上通过，`cargo fmt`、`clippy -D warnings` 干净；前端类型检查、42 个单元测试和构建通过。

未覆盖：服务重启后接回旧版本沙箱的协商只在单元测试里用假 bridge 验证。真实的服务重启接管与升级已在 A17 中手工验证（[发行包的 A17 验证记录](release.md#a17-验证记录)），但两个版本都只有协议 v3，按版本选择帧的分支还没有实际用处。

## Responses 适配器与单一 bash 工具（01）

按 [01](../proposals/01-shell-protocol.md#通道映射) 的通道映射实现上文[模型接口](#responses-与消息阶段)两节：

- `provider.rs`：请求消息带调用 ID 和消息阶段；回答统一为“脚本、截断、拒绝、空、协议冲突”五种，另记 `commentary` 和工具调用旁的文本。三种接口各自构造工具定义、解析工具调用、重放带 ID 的脚本。
- `context.rs`：脚本记录的 `tool_call` 和 `message_phase` 带进请求；带调用 ID 的脚本之后那段终端记录标为该次调用的结果。
- `store_ext.rs`：派发时把这两个字段写进脚本记录。
- `agent_loop.rs`：生成记录增加 `commentary`、`text`；不执行时 `reason` 区分截断、拒绝、没有脚本和协议冲突。
- 配置增加 `bash_tool_models`，`kind` 增加 `responses`。Codex 的 API Key 账号也接受 `responses` 连接（见[第三方后端](agent-backends.md)）。

测试：

- 单元测试：Responses 没有阶段字段、带阶段字段两种回答（01 要求两者都测），聚合字段 `output_text` 不读；多个 `final_answer`、没有阶段时多个 `message`、未完成的三种原因、`refusal` 片段、未注册的工具调用；三种接口的工具模式下恰好一次调用、调用旁的文本、没有调用、两次调用、工具名不对、参数不是 JSON、参数多出字段或类型不对；三种接口按开关重放工具调用和阶段；脚本记录到请求消息的转换；`bash_tool_models` 必须列在 `models` 里。
- `a44_model_loop` 新增三条：`responses` 带阶段回答两条来信，脚本记录有 `message_phase`，生成记录有 `commentary`，第二次请求按阶段重放、不重放 commentary 和推理；`openai` 与 `responses` 的工具模式各两条来信，脚本记录有调用 ID，第二次请求把第一条脚本重放为工具调用和调用结果。

未覆盖：`anthropic` 的工具模式只有单元测试。阶段字段的实际出现比例和模型对工具的适应程度要按 [12](../proposals/12-implementation-plan.md) 用真实模型试验。

## 实例出网的放行规则

2026-12-25 在一台 x86_64 Debian 13 宿主（Docker 29.6，`FORWARD` 默认 `DROP`）上核对放行规则：去掉时实例访问外部和同节点互访都超时，加上后虚拟机和容器都能访问外部 HTTPS、局域网和彼此。访问宿主的 22 端口、Docker 容器的内部地址（宿主自己能连）、`169.254.169.254` 仍超时，从模拟的外部网段主动连实例也超时。清空 `AOS-FORWARD` 后 10 秒内补回。一台 ARM64 节点（默认策略为 `ACCEPT`）上访问外部、拒绝访问宿主，以及与它之间的跨节点 TCP 都正常。

## 提示词缓存与压缩（2026-12-26）

提交 `9d4ce1a`、`56ff720`、`2be7876`、`af47456`。模型是 gpt-6-luna，经 New API 的 `openai` 接口，文本模式；这个接口自动缓存超过 1024 token 的前缀，返回命中数。

**平时的请求**。窗口内的记录只追加，所以每次请求命中的约等于上一次请求的全部输入。[管理 Agent 的端到端验证](main-agent.md#端到端只跟总管说话2026-12-26)里各实例的合计：

| 实例 | 请求 | 输入 token | 命中 |
| --- | --- | --- | --- |
| 总管（前一轮，压缩 3 次） | 52 | 612,177 | 90% |
| 总管（最后一轮） | 28 | 284,441 | 94% |
| 监测实例（前一轮，没有压缩） | 55 | 1,198,115 | 97% |
| 监测实例（最后一轮，小窗口，压缩 1 次） | 16 | 63,592 | 80% |
| 计算实例（最后一轮，小窗口，压缩 2 次） | 33 | 224,673 | 91% |

服务重启、虚拟机恢复之后仍然命中。修改系统提示词后的第一次请求不命中。字节数除以 3 的估计是实际 token 数的 1.07 到 1.35 倍，压缩因此略早于设定的比例。

**压缩**。小窗口设为 14000 token，用同一个记账任务和上面的实例反复压缩：

| | 压缩次数 | 摘要请求的输入合计 | 其中命中 |
| --- | --- | --- | --- |
| 原来，每次都是单独的请求 | 4 | 37,542 | 0 |
| 沿用主请求 | 13 | 160,680 | 122,900（76%） |

- 没有命中的是上一次请求之后新增的内容。窗口越大，这部分占得越少：一次 30,024 token 的摘要请求命中 29,513。
- 13 次里有 2 次沿用主请求没有得到摘要，又发了单独的请求：一次模型写了一段脚本，一次把摘要包在 heredoc 里，后者现在能取出。没有一次退到确定性截断。
- 压缩后记账任务仍记得最初的全部要求。总管在小窗口里连续压缩 3 次后，还能答对各项工作的结果、所在机器、设备和用户改过的要求。

过程中修正的问题：

| 现象 | 处理 |
| --- | --- |
| 压缩之后，模型把同一段答复用 `printf` 打印了 8 遍，用户没有收到 | 没有回复时提醒，连续 3 个只打印文字的脚本视为等待 |
| 摘要丢掉了还没办完的来信里的细节 | 未回复的来信附原文 |
| 有作业在后台时，模型每两三秒查看一次 | `agent job read` 说明结束时会叫醒它 |
| 正文写成 `agent reply` 的参数，双引号里的反引号被 Shell 执行，路径丢失 | 报错并给出 heredoc 写法 |
| **升级工具后，运行中的虚拟机里所有脚本报“无法运行 Bash”** | 清理旧工具版本时只看 `config.json`，把虚拟机还在用的版本删了。现在也看 `vm.json`。换一版工具再启动另一台虚拟机，两个版本都保留，原来的虚拟机照常执行 |

单元测试覆盖沿用主请求、退回单独请求、暂时失败时不截断、来信附原文、视为等待和提醒的规则，以及三种接口的缓存命中数。`anthropic` 接口的缓存标记只有单元测试，没有对真实接口验证。

## 限制

- 13 号已取消本机模型代理，配置里的开关已删除，见[存储](storage.md)的迁移版本 3。
- `responses` 适配器已通过 New API 接真实模型运行（见[总管的端到端记录](main-agent.md)），消息阶段的实际出现比例需要开发者的真实模型试验（[12](../proposals/12-implementation-plan.md)）。
- `AOS-FORWARD` 排在宿主其他转发规则前面。管理员在 `FORWARD` 或 `DOCKER-USER` 里另写的、拦截实例出网的规则因此不起作用，要拦就写在上游网关，或在 `mangle` 表的 `FORWARD` 里写。
- 只管 iptables。`firewalld` 等用独立的 nftables 表拦截转发时，仍要在它那边放行实例网桥。
- 首次建立网络或接回已有网络时安装宿主规则，之后每 10 秒用一次 `iptables-save` 核对跳转、宿主链和中继链条数。发现链被清空或跳转丢失时重装，截获端口恢复可用时重新监听。复查存在时间窗口，条数相同的规则替换也可能漏检。
- `AOS-*` 链按固定名称在每个服务里清空重建。同一宿主上的多个服务（或并行的真实沙箱用例）会互相覆盖，只保留最后建立的网段的访问边界和地址转换。
- OpenAI 官方直连未单独验证。`anthropic` 适配器没有对真实接口测试。
- 宿主进程启动器（`ProcessLauncher`）只供测试，脚本直接在宿主上以当前用户运行，没有隔离，不能用于部署；配置无法选到它。
- 沙箱意外退出时若已有操作在途，由该操作结束后的核对处理。

---

[管理端后端实现](admin-backend.md) · [提案索引](../proposals/README.md)

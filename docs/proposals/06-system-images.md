---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-18
---

# 06 · 最低系统要求与基础系统归档

> 本篇描述现行的 gVisor 做法。[25](25-instance-isolation.md) 提议改用 KVM 虚拟机或容器，实现并验收后再更新本篇。

## 安装在现有 Linux 上

下表按单机部署列出。[多节点部署](18-execution-nodes.md)时，运行环境、资源和实例网络要求适用于每个执行节点。只做管理的 Main 无需 runsc 或 CNI。数据库和模型连接只在 Main 配置。

| 项目 | 首版要求 |
| --- | --- |
| 主机 | x86_64 或 ARM64 Linux，满足 [gVisor 的安装要求](https://gvisor.dev/docs/user_guide/install/)（Linux 5.9 及以上）和所选版本的运行条件 |
| 运行环境 | 本机安装 `runsc` 及同版本配套文件，使用 [Systrap](https://gvisor.dev/docs/architecture_guide/platforms/)，无需 KVM |
| 资源 | cgroup v2，可为实例设置 CPU、内存和进程上限。磁盘可容纳实例的系统目录和工作区 |
| 应用 | 一个 Rust 服务，包含管理页和数据库支持（默认内置 SQLite，可选连接远端 PostgreSQL），另附实例工具目录。模型和消息由宿主连接 |
| 数据库（可选） | 使用远端 PostgreSQL 时需 PostgreSQL 14 及以上（首版在 16 上验证），实例网络不能访问该数据库，见 [04](04-state-and-replay.md) |
| 网络 | 联网实例默认互访。固定地址需 CNI `bridge` 和 `static`，跨节点 TCP 由节点截获转发，见 [20](20-instance-network.md)。可单独配置为离线实例 |

启动前以一次性目录测试 runsc、工作区读写、脚本执行和 CLI 双向流。报告版本和失败环节。检查未通过时保留管理页，禁止把脚本转到宿主执行。

## 一个基础系统，三类目录

Debian 13 镜像包含 systemd、D-Bus、Bash、apt、证书、Git 和 Python。PID 1 是 `/sbin/init`，`agent.service` 随系统启动，它退出时实例关机，见 [03](03-rust-runtime.md)。宿主只从可信归档建立系统目录，使用固定 OCI 模板和 [05](05-root-and-gateway.md) 的能力集。

| 目录 | 创建与保留 |
| --- | --- |
| 实例系统目录 | 首次启动时解包为私有可写 rootfs。普通停启复用，重置时从归档生成全新目录，`/root` 也随之清空 |
| 实例工作区 | 首次创建时单独分配，绑定到 `/workspace`。停启和重置都保留。身份不符或目录缺失时停止并报告 |
| 工具目录 | `agent` 与执行脚本用的静态 Bash，以及与宿主 Codex app-server 同版本的 `codex-exec-server`（见 [13](13-agent-backends.md)），其中执行端由管理员另行提供，工具目录只读挂到 `/opt/agent-os`。实例启动时绑定当时的版本，见 [03](03-rust-runtime.md) |

系统目录和工作区是互相独立的宿主目录，不能将工作区放在会被清理的 rootfs 之下。首版用独立副本换取简单的停启语义，磁盘占用随实例数量增加。用 `--overlay2=none` 直接写入副本。`root:self` 的文件只为实例内的临时层提供后端，[正常销毁会清理该文件](https://github.com/gvisor/gvisor/blob/release-20261207.4/runsc/container/container.go#L1234-L1251)，不能依靠它保留安装结果。启动前核对目录归属和写权限。数据库和工作区需另行备份：本地 SQLite 备份数据目录中的数据库文件，远端 PostgreSQL 按数据库自己的方式备份（例如 `pg_dump`）。

OCI 模板为 `/run` 和 `/tmp` 分别挂载实例私有的 tmpfs，根目录权限分别为 `0755` 和 `1777`。两者随每次新启动清空，Runtime 重连时保留。控制 socket、PID 文件和临时输出不进入系统归档或工作区备份。

## 存储与服务

和普通电脑一样，程序直接使用文件系统的可用空间。宿主不按实例分配磁盘额度，也不轮询目录大小来暂停任务。共享磁盘写满可能影响其他实例。程序收到真实写入错误，宿主无法提交记录时按 [04](04-state-and-replay.md) 处理。实例目录的挂载要求见 [05](05-root-and-gateway.md)。

程序在后台运行还是作为服务运行，由 Agent 用普通 Linux 工具自己决定，宿主不提供专门机制，也不运行工作区里的启动脚本。停启保留系统目录，已启用的 unit 随系统启动。重建会清除系统目录，自定义 unit、软件包和 `/root` 一并消失。需要恢复的内容保存在工作区，Agent 收到 `system.booted` 后自行恢复。

## 联网和资源

联网实例各有独立网络命名空间及局域网地址。Main 规划受管子网和实例 IP，Node 用 CNI 在本机配置网桥、接口、地址和路由。[gVisor 网络栈](https://gvisor.dev/docs/architecture_guide/networking/) 启动时读取命名空间中的接口配置。节点在 OCI 中指定网络命名空间，使用 `--network=sandbox`。同一网桥内直接通信。跨节点时，Node 按 [20](20-instance-network.md) 截获发往其他节点的 TCP 连接，经 [19](19-node-connection.md) 的节点会话转发。同节点实例间的流量保留源 IP，普通出网仍按节点网段做地址转换。默认可达范围见 [05](05-root-and-gateway.md)。每次建立网络时只为本项目的网桥配置转发与访问边界，保留已有宿主网络规则。节点启用或变更截获范围前，检查所有受管网段与本机网络的冲突。停止和归档只清理该代接口，保留实例的固定地址。初始化失败时不借用宿主网络。离线实例用 `--network=none`，仍可通过 bridge 使用本机 CLI。

宿主 cgroup 约束整个实例。沙箱内单独使用 runsc 提供的可写 cgroup v2，禁止绑定宿主 cgroup 目录。

---

[上一篇](05-root-and-gateway.md) · [提案索引](README.md) · [下一篇](08-self-improvement.md)

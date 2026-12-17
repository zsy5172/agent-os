---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-17
---

# 06 · 最低系统要求与基础系统归档

## 安装在现有 Linux 上

| 项目 | 首版要求 |
| --- | --- |
| 主机 | x86_64 或 ARM64 Linux，满足 [gVisor 的安装要求](https://gvisor.dev/docs/user_guide/install/)（Linux 5.9 及以上）和所选版本的运行条件 |
| 运行环境 | 本机安装 `runsc` 及同版本配套文件，使用 [Systrap](https://gvisor.dev/docs/architecture_guide/platforms/)，无需 KVM |
| 资源 | cgroup v2，可为实例设置 CPU、内存和进程上限。磁盘可容纳实例的系统目录和工作区 |
| 应用 | 一个 Rust 服务，包含管理页和数据库支持（默认内置 SQLite，可选连接远端 PostgreSQL），另附实例工具目录。模型和消息由宿主连接 |
| 数据库（可选） | 使用远端 PostgreSQL 时需 PostgreSQL 14 及以上（首版在 16 上验证），实例网络不能访问该数据库，见 [04](04-state-and-replay.md) |
| 网络 | 联网实例使用局域网互访。可单独配置为离线实例 |

启动前以一次性目录测试 runsc、工作区读写、脚本执行和 CLI 双向流。报告版本和失败环节。检查未通过时保留管理页，禁止把脚本转到宿主执行。

## 一个基础系统，三类目录

Debian 13 镜像包含 systemd、D-Bus、Bash、apt、证书、Git 和 Python。PID 1 是 `/sbin/init`，`agent.service` 随系统启动。宿主只从可信归档建立系统目录，使用固定 OCI 模板和 [05](05-root-and-gateway.md) 的能力集。

| 目录 | 创建与保留 |
| --- | --- |
| 实例系统目录 | 首次启动时解包为私有可写 rootfs。普通停启复用，重置时从归档生成全新目录，`/root` 也随之清空 |
| 实例工作区 | 首次创建时单独分配，绑定到 `/workspace`。停启和重置都保留。身份不符或目录缺失时停止并报告 |
| 工具目录 | `agent` 与执行脚本用的静态 Bash，以及与宿主 Codex app-server 同版本的 `codex-exec-server`（见 [13](13-agent-backends.md)），随宿主软件包发布，只读挂到 `/opt/agent-os`。实例启动时绑定当时的版本，见 [03](03-rust-runtime.md) |

系统目录和工作区是互相独立的宿主目录，不能将工作区放在会被清理的 rootfs 之下。首版用独立副本换取简单的停启语义，磁盘占用随实例数量增加。用 `--overlay2=none` 直接写入副本。`root:self` 的文件只为实例内的临时层提供后端，[正常销毁会清理该文件](https://github.com/gvisor/gvisor/blob/release-20261207.4/runsc/container/container.go#L1234-L1251)，不能依靠它保留安装结果。启动前核对目录归属和写权限。数据库和工作区需另行备份：本地 SQLite 备份数据目录中的数据库文件，远端 PostgreSQL 按数据库自己的方式备份（例如 `pg_dump`）。

OCI 模板为 `/run` 和 `/tmp` 分别挂载实例私有的 tmpfs，根目录权限分别为 `0755` 和 `1777`。两者随每次新启动清空，Runtime 重连时保留。控制 socket、PID 文件和临时输出不进入系统归档或工作区备份。

## 存储与启动脚本

和普通电脑一样，程序直接使用文件系统的可用空间。宿主不按实例分配磁盘额度，也不轮询目录大小来暂停任务。共享磁盘写满可能影响其他实例。程序收到真实写入错误，宿主无法提交记录时按 [04](04-state-and-replay.md) 处理。实例目录的挂载要求见 [05](05-root-and-gateway.md)。

保留可选的 `/workspace/.agent/boot`，用于重建后恢复依赖等一次性准备。每代启动先在私有 `/run` 占位。脚本可执行且管理员没有跳过时运行一次，输出和退出码按作业记录。重连或重启 daemon 不再执行。

常驻程序由 systemd 管理，用 `systemctl enable --now <服务>` 设置开机启动。普通停启保留自定义 unit 和软件包，重建会清除系统目录。需要恢复的 unit 源文件和安装步骤保存在工作区。

## 联网和资源

联网实例各有独立网络命名空间及局域网地址。宿主可用[现有 CNI 插件](https://gvisor.dev/docs/tutorials/cni/)将它们接入同一网桥，写入 OCI 网络配置，使用 `--network=sandbox`。支持实例间直接通信，默认可达范围见 [05](05-root-and-gateway.md)。每次建立网络时只为本项目的网桥配置转发与访问边界，保留已有宿主网络规则。停止后清理该代网络，初始化失败时不借用宿主网络。离线实例用 `--network=none`，仍可通过 bridge 使用本机 CLI。

宿主 cgroup 约束整个实例。沙箱内单独使用 runsc 提供的可写 cgroup v2，禁止绑定宿主 cgroup 目录。

---

[上一篇](05-root-and-gateway.md) · [提案索引](README.md) · [下一篇](08-self-improvement.md)

---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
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

每个架构发布一份 Debian 13 根文件系统归档，包含 Bash、包管理器、证书、Git 和 Python，`/usr/bin/agent` 是指向工具目录的链接。宿主根据固定模板生成 OCI bundle，实例启动时由 `agent init` 担任 PID 1，沙箱内的能力集见 [05](05-root-and-gateway.md)。只从已安装的可信归档初始化新的系统目录，不提供任意镜像导入。

| 目录 | 创建与保留 |
| --- | --- |
| 实例系统目录 | 首次启动时解包为私有可写 rootfs。普通停启复用，重置时从归档生成全新目录，`/root` 也随之清空 |
| 实例工作区 | 首次创建时单独分配，绑定到 `/workspace`。停启和重置都保留。身份不符或目录缺失时停止并报告 |
| 工具目录 | `agent` 与执行脚本用的静态 Bash，以及与宿主 Codex app-server 同版本的 `codex-exec-server`（见 [13](13-agent-backends.md)），随宿主软件包发布，只读挂到 `/opt/agent-os`。实例启动时绑定当时的版本，见 [03](03-rust-runtime.md) |

系统目录和工作区是互相独立的宿主目录，不能将工作区放在会被清理的 rootfs 之下。首版用独立副本换取简单的停启语义，磁盘占用随实例数量增加。用 `--overlay2=none` 直接写入副本。`root:self` 的文件只为实例内的临时层提供后端，[正常销毁会清理该文件](https://github.com/gvisor/gvisor/blob/release-20261207.4/runsc/container/container.go#L1234-L1251)，不能依靠它保留安装结果。启动前核对目录归属和写权限。数据库和工作区需另行备份：本地 SQLite 备份数据目录中的数据库文件，远端 PostgreSQL 按数据库自己的方式备份（例如 `pg_dump`）。

OCI 模板为 `/run` 和 `/tmp` 分别挂载实例私有的 tmpfs，根目录权限分别为 `0755` 和 `1777`。两者随每次新启动清空，Runtime 重连时保留。控制 socket、PID 文件和临时输出不进入系统归档或工作区备份。

## 存储与启动脚本

和普通电脑一样，程序直接使用文件系统的可用空间。宿主不按实例分配磁盘额度，也不轮询目录大小来暂停任务。共享磁盘写满可能影响其他实例。程序收到真实写入错误，宿主无法提交记录时按 [04](04-state-and-replay.md) 处理。实例目录的挂载要求见 [05](05-root-and-gateway.md)。

每次新启动时，若 `/workspace/.agent/boot` 存在且可执行，init 就在实例内运行一次。每个启动代次只触发一次，启动命令与结果查询分开。重复收到同代启动请求时返回原作业号，不再次拉起常驻程序。只重连时跳过，管理员也可跳过故障启动项。

记录启动脚本输出与退出码，超时转后台。失败时仍可操作终端。常驻服务通过 `agent job start --restart -- PROGRAM ARG...` 启动，指定程序自己的前台运行选项，避免自行转为守护进程。`agent job cancel` 取消本次运行和重试。若下次开机也不想再启动，需同时修改启动脚本。

## 联网和资源

联网实例各有独立网络命名空间及局域网地址。宿主可用[现有 CNI 插件](https://gvisor.dev/docs/tutorials/cni/)将它们接入同一网桥，写入 OCI 网络配置，使用 `--network=sandbox`。支持实例间直接通信，默认可达范围见 [05](05-root-and-gateway.md)。每次建立网络时只为本项目的网桥配置转发与访问边界，保留已有宿主网络规则。停止后清理该代网络，初始化失败时不借用宿主网络。离线实例用 `--network=none`，仍可通过 bridge 使用本机 CLI。

每代实例独立设置 cgroup，核对限制和所属进程。早期[实验](../implementation/gvisor-systrap.md)使用只读根、关闭网络并跳过 cgroup。完整的可写系统、网络和限额仍需实测。

---

[上一篇](05-root-and-gateway.md) · [提案索引](README.md) · [下一篇](08-self-improvement.md)

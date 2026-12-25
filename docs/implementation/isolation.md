---
doc_status: implementation
doc_owner: agent-os
status_reviewed: 2026-12-25
---

# 实例运行方式实现 · 容器与虚拟机

本文实现 [25 号提案](../proposals/25-instance-isolation.md)：支持 KVM 的机器用 Cloud Hypervisor 虚拟机，不支持的用 runc 容器，现有的 gVisor 在迁移期间继续可用。验收项为 [12](../proposals/12-implementation-plan.md) 的 A119–A124。未写明的行为沿用 [Runtime 实现](runtime.md) 的 runsc 驱动，例如代次、握手、作业补发、系统目录标识和启动前清理现场。

## 分批

| 批次 | 内容 | 能否在 CI 验证 |
| --- | --- | --- |
| 1 | 运行方式字段、节点检查与上报、新建与切换、接口与页面、`agent admin create --isolation`、启动器按运行方式分派 | 能 |
| 2 | 容器启动器 | 能，需要 runc 和可用的用户命名空间 |
| 3 | 虚拟机启动器、daemon 的 vsock 通道、内核与磁盘镜像 | 只能验证程序逻辑，开机要在有 KVM 的机器上 |
| 4 | 迁移提示：管理页列出仍用 gVisor 的实例 | 能 |

移除 gVisor 按 25 号留到之后的版本，不在本文范围。

## 运行方式字段

- **取值**。`kvm`、`container`，以及迁移期间的 `gvisor`。
- **存放位置**。作为运行设置的一项放进 `RuntimeSettings`，与基础系统、资源和网络一样分已应用和待应用两份。值为 `gvisor` 时不写出，读取时缺省为 `gvisor`，所以旧库不用迁移数据，已有实例都按 `gvisor` 读出。新建实例写入选定的值。
- **切换**。修改运行方式只改待应用设置，管理员执行“重建系统”时生效，与修改基础系统相同。重建保留工作区、会话和授权，`/workspace` 以外的内容按新方式重新生成（14）。
- **`runtime_id`**。数据库列 `instances.runsc_id` 改名为 `runtime_id`，代码中的 `runsc_id` 一并改名。格式仍是 `aos-<实例 ID>-e<代次>`，即“实例 ID 加代次”。节点会话里的字段名保持 `runsc_id`，旧版本节点照常能解析。
- **启动请求**。运行方式随 `StartRequest` 和节点会话 `launch` 请求里的 `runtime` 一起传递。`gvisor` 不写出，旧版本节点照常接受；其他方式会带上 `isolation`，旧版本节点的运行设置拒绝未知字段，启动失败。Main 也会按下一节的检查结果提前拒绝。

## 节点检查与上报

节点在现有的本机检查里加三项，名称为 `isolation:kvm`、`isolation:container`、`isolation:gvisor`。本机节点由 Main 用同一函数检查。管理页的节点详情显示每项的结果和原因。

| 检查 | 通过条件 | 不通过时的原因示例 |
| --- | --- | --- |
| `isolation:kvm` | 能以读写方式打开 `/dev/kvm`；ARM64 上 `/proc/interrupts` 或设备树表明中断控制器是 GICv3；`[runtime.vm]` 配置的 Cloud Hypervisor、`virtiofsd`、内核和初始内存盘都存在且可执行或可读 | `没有 /dev/kvm`、`中断控制器是 GICv2，Cloud Hypervisor 需要 GICv3`、`找不到 /usr/lib/agent-os/vm/cloud-hypervisor` |
| `isolation:container` | `runc --version` 成功；`/proc/sys/user/max_user_namespaces` 大于 0；cgroup v2（或混合挂载里同时有 v2 层和 `name=systemd` 层）；内核支持映射挂载（在数据目录所在的文件系统上实际建一次映射挂载） | `内核不支持映射挂载`、`没有 cgroup v2` |
| `isolation:gvisor` | 现有的 runsc 检查 | 现有文字 |

- **所有者限制**。`/etc/agent-os/agent-os.toml` 的 `[runtime] isolation = ["kvm", "container"]` 限制本机可用的方式，不写时为本机支持的全部方式。被限制的方式检查结果记为不通过，原因为 `节点所有者没有开放`。
- **可用方式**。检查通过的方式按 `kvm`、`container`、`gvisor` 排列。只要 `kvm` 或 `container` 可用，新建实例就不能再选 `gvisor`；两者都不可用时才允许 `gvisor`，原有节点因此照常可用。
- **默认值**。可用方式中的第一项。
- **Main 所在机器的提示**。本机节点不支持 `kvm` 时，节点详情始终显示 25 号的提示：换一台支持 KVM 的机器，或关闭本机执行。不阻止使用容器。
- **旧版本节点**。上报里没有 `isolation:*` 检查的节点只支持 `gvisor`。
- **节点可用性**。`isolation:*` 检查不计入“节点缺少”的判断，只决定可选的方式。节点有 `kvm` 或 `container` 可用时，`runsc` 检查不通过也不算缺少。
- **尚未实现的方式**。某种方式的启动器还没有实现时，它的检查记为不通过，原因为“本版本尚未实现虚拟机”或“…容器”，新建实例因此选不到它。各批实现后去掉。

## 新建、修改与命令

- **接口**。`POST /api/instances` 和 `PATCH` 的运行设置接受 `isolation`。值不在该节点可用方式中时返回 422 `isolation_unavailable`，带节点给出的原因。省略时用默认值。
- **页面**。新建页先选节点，再在“运行方式”里列出该节点的可用方式，默认选中第一项，每项附一句说明：虚拟机“独立内核，隔离最强，每个实例约 150 MiB 起”，容器“与宿主共用内核，每个实例约 30 MiB 起”。设置页可以改运行方式，保存后与其他待应用设置一样提示重建生效。概览页的“基本信息”显示运行方式。
- **管理 Agent**。`agent admin create --isolation kvm|container`，省略时用默认值。`agent admin config set ID --rev N --isolation kvm|container` 修改待应用的运行方式。`agent admin show` 显示运行方式。
- **KVM 后来不可用**。选定 `kvm` 的实例启动时，节点再检查一次 `isolation:kvm`。不通过时启动失败，实例进入 `error`，原因为检查给出的文字，不改用容器（A119）。

## 启动器分派

节点和 Main 本机都只有一个 `Launcher` 对象。它改为按运行方式分派的组合启动器，里面放 runsc、runc 和虚拟机三个启动器，没有配置或检查不通过的为空。

- `launch` 按请求里的运行方式选择。选中的启动器为空时启动失败，原因为对应检查的文字。
- 启动前在 bundle 目录 `instances/<id>/bundles/<runtime_id>/` 里写一个 `isolation` 文件，内容是运行方式。其余调用只带 `runtime_id`，组合启动器读这个文件决定交给谁。文件不存在时按 `gvisor` 处理，覆盖本功能之前的 bundle。
- 停止、核对、接回、用量和执行的行为与 runsc 驱动相同，只是各自的底层调用不同，见下两节。

## 容器

### 调用

使用私有的 `--root <data_dir>/runc`。所有调用用参数数组。

| 目的 | 调用 |
| --- | --- |
| 启动 | 准备系统目录、网络和 bundle，`runc create --bundle <路径> <ID>`，把容器的 cgroup 目录交给映射后的 root（下文），再 `runc start <ID>` |
| 核对 | `runc state <ID>`，比对状态、ID 和 bundle 路径 |
| 连接 | `runc exec <ID> /opt/agent-os/bin/agent bridge` |
| 执行 | `runc exec <ID> <程序>`，Codex 执行端直接启动 |
| 停止 | `runc exec <ID> /usr/bin/systemctl --no-block poweroff`，强制时 `runc kill <ID> KILL`，确认停止后 `runc delete --force <ID>` 并清理本代网络 |
| 用量 | `runc events --stats <ID>`，格式与 runsc 相同 |

### 用户命名空间

- **编号段**。每个实例独占一段 65536 个编号，宿主上的起点为 `1073741824 + 槽位 × 65536`。槽位由节点分配，记在 `instances/<id>/idmap`：在锁内扫描本机全部实例目录，取最小的空闲槽位。实例目录删除时槽位释放。不同实例的编号段因此不重叠（A122）。
- **映射挂载**。系统目录、工作区和工具版本目录都用映射挂载，宿主上的文件属主不变：实例里的 root 写出的文件在宿主上仍属于 root。三处都由节点建立：用 `open_tree` 克隆源目录，`mount_setattr` 加上实例的映射，再 `move_mount` 到 `/run/agent-os/mnt/<runtime_id>/` 下的 `rootfs`、`workspace`、`tools`。工作区加 `nosuid,nodev`，工具目录再加只读。挂载点放在 `/run/agent-os` 而不放在数据目录里，是因为映射后的 root 要能逐级进入挂载点的每一层上级目录，而数据目录是 `0700`；`/run/agent-os`、`mnt` 和每个 `<runtime_id>` 目录为 `0711`，只能进入，列不出其他实例。`config.json` 里的根目录、工作区和工具目录都指向这三个挂载点。建立映射挂载失败时启动失败，不退回到没有映射的容器。停止或启动失败时卸载三处并删除目录。
- **工具版本**。挂载点不再带工具版本号，节点把本代钉住的工具版本目录写进 `config.json` 的注解 `io.agent-os.tools`，接回时从注解读出版本。
- **cgroup**。容器的 cgroup 为 `/agent-os/<runtime_id>`，资源上限与 runsc 相同。`runc create` 之后、`runc start` 之前，节点把这个目录和其中的 `cgroup.procs`、`cgroup.subtree_control`、`cgroup.threads` 交给映射后的 root，systemd 才能建立自己的子 cgroup（25）。宿主是 cgroup v1 与 v2 的混合挂载时，交出 `systemd/agent-os/<runtime_id>` 和 `unified/agent-os/<runtime_id>` 两层，v1 层另交出 `tasks`。
- **文件数上限**。用户命名空间里不能把上限提到节点服务自身的硬上限以上，`RLIMIT_NOFILE` 设为节点服务的硬上限，最多 65536。
- **命名空间**。pid、ipc、uts、mount、network、cgroup、user。联网实例的 network 指向本代的命名空间文件，由宿主建立，实例里的 root 不能改它的地址和路由。

### 权限与设备

- 能力集与 runsc 相同，Docker 默认能力去掉 `CAP_NET_RAW`，共 13 项，都只在实例自己的用户命名空间里有效。
- seccomp 使用随程序发布的规则，内容取自 Docker 的默认规则（moby/profiles 提交 8c7b0d2 的 `seccomp/default.json`，Apache-2.0，来源写在 `oci.rs` 的注释里），按上面 13 项能力和本机架构筛选后写进 `config.json`，默认拒绝，返回 `EPERM`。加载内核模块、`kexec`、`bpf`、`mount`、`unshare` 等因此被拒绝。实例的 systemd 在挂载被拒时照常启动，不需要 `CAP_SYS_ADMIN`。
- 设备规则先拒绝全部，再由 runc 放行它默认的 `/dev/null`、`/dev/zero`、`/dev/full`、`/dev/random`、`/dev/urandom`、`/dev/tty`、`/dev/ptmx` 和 `/dev/pts`。授权硬件的设备文件由 24 号的实现加入。
- `/sys` 只读：离线实例挂实例自己的 sysfs；联网实例加入宿主建立的网络命名空间，内核不许在里面新挂 sysfs，改为递归只读绑定宿主的 `/sys`（与 runc 无特权模式相同），实例看到的内容与宿主上的普通用户相同，写不进去。`/proc` 下的 `sys`、`sysrq-trigger`、`irq`、`bus` 只读，`kcore`、`keys`、`timer_list` 等用空文件遮住，与 runc 的默认做法相同。

### 启动前检查

- `/proc/sys/fs/inotify/max_user_instances` 小于 128 或 `max_user_watches` 小于 8192 时启动失败，原因写明当前值和处理命令，例如 `sysctl -w fs.inotify.max_user_instances=128`。节点不自行修改宿主设置。每个实例的 root 在宿主上是不同的用户，限额按用户计算，实例之间互不占用。
- 映射后的 root 只经过 `/run/agent-os/mnt/<runtime_id>` 访问系统目录、工作区和工具，数据目录的模式不变。

### 网络

与 runsc 相同：每代一个网络命名空间，CNI `bridge` 加 `static` 接入网桥。容器直接使用这个命名空间里的网卡，CNI `DEL` 能按网卡地址删除自己的规则。

## 虚拟机

### 文件与配置

```toml
[runtime.vm]
# 以下为默认值
cloud_hypervisor = "/usr/lib/agent-os/vm/cloud-hypervisor"
virtiofsd = "/usr/lib/agent-os/vm/virtiofsd"
kernel = "/usr/lib/agent-os/vm/vmlinux"      # ARM64 为 Image
initrd = "/usr/lib/agent-os/vm/initrd.img"
modules = "/usr/lib/agent-os/vm/modules"
disk_gib = 16
```

- **内核**。Debian 官方内核。`scripts/build-vm.sh` 从 Debian 的内核包解出内核、模块目录，x86_64 另解出未压缩的 `vmlinux`；再用一个只含所需模块的初始内存盘（virtio 磁盘、virtiofs、vsock、virtio 网卡、ext4），由同一脚本生成。内核和模块不放进系统镜像，同一个系统镜像在三种方式下通用。
- **系统盘**。`instances/<id>/system.img`，ext4，稀疏文件，大小 `disk_gib`。首次启动和重建时把基础系统归档解包到临时目录，用 `mkfs.ext4 -d` 生成镜像，再删除临时目录。普通停启复用原镜像。系统目录标识的写法与 runsc 相同。
- **工作区和工具目录**。各用一个 `virtiofsd` 共享：工作区可写，工具目录只读。模块目录也用只读的 virtiofs 挂入 `/lib/modules`。
- **内核命令行**。`console=hvc0 root=/dev/vda rw agent_os.instance=<ID> agent_os.epoch=<代次> systemd.mount-extra=workspace:/workspace:virtiofs systemd.mount-extra=tools:/opt/agent-os:virtiofs:ro systemd.mount-extra=modules:/lib/modules:virtiofs:ro`。`agent.service` 改为在 `AGENT_OS_INSTANCE` 为空时从 `/proc/cmdline` 读取实例 ID 和代次，容器和 runsc 照旧用环境变量。

### 进程与权限

- **低权限用户**。Cloud Hypervisor 和 `virtiofsd` 以实例编号段里的一个普通编号运行（与容器共用槽位分配，起点加 65535），不带任何能力，没有对应的系统账号。工作区和工具目录先建成映射到该编号段的映射挂载，`virtiofsd` 在只包含这段映射的用户命名空间里运行，实例里的 root 对应宿主上的 root 属主。`/dev/kvm` 和网卡由节点在启动前打开，把描述符交给子进程，子进程本身不需要访问这些设备文件的权限（需实测）。
- **Cloud Hypervisor 参数**。`--kernel`、`--initramfs`、`--cmdline`、`--disk path=system.img`、`--fs` 两到三项、`--vsock cid=3,socket=<bundle>/vsock.sock`、`--net fd=<描述符>`（联网实例）、`--cpus boot=<核数>`、`--memory size=<上限>M,shared=on`（virtiofs 需要共享内存）、`--balloon free_page_reporting=on`、`--seccomp true`、`--landlock`、`--api-socket <bundle>/api.sock`、`--serial off --console off`。不提供其他设备。
- **cgroup**。Cloud Hypervisor 和各 `virtiofsd` 放进 `/agent-os/<runtime_id>`，内存上限为实例内存加 256 MiB（自定），进程数上限 64。
- **网络**。节点在本代网络命名空间里建一个 tap 设备，CNI 把它接入网桥，地址由虚拟机里的 systemd-networkd 按内核命令行 `ip=<地址>::<网关>:<掩码>::eth0:off` 配置。

### 命令通道

宿主侧经 Cloud Hypervisor 的 vsock 套接字连接实例：连到 `<bundle>/vsock.sock`，写入 `CONNECT <端口>\n`，读到 `OK <端口>\n` 后就是到实例内该端口的字节流。套接字文件模式 `0600`，属于运行 Cloud Hypervisor 的编号，只有节点服务（root）能打开。

| 端口 | 用途 | 内容 |
| --- | --- | --- |
| 1024 | bridge | 与 `bridge.sock` 完全相同的帧流 |
| 1025 | 执行 | 第一行为 JSON `{"argv":[...]}`，之后双方按“类型 1 字节 + 长度 4 字节 + 内容”交换：类型 0 为 stdin，1 为 stdout，2 为 stderr，3 为退出码（4 字节），4 为关闭 stdin |

- daemon 在虚拟机里监听这两个端口，`--vsock` 启动参数由 `agent.service` 在检测到 `/dev/vsock` 时加上。只接受对端 CID 为 2（宿主）的连接，其余立即关闭。端口被占用时 daemon 报错退出，按 unit 设置实例关机。
- 停止时经端口 1025 执行 `/usr/bin/systemctl --no-block poweroff`。通道不可用或强制停止时，经 API 套接字发送 `vm.power-button`，超时后结束 Cloud Hypervisor 进程。
- 宿主侧的 bridge 和执行流没有子进程，`Proc` 的结束和等待作用在连接上。

### 核对与接回

- Cloud Hypervisor 用 `setsid` 启动，不随节点服务退出。进程号和启动时间写在 bundle 的 `vmm.pid`。核对时进程仍在、启动时间一致且 API 套接字的 `vm.info` 返回运行中，就算运行中。
- 节点服务重启后按上述核对接回，不另开一份（A121）。
- 用量：CPU 和内存取 Cloud Hypervisor 与 `virtiofsd` 所在 cgroup 的统计，进程数取不到，显示为空。

### 备份与工作区

- 实例停机时工作区仍是宿主上的普通目录，管理页、备份和记忆照常访问（25）。
- 备份的 `system` 部分对虚拟机实例是一个条目 `system.img`，按稀疏文件写入归档，恢复时写回。

## 迁移提示

- 实例列表和概览页对 `gvisor` 实例显示“仍在使用 gVisor，可在设置里改为虚拟机或容器，重建后生效”，前提是它所在的节点已有 `kvm` 或 `container` 可用。
- 节点详情列出仍用 `gvisor` 的实例数。

## 自定的默认值

| 项目 | 取值 |
| --- | --- |
| 编号段起点与长度 | `1073741824`，每实例 65536 |
| inotify 下限 | `max_user_instances` 128，`max_user_watches` 8192 |
| 虚拟机磁盘 | 16 GiB，稀疏 |
| 虚拟机程序的额外内存 | 256 MiB |
| vsock 端口 | bridge 1024，执行 1025，实例 CID 3 |

## 测试计划

- 批 1：迁移后旧实例为 `gvisor`；节点检查和所有者限制；新建时的默认值、可用方式和 422；修改运行方式进入待应用、重建后生效；`agent admin create --isolation`；组合启动器按 `isolation` 文件分派；旧版本节点只算 `gvisor`。
- 批 2：用真实的系统归档跑容器（`tests/a122_container.rs`，设置 `AGENT_OS_TEST_RUNC` 时运行），覆盖 A120 中可在一台机器上完成的部分，以及 A122：宿主上的编号、两个实例编号段不重叠、加载模块和写内核参数被拒、打不开未授权设备、看不到其他实例、映射挂载不支持时拒绝启动、inotify 限额不足时的报告。
- 批 3：命令行参数、vsock `CONNECT` 握手、执行流的分帧、daemon 拒绝非宿主连接和端口被占用时退出，用模拟的套接字测试。真实开机、接回和 A121 其余部分要在有 KVM 的机器上运行。
- 批 4：迁移提示的显示条件。

## 实现记录

| 批次 | 提交 | 结果 |
| --- | --- | --- |
| 1 | 4f4d423 | 运行方式字段、`runtime_id` 改名（迁移 13）、三项节点检查和可用方式、新建与修改的校验和 422、`agent admin create/config set --isolation`、组合启动器、管理页的选择和节点提示。`cargo test -p agent-os` 在 SQLite 和本机 PostgreSQL 16 上各 382 项通过，clippy 无警告；前端类型检查、59 个单元测试和构建通过。虚拟机和容器在本批记为“尚未实现” |
| 2 | 待写 | |
| 3 | 待写 | |
| 4 | 待写 | |
| 2 | 1dce3b4 | runc 容器启动器：编号段槽位、三处映射挂载、cgroup 委托（v2 与混合挂载）、Docker 默认 seccomp、设备全拒、遮蔽与只读路径、inotify 检查、联网实例只读绑定 `/sys`；节点检查加映射挂载探测；容器记为已实现。真实测试在云端一台 cgroup 混合挂载、内核 6.18 的机器上以 root 运行，Debian 软件源在这里访问不了，改用按 `build-rootfs.sh` 同样步骤做的 Ubuntu 24.04 系统归档：两个实例（一个离线、一个联网）都开机到 systemd 无失败服务，编号段不重叠，写内核参数、自建设备节点、`unshare` 和联网实例改地址都被拒绝，宿主设备不可见，实例写的文件在宿主上属于 root，停止、再启动和用量正常，停止后不留挂载。没测到的：在不支持映射挂载的文件系统上拒绝启动（只有检查项和启动器的出错路径），纯 cgroup v2 宿主上的委托，Debian 13 系统归档。`cargo test -p agent-os` 在 SQLite 和 PostgreSQL 16 上各 387 项通过，clippy 无警告 |

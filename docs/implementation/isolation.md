---
doc_status: implementation
doc_owner: agent-os
status_reviewed: 2026-12-26
---

# 实例运行方式实现 · 容器与虚拟机

本文实现 [25 号提案](../proposals/25-instance-isolation.md)：支持 KVM 的机器用 Cloud Hypervisor 虚拟机，不支持的用 runc 容器，现有的 gVisor 在迁移期间继续可用。验收项为 [12](../proposals/12-implementation-plan.md) 的 A119–A124。未写明的行为沿用 [Runtime 实现](runtime.md) 的 runsc 驱动，例如代次、握手、作业补发、系统目录标识和启动前清理现场。

## 分批

| 批次 | 内容 | 能否在 CI 验证 |
| --- | --- | --- |
| 1 | 运行方式字段、节点检查与上报、新建与切换、接口与页面、`agent admin create --isolation`、启动器按运行方式分派 | 能 |
| 2 | 容器启动器 | 能，需要 runc 和可用的用户命名空间 |
| 3 | 虚拟机启动器、daemon 的 vsock 通道、内核与磁盘镜像 | 程序逻辑能；开机需要 KVM，见[真机验证记录](#真机验证记录) |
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
| `isolation:kvm` | 能以读写方式打开 `/dev/kvm`；ARM64 上 `/proc/interrupts` 或设备树表明中断控制器是 GICv3；`[runtime.vm]` 配置的 Cloud Hypervisor、`virtiofsd`、内核、初始内存盘和模块目录都存在且可执行或可读；有 `mkfs.ext4`；cgroup v2 | `没有 /dev/kvm`、`中断控制器是 GICv2，Cloud Hypervisor 需要 GICv3`、`找不到 /usr/lib/agent-os/vm/cloud-hypervisor` |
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
- `Launcher::running` 列出本机仍在运行的沙箱，供 `node leave --stop` 和备份、恢复核对：runsc 和 runc 用各自的 `list`，虚拟机看进程记录。状态目录里没有本项目的沙箱时不要求装有对应的程序；有记录却查不了时报错，不当成没有在运行。
- 不重建就启动时先核对系统的格式：实例目录里只有另一种格式的系统（容器的 `system/` 或虚拟机的 `disk/system.img`）时拒绝启动，提示重建或恢复对应的备份，不会另建一份盖掉它。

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

- **命名空间由节点建立**。节点用子进程换成实例编号段的起点（保留能力）后 `unshare(CLONE_NEWUSER)`，所以命名空间归实例的编号所有。`config.json` 里只给它的路径（节点进程的描述符，`runc create` 完成前一直开着），不给编号映射，runc 不接受两者同时出现。归属有实际影响：inotify 等限额除了记在实例自己的编号上，还逐级记在命名空间的所有者上，由 runc 自己建立时归宿主 root，所有实例会和宿主的 root 进程共用一份 `max_user_instances`。
- **编号段**。每个实例独占一段 65536 个编号，宿主上的起点为 `1073741824 + 槽位 × 65536`。槽位由节点分配，记在 `instances/<id>/idmap`：在锁内扫描本机全部实例目录，取最小的空闲槽位。实例目录删除时槽位释放。不同实例的编号段因此不重叠（A122）。
- **映射挂载**。系统目录、工作区和工具版本目录都用映射挂载，宿主上的文件属主不变：实例里的 root 写出的文件在宿主上仍属于 root。三处都由节点建立：用 `open_tree` 克隆源目录，`mount_setattr` 加上实例的映射，再 `move_mount` 到 `/run/agent-os/mnt/<runtime_id>/` 下的 `rootfs`、`workspace`、`tools`。三处都加 `nodev`，里面的设备节点打不开；工作区另加 `nosuid`，工具目录加 `nosuid` 和只读。挂载点放在 `/run/agent-os` 而不放在数据目录里，是因为映射后的 root 要能逐级进入挂载点的每一层上级目录，而数据目录是 `0700`；`/run/agent-os`、`mnt` 和每个 `<runtime_id>` 目录为 `0711`，只能进入，列不出其他实例。`config.json` 里的根目录、工作区和工具目录都指向这三个挂载点。建立映射挂载失败时启动失败，不退回到没有映射的容器。停止或启动失败时卸载三处并删除目录。
- **工具版本**。挂载点不再带工具版本号，节点把本代钉住的工具版本目录写进 `config.json` 的注解 `io.agent-os.tools`，接回时从注解读出版本。
- **cgroup**。容器的 cgroup 为 `/agent-os/<runtime_id>`，资源上限与 runsc 相同。`runc create` 之后、`runc start` 之前，节点把这个目录和其中的 `cgroup.procs`、`cgroup.subtree_control`、`cgroup.threads` 交给映射后的 root，systemd 才能建立自己的子 cgroup（25）。宿主是 cgroup v1 与 v2 的混合挂载时，交出 `systemd/agent-os/<runtime_id>` 和 `unified/agent-os/<runtime_id>` 两层，v1 层另交出 `tasks`。
- **文件数上限**。用户命名空间里不能把上限提到节点服务自身的硬上限以上，`RLIMIT_NOFILE` 设为节点服务的硬上限，最多 65536。
- **命名空间**。pid、ipc、uts、mount、network、cgroup、user。联网实例的 network 指向本代的命名空间文件，由宿主建立。

### 权限与设备

- 能力集为 Docker 的 14 项默认能力加 `CAP_NET_ADMIN`，共 15 项，都只在实例自己的用户命名空间里有效。`CAP_NET_ADMIN` 和 `CAP_NET_RAW` 用来配置授权给实例的 USB 网卡（见[硬件](hardware.md#网卡)），runsc 没有这两项。代价是实例能改自己在网桥上的地址，也能用到内核里更多的网络功能；前一点与虚拟机相同。
- seccomp 使用随程序发布的规则，内容取自 Docker 的默认规则（moby/profiles 提交 8c7b0d2 的 `seccomp/default.json`，Apache-2.0，来源写在 `oci.rs` 的注释里），按上面 15 项能力和本机架构筛选后写进 `config.json`，默认拒绝，返回 `EPERM`。加载内核模块、`kexec`、`bpf`、`mount`、`unshare` 等因此被拒绝。实例的 systemd 在挂载被拒时照常启动，不需要 `CAP_SYS_ADMIN`。
- 设备规则先拒绝全部，再由 runc 放行它默认的 `/dev/null`、`/dev/zero`、`/dev/full`、`/dev/random`、`/dev/urandom`、`/dev/tty`、`/dev/ptmx` 和 `/dev/pts`。另放行全部字符设备的读写，供授权的硬件使用：容器里建不了设备节点，能打开的只有节点放进 `/dev` 的（见[硬件](hardware.md#两端的内核接口)）。
- `/sys` 只读：离线实例挂实例自己的 sysfs；联网实例加入宿主建立的网络命名空间，内核不许在里面新挂 sysfs，改为递归只读绑定宿主的 `/sys`（与 runc 无特权模式相同），实例看到的内容与宿主上的普通用户相同，写不进去。`/proc` 下的 `sys`、`sysrq-trigger`、`irq`、`bus` 只读，`kcore`、`keys`、`timer_list` 等用空文件遮住，与 runc 的默认做法相同。

### 启动前检查

- `/proc/sys/fs/inotify/max_user_instances` 小于 128 或 `max_user_watches` 小于 8192 时启动失败，原因写明当前值和处理命令，例如 `sysctl -w fs.inotify.max_user_instances=128`。节点不自行修改宿主设置。每个实例的 root 在宿主上是不同的用户，用户命名空间也归它所有（见“用户命名空间”），限额按用户计算，实例之间、实例与宿主之间互不占用。
- 映射后的 root 只经过 `/run/agent-os/mnt/<runtime_id>` 访问系统目录、工作区和工具，数据目录的模式不变。

### 网络

每代一个网络命名空间，CNI `bridge` 加 `static` 接入网桥，与 runsc 相同。不同的是这个命名空间建在实例的用户命名空间里，并由节点启用环回网卡：Debian 13 的 runc 1.1 先加入用户命名空间，归宿主所有的网络命名空间它加入不了。它归实例的用户命名空间所有，所以实例的 root 能配置里面的网卡。容器直接使用这个命名空间里的网卡，CNI `DEL` 能按网卡地址删除自己的规则。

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

- **准备文件**。`scripts/build-vm.sh <目录>` 在 Debian 13 上运行。Debian 没有 `cloud-hypervisor` 包，脚本下载官方发布的静态程序，版本（v55.0）和两个架构的 sha256 固定在脚本里。`virtiofsd` 和官方内核包用 `apt-get download` 取得，只解包不安装。x86_64 从 `vmlinuz` 解出未压缩的 `vmlinux`（PVH 启动），ARM64 用 `Image`。模块目录按 `<版本>/` 的布局放进 `modules`。初始内存盘只含静态 busybox 和所需模块（virtio PCI、virtio 磁盘、ext4、virtiofs、vsock、virtio 网卡及其依赖，压缩的模块解压后放入），加载模块后挂 `/dev/vda`，再把模块目录（virtiofs 标签 `modules`）只读挂到 `/lib/modules`，然后切换根目录。模块目录要在 systemd 启动前挂好：udev 开机时只扫一遍设备，由 systemd 挂载时已经晚了，`virtio_balloon`、`virtio-rng` 等驱动加载不上。内核和模块不放进系统镜像，同一个系统归档在三种方式下通用。
- **系统盘**。`instances/<id>/disk/system.img`，ext4，稀疏文件，大小 `disk_gib`。首次启动和重建时把基础系统归档解包到 `disk/.system`，写好 `/etc` 的几个文件，建 `/workspace`、`/opt/agent-os`、`/lib/modules`；镜像里有 `systemd-networkd` 和 `systemd-network-generator` 时把它们设为开机启动；再用 `mkfs.ext4 -d` 生成镜像，删除解包目录。普通停启复用原镜像。系统目录标识的写法与 runsc 相同。基础系统里必须有 `udev` 和 `kmod`（`build-rootfs.sh` 已加入），缺少时拒绝生成系统盘并说明原因：没有 udev 时 `systemd-networkd` 一直等网卡初始化，联网实例没有地址也不报错；没有 `kmod` 时加载不了硬件驱动。从虚拟机改为容器并重建时，`disk` 目录随之删除。
- **工作区、工具目录和模块**。各用一个 `virtiofsd` 共享：工作区可写，工具目录和模块目录只读。
- **内核命令行**。`console=hvc0 root=/dev/vda rw panic=1 net.ifnames=0 agent_os.instance=<ID> agent_os.epoch=<代次> systemd.mount-extra=workspace:/workspace:virtiofs systemd.mount-extra=tools:/opt/agent-os:virtiofs:ro`，联网实例另加 `ip=<地址>::<网关>:<掩码>::eth0:off`。
- **实例里的 daemon**。`agent.service` 不变。虚拟机里 `AGENT_OS_INSTANCE` 和 `AGENT_OS_EPOCH` 为空，daemon 收到空参数时从 `/proc/cmdline` 读实例 ID 和代次。内核命令行带 `agent_os.instance=` 且有 `/dev/vsock` 时 daemon 才监听 vsock，宿主上的进程驱动、容器和 runsc 都不满足这个条件。

### 进程与权限

- **编号**。Cloud Hypervisor 以实例编号段的最后一个编号（起点加 65535）运行，补充组只有 `/dev/kvm` 的属组，设置 `no_new_privs`，不带任何能力，没有对应的系统账号。槽位与容器共用一套分配。
- **virtiofsd**。工作区、工具目录和模块目录先建成映射挂载（`/run/agent-os/mnt/<runtime_id>/` 下，与容器相同），映射为实例编号段。`virtiofsd` 进入只含这段映射的用户命名空间，在其中以 root 运行（宿主上是编号段的起点，没有宿主能力），实例里的 root 对应宿主上的 root 属主。参数为 `--fd=3 --shared-dir=<挂载点> --sandbox=namespace --cache=auto`，只读的两处另加 `--readonly`。监听套接字由节点建立，属于 Cloud Hypervisor 的编号、模式 `0600`，以描述符 3 交给 `virtiofsd`。
- **套接字目录**。`/run/agent-os/vm/<runtime_id>/`，属于 Cloud Hypervisor 的编号，模式 `0700`，放 `api.sock`、`vsock.sock`、三个 `fs-*.sock`。系统盘的属主改为 Cloud Hypervisor 的编号，绑定挂到这个目录的 `system.img`，Cloud Hypervisor 不需要进入 `0700` 的数据目录。
- **进程记录**。`/run/agent-os/vm/<runtime_id>.pid`，在 root 的目录里，虚拟机进程改不了：Cloud Hypervisor 的进程号、启动时间和三个 `virtiofsd` 的进程号。
- **Cloud Hypervisor 参数**。`--kernel`、`--initramfs`、`--cmdline`、`--disk path=<套接字目录>/system.img,image_type=raw`、`--fs tag=<标签>,socket=...` 三项、`--vsock cid=3,socket=<套接字目录>/vsock.sock`、`--net fd=3,mac=<地址>`（联网实例）、`--cpus boot=<核数向上取整>`、`--memory size=<上限>M,shared=on`（virtiofs 需要共享内存）、`--balloon size=0,free_page_reporting=on`、`--seccomp true`、`--landlock`、`--api-socket path=<套接字目录>/api.sock`、`--guest-reset-action exit-vmm`、`--serial off --console off`。不提供其他设备。磁盘格式必须写明，否则实例可以把盘头改成带后端文件的 qcow2 去读宿主文件。参数和工具版本记在 bundle 的 `vm.json`。
- **cgroup**。虚拟机需要 cgroup v2。Cloud Hypervisor 和各 `virtiofsd` 在子进程里先把自己写进 `/agent-os/<runtime_id>` 再降权：内存上限为实例内存加 256 MiB（自定），进程数上限 64，CPU 上限与 runsc 相同。
- **网络**。CNI 照常在本代命名空间建 `eth0`。节点在命名空间里以 `TUNSETIFF` 建一个不持久的 `tap0`（描述符关闭即删除），用 `tc` 的 `mirred` 在 `eth0` 与 `tap0` 之间互相转发全部帧，清掉 `eth0` 上的地址，把 `eth0` 的网卡地址交给虚拟机。虚拟机里的地址由 `systemd-networkd` 按内核命令行配置。宿主访问边界仍在宿主上的 iptables 链里，不受影响。

### 命令通道

宿主侧经 Cloud Hypervisor 的 vsock 套接字连接实例：连到 `vsock.sock`，写入 `CONNECT <端口>\n`，读到 `OK ...\n` 后就是到实例内该端口的字节流。端口没有监听时 Cloud Hypervisor 直接关闭连接。

| 端口 | 用途 | 内容 |
| --- | --- | --- |
| 1024 | bridge | 与 `bridge.sock` 完全相同的帧流，daemon 把连接接到自己的 `bridge.sock` |
| 1025 | 执行 | 第一行为 JSON `{"argv":[...]}`，之后双方按“类型 1 字节 + 长度 4 字节（大端）+ 内容”交换：类型 0 为 stdin，1 为 stdout，2 为 stderr，3 为退出码（4 字节，被信号结束时为 128 加信号），4 为关闭 stdin。程序在 `/workspace` 运行，环境变量与作业相同。宿主断开时结束程序 |

- daemon 只接受对端 CID 为 2（宿主）的连接，其余立即关闭。端口被占用时 daemon 报错退出，按 unit 设置实例关机。
- API 应答后 Cloud Hypervisor 不关闭连接，宿主按 `Content-Length` 判断收完。
- 实例里执行 `reboot`，或内核崩溃（`panic=1` 随即重启）时，Cloud Hypervisor 退出，宿主按 `init_crash` 开始新一代。不能原地重启：`virtiofsd` 在 Cloud Hypervisor 断开后已经退出。
- 停止时经端口 1025 执行 `/usr/bin/systemctl --no-block poweroff`，5 秒内没有成功就经 API 套接字发送 `vm.power-button`。强制停止先发 `vm.power-button`，10 秒后进程还在就结束 Cloud Hypervisor。
- 宿主侧的 bridge 和执行流没有子进程，`Proc` 的结束作用在转发任务和连接上，等待即等连接结束或拿到退出码。

### 核对与接回

- Cloud Hypervisor 和 `virtiofsd` 用 `setsid` 启动，不随节点服务退出。没有进程记录为不存在；记录里的进程号不在或启动时间不符为已停止；否则问 API 的 `vm.info`，运行中、暂停或已创建都算运行中，API 暂时不应答也按运行中，交给停止流程处理。
- 启动后最多等 15 秒，直到 `vm.info` 应答；Cloud Hypervisor 先退出时，失败原因取它日志的最后一行（`logs/cloud-hypervisor.log`，`virtiofsd` 的日志在 `logs/virtiofsd-<标签>.log`）。
- 节点服务重启后按上述核对接回，不另开一份（A121）。
- bridge 断开后重新连接 `vsock.sock` 时，每 500 毫秒看一次虚拟机进程，已经退出就立即返回，由宿主开始新一代。原来会一直重试满 10 秒。强行结束 Cloud Hypervisor 实测：1.6 秒发现，约 6 秒后新一代就绪。
- 用量：CPU 和内存取 cgroup 的 `cpu.stat` 与 `memory.current`，进程数取不到，显示为空。
- 销毁时结束仍在的进程，拆网络，卸载映射挂载和系统盘的绑定挂载，删除套接字目录、进程记录和 cgroup。

### 备份与工作区

- 实例停机时工作区仍是宿主上的普通目录，管理页、备份和记忆照常访问（25）。
- 备份的 `system` 部分对虚拟机实例是 `disk` 目录（其中只有 `system.img`）。清单记录运行方式和系统格式，恢复按清单决定写到 `disk` 还是 `system`，目标机器上不需要先启动过一次；实例的运行方式与备份的格式不符时拒绝，见[备份与恢复](backup.md#虚拟机的系统盘)。
- 归档里系统盘按完整大小存放，空洞读出为零，用 `.tar.zst` 时几乎不占空间；恢复时整块为零的部分写回为空洞。

## 迁移提示

- 实例列表和概览页对 `gvisor` 实例显示“仍在使用 gVisor，可在设置里改为虚拟机或容器，重建后生效”，前提是它所在的节点已有 `kvm` 或 `container` 可用。
- 节点详情列出仍用 `gvisor` 的实例数。
- 接口：实例概要加 `isolation`（已应用的方式）和 `gvisor_hint`（已应用和待应用都是 `gvisor`、未归档、所在节点有 `kvm` 或 `container` 可用时为真）；节点加 `gvisor_instances`（未归档、已应用 `gvisor` 的实例数，改了待应用设置但还没重建的仍算）。侧栏实例列表在提示为真时显示黄色的 `gVisor` 标签，悬停显示上面的文字；概览页显示同样的横幅；节点页显示实例数。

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
- 批 3：命令行参数、vsock `CONNECT` 握手、执行流的分帧、daemon 拒绝非宿主连接、内核命令行解析、API 响应解析、备份的空洞写回，用模拟的套接字测试。真实开机用 `tests/a121_vm.rs`（设置 `AGENT_OS_TEST_VM` 时运行，需要 root 和 KVM）：两个实例（设置 `AGENT_OS_TEST_VM_CNI` 时一个联网）开机到没有失败的服务、宿主上的编号和能力、实例内部连自己的执行端口被拒、经 tap 访问实例、`reboot` 和内核崩溃后换代、停止后不留进程、挂载和套接字。
- 批 4：迁移提示的显示条件。

## 实现记录

| 批次 | 提交 | 结果 |
| --- | --- | --- |
| 1 | 4f4d423 | 运行方式字段、`runtime_id` 改名（迁移 13）、三项节点检查和可用方式、新建与修改的校验和 422、`agent admin create/config set --isolation`、组合启动器、管理页的选择和节点提示。`cargo test -p agent-os` 在 SQLite 和本机 PostgreSQL 16 上各 382 项通过，clippy 无警告；前端类型检查、59 个单元测试和构建通过。虚拟机和容器在本批记为“尚未实现” |
| 2 | 1dce3b4 | runc 容器启动器：编号段槽位、三处映射挂载、cgroup 委托（v2 与混合挂载）、Docker 默认 seccomp、设备全拒、遮蔽与只读路径、inotify 检查、联网实例只读绑定 `/sys`；节点检查加映射挂载探测；容器记为已实现。真实测试在云端一台 cgroup 混合挂载、内核 6.18 的机器上以 root 运行，Debian 软件源在这里访问不了，改用按 `build-rootfs.sh` 同样步骤做的 Ubuntu 24.04 系统归档：两个实例（一个离线、一个联网）都开机到 systemd 无失败服务，编号段不重叠，写内核参数、自建设备节点、`unshare` 和联网实例改地址都被拒绝，宿主设备不可见，实例写的文件在宿主上属于 root，停止、再启动和用量正常，停止后不留挂载。没测到的：在不支持映射挂载的文件系统上拒绝启动（只有检查项和启动器的出错路径），纯 cgroup v2 宿主上的委托，Debian 13 系统归档。`cargo test -p agent-os` 在 SQLite 和 PostgreSQL 16 上各 387 项通过，clippy 无警告 |
| 3 | 6a91b83 | 虚拟机启动器 `supervisor/vm.rs`：系统盘、三个 `virtiofsd`、低权限的 Cloud Hypervisor、cgroup、tap 转发、vsock 的 bridge 与执行、停止、核对、接回和用量；实例内 daemon 的 vsock 监听和从内核命令行读身份（`guest/vsock.rs`）；`[runtime.vm]` 配置、`isolation:kvm` 检查补全、虚拟机记为已实现；备份的系统盘和空洞写回；`scripts/build-vm.sh`。云端没有 KVM、Cloud Hypervisor 和 Debian 软件源，只做了单元测试（命令行、握手、分帧、断开结束程序、只收宿主连接、HTTP 解析、空洞写回）；`build-vm.sh` 只查过语法。真实开机、低权限运行能否打开 `/dev/kvm`、`virtiofsd` 在用户命名空间里的运行、tap 转发、接回都没有验证，要在有 KVM 的 Debian 13 机器上跑。`cargo test -p agent-os` 在 SQLite 和 PostgreSQL 16 上各 398 项通过，clippy 无警告 |
| 4 | 0f7a027 | 迁移提示：实例概要的 `isolation`、`gvisor_hint`，节点的 `gvisor_instances`，侧栏标签、概览横幅和节点页的实例数。`cargo test -p agent-os` 在 SQLite 和 PostgreSQL 16 上各 399 项通过，clippy 无警告；前端类型检查、60 个单元测试和构建通过。gVisor 的启动器按 25 号留到以后的版本再删 |
| 真机修正 | 14add3c、d6c7c9f、db8c979、23a5997 | 在有 KVM 的 Debian 13 上首次开机，修正 `build-vm.sh`、系统镜像、虚拟机和容器启动器，统一沙箱枚举，备份记录系统格式，补上 `tests/a121_vm.rs`。CI 增加真实的沙箱测试：x86_64 测容器和虚拟机，ARM64 测容器。结果见[真机验证记录](#真机验证记录) |

## 真机验证记录

2026-12-25，x86_64，Debian 13，内核 6.12.96，16 核 31 GiB，纯 cgroup v2，宿主装有 Docker。Cloud Hypervisor v55.0，`virtiofsd` 1.13.2，虚拟机内核 6.12.122，runc 1.3.6（另用 Debian 13 自带的 1.1.15 复验容器），基础系统由 `build-rootfs.sh` 构建。服务用独立的数据目录、端口和网桥，模型是本机的假服务。

### 发现并修正的问题

| 现象 | 原因与处理 |
| --- | --- |
| `build-vm.sh` 报 `Unable to locate package cloud-hypervisor` | Debian 各版本都没有这个包。改为下载官方静态程序，固定版本和 sha256 |
| `build-vm.sh` 报“内核包里没有模块目录” | Debian 13 的内核包把模块放在 `/usr/lib/modules`。解包后补 `lib` 链接 |
| `Image type required for disk` | v55.0 要求写明磁盘格式。加 `image_type=raw`，也防止实例改盘头冒充 qcow2 |
| 打开系统盘 `Permission denied` | 启动时先绑定系统盘，建立共享目录前的清理又把它卸掉了。清理改在最前面 |
| 虚拟机已开机，启动仍报“停止超时” | Cloud Hypervisor 应答后不关闭连接，读到连接结束才返回的写法每次都等满 5 秒。改为按 `Content-Length` 收完 |
| 联网实例的 `eth0` 没有地址；`systemd-modules-load` 失败 | 系统镜像里没有 `udev` 和 `kmod`。加入镜像，缺少时拒绝生成系统盘 |
| `virtio_balloon` 没有加载，空闲内存不归还 | 模块目录由 systemd 挂载，晚于 udev 扫描设备。改由初始内存盘挂载 |
| 实例里 `reboot` 后一直连不上；内核崩溃后一个核占满 | 原地重启时 `virtiofsd` 已经退出；崩溃后内核原地循环。加 `--guest-reset-action exit-vmm` 和 `panic=1`，两种情况都换代 |
| 容器启动 2 秒后退出，没有日志 | systemd 的 `inotify_init1` 返回 `EMFILE`。用户命名空间由 runc 建立时归宿主 root 所有，限额与宿主 root 的进程共用，这台宿主已用满 128 个。改由节点以实例的编号建立 |

### 核对结果

| 项目 | 结果 |
| --- | --- |
| 开机 | 从启动到就绪约 3 秒，系统内约 2.8 秒，`systemctl is-system-running` 为 `running`，没有失败的服务。每台空闲时占宿主约 150 MiB |
| 低权限 | Cloud Hypervisor 以编号段的最后一个编号运行，没有生效的能力，`no_new_privs`，补充组只有 `/dev/kvm` 的属组，能打开 `/dev/kvm`；seccomp 和 Landlock 都已启用。三个 `virtiofsd` 在只含本段映射的用户命名空间里运行 |
| 通道 | 实例内的 root 加载 `vsock_loopback` 后能连到自己的 1024 至 1026 端口，但连接立即被关闭，命令没有执行。端口被别的程序占用时实例关机，启动失败 |
| 联网 | 宿主与实例经 tap 转发互通，实例能解析域名、访问外网和用 `apt` 安装软件，访问宿主被拒。宿主 `FORWARD` 默认为 `DROP`，当时测外网要临时放行测试网段，后来由节点自己放行 |
| 接回 | 重启节点服务后进程号、代次和虚拟机的 boot id 不变。作业运行到一半时停掉服务 8 秒再启动，20 行输出和退出码完整，作业只执行一次 |
| 内存 | 占用 600 MiB 后释放，宿主上的占用 5 秒内从 779 降到 273 MiB，15 秒后为 205 MiB |
| 占满资源 | 8 个死循环加不断申请内存加写大文件：占用停在 1280 MiB（1 GiB 加 256 MiB）和 2 核以内，没有进程被杀，同一宿主上另一台实例执行命令约 30 毫秒 |
| 停止 | 空闲时约 1 秒，有前台脚本时约 7 秒；内核崩溃的实例强制停止 11 秒。停止后不留进程、挂载、套接字和 cgroup |
| 备份 | 16 GiB 的系统盘归档为 126 MB；移走整个实例目录后直接恢复并启动，系统盘里的文件还在，恢复后仍是稀疏文件（占 397 MB） |
| 容器 | `a122_container` 在纯 cgroup v2 和 Debian 13 归档上通过，补上了批 2 没测到的两项。runc 1.1.15 和 1.3.6 上离线、联网都正常，环回可用。当时容器还没有 `CAP_NET_ADMIN`，不能改自己的地址，后来为 USB 网卡加上 |
| gVisor | 镜像加入 `udev` 和 `kmod` 后 `a45_runsc` 两项仍通过 |
| 节点维护 | 没有安装 runsc 的节点上，运行中的虚拟机和容器都拒绝备份；`node leave --stop` 4 秒内正常关闭两者，之后可以备份 |

GitHub 托管的 runner（Ubuntu 24.04）上，x86_64 的容器和虚拟机、ARM64 的容器都通过同样的测试，ARM64 的虚拟机文件能构建。

同日在 Orange Pi Zero 2W（ARM64，1 GB 内存，厂商内核 6.1.31，runc 1.3.4）上作为执行节点运行容器：没有 KVM 时默认选容器并说明原因，Debian 13 实例开机后没有失败的服务，空闲占 37 MB，首次启动 124 秒，主要是在 SD 卡上解包。真实硬件的传递见[硬件的真机验证记录](hardware.md#真机验证记录)。

没有验证：ARM64 上的虚拟机、宿主重启后的恢复，以及长时间运行。`release.yml` 增加的步骤与 CI 用同样的脚本，发布流程本身还没有运行过。

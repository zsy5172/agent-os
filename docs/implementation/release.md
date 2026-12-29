---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-29
---

# 发行包、安装与更新

本篇记录 [09](../proposals/09-build-and-release.md) 的实现：发行包的内容、安装脚本、宿主上的 systemd unit、更新流程和发布工作流。提交、测试环境、结果和限制记在文末。

## 范围

| 09 的内容 | 实现 |
| --- | --- |
| 宿主发行包 | `scripts/package.sh` 生成 `agent-os-<版本>-<架构>.tar.gz`：静态 `agent-os`、工具目录、示例配置、systemd unit、安装脚本 |
| 基础系统归档 | `scripts/build-rootfs.sh` 不变，发布时每种架构生成一份，资产名 `rootfs-debian-13-<架构>.tar.zst` |
| 虚拟机文件归档 | `scripts/package-vm.sh` 在 Debian 13 容器里运行 `build-vm.sh`，每种架构一份，资产名 `vm-<架构>.tar.zst`（25） |
| 安装与更新 | 包内的 `install.sh`，可重复执行。更新即用新包再执行一次，然后重启服务 |
| 服务管理 | 包内的 `agent-os.service`，由管理员启用 |
| 发布 | `.github/workflows/release.yml`：版本标签触发，测试、按架构构建、检查后发布 |

管理页前端见[管理端前端](admin-frontend.md)。发布工作流先用 `scripts/build-web.sh` 构建 `web/dist`，发行包因此带 `embed-web`；本地打包时没有 `web/dist` 则不嵌入，访问页面显示“前端未构建”的说明页，见[管理端后端](admin-backend.md#静态资源)。Codex 的二进制不进发行包，见[第三方后端](agent-backends.md)。

## 代码结构

```text
scripts/package.sh              构建并打包一种架构（本机架构）
scripts/package-vm.sh           构建虚拟机文件归档
scripts/check-sandbox.sh        用真实的容器和虚拟机跑沙箱测试
scripts/install.sh              随包分发的安装脚本
scripts/install-node.sh         发行页提供的独立节点安装与加入脚本
scripts/agent-os.service        宿主上的 systemd unit
scripts/agent-os-node.service   执行节点上的 systemd unit（19，见 nodes.md）
scripts/check-package.sh        解包、安装、启动、再安装、再启动的冒烟检查
.github/workflows/release.yml   发布工作流
```

## 发行包

`scripts/package.sh <版本> [输出目录]` 在本机架构（`x86_64` 或 `aarch64`）上构建，输出目录默认为 `dist/`。

```text
agent-os-<版本>-<架构>/
  bin/agent-os                 musl 静态链接的宿主服务
  tools/bin/agent              scripts/build-tools.sh 的输出（musl 静态）
  tools/bin/bash               静态 Bash
  share/agent-os.example.toml
  share/agent-os.service
  share/agent-os-node.service
  install.sh
  VERSION                      版本号一行
  LICENSE  README.md
```

- 两个二进制都用 `<架构>-unknown-linux-musl` 目标、`--locked` 和 release 配置构建，不依赖宿主的 glibc。`agent-os` 在 `web/dist/index.html` 存在时加 `--features embed-web`。
- 打包时文件属主记为 root，归档内不含构建目录的路径、凭据或缓存。同时写出 `<包名>.tar.gz.sha256`。

## 安装脚本

`install.sh` 以 root 运行，可重复执行。所有路径都可以用 `--root DIR` 放到另一个根目录下，供检查脚本使用。

| 选项 | 默认 | 说明 |
| --- | --- | --- |
| `--root DIR` | `/` | 安装到这个根目录下 |
| `--codex-exec-server FILE` | 升级沿用现有独立执行端 | 从可执行文件安装到 `/opt/agent-os/bin/codex-exec-server`，与宿主 app-server 同版本 |
| `--rootfs FILE` | 无 | 同时安装一份基础系统归档 |
| `--rootfs-name NAME` | `debian-13-<版本>` | 归档安装为 `<images_dir>/<NAME>.tar.zst`。没写这个选项、而 `images_dir` 里已有内容相同的归档时沿用它，不另存 |
| `--images-dir DIR` | `/var/lib/agent-os/images` | 基础系统归档目录。与 `--data-dir` 一样，填写目标根目录内的绝对路径 |
| `--vm FILE` | 无 | 同时安装虚拟机文件归档到 `/usr/lib/agent-os/vm`，只有用虚拟机的机器需要 |
| `--data-dir DIR` | `/var/lib/agent-os` | 服务的数据目录，用来检查仍直接挂载旧工具目录的沙箱 |

步骤：

1. **宿主服务**。新文件先写到 `/usr/local/bin/agent-os.new`，再改名替换。正在运行的服务继续使用旧文件，重启后才用新版本。
2. **工具目录**。写到 `/opt/agent-os.new`，然后把现有的 `/opt/agent-os` 改名为 `/opt/agent-os.prev`（只保留上一份，供回退），再把新目录改名为 `/opt/agent-os`。实例挂载的是服务启动沙箱时复制的版本目录（[Runtime](runtime.md#工具版本)），不受替换影响，停启或重建后才用新工具（09）。
   早于版本目录的沙箱直接挂载 `/opt/agent-os`，改名后它们用的是 `/opt/agent-os.prev`。所以脚本在改动任何文件之前检查数据目录里的 bundle：有 `config.json` 仍以 `/opt/agent-os` 为来源、且 `/opt/agent-os.prev` 已存在时拒绝安装，提示先停启这些实例。
3. **配置**。`/etc/agent-os/agent-os.toml` 不存在时从示例复制，属主 root，权限 0640；已有配置文件和配置目录的权限保持不变。配置是失效的符号链接时中止安装。示例另存为 `/etc/agent-os/agent-os.example.toml` 供对照。除非实际配置指向这个文件，每次安装都会刷新示例。
4. **systemd unit**。写到 `/usr/lib/systemd/system/agent-os.service` 和 `agent-os-node.service`（节点用，见 [节点](nodes.md#node-端命令)）。目标根目录是 `/` 且有 `systemctl` 时执行 `systemctl daemon-reload`。脚本不启用、不启动、不重启服务。
5. **基础系统**（给了 `--rootfs` 时）。没写 `--rootfs-name` 时，先在 `images_dir` 里找内容相同的 `*.tar.zst`（先比大小再逐字节比较）：找到就沿用那个名字，不另存，并提示配置里继续用它（默认名带版本号，内容相同的归档每次升级本来会另存一份，自定）。否则目标文件已存在且内容不同就拒绝，不覆盖已绑定实例可能还在用的归档（09）；内容相同时跳过；安装后提示把名字加入 `base_systems`。写了 `--rootfs-name` 时只按这个名字处理。已存在同名的未压缩 `.tar` 且没有 `.tar.zst` 时，拒绝新增同名压缩包，以免改变已有实例重置系统时使用的归档。
6. **虚拟机文件**（给了 `--vm` 时）。替换服务之前先解到同级临时目录，检查本机架构的内核、程序、初始内存盘、版本文件和模块目录。与已安装的内容相同时跳过，否则把现有目录改名为 `vm.prev` 再换上。运行中的虚拟机仍挂着旧的模块目录，所以上一份保留到下次更新；连续更新两次之前，先停启仍在运行的虚拟机。归档里的 `versions` 记录 Cloud Hypervisor、`virtiofsd` 和内核包的版本。
7. 打印版本、安装的路径和下一步要执行的命令。

旧配置若指定 `exec_server = "/opt/agent-os/bin/codex"`，请先安装独立执行端，删除该配置项以使用新默认值，重启服务并停启相关实例。仍使用旧 CLI 时需要自行维护工具目录里的 CLI 和依赖。

安装脚本不检查远端版本，不下载任何东西（09）。

## 安装执行节点

在装有 systemd、CNI 的 `bridge` 和 `static` 插件、iptables、curl 和校验工具的 Linux 上，从对应版本的 Release 取回 `install-node.sh`，核对脚本来源后运行。把示例版本换成 Main 的发布标签。

```sh
sudo bash install-node.sh v1.2.3
```

脚本按 `uname -m` 选择 x86_64 或 aarch64，从项目的 GitHub Release 下载 `SHA256SUMS`、发行包和 Debian 13 基础系统。有可用的 KVM 时（ARM64 还要求中断列表或设备树显示支持 GICv3）另取虚拟机文件归档；没有 KVM 的机器要装 runc。校验各个归档后调用包内安装脚本，镜像名为 `debian-13`。安装成功后用 `node join` 提示输入邀请并启动节点服务。也可把邀请从标准输入传入。邀请不会决定下载地址或安装参数。

离线安装时，第二个参数可指定包含上述文件的本地发行目录。校验清单和产物来自同一发布源，仍需信任该来源。脚本用于首次安装，已有同名但内容不同的镜像会中止安装。升级沿用下文的手工流程。打包时把发行版本传给编译器，节点协商与 `agent-os --version` 使用同一版本。

## 宿主 unit

```ini
[Service]
ExecStart=/usr/local/bin/agent-os --config /etc/agent-os/agent-os.toml serve
KillMode=process
TimeoutStopSec=90
Restart=on-failure
RestartSec=5
```

- `KillMode=process`：停止或重启服务时只结束 `agent-os` 本身。实例的沙箱和其中的作业继续运行，服务启动后按 [03](../proposals/03-rust-runtime.md) 接回（[Runtime](runtime.md) 的“重连与恢复”）。沙箱的 cgroup 在 `/agent-os/<沙箱 ID>`，不在服务的 cgroup 里。
- `TimeoutStopSec=90`：宿主关机时服务先让本机的实例正常关机，再退出（[Runtime](runtime.md#启动与停止) 的“宿主关机”）。节点的 unit 相同。
- 服务以 root 运行，因为 runc、虚拟机、CNI 和实例目录都需要 root（[06](../proposals/06-system-images.md)）。
- `ExecReload` 发 `SIGHUP`：改了模型连接或管理员凭据后执行 `systemctl reload agent-os` 即可，监听地址、TLS 设置、运行时和数据库配置的变更需要重启（[配置](admin-backend.md)）。
- `After=network-online.target`，`WantedBy=multi-user.target`。

## 更新

管理员的步骤（与 09 一致）：

1. 备份数据目录；用 PostgreSQL 时同时备份数据库。
2. 解开新包，执行 `./install.sh`。自定义了数据目录时，用 `--data-dir` 指定该目录，以检查旧沙箱的工具挂载。
3. Main 执行 `systemctl restart agent-os`，执行节点使用 `systemctl restart agent-os-node`。

服务启动时：

- 数据库按迁移版本升级。数据库比程序新时拒绝启动，说明双方版本（[存储](storage.md)）。
- 仍启用的实例逐个接回。宿主与 daemon 的协议有交集时按最高共同版本继续；没有交集时实例进入 `paused`，原因里有双方支持的范围，作业保留，不强制重建（[Runtime](runtime.md#暂停)）。管理员停启该实例后，新一代换用新的工具版本，系统目录里已安装的软件保留。
- 新的基础系统归档只给新建实例或管理员改选后重建的实例使用。
- 硬件（24）：升级后的节点默认开放本机的全部硬件，Main 的管理员可以启用并授权给实例。不想开放的，在 `/etc/agent-os/agent-os.toml` 加 `[hardware]`，用 `allow`、`allow_remote`、`allow_usbip` 收紧后重启服务，见 [hardware](hardware.md)。

## 分支与发布步骤

| 分支 | 内容 |
| --- | --- |
| `main` | 最新的正式版，只在发布时更新 |
| `dev` | 下一版，放还在测试的功能，版本号带 `-dev` |
| `wip/**` 等功能分支 | 从 `dev` 拉出，CI 通过后快进合并回 `dev` |

发布一版：

1. 在 `dev` 上把 `crates/agent-os/Cargo.toml` 和 README 里的版本改成正式版本号，等 CI 通过。
2. `main` 快进到这个提交：`git push origin dev:main`。
3. 从 `main` 运行下面的发布工作流，写发行说明。
4. `dev` 的版本号改成下一版的 `-dev`。

正式版要紧急修复时，从 `main` 拉分支修好并发布，再把 `main` 合并进 `dev`，下次才能继续快进。

## 发布工作流

`release.yml` 支持推送版本标签，也可用 `gh workflow run release.yml --ref main -f tag=v0.4.0` 指定新版本，手动运行只接受 `main`。手动发布在测试与构建通过后才为本次提交创建标签，不覆盖已有标签。

| 任务 | 权限 | 内容 |
| --- | --- | --- |
| `test` | 只读 | 复用 ci.yml 的格式、静态检查、SQLite、PostgreSQL、真实的容器和虚拟机、前端和 Chromium 测试 |
| `build`（x86_64、aarch64 两个原生 runner） | 只读 | `package.sh`、`check-package.sh`、`build-rootfs.sh`、`package-vm.sh`，再用 `check-release.sh` 对这些产物检验独立执行端、真实的容器和虚拟机，上传已测产物。托管的 ARM64 runner 没有 `/dev/kvm`，虚拟机只在 x86_64 上测 |
| `publish` | `contents: write` | 下载产物，生成 `SHA256SUMS`，用 `gh release create --verify-tag` 发布 |

- 测试与构建并行，两者均通过后才发布。只有 `publish` 取得写权限，且不检出代码、不运行构建产物。
- Action 都固定到提交号。没有使用第三方发布 Action，发布用 runner 自带的 `gh`。
- 打包前用 `actions/setup-node` 装 Node 22，运行 `scripts/build-web.sh`（pnpm 冻结锁文件安装、类型检查、构建、单元测试），失败则不打包。

## 提交、测试与结果

环境：Ubuntu 24.04 x86_64，Rust 1.97.0，`x86_64-unknown-linux-musl`。

- `scripts/package.sh v0.0.0-test /tmp/dist` 生成的包约 11 MB（未去符号的 `agent-os` 约 24 MB），归档里的属主都是 0。
- `scripts/check-package.sh` 通过：摘要正确；安装后文件齐全，配置权限 0640；`sim` 驱动启动并在回环地址响应；再次安装后配置未变、保留了 `/opt/agent-os.prev`、数据库未被改动，服务再次启动正常。
- 手工检查 `--rootfs`：同名同内容跳过；同名不同内容在安装任何文件之前拒绝，退出码 1；名称含空格等字符时退出码 2。`check-package.sh` 另外检查：模拟升级（改 `VERSION`）时内容相同的归档沿用旧名字、不另存；内容不同时按新默认名安装；写了 `--rootfs-name` 时按这个名字安装。
- `release.yml` 已用来发布 v0.1.0、v0.2.0 和 v0.3.0，两个架构的构建、测试和产物检验都在托管 runner 上完成。

## A17 验证记录

2026-12-18 在一台 x86_64 宿主上，按上文“更新”的步骤手工验证。旧版本发行包用 `6ca11d7` 构建，新版本用 `16e46ce` 的代码构建。

- 环境：systemd 作 PID 1，当时的沙箱启动器后来已移除，CNI 插件在 `/usr/lib/cni`，基础系统是 `build-rootfs.sh` 构建的 Debian 13。宿主装有 Docker。数据库用默认的 SQLite。
- 两个包的 `sha256sum -c` 都通过，归档里的属主都是 0。两版的 `agent` 不同，所以工具版本会变。

| 步骤 | 结果 |
| --- | --- |
| 安装旧版本 | 在没有网络的命名空间（`unshare -n`）里执行 `install.sh --rootfs …`，成功。配置从示例新建（0640），unit 写入并且 `daemon-reload` 生效，没有启用 |
| 配置与启动 | 改用真实驱动，填入基础系统名和模型连接，然后 `systemctl start agent-os`。unit 的 `KillMode=process` 生效 |
| 运行中重启 | 新建原生实例，作业 `sleep 90; …` 运行中执行 `systemctl restart agent-os`：沙箱 PID 不变，代次仍为 1，日志有“已接回运行中的沙箱”，协议 3。作业跑完，作业里的 `agent reply` 照常送达 |
| 替换发行包 | 另一个作业运行中，同样在断网环境下安装新版本：配置逐字节不变，`/opt/agent-os.prev` 是旧工具，宿主服务和工具目录换成新版本，旧服务继续运行 |
| 升级后重启 | `systemctl restart agent-os`：实例原地接回，作业完成并回复。运行中的实例仍用旧版本的 `agent`（固定的工具版本） |
| 停启实例 | 第 2 代换用新版本工具，旧工具版本目录被清理。工作区文件和装在系统目录里的程序都保留（`system_kept: true`）。|

- 新版本的基础系统归档和旧版本内容相同，但默认名带版本号，所以又存了一份（约 119 MB）。后来改为没写 `--rootfs-name` 时沿用内容相同的已有归档（见[安装脚本](#安装脚本)）。

### 2026-12-19 复验

- 构建带管理页的 x86_64 发行包 `v0.1.0-lab`，通过包检查和 6 项 Chromium 端到端测试。在独立虚拟机完成[节点安装、加入和退出](nodes.md#执行节点实测)。使用本地发行目录，未发布到 GitHub。

### 宿主重启（2026-12-28）

在一台装了完整 Main 的 Debian 13 虚拟机里（只用容器、SQLite、服务已启用），从 v0.3.0 发行包升级后整机重启：

- **升级**。配置是符号链接，归档和数据目录都不在默认位置。替换发行包、重启服务后，运行中的脚本没有中断，60 块输出和退出码 5 都收齐。v0.3.0 写的备份用新版恢复，属主、链接和系统目录都对；截断的备份、失效的配置链接、不完整的虚拟机文件归档和同名不同内容的归档都被拒绝，原文件没动。
- **重启后恢复**。服务和两个实例自动启动，每个实例只有一条 `host_reboot`，实例里已启用的服务也回来了，被打断的脚本记为中断。
- **关机**。原来没有人通知实例：容器里的 systemd 不理会 `SIGTERM`，宿主多等 90 秒才强杀它；虚拟机进程则立即退出，等于断电。现在服务先让实例正常关机（[Runtime](runtime.md#启动与停止)）。两个容器用 3.8 秒，停止时要 3 秒收尾的服务也跑完了。ARM64 开发板作为节点重启，结果相同，发出命令 9 秒后断开。虚拟机这一天没有在真实重启中验证，是让 `systemctl` 固定答复 `stopping` 再停服务，三台虚拟机和一个容器共用 4.7 秒，都正常关机。真实重启见下一节。

### 运行虚拟机的宿主（2026-12-29）

宿主是一台打开了嵌套 KVM 的 Debian 13 虚拟机（6 核、8 GB、SQLite），里面三个虚拟机实例、一个容器实例和一个停用的实例。真实重启了十几次，其中三次直接断电。嵌套两层，虚拟机实例要 30 到 40 秒才就绪，比物理机慢得多，正好用来试慢机器。

- **关机**。4 个实例 5 到 7 秒全部正常关机，要 3 秒收尾的服务都跑完了。放一个不肯停的服务时，那一台 30 秒后被强制停止，其他三台不受影响，服务共用 41 秒停下。
- **恢复**。服务和启用的实例自动启动，停用的没有被拉起；每次重启每个实例只多一条 `host_reboot`，被打断的脚本记为中断，实例里启用的服务也回来了。没有残留的进程、挂载、套接字和网卡。
- **文件**。重启前刚写完、没有 `sync` 的大文件和 300 个小文件校验一致，SQLite 数据库完整。
- **断电**。宿主和实例都能自己恢复。实例里落过盘的提交一笔不少；没有落盘的新文件损坏，这是正常的。

这次发现并改掉的问题：

| 原来 | 现在 |
| --- | --- |
| 虚拟机开机超过 30 秒就停在 `error`，等管理员处理 | 自动启动时多等一会儿，失败后[再试](runtime.md#启动与停止)。默认时限下三台虚拟机一次就启动成功；把时限压到 8 秒，第一次失败、第二次成功 |
| 断电丢掉最近几秒到几十秒已确认的来信 | SQLite [每次提交都落盘](storage.md#保证如何对应)。复测时一边发消息一边断电，确认过的 32 条都在 |
| 管理端要等所有实例启动完才能打开，开机后 31 到 57 秒 | 先监听，实例在后台启动。服务启动后不到 3 秒就能登录，看得到各实例的进度 |
| 防火墙跳转规则有时插入两遍，每次开机都有 CNI `DEL` 失败的警告 | 都没有了 |

没有验证：物理机上的虚拟机、ARM64、PostgreSQL，以及插着 USB 设备重启。

## 限制

- 版本的实际发布状态以 [Releases](https://github.com/zsy5172/agent-os/releases) 和 [工作流](https://github.com/zsy5172/agent-os/actions/workflows/release.yml) 为准。
- A17 只在 x86_64 上、用 SQLite 手工验证过（[A17 验证记录](#a17-验证记录)）。没有验证：PostgreSQL、aarch64 上的 Main，以及跨协议版本的升级（两个版本都只有协议 v3）。
- 发行包不含 Codex 二进制。
- 安装脚本只处理 systemd；没有 deb、rpm 包。

---

[Runtime 实现](runtime.md) · [提案索引](../proposals/README.md)

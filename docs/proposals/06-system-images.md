---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 06 · 系统镜像、分区与工作区

## 首版目标机与制品

先验证 x86_64、UEFI、单块 SSD、有硬件看门狗的专用设备。用 QEMU + OVMF 做可重复测试。实机需另测存储驱动、网卡固件、看门狗交接和断电。其他架构按机型重新定义镜像配置。

| 制品 | 构建输入 | 设备上如何使用 |
| --- | --- | --- |
| `recovery-amd64.efi` | 基于 Debian 13 内核源码与项目配置构建的内核、启动所需模块及固件、BusyBox、静态 Rust Recovery 与 `agent-vault`、固定 SELinux 策略、initramfs、EFI stub | `ukify` 组合成 UKI。每次启动首先进入其 `/init` |
| `system-amd64.squashfs` | `mmdebstrap` 构建 Debian 13 trixie 最小根目录，加入 systemd、Bash、基础工具、Supervisor、Executor、Updater、匹配内核的模块和服务配置 | 两个系统槽使用同一格式，启动时作为 OverlayFS 下层 |
| `agent-amd64.tar.zst` | Rust Runtime、CLI、默认提示词及必要的版本化资源 | 独立版本目录，原子切换。Rust 动态依赖在目标根系统中验证 |
| `agent-os-amd64.img.zst` | GPT 布局、引导、初始可启动组合、空数据文件系统 | 仅首次安装或灾难重装使用，不能作为日常 OTA 覆盖整盘 |

Recovery 与 `agent-vault` 用 `x86_64-unknown-linux-musl`（其他架构使用对应 `musl` 目标）构建并检查没有动态加载器依赖。正常程序可用 `x86_64-unknown-linux-gnu`，构建环境的 glibc 基线不高于目标系统。Rust 依赖优先使用可交叉编译的实现。

## 一个容易破坏回退的细节

首版采用共用内核的 `switch_root`。进入正式系统时仍在运行 UKI 内的内核，`/lib/modules/<kernel_release>` 必须匹配。清单登记内核发布标识、模块集摘要和配对关系。更换内核时一起发布 Recovery 和 System，任何一端不匹配都拒绝激活。只有一套 UKI 时无法靠切换系统根目录修复坏内核，故保留两个 Recovery 入口。

Recovery 组件按整份 UKI 的摘要识别。只改 Vault、内置 CA、SELinux 策略或 Recovery 程序也会生成新 UKI。内核和模块集不变且接口兼容时可以复用原根槽，仍需试启动并确认新入口。

## GPT 布局

容量为首轮测试建议，可按硬件调整。使用分区标识和用途识别磁盘，禁止依赖枚举顺序。启动只允许选择指定系统盘中唯一匹配的分区。

| 分区标签 | 格式 | 示例容量 | 用途 |
| --- | --- | ---: | --- |
| `ESP` | FAT32 | 1 GiB | systemd-boot、引导项和两份 UKI |
| `RECOVERY` | ext4 | 2 GiB | 离线救援工具、已知可用组合的副本及 `known-good.json` |
| `BOOT_STATE` | ext4 | 64 MiB | 安装时固定的来源仓库、受保护的发布清单、双份启动记录。运行期只由 Recovery 和 Supervisor 维护 |
| `SECRETS` | ext4 | 16 MiB | 启用托管时保存凭据与源站绑定，仅在启动早期只读挂载，移交前卸载 |
| `SYS_A`、`SYS_B` | SquashFS | 各 4 GiB | 当前与备用的系统根，按最大支持镜像尺寸校验 |
| `OVERLAY` | ext4 | 16 GiB | 每次启动创建独立的 upper 和 work 目录 |
| `STATE` | ext4 | 8 GiB | `/state`，SQLite、下载缓存，以及独立保护的程序版本和维护暂存区 |
| `WORKSPACE` | Btrfs | 其余容量 | `/workspace`，模型长期数据、代码、重建脚本和本地快照 |

EFI 固件从 ESP 装载。Recovery 的最小逻辑已装入内存，单独的 RECOVERY 分区损坏不应妨碍尝试可用的正式槽。救援副本保存最近一次已通过启动检查并成功归档的组合，包括它的 UKI、根系统、程序包和 Release 清单，组合摘要记在同分区的 `known-good.json`。Supervisor 在提交后先写入并回读新副本，再原子替换该记录，最后删除旧副本。归档中断时仍用上一份完整副本，恢复后重试归档。启动记录单独放在 `BOOT_STATE`，即使 STATE 内容丢失也能确定要恢复的组合。维护分区的文件和设备访问遵循 [05](05-root-and-gateway.md)。构建时核算空间，放不下就调整布局，禁止悄悄省略副本。

## 根目录的可写语义

1. Recovery 在独立的 `/run` 挂载上准备运行目录，加载 UKI 中的固定策略并确认 enforcing、进程域和挂载标签。按 BOOT_STATE 中受保护的清单核对候选槽，首版对实际镜像长度做 SHA-256，不能把分区尾部填充计入。
2. 挂载只读 lower，创建同一文件系统上独立的 upper 与空 work 目录，组装新的根。正常启动也使用新的写层，旧写层按空间策略回收。
3. 在新根挂载独立的 `/state` 和 `/workspace`，对照分区身份确认挂载成功。工作区缺失时不允许把同名空目录当成持久卷继续运行。
4. 启用托管时按 [07](07-recovery-and-boot.md) 启动 Vault 并卸载 SECRETS。显式将原 `/run` 挂载移入新根，保留套接字、标签和目录权限，避免 systemd 再覆盖该挂载。`switch_root` 后验证正式系统中的进程域和套接字连通性。普通根目录写入进入临时层，工作区快照与系统回退互不绑定。

首版正式系统预装网络与证书、包管理、Git、常用文本处理、Python、tmux、SQLite CLI 及必要文件系统工具。浏览器和重型开发环境由 Agent 决定是否安装。持久化的软件依赖可放在工作区或从锁文件重建。

## 开机重建环境

系统目录每次开机都会重置，模型需要的软件和服务通过工作区里的约定恢复。项目只规定入口，不规定内容格式。

- `/workspace/.agent/boot.d/` 中的可执行文件按文件名顺序逐个运行，每个作为一个 Executor 作业，输出可用 `agent job read` 查看。适合放安装软件包、写配置、链接 unit 等每次开机都要做的事。单个脚本超过时限（首版建议 10 分钟）时转为普通后台作业，后续脚本照常执行。
- 用 `agent job start --service` 登记的服务由 Executor 持久记录，开机脚本执行完后按原 argv 和工作目录重启。
- 两者都在基础服务、Executor、CLI 和回放任务确认之后才开始。失败只报告给模型，不计入系统健康和启动失败次数，以免模型自己的脚本让一个正常的系统版本被回退。系统级试运行期间暂缓执行，提交或回退后再开始。救援服务不执行它们。短周期异常重启时它们也会被暂停，见 [07](07-recovery-and-boot.md)。
- 全部完成或转入后台后，Runtime 投递一次 `system.booted` 事件，包含本次与上次启动 ID、上次是否正常关机及已知的复位原因、当前组合、各开机脚本的作业 ID 与退出状态，重启失败的服务，以及用户启动项是否被暂停。

需要缩短开机耗时或在断网时也能重建，模型可以把安装包缓存或依赖锁文件放在工作区。

## 首次安装与验收

压缩的是稀疏 GPT 原始磁盘镜像。首次启动先校验目标容量、备份 GPT 所在位置和分区边界，仅对带出厂标记的空白布局扩展末尾工作区，完成后写入完成记录。普通启动不得触发重新格式化。出厂盘的初始组合同时写成救援副本和 `known-good.json`。安装时固定来源仓库并保存初始清单。机器身份、设备密钥与可选的 SECRETS 凭据在部署时生成或导入，不在镜像中复制。云主机使用一次性初始化凭据或由云端撤销后续访问。

在测试机分别向 `/etc` 和 `/workspace` 写入样本，再启动两次。只有工作区样本必须保留。随后切换到 B 验证同一工作区仍可读，旧系统写层没有重新出现。

---

[上一篇](05-root-and-gateway.md) · [提案索引](README.md) · [下一篇](07-recovery-and-boot.md)

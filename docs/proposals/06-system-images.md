---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 06 · 系统镜像、分区与工作区

## 首版目标机与制品

先在 x86_64 UEFI 专用设备验证完整引导，在 x86_64 与 ARM64 Linux 验证应用环境。两种架构均使用原生的 gVisor Systrap，不要求 KVM。ARM64 的启动固件、磁盘布局和看门狗需要按机型另验。Linux runner 上启动沙箱不能代替物理机断电演练。

| 制品（以 amd64 为例） | 内容 | 切换范围 |
| --- | --- | --- |
| `recovery-amd64.efi` | Debian 内核、早期驱动、静态 Rust Recovery、initramfs、EFI stub | UEFI 入口 |
| `system-amd64.squashfs` | 可信 Debian 宿主、内核模块、systemd、Supervisor、Executor、Updater、可选 Vault | 宿主 A/B |
| `agent-amd64.tar.zst` | 宿主 Rust Runtime、提示词和资源 | Runtime 接管 |
| `sandbox-amd64.tar.zst` | 独立 Debian 13 用户空间、Bash、systemd、agent CLI 与桥接程序 | 按环境重建 |
| `gvisor-amd64.tar.zst` | 固定版本 runsc 和与之匹配的 gvisor-bin 辅助程序 | 按环境重建 |
| `agent-os-amd64.img.zst` | 首次安装或灾难重装的完整 GPT 盘 | 不用于日常升级 |

宿主不需要 Docker daemon。Executor 直接调用 runsc。构建时检查 Recovery、Vault 静态链接，分别验证宿主与沙箱程序的运行库。内层 Docker 属于可选环境，见 [14](14-sandboxes.md)。

## 一个容易破坏回退的细节

首版采用共用内核的 `switch_root`。进入正式系统时仍在运行 UKI 内的内核，`/lib/modules/<kernel_release>` 必须匹配。清单登记内核发布标识、模块集摘要和配对关系。更换内核时一起发布 Recovery 和 System，任何一端不匹配都拒绝激活。只有一套 UKI 时无法靠切换系统根目录修复坏内核，故保留两个 Recovery 入口。

只改 Recovery 或启动参数时仍按整份 UKI 摘要试启动。只改宿主 Vault 时走宿主槽更新。环境镜像和 gVisor 另行版本化，不写 ESP。

## GPT 布局

容量为首轮测试建议，可按硬件调整。使用分区标识和用途识别磁盘，禁止依赖枚举顺序。启动只允许选择指定系统盘中唯一匹配的分区。

| 分区标签 | 格式 | 示例容量 | 用途 |
| --- | --- | ---: | --- |
| `ESP` | FAT32 | 1 GiB | systemd-boot、引导项和两份 UKI |
| `RECOVERY` | ext4 | 按两套完整副本核算 | 离线救援工具、已知可用组合的副本及 `known-good.json` |
| `BOOT_STATE` | ext4 | 64 MiB | 安装时固定的来源仓库、受保护的发布清单、双份启动记录。运行期只由 Recovery 和 Supervisor 维护 |
| `SECRETS` | ext4 | 16 MiB | 启用托管时保存凭据与源站绑定，仅可选的宿主 Vault 服务在私有挂载中只读访问 |
| `SYS_A`、`SYS_B` | SquashFS | 各 4 GiB | 当前与备用的系统根，按最大支持镜像尺寸校验 |
| `OVERLAY` | ext4 | 16 GiB | 每次启动创建独立的 upper 和 work 目录 |
| `STATE` | ext4 | 8 GiB | `/state`，SQLite、下载缓存，以及独立保护的程序版本和维护暂存区 |
| `WORKSPACE` | Btrfs | 其余容量 | 宿主私有挂载，按环境隔离子卷，仅映射各自的 `/workspace` |

EFI 固件从 ESP 装载。Recovery 的最小逻辑已装入内存，单独的 RECOVERY 分区损坏不应妨碍尝试可用的正式槽。救援副本保存最近一次已通过启动检查并成功归档的组合，包括它的 UKI、宿主根、程序包、默认环境、匹配的 runsc 套件和 Release 清单，组合摘要记在同分区的 `known-good.json`。Supervisor 在提交后先写入并回读新副本，再原子替换该记录，最后删除旧副本。归档中断时仍用上一份完整副本，恢复后重试归档。启动记录单独放在 `BOOT_STATE`，即使 STATE 内容丢失也能确定要恢复的组合。维护分区的文件和设备访问遵循 [05](05-root-and-gateway.md)。构建时核算空间，放不下就调整布局，禁止悄悄省略副本。

## 两层根目录

宿主 Recovery 从受保护清单核对实际镜像长度和摘要，挂载已验证的只读槽与全新写层。核对 STATE 和 WORKSPACE 的分区身份，后者仅挂到宿主私有目录。移交 systemd 后由宿主服务启动沙箱。缺失的数据卷不得用同名空目录替代。

沙箱的只读制品可复用，每次创建均分配独立可写层。宿主将该环境唯一的子卷映射到其 `/workspace`。重建 A 仅丢弃 A 的临时层。宿主和其他沙箱的目录、快照根及设备不向 A 暴露。工作区与版本回退分离。

普通环境预装网络与证书、软件包管理、Git、Python、tmux 和 SQLite CLI。浏览器与开发工具可以按需安装。已经安装在临时层的包需要在重建后重新安装。

## 开机重建环境

沙箱系统目录每次重建都会重置，模型需要的软件和服务通过工作区里的约定恢复。项目只规定入口，不规定内容格式。

- `/workspace/.agent/boot.d/` 中的可执行文件按文件名顺序逐个运行，每个作为一个沙箱内作业，输出可用 `agent job read` 查看。适合放安装软件包、写配置、链接 unit 等每次开机都要做的事。单个脚本超过时限（首版建议 10 分钟）时转为普通后台作业，后续脚本照常执行。
- 用 `agent job start --service` 登记的服务由 Executor 持久记录，开机脚本执行完后按原 argv 和工作目录重启。
- 两者都在基础服务、Executor、CLI 和回放任务确认之后才开始。失败只报告给模型，不计入系统健康和启动失败次数，以免模型自己的脚本让一个正常的系统版本被回退。系统级试运行期间暂缓执行，提交或回退后再开始。救援服务不执行它们。短周期异常重启时它们也会被暂停，见 [07](07-recovery-and-boot.md)。
- 全部完成或转入后台后，Runtime 投递一次 `system.booted` 事件，包含环境 ID、新旧代次、宿主启动 ID、上次是否正常关机及已知的复位原因、当前组合、各开机脚本的作业 ID 与退出状态，重启失败的服务，以及用户启动项是否被暂停。

需要缩短开机耗时或在断网时也能重建，模型可以把安装包缓存或依赖锁文件放在工作区。

## 首次安装与验收

压缩的是稀疏 GPT 原始磁盘镜像。首次启动先校验目标容量、备份 GPT 所在位置和分区边界，仅对带出厂标记的空白布局扩展末尾工作区，完成后写入完成记录。普通启动不得触发重新格式化。出厂盘的初始组合同时写成救援副本和 `known-good.json`。安装时固定来源仓库并保存初始清单。机器身份、设备密钥与可选的 SECRETS 凭据在部署时生成或导入，不在镜像中复制。云主机使用一次性初始化凭据或由云端撤销后续访问。

在测试环境内分别向 `/etc` 和 `/workspace` 写入样本，再启动两次。只有工作区样本必须保留。随后切换到 B 验证同一工作区仍可读，旧系统写层没有重新出现。

---

[上一篇](05-root-and-gateway.md) · [提案索引](README.md) · [下一篇](07-recovery-and-boot.md)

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
| `recovery-amd64.efi` | Debian 13 内核、启动所需模块及固件、BusyBox、静态 Rust Recovery、initramfs、EFI stub | `ukify` 组合成 UKI。每次启动首先进入其 `/init` |
| `system-amd64.squashfs` | `mmdebstrap` 构建 Debian 13 trixie 最小根目录，加入 systemd、Bash、基础工具、Supervisor、Executor、匹配内核的模块和服务配置 | 两个系统槽使用同一格式，启动时作为 OverlayFS 下层 |
| `agent-amd64.tar.zst` | Rust Runtime、CLI、默认提示词及必要的版本化资源 | 独立版本目录，原子切换。Rust 动态依赖在目标根系统中验证 |
| `agent-os-amd64.img.zst` | GPT 布局、引导、初始可启动组合、空数据文件系统 | 仅首次安装或灾难重装使用，不能作为日常 OTA 覆盖整盘 |

Recovery 用 `x86_64-unknown-linux-musl` 构建并检查没有动态加载器依赖。正常程序可用 `x86_64-unknown-linux-gnu`，构建环境的 glibc 基线不高于目标系统。Rust 依赖优先使用可交叉编译的实现。

## 一个容易破坏回退的细节

首版采用共用内核的 `switch_root`。进入正式系统时仍在运行 UKI 内的内核，`/lib/modules/<kernel_release>` 必须匹配。清单登记内核发布标识、模块集摘要和配对关系。更换内核时一起发布 Recovery 和 System，任何一端不匹配都拒绝激活。只有一套 UKI 时无法靠切换系统根目录修复坏内核，故保留两个 Recovery 入口。

## GPT 布局

容量为首轮测试建议，可按硬件调整。使用分区标识和用途识别磁盘，禁止依赖枚举顺序。启动只允许选择指定系统盘中唯一匹配的分区。

| 分区标签 | 格式 | 示例容量 | 用途 |
| --- | --- | ---: | --- |
| `ESP` | FAT32 | 1 GiB | systemd-boot、引导项和两份 UKI |
| `RECOVERY` | ext4 | 2 GiB | 离线救援工具及受签名清单约束的已知可用镜像副本 |
| `SYS_A`、`SYS_B` | SquashFS | 各 4 GiB | 当前与备用的系统根，按最大支持镜像尺寸校验 |
| `OVERLAY` | ext4 | 16 GiB | 每次启动创建独立的 upper 和 work 目录 |
| `STATE` | ext4 | 8 GiB | `/state`，启动与更新记录、程序版本、SQLite、下载缓存 |
| `WORKSPACE` | Btrfs | 其余容量 | `/workspace`，模型长期数据、代码、重建脚本和本地快照 |

EFI 固件从 ESP 装载。Recovery 的最小逻辑已装入内存，单独的 RECOVERY 分区损坏不应妨碍尝试可用的正式槽。救援副本应包括能与保留 UKI 配对的根系统和程序包。构建时核算空间，放不下就调整布局，禁止悄悄省略副本。

## 根目录的可写语义

1. 按签名清单验证候选槽，首版对实际镜像长度做 SHA-256，不能把分区尾部填充计入。若启动时延不满足目标，再引入以可信根哈希为基础的 dm-verity。
2. 挂载只读 lower，创建同一文件系统上独立的 upper 与空 work 目录，组装新的根。正常启动也使用新的写层，旧写层按空间策略回收。
3. 在新根挂载独立的 `/state` 和 `/workspace`，对照分区身份确认挂载成功。工作区缺失时不允许把同名空目录当成持久卷继续运行。
4. `switch_root` 到 systemd。普通根目录写入进入临时层，程序版本和数据按各自路径管理。工作区快照与系统回退互不绑定。

首版正式系统预装网络与证书、包管理、Git、常用文本处理、Python、tmux、SQLite CLI 及必要文件系统工具。浏览器和重型开发环境由 Agent 决定是否安装。持久化的软件依赖可放在工作区或从锁文件重建。

## 首次安装与验收

压缩的是稀疏 GPT 原始磁盘镜像。首次启动先校验目标容量、备份 GPT 所在位置和分区边界，仅对带出厂标记的空白布局扩展末尾工作区，完成后写入完成记录。普通启动不得触发重新格式化。机器身份和设备密钥在部署时生成，不在镜像中复制。

在测试机分别向 `/etc` 和 `/workspace` 写入样本，再启动两次。只有工作区样本必须保留。随后切换到 B 验证同一工作区仍可读，旧系统写层没有重新出现。

---

[上一篇](05-root-and-gateway.md) · [提案索引](README.md) · [下一篇](07-recovery-and-boot.md)

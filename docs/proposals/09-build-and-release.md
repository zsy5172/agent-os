---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 09 · 单仓库构建与 GitHub Release

## 一个仓库，两种权限

`master` 是发布源。对目标分支配置必须通过 PR、必需检查和独立批准，新提交使旧批准失效。提议身份无绕过权。除审核合并外，不给设备部署或发布环境再加人工确认。这里描述待配置的规则，不代表仓库已经启用。

- `pull_request` 运行只读测试，没有发布权限。用一次性执行环境，禁止在有发布凭据的作业中执行未合并代码。
- 合并产生的 `push` 触发 `release.yml`，对实际合并 SHA 重新构建。正式作业不直接信任 PR 生成的二进制或缓存。串行发布，拒绝将迟到的旧提交提升为最新版本。
- 采用 GitHub Actions 默认的 `concurrency` 排队策略。同一组只保留一个运行中和一个排队中的运行，更晚的合并会取消排队中的旧运行。所以一次发布可能包含多个合并：清单用 `previous_commit` 和 `commit` 给出本版包含的提交范围。被取消的运行不分配序号，最新一次运行失败时，重跑或下一次合并会带上全部未发布的提交。

## 构建图

```mermaid
flowchart TD
  P[合并后的提交] --> D[按锁文件和输入摘要规划]
  D --> K[按需构建或复用内核与模块集]
  K --> R[Recovery UKI]
  K --> S[Debian 根镜像]
  D --> A[Rust 程序包]
  R --> M[检查组件兼容性]
  S --> M
  A --> M
  M --> V[计算组件 SHA-256 并生成清单]
  V --> I[按需制作 GPT 安装盘]
  V --> T[启动和旧版升级测试]
  I --> T
  T --> G[上传草稿并核对资产]
  G --> L[发布不可变 Release]
  L --> U[设备后台检查正式 Release]
```

## Workflow 合同

建议在 `.github/workflows/` 放置下列文件。顶层用 `jobs.<id>.uses` 调用声明 `workflow_call` 的子流程。Job 间传递小型输出和有摘要的 Actions Artifact，设备只读正式 Release。

| 文件 | 输入与命令 | 产出 |
| --- | --- | --- |
| `ci.yml` | PR，运行 fmt、clippy、测试、公开内容检查 | 受保护分支所需检查 |
| `release.yml` | `push.branches: [master]`，`concurrency` 组串行，固定触发 SHA | 版本序号、构建计划、组件依赖 |
| `build-agent.yml` | `cargo xtask build-agent` | 目标架构程序包、协议范围 |
| `build-kernel.yml` | `cargo xtask build-kernel` | 同一构建的内核、签名模块集、最终配置和输入摘要 |
| `build-recovery.yml` | `cargo xtask build-recovery` | UKI、内核标识、Vault 协议范围、启动环境测试 |
| `build-system.yml` | `cargo xtask build-system` | SquashFS、内核模块与软件包清单 |
| `build-disk.yml` | `cargo xtask build-disk` | 首发或布局变化时生成出厂盘，复用组件时明确返回结果 |
| `test-upgrade.yml` | `cargo xtask test-boot` 和 `cargo xtask test-upgrade` | 实际制品的试启动、掉电与回退报告 |
| `publish.yml` | 核对来源和已测清单，上传草稿、校验并发布 | 已发布版本及资产标识 |

`cargo xtask` 是拟在 `.cargo/config.toml` 定义的别名。默认 `contents: read`，仅发布作业授予 `contents: write`。发布作业只接收已测试的制品和构建记录，第三方 Action 固定到审核过的提交。

### 典型构建调用

下列是 `xtask` 的底层调用示意，命令在隔离的构建目录内运行。`SOURCES` 指向固定快照的 APT 源文件，`WORK`、`OUT` 是新建的空目录。制镜任务需要相应的挂载和文件所有权处理能力。PR 和正式作业不能共享可写执行目录。

```bash
set -eu
cargo build --release --locked --target x86_64-unknown-linux-musl -p recovery -p vault
cargo build --release --locked -p runtime -p cli -p supervisor -p shell -p updater

mmdebstrap --variant=minbase --architectures=amd64 \
  --include="$(paste -sd, images/system/packages.list)" \
  trixie "$WORK/rootfs" "$SOURCES"
```

包表每行一个包名。首版使用 Debian 13 用户空间，内核基于锁定版本的 Debian 源码及补丁集构建。项目维护最小配置差异，`xtask` 核对最终配置中的模块强制签名、Lockdown、SELinux、EFI 和目标存储驱动，并确认 `CONFIG_LSM` 包含 `lockdown` 和 `selinux`。内核与模块在同一任务构建并按[内核模块签名机制](https://docs.kernel.org/admin-guide/module-signing.html)配对，构建用私钥不进入镜像、缓存或发布资产。引导签名是机型选项，模块签名不替代 UKI 签名。

`KERNEL` 指向该任务产出的内核。制镜时安装匹配的模块、服务及网络配置，设置文件权限与 SELinux 标签，清理构建身份。Recovery 的 `/init`、`agent-vault`、固定策略和救援工具按独立清单打入 initramfs，核对静态程序无动态加载器依赖。UKI 命令行选择锁定级别，编译选项在前一步验证。

```bash
set -eu
mksquashfs "$WORK/rootfs" "$OUT/system-amd64.squashfs" -comp zstd -noappend
ukify build --linux="$KERNEL" --initrd="$WORK/recovery.cpio.gz" \
  --cmdline="lockdown=confidentiality" \
  --output="$OUT/recovery-amd64.efi"
```

打包程序时只收录 Runtime、CLI 和版本化资源，产物根目录固定为 `bin/` 和 `share/`。Supervisor、Executor 与 Updater 跟随正式根镜像。发布前校验压缩包内路径和展开后的文件列表，禁止把整个构建目录打包。

## 重建条件

1. Rust 工具链、锁文件、目标架构、构建开关、默认提示词和依赖源码参与程序包缓存键。依赖图不完整则重建。
2. 内核缓存键包含 Debian 源码、补丁、配置差异、架构和工具链。内核或模块集变化时一起重建 Recovery 和 System。Vault、内置 CA、固定策略、Recovery 或启动参数变化时重建 UKI，即使内核不变。策略影响系统文件标签时同步重建 System。System 还跟踪 Debian 快照、固件、服务配置、Supervisor、Executor 和 Updater。内核及模块集按已验证的构建摘要成对复用。
3. 不变组件可引用旧的不可变资产，引用需包含原版本和摘要。发布前确认仍可下载，保留所有受支持组合引用的资产。只改文档时只跑文档检查，不发布设备版本。
4. 工作目录与制品按体积预算拆在独立 Job。压缩出厂盘，每个 Release 资产小于 2 GiB。过大时按有序分片发布，记录每片长度与摘要及重组后的整体摘要。

## 发布清单 v1

每个正式 Release 都附带一份 `manifest.json`。以下为字段结构示例，缩写的摘要不可用于安装。

```json
{
  "schema": 1, "arch": "x86_64",
  "sequence": 18, "version": "0.1.18",
  "commit": "<merge-sha>", "previous_commit": "<prev-release-sha>",
  "min_updater": 1, "layout": 1, "ipc": [1, 1], "vault_ipc": [1, 1], "db": [4, 5],
  "min_from_sequence": 12,
  "components": {
    "recovery": {"tag":"v0.1.17","asset":"recovery-amd64.efi","size":90000000,"sha256":"<r1>","kernel":"k1"},
    "system": {"tag":"v0.1.18","asset":"system-amd64.squashfs","size":480000000,"sha256":"<s2>","kernel":"k1"},
    "agent": {"tag":"v0.1.18","asset":"agent-amd64.tar.zst","size":16000000,"sha256":"<a8>"}
  }
}
```

`size` 为传输字节数，`ipc`、`vault_ipc` 与 `db` 是闭区间。`vault_ipc` 为组合内 Vault 与客户端共同支持的协议范围，构建时由组件声明取交集，无交集禁止发布。`kernel` 绑定内核和模块集，`recovery.sha256` 标识完整 UKI。`min_from_sequence` 给出可直接升级的最低已确认序号。所有组件引用均为同一仓库的正式标签和资产名。运行中的设备按摘要复用已有组件。

## 发布与信任范围

设备通过 HTTPS 从安装时指定的 GitHub 仓库取得正式 Release，信任该仓库的维护者和构建流水线。SHA-256 用来发现传输损坏和本地文件变化，无法独立发现上游同时替换清单及文件。建议仓库开启 Immutable Releases。安装盘和本地救援副本带上对应清单，离线启动无需访问 GitHub。

1. 对同一合并 SHA 复用发布序号和标签。正式序号递增，迟到的旧构建不能替代新版本。构建计划对比上一正式版本到当前提交的完整差异，不能因最后一个提交只改文档而遗漏排队时合入的代码。
2. 以合并 SHA 创建草稿，上传已测制品与清单，回读核对长度和摘要。重跑可续传草稿。只有完整核对后才公开为最新正式 Release。
3. 同一已发布版本和摘要重复执行返回成功，内容冲突则终止。修复通过新 PR 和更高序号交付。设备发现、下载和重启见 [10](10-background-update.md)。
4. 长时间运行和真实模型试验由开发者在测试环境自行安排，见 [12](12-implementation-plan.md)。发布后设备直接按版本检查，不等待额外的人工操作或计时任务。


---

[上一篇](08-self-improvement.md) · [提案索引](README.md) · [下一篇](10-background-update.md)

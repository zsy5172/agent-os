---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 09 · 单仓库构建与签名发布

## 一个仓库，两种权限

`master` 是发布源。对目标分支配置必须通过 PR、必需检查和独立批准，新提交使旧批准失效。提议身份无绕过权。除审核合并外，不给设备部署或发布环境再加人工确认。这里描述待配置的规则，不代表仓库已经启用。

- `pull_request` 运行只读测试，不取正式签名身份，不向正式通道发布。用一次性执行环境，禁止在有发布凭据的作业中执行未合并代码。
- 合并产生的 `push` 触发 `release.yml`，对实际合并 SHA 重新构建。正式作业不直接信任 PR 生成的二进制或缓存。串行发布，拒绝将迟到的旧提交提升为最新版本。
- GitHub 的 `concurrency` 组只保留一个运行中和一个排队中的运行，更晚的合并会取消排队中的旧运行。所以一次发布可能包含多个合并：清单用 `previous_commit` 和 `commit` 给出本版包含的提交范围。被取消的运行不分配序号，最新一次运行失败时，重跑或下一次合并会带上全部未发布的提交。

## 构建图

```mermaid
flowchart TD
  P[合并后的提交] --> D[按锁文件和输入摘要规划]
  D --> R[Recovery UKI]
  D --> S[Debian 根镜像]
  D --> A[Rust 程序包]
  R --> M[检查组件兼容性]
  S --> M
  A --> M
  M --> I[按需制作 GPT 安装盘]
  M --> T[启动和旧版升级测试]
  I --> T
  T --> V[校验摘要并签署清单]
  V --> G[上传草稿并核对资产]
  G --> L[发布不可变 Release]
  L --> C[更新 canary 指针]
  C --> K[浸泡通过后提升到 stable]
```

## Workflow 合同

建议在 `.github/workflows/` 放置下列文件。顶层用 `jobs.<id>.uses` 调用声明 `workflow_call` 的子流程。Job 间传递小型输出和有摘要的 Actions Artifact，设备只读正式 Release。

| 文件 | 输入与命令 | 产出 |
| --- | --- | --- |
| `ci.yml` | PR，运行 fmt、clippy、测试、公开内容检查 | 受保护分支所需检查 |
| `release.yml` | `push.branches: [master]`，`concurrency` 组串行，固定触发 SHA | 版本序号、构建计划、组件依赖 |
| `build-agent.yml` | `cargo xtask build-agent` | 目标架构程序包、协议范围 |
| `build-recovery.yml` | `cargo xtask build-recovery` | UKI、内核标识、启动环境测试 |
| `build-system.yml` | `cargo xtask build-system` | SquashFS、内核模块与软件包清单 |
| `build-disk.yml` | `cargo xtask build-disk` | 首发或布局变化时生成出厂盘，复用组件时明确返回结果 |
| `test-upgrade.yml` | `cargo xtask test-boot` 和 `cargo xtask test-upgrade` | 实际制品的试启动、掉电与回退报告 |
| `publish.yml` | 读取通过验证的输出和来源，签名，上传，核对，发布，更新 canary 指针 | 已发布版本及资产标识 |
| `promote.yml` | 每天定时运行，读取浸泡检查和 `release/withdrawn.txt` | 提升到 stable 的版本，重签的两个通道指针 |

`cargo xtask` 是拟在 `.cargo/config.toml` 定义的别名。顶层默认 `contents: read`，仅发布作业授予写 Release 所需的 `contents: write`。使用 OIDC 访问独立签名服务时仅签名作业获 `id-token: write`，签名服务约束仓库、工作流、受保护分支和来源提交。正式签名作业不执行候选二进制。第三方 Action 固定到审核过的提交。

### 典型构建调用

下列是 `xtask` 的底层调用示意，命令在隔离的构建目录内运行。`SOURCES` 指向固定快照的 APT 源文件，`WORK`、`OUT` 是新建的空目录。制镜任务需要相应的挂载和文件所有权处理能力。PR 和正式作业不能共享可写执行目录。

```bash
set -eu
cargo build --release --locked --target x86_64-unknown-linux-musl -p recovery
cargo build --release --locked -p runtime -p cli -p supervisor -p shell -p updater

mmdebstrap --variant=minbase --architectures=amd64 \
  --include="$(paste -sd, images/system/packages.list)" \
  trixie "$WORK/rootfs" "$SOURCES"
```

包表每行一个包名。Rust 构建命令中的包名对应 workspace 成员。`xtask` 在两段调用之间检查启动驱动，安装匹配的模块、服务与网络配置，设置二进制属主和模式、创建挂载点，清理构建身份。Recovery 的 `/init` 和救援工具按独立清单打入 `newc` 格式的 initramfs。`KERNEL` 是同一批内核包解出的内核文件。

```bash
set -eu
mksquashfs "$WORK/rootfs" "$OUT/system-amd64.squashfs" -comp zstd -noappend
ukify build --linux="$KERNEL" --initrd="$WORK/recovery.cpio.gz" \
  --output="$OUT/recovery-amd64.efi"
```

打包程序时只收录 Runtime、CLI 和版本化资源，产物根目录固定为 `bin/` 和 `share/`。Supervisor、Executor 与 Updater 跟随正式根镜像。发布前校验压缩包内路径和展开后的文件列表，禁止把整个构建目录打包。

## 重建条件

1. Rust 工具链、锁文件、目标架构、构建开关、默认提示词和依赖源码参与程序包缓存键。依赖图不完整则重建。
2. 固定 Debian 快照及包版本、固件、内核、服务配置、Supervisor、Executor 与 Updater。内核变化同时重建 Recovery 和 System。制镜时使用空目录白名单，清除设备标识、机器密钥、缓存和运行记录。
3. 不变组件可引用旧的不可变资产，引用需包含原版本和摘要。发布前确认仍可下载，保留所有受支持组合引用的资产。只改文档时只跑文档检查，不发布设备版本。
4. 工作目录与制品按体积预算拆在独立 Job。压缩出厂盘，每个 Release 资产小于 2 GiB。过大时按有序分片发布，记录每片长度与摘要及重组后的整体摘要。

## 发布清单 v1

正式发布必须提供 `manifest.json` 和分离的 `manifest.json.sig`。以下为字段结构示例，缩写的摘要不可用于安装。

```json
{
  "schema": 1, "arch": "x86_64",
  "sequence": 18, "version": "0.1.18",
  "commit": "<merge-sha>", "previous_commit": "<prev-release-sha>",
  "min_updater": 1, "layout": 1, "ipc": [1, 1], "db": [4, 5],
  "min_from_sequence": 12,
  "components": {
    "recovery": {"tag":"v0.1.17","asset":"recovery-amd64.efi","size":90000000,"sha256":"<r1>","kernel":"k1"},
    "system": {"tag":"v0.1.18","asset":"system-amd64.squashfs","size":480000000,"sha256":"<s2>","kernel":"k1"},
    "agent": {"tag":"v0.1.18","asset":"agent-amd64.tar.zst","size":16000000,"sha256":"<a8>"}
  }
}
```

`size` 为传输字节数，范围为闭区间。`min_from_sequence` 是能直接升级到本版的最低已确认序号。`kernel` 的实际值绑定内核版本和模块集。清单不写通道，同一份字节先进入 canary，浸泡通过后原样进入 stable。使用 Ed25519 对清单文件原始字节签名，验证方不得重排 JSON 后验签，签名密钥须在下文的 `keys.json` 中有效。不接受同一下载目录自行提供的公钥。

## 通道与发布节奏

设备不读 `releases/latest`，改读 `channels` 分支上的签名通道指针 `canary.json` 和 `stable.json`。Release 只是不可变的资产仓库，装哪个版本由指针决定。

```json
{
  "schema": 1, "channel": "stable",
  "sequence": 18, "tag": "v0.1.18", "manifest_sha256": "<m18>",
  "transitions": [{"sequence": 12, "tag": "v0.1.12", "min_from_sequence": 1}],
  "withdrawn": [16], "keys_version": 3,
  "signed_at": "2026-12-15T02:00:00Z", "expires": "2026-12-22T02:00:00Z"
}
```

- **canary**：每次发布在 Release 公开后把 `canary.json` 指向新版本。金丝雀设备把 `channel` 配成 `canary`，首版是维护者自己的设备和浸泡机。
- **浸泡**：自托管的浸泡机先装当前 stable，再升级到新的 canary 版本，按 [12](12-implementation-plan.md) 的真实模型试用任务连续运行（首版建议 48 小时），使用单独的模型凭据和预算。出现回退、拒绝记录或指标未达放行线即失败。结果作为该提交的状态检查写回仓库。
- **提升**：`promote.yml` 每天运行一次，从浸泡通过且未撤回的 canary 版本中选序号最高的写入 `stable.json`。浸泡中的新版本不妨碍提升已经通过的旧版本，持续合并不会让 stable 停滞。提升作业还要保证每个仍受支持的 stable 序号都有一条只经过 stable 版本的升级路径，缺过渡版本时先提升它，并维护 `transitions`。提升不加人工确认，浸泡时长写在仓库配置里，紧急时经 PR 缩短。
- **撤回**：有问题的版本经 PR 写进 `release/withdrawn.txt`。提升作业不再选它，两个指针的 `withdrawn` 都带上它，设备不再安装。已在运行该版本的设备不自动降级，等下一个可用版本。
- **过期**：`promote.yml` 每天重签两个指针，`expires` 首版建议 7 天。指针过期、`signed_at` 早于本机见过的指针，或本机时钟未同步时，设备只暂停安装新版本，当前系统照常运行，`agent update status` 显示原因。
- **并发**：指针只经 fast-forward 推送更新，两个作业同时推送时后到的重读再算。指针序号只增不减，撤回只追加 `withdrawn`。

## 签名密钥分两级

镜像预置的信任集合只含根公钥。根私钥离线保存，不进入 CI，只用来签 `channels` 分支上的 `keys.json`。它列出当前有效的发布公钥、各自的有效期和递增的 `version`。发布密钥由 OIDC 约束的签名服务持有，签清单和通道指针。

- 设备保存见过的最高 `keys.json` 版本。指针的 `keys_version` 更高时，先下载新的 `keys.json` 并用根公钥验证。版本回退的 `keys.json` 一律拒绝。状态盘丢失后退回镜像内置的信任集合。
- 轮换或撤销发布密钥只需根密钥签一份去掉旧钥的新 `keys.json`，不需要过渡版本。撤销只阻止安装尚未安装的清单，已确认的组合照常运行。
- 轮换根密钥时，新 `keys.json` 同时由新旧根签名，设备逐版本验证后更新本机信任集合。
- 清单与签发时有效的 `keys.json` 一起保存在候选目录和救援副本中，Recovery 据此离线验证。

## 发布顺序与重跑

发布序号全局单调递增，两个通道共用同一序号空间，stable 只是跳过部分序号。对合并 SHA 分配一次序号，重跑复用原记录。先创建目标指向该 SHA 的草稿，上传全部新资产并回读比对，确认清单对应的完整组合已在虚拟机验证，再公开发布。草稿失败可续传，已发布相同提交和摘要返回成功，同序号不同摘要必须终止。发布后不覆盖同名包，修复通过新 PR 和新序号交付。

QEMU 测试使用与生产隔离的测试签名身份或外置测试信任，生产设备绝不接受测试公钥。最终发布对受测字节原样签名，若改变镜像内容必须重新测试。

---

[上一篇](08-self-improvement.md) · [提案索引](README.md) · [下一篇](10-background-update.md)

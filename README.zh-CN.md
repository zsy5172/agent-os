# Agent OS

**给每个 AI Agent 一台可以长期使用的 Linux 电脑。**

[English](README.md) · 简体中文

Agent OS 是一个安装在已有 Linux 服务器上的 Rust 服务。它在同一台服务器上运行多个独立的 Agent，每个 Agent 都有一台属于自己的沙箱 Linux 电脑：终端、文件、消息收件箱和自己的工作习惯。你用自然语言交代任务，它用 Bash 操作自己的电脑完成。

> **状态：早期、实验性。** 设计已完整成文，核心部分已实现：[管理端后端](docs/implementation/admin-backend.md)、[Runtime](docs/implementation/runtime.md)（实例内的 daemon 与 bridge、原生模型循环）、KVM 虚拟机和 runc 容器两种[运行方式](docs/implementation/isolation.md)、[执行节点](docs/implementation/nodes.md)、[硬件传递](docs/implementation/hardware.md)、支持 SQLite 和 PostgreSQL 的[存储层](docs/implementation/storage.md)，[管理 Agent 与实例间消息](docs/implementation/main-agent.md)、飞书和企业微信的[即时消息入口](docs/implementation/im-entry.md)、[Codex 后端](docs/implementation/agent-backends.md)、[发行包](docs/implementation/release.md)、[实例备份与恢复](docs/implementation/backup.md)以及[管理页面](docs/implementation/admin-frontend.md)。虚拟机和容器在一台有 KVM 的 x86_64 机器和 CI 上做过真实测试，USB 声卡、通信模块和网卡已在真实的 ARM64 开发板与另一台机器的虚拟机、容器之间传递过，GPIO 目前还用不了。还没有发布过版本，接口仍可能变化。欢迎反馈和参与。

## 为什么需要 Agent OS？

大多数 Agent 每次都从零开始。Agent OS 给它们一台能留住成果的电脑。

假设你说：“每天早上帮我汇总昨天的订单。如果有重复记录，单独列出来。”

- **第一天**，Agent 检查文件格式，写一个小程序，用几份样本核对结果，再把程序和测试保存在 `/workspace`。
- **第二天**，它只需运行已有程序。
- **数据源更换列名时**，它补一个测试，再修好读取逻辑。

任务在后台运行时，你依然可以发消息追问进度。没有新事件时，Agent 只是等待，不调用模型。

## 功能

- **每个 Agent 一台电脑。** 每个 Agent 运行在独立的虚拟机里（KVM，用 Cloud Hypervisor）；没有 KVM 的机器上改用独立的容器（runc 加用户命名空间）。它在里面拥有 root，有自己的 `/workspace`、后台作业和提醒。已有的 gVisor 实例在迁移期间照常可用。
- **纯 Bash 协议。** 模型的回答就是脚本。新消息像一封终端来信，独立于正在执行的程序，Agent 用 `agent reply` 回复。
- **一台服务器运行多个 Agent。** 管理员通过管理端接口添加实例，为每个实例选择模型、编辑系统提示词、分配资源和绑定消息入口。停止其中一个不会影响其他实例。
- **Agent 之间可以协作。** 联网的 Agent 像局域网里的电脑一样互访（一台提供数据清洗服务，另一台用 `curl` 调用），也可以用 `agent send` 直接互发消息。
- **安全重置。** `agent reset` 从干净的基础系统重建本机。正在运行的程序会退出，`/workspace` 中的文件、消息、会话记录和记忆会留下。
- **长期记忆。** 你纠正过的做法和交代的偏好记在工作区的记忆文件（`AGENTS.md`、`MEMORY.md`）里，上下文压缩或系统重置后仍然有效。管理员可以查看和修改。
- **Agent 也能管理 Agent。** 给某个实例开启管理权，它就能用 `agent admin` 新建、配置和照看其他实例。
- **多台机器，一个管理页。** 其他 Linux 机器可以作为[执行节点](docs/proposals/19-node-connection.md)加入，各节点上的实例在同一个管理页里，彼此用 TCP 互访。
- **接真实硬件。** 接在任一节点上的 USB 设备、串口、I²C 传感器和 GPIO 引脚，在管理页启用后可以授权给任一节点上的实例。实例里看到的是 `/dev/aos/` 下的普通设备，U 盘挂在 `/media/<名称>`。
- **即时消息和语音。** 把飞书或企业微信机器人绑定到实例，也可以在管理页直接呼叫 Agent。
- **不怕重启。** 重启宿主服务不会停止正在运行的程序，重连后补读期间暂存的输出。
- **自选模型。** 在 TOML 中配置 OpenAI 或 Anthropic 风格的模型接口。密钥来自环境变量或文件，不写进配置。

## 工作原理

```text
             Linux 宿主（x86_64 / ARM64）
 ┌────────────────────────────────────────────────┐
 │  agent-os（一个 Rust 服务）                    │
 │   ├─ 管理端接口（HTTPS :7700，密码登录）       │
 │   ├─ 模型循环  ──► 你的模型接口                │
 │   ├─ 存储      （SQLite 或 PostgreSQL）        │
 │   ├─ 硬件      （节点之间走 USB/IP）           │
 │   └─ 启动器    （虚拟机 · 容器 · gVisor）      │
 │        │                                       │
 │   ┌────┴───────────┐   ┌────────────────┐      │
 │   │ KVM 虚拟机     │   │ runc 容器      │ ...  │
 │   │                │   │ （没有 KVM 时）│      │
 │   │  agent daemon  │   │  agent daemon  │      │
 │   │  bash、apt …   │   │  bash、apt …   │      │
 │   │  /workspace    │   │  /workspace    │      │
 │   └────────────────┘   └────────────────┘      │
 └────────────────────────────────────────────────┘
        ▲ 其他机器作为执行节点加入
```

每个节点上报自己支持的运行方式，新建实例默认用其中的第一项：**KVM 虚拟机**（Cloud Hypervisor，独立内核，隔离最强，每个约 150 MiB 起），没有 KVM 时用 **runc 容器**（与宿主共用内核，用户命名空间把里面的 root 映射成外面的普通编号，每个约 30 MiB 起）。gVisor 只为已有实例在迁移期间保留，之后的版本移除，管理页会标出仍在用它的实例。切换运行方式要重建系统，工作区和会话保留。见[运行方式实现记录](docs/implementation/isolation.md)。

每个 Debian 13 系统由 systemd 启动。用 `systemctl` 管理服务，`journalctl` 查看日志。运行过久或被来信打断的脚本会转到后台，用 `agent job` 查看。实例内的 `agent.service` 运行 `agent daemon`，经 bridge 与宿主通信（虚拟机里走 vsock）。它不会被单独重启：daemon 退出时实例关机，宿主开始新一代。

硬件留在插着它的机器上。硬件所在的节点经加密的节点连接用 USB/IP 导出，实例所在的节点挂入：虚拟机由它自己的内核接管，容器只放进授权的设备文件。板载串口、I²C 地址和 GPIO 引脚由节点模拟成 USB 适配器。见[硬件实现记录](docs/implementation/hardware.md)。

## 快速开始

> 目前还没有发布过版本。下面的步骤从源码构建，用于开发和试用。自己生成安装包见[生成发行包](#生成发行包)。

### 环境要求

- x86_64 或 ARM64 Linux
- 通过 `rustup` 安装的 Rust（会自动使用 `rust-toolchain.toml` 中固定的版本）
- 运行真实实例还需要：root、用于联网的 CNI 插件，以及以下两者之一
  - **虚拟机**：可读写的 `/dev/kvm`（ARM64 须是 GICv3）、cgroup v2、`mkfs.ext4`，以及 `scripts/build-vm.sh` 生成的 Cloud Hypervisor、virtiofsd 和内核文件
  - **容器**：`runc`、用户命名空间、cgroup v2（或带 v2 层的混合挂载），内核支持映射挂载
- 使用硬件：相关节点上有 `usbip-host` 和 `vhci-hcd` 内核模块

### 构建与测试

```sh
git clone https://github.com/zsy5172/agent-os.git
cd agent-os
cargo build --release
cargo test
```

### 不用沙箱先试一试

`sim` 驱动在进程内模拟实例，没有隔离，也不运行模型循环，用于开发和前端联调。

```sh
sudo mkdir -p /etc/agent-os
sudo cp configs/agent-os.example.toml /etc/agent-os/agent-os.toml   # 默认 driver = "sim"
./target/release/agent-os admin hash-password       # 把输出的哈希填进 [admin] password_hash
sudo ./target/release/agent-os                      # 等同于 `agent-os serve`
```

管理端接口和管理页面默认监听 7700 端口并使用自签名证书，`agent-os admin tls-fingerprint` 显示证书指纹。从源码构建时，先运行 `scripts/build-web.sh` 并加 `--features embed-web` 才带管理页面；发行包总是带。用 `--config <路径>` 指定其他配置文件。

### 运行真实实例

把 `[runtime] driver` 改为 `"runsc"`（这个名字早于虚拟机，现在表示运行真实实例，按节点选用虚拟机、容器或 gVisor），再构建实例需要的文件：

```sh
rustup target add "$(uname -m)-unknown-linux-musl"
scripts/build-tools.sh target/tools   # musl-tools, bash-static
sudo install -D -m 0755 -t /opt/agent-os/bin target/tools/bin/agent target/tools/bin/bash
sudo scripts/build-rootfs.sh    # Debian 13 基础系统 → /var/lib/agent-os/images（需要 mmdebstrap、debian-archive-keyring、zstd）
sudo scripts/build-vm.sh /usr/lib/agent-os/vm   # 只有虚拟机需要；在 Debian 13 上运行
```

然后至少添加一个 `[[model_connections]]`。`[runtime] isolation = ["kvm", "container"]` 可以限制本机提供的运行方式。详见 [Runtime](docs/implementation/runtime.md) 和[运行方式](docs/implementation/isolation.md)实现记录。

### 生成发行包

```sh
scripts/package.sh v0.1.0          # dist/agent-os-v0.1.0-<架构>.tar.gz（需要 musl-tools、bash-static）
scripts/check-package.sh dist/agent-os-v0.1.0-$(uname -m).tar.gz
tar -xzf dist/agent-os-v0.1.0-$(uname -m).tar.gz && cd agent-os-v0.1.0-$(uname -m)
sudo ./install.sh                  # 宿主服务、/opt/agent-os 工具目录、缺少时新建配置、systemd unit
sudo systemctl enable --now agent-os
```

更新时运行新包的 `install.sh`，再 `systemctl restart agent-os`。运行中的实例不停，服务启动后接回；实例停启后换用新工具。详见[发行包实现记录](docs/implementation/release.md)。

备份实例时先在管理页停止它，再运行 `agent-os backup --instance <ID> --out inst.tar.zst`；用 `agent-os restore --instance <ID> --from inst.tar.zst` 恢复。符号链接只归档链接文本，不跟随；其中的挂载点跳过。数据库另行备份（SQLite 文件或 `pg_dump`）。详见[备份与恢复实现记录](docs/implementation/backup.md)。

**从旧原型升级**。先停用实例，备份工作区、系统目录和数据库。重新构建工具和 Debian 镜像后，旧实例需要重建系统。重建只保留工作区和宿主记录。工作区启动脚本不再运行，它启动的程序请改为 systemd unit，或由 Agent 在收到 `system.booted` 后自行恢复，并检查已有的自定义提示词。

## 配置

所有配置在一个 TOML 文件里，默认是 `/etc/agent-os/agent-os.toml`。从 [`configs/agent-os.example.toml`](configs/agent-os.example.toml) 开始，其中逐项说明了每个字段。

| 配置节 | 作用 |
| --- | --- |
| `[runtime]` | 数据目录、驱动（`sim` 或 `runsc`）、允许的运行方式（`isolation`）、基础系统、超时、实例网络 |
| `[runtime.vm]` | Cloud Hypervisor、virtiofsd、内核、初始内存盘和模块的路径，系统盘大小 |
| `[nodes]` | 本机是否运行实例、分给各节点的地址池 |
| `[hardware]` | 开放本机哪些种类的硬件（`allow`）、是否允许其他节点上的实例使用（`allow_remote`）、是否允许添加 USB/IP 来源（`allow_usbip`） |
| `[[model_connections]]` | 模型接口（`openai` 或 `anthropic` 风格）、模型、上下文与输出上限、密钥的环境变量或文件 |
| `[database]` | 存储后端，见下文 |
| `[admin]` | 监听地址、TLS 模式、用户名、Argon2id 密码哈希、会话时长 |

**数据库。** 不写 `[database]` 时使用数据目录中的 SQLite（`<data_dir>/agent-os.db`），无需额外设置。使用远端 PostgreSQL 时写 `url = "postgres://user@host:5432/db"`，密码通过 `password_env` 或 `password_file` 提供，不写进地址。CI 会对两种后端各跑一遍全部测试。见[存储层实现](docs/implementation/storage.md)。

## 文档

Agent OS 以文档驱动开发：设计写成提案，已实现的行为另行记录提交、测试和限制。

- [了解 Agent OS](docs/README.md)：管理员和 Agent 分别看到什么、Agent 之间的协作、重启与重置的区别
- [提案索引](docs/proposals/README.md)：完整设计，从 Bash 协议到沙箱、记忆、管理端和第三方 Agent 后端
- 实现记录：[管理端后端](docs/implementation/admin-backend.md) · [Runtime](docs/implementation/runtime.md) · [运行方式](docs/implementation/isolation.md) · [执行节点](docs/implementation/nodes.md) · [硬件](docs/implementation/hardware.md) · [即时消息入口](docs/implementation/im-entry.md) · [存储](docs/implementation/storage.md) · [管理 Agent 与实例间消息](docs/implementation/main-agent.md) · [Codex 后端](docs/implementation/agent-backends.md) · [发行包与安装](docs/implementation/release.md) · [备份与恢复](docs/implementation/backup.md) · [确定性回放](docs/implementation/replay.md) · [管理端前端](docs/implementation/admin-frontend.md) · [gVisor 验证记录](docs/implementation/gvisor-systrap.md)

## 发布与验证

[GitHub Releases](https://github.com/zsy5172/agent-os/releases) 提供两种架构的 Linux 发行包、Debian 13 基础系统、虚拟机文件（用 `install.sh --vm` 安装）及 SHA256SUMS。使用 Codex 时，CLI 和 code-mode 辅助程序留在宿主。每台执行主机安装时传入 `--codex-exec-server /path/to/codex-exec-server`，各组件版本须一致。

在 1 GiB ARM64 香橙派上，Main 与两个 Arch Linux ARM 本地沙箱同时运行。Codex 0.178.0 执行对账脚本，gpt-6.1-terra 独立复核。共享工具快照从 371 MiB 降至 81.5 MiB，全部停机并重启服务后仍可复用。详见[测试条件与限制](docs/implementation/arm64-validation.md)。

## 路线图

- 在 ARM64 的 KVM 机器上启动虚拟机，在 ARM64 开发板上补完硬件传递（GPIO、板载串口、I²C 传感器、摄像头、U 盘），之后移除 gVisor。
- 验证 Codex 官方 API 密钥登录和真实限流，继续调研 Claude Code 等后端。
- 用真实接口测试 Anthropic 适配器，扩展双架构沙箱的常规测试范围。

## 参与贡献

欢迎任何规模的贡献：问题报告、提问、文档修正和代码。

- **有一个希望 Agent 长期完成的任务？** 在 Issues 中分享。真实的使用场景会影响设计。
- **要改变行为？** 从相应的提案开始。代码要忠实反映文档；接口变化时，在同一个 PR 中更新引用它的示例和用例。
- **提交 PR 前**，运行与 CI 相同的检查：

  ```sh
  cargo fmt --all --check
  cargo clippy --all-targets --locked -- -D warnings
  cargo test --locked
  ```

- **文档**遵循[文档贡献指南](docs/CONTRIBUTING.md)的约定。只用合成数据：不要粘贴真实终端会话、私有路径、用户标识或密钥。

## 许可证

Agent OS 以 [GNU Affero General Public License v3.0](LICENSE) 授权。

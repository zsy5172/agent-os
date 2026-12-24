# Agent OS

**给每个 AI Agent 一台可以长期使用的 Linux 电脑。**

[English](README.md) · 简体中文

Agent OS 是一个安装在已有 Linux 服务器上的 Rust 服务。它在同一台服务器上运行多个独立的 Agent，每个 Agent 都有一台属于自己的沙箱 Linux 电脑：终端、文件、消息收件箱和自己的工作习惯。你用自然语言交代任务，它用 Bash 操作自己的电脑完成。

> **状态：早期、实验性。** 设计已完整成文，核心部分已实现：[管理端后端](docs/implementation/admin-backend.md)、[Runtime](docs/implementation/runtime.md)（gVisor `runsc` 驱动、沙箱内的 daemon 与 bridge、原生模型循环）、支持 SQLite 和 PostgreSQL 的[存储层](docs/implementation/storage.md)，[管理 Agent 与实例间消息](docs/implementation/main-agent.md)、[Codex 后端](docs/implementation/agent-backends.md)、[发行包](docs/implementation/release.md)、[实例备份与恢复](docs/implementation/backup.md)以及[管理页面](docs/implementation/admin-frontend.md)。目前还没有发布过版本，接口仍可能变化。欢迎反馈和参与。

## 为什么需要 Agent OS？

大多数 Agent 每次都从零开始。Agent OS 给它们一台能留住成果的电脑。

假设你说：“每天早上帮我汇总昨天的订单。如果有重复记录，单独列出来。”

- **第一天**，Agent 检查文件格式，写一个小程序，用几份样本核对结果，再把程序和测试保存在 `/workspace`。
- **第二天**，它只需运行已有程序。
- **数据源更换列名时**，它补一个测试，再修好读取逻辑。

任务在后台运行时，你依然可以发消息追问进度。没有新事件时，Agent 只是等待，不调用模型。

## 功能

- **每个 Agent 一台电脑。** 每个 Agent 运行在独立的 gVisor 沙箱里，在沙箱内拥有 root，有自己的 `/workspace`、后台作业和提醒。
- **纯 Bash 协议。** 模型的回答就是脚本。新消息像一封终端来信，独立于正在执行的程序，Agent 用 `agent reply` 回复。
- **一台服务器运行多个 Agent。** 管理员通过管理端接口添加实例，为每个实例选择模型、编辑系统提示词、分配资源和绑定消息入口。停止其中一个不会影响其他实例。
- **Agent 之间可以协作。** 联网的 Agent 像局域网里的电脑一样互访（一台提供数据清洗服务，另一台用 `curl` 调用），也可以用 `agent send` 直接互发消息。
- **安全重置。** `agent reset` 从干净的基础系统重建本机。正在运行的程序会退出，`/workspace` 中的文件、消息、会话记录和记忆会留下。
- **长期记忆。** 你纠正过的做法和交代的偏好记在工作区的记忆文件（`AGENTS.md`、`MEMORY.md`）里，上下文压缩或系统重置后仍然有效。管理员可以查看和修改。
- **Agent 也能管理 Agent。** 给某个实例开启管理权，它就能用 `agent admin` 新建、配置和照看其他实例。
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
 │   └─ runsc 驱动                                │
 │        │                                       │
 │   ┌────┴───────────┐   ┌────────────────┐      │
 │   │ gVisor 沙箱    │   │ gVisor 沙箱    │ ...  │
 │   │  agent daemon  │   │  agent daemon  │      │
 │   │  bash、apt …   │   │  bash、apt …   │      │
 │   │  /workspace    │   │  /workspace    │      │
 │   └────────────────┘   └────────────────┘      │
 └────────────────────────────────────────────────┘
```

宿主服务以 Systrap 平台直接调用 gVisor 的 `runsc`，**无需 KVM**。每个 Debian 13 沙箱由 systemd 启动。用 `systemctl` 管理服务，`journalctl` 查看日志。运行过久或被来信打断的脚本会转到后台，用 `agent job` 查看。实例内的 `agent.service` 运行 `agent daemon`，经 bridge 与宿主通信。它不会被单独重启：daemon 退出时实例关机，宿主开始新一代。依赖内核模块或特殊设备的软件可能无法运行。已验证的范围见 [gVisor 验证记录](docs/implementation/gvisor-systrap.md)。

## 快速开始

> 目前还没有发布过版本。下面的步骤从源码构建，用于开发和试用。自己生成安装包见[生成发行包](#生成发行包)。

### 环境要求

- x86_64 或 ARM64 Linux
- 通过 `rustup` 安装的 Rust（会自动使用 `rust-toolchain.toml` 中固定的版本）
- 运行真实沙箱还需要：root、[gVisor](https://gvisor.dev) `runsc` 和用于联网的 CNI 插件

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

### 运行真实沙箱

把 `[runtime] driver` 改为 `"runsc"`，再构建沙箱需要的文件：

```sh
rustup target add "$(uname -m)-unknown-linux-musl"
scripts/build-tools.sh target/tools   # musl-tools, bash-static
sudo install -D -m 0755 -t /opt/agent-os/bin target/tools/bin/agent target/tools/bin/bash
sudo scripts/build-rootfs.sh    # Debian 13 基础系统 → /var/lib/agent-os/images（需要 mmdebstrap、debian-archive-keyring、zstd）
```

然后至少添加一个 `[[model_connections]]`。详见 [Runtime 实现记录](docs/implementation/runtime.md)。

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
| `[runtime]` | 数据目录、驱动（`sim` 或 `runsc`）、基础系统、超时、沙箱网络 |
| `[[model_connections]]` | 模型接口（`openai` 或 `anthropic` 风格）、模型、上下文与输出上限、密钥的环境变量或文件 |
| `[database]` | 存储后端，见下文 |
| `[admin]` | 监听地址、TLS 模式、用户名、Argon2id 密码哈希、会话时长 |

**数据库。** 不写 `[database]` 时使用数据目录中的 SQLite（`<data_dir>/agent-os.db`），无需额外设置。使用远端 PostgreSQL 时写 `url = "postgres://user@host:5432/db"`，密码通过 `password_env` 或 `password_file` 提供，不写进地址。CI 会对两种后端各跑一遍全部测试。见[存储层实现](docs/implementation/storage.md)。

## 文档

Agent OS 以文档驱动开发：设计写成提案，已实现的行为另行记录提交、测试和限制。

- [了解 Agent OS](docs/README.md)：管理员和 Agent 分别看到什么、Agent 之间的协作、重启与重置的区别
- [提案索引](docs/proposals/README.md)：完整设计，从 Bash 协议到沙箱、记忆、管理端和第三方 Agent 后端
- 实现记录：[管理端后端](docs/implementation/admin-backend.md) · [Runtime](docs/implementation/runtime.md) · [存储](docs/implementation/storage.md) · [管理 Agent 与实例间消息](docs/implementation/main-agent.md) · [Codex 后端](docs/implementation/agent-backends.md) · [发行包与安装](docs/implementation/release.md) · [备份与恢复](docs/implementation/backup.md) · [确定性回放](docs/implementation/replay.md) · [管理端前端](docs/implementation/admin-frontend.md) · [gVisor 验证记录](docs/implementation/gvisor-systrap.md)

## 发布与验证

[GitHub Releases](https://github.com/zsy5172/agent-os/releases) 提供两种架构的 Linux 发行包、Debian 13 基础系统及 SHA256SUMS。使用 Codex 时，CLI 和 code-mode 辅助程序留在宿主。每台执行主机安装时传入 `--codex-exec-server /path/to/codex-exec-server`，各组件版本须一致。

在 1 GiB ARM64 香橙派上，Main 与两个 Arch Linux ARM 本地沙箱同时运行。Codex 0.178.0 执行对账脚本，gpt-6.1-terra 独立复核。共享工具快照从 371 MiB 降至 81.5 MiB，全部停机并重启服务后仍可复用。详见[测试条件与限制](docs/implementation/arm64-validation.md)。

## 路线图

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

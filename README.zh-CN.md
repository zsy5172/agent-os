# Agent OS

**只跟一个 Agent 说话，它替你用好你所有的机器，和插在上面的设备。**

[English](README.md) · 简体中文

Agent OS 是一个装在你自己 Linux 机器上的 Rust 服务。云服务器、家里的主机、办公室的开发板都可以加进来。你把事情告诉总管，它选机器、启用设备、新建 Agent、把活派下去，做完向你汇报。每个 Agent 都有一台自己的电脑（虚拟机或容器），一台出了问题，其他的照常工作。

## 一个例子

你有一台服务器，还有一块 1 GB 内存的开发板，上面插着麦克风。你给总管写一封信：

> 帮我弄两件事。一，办公室里一有比较大的响动就记一笔时间和响度，不要存录音，一直跑着，我想知道的时候会来问你。二，算一下 1000 亿以内有多少对孪生素数，算完告诉我数目就行，算完那台就可以收掉了。

信里没有提机器、设备和 Agent，这些由总管决定：

```text
                         你
                         │  写信、收回复
                      ┌──┴───┐
                      │ 总管 │  选机器、启用设备、派活、核对
                      └──┬───┘
           ┌─────────────┴─────────────┐
 ┌─────────┴──────────┐      ┌─────────┴──────────┐
 │ 开发板（ARM64）    │      │ 服务器（x86_64）   │
 │                    │      │                    │
 │ 监测响动的 Agent   │      │ 负责计算的 Agent   │
 │ /dev/aos/office-mic│      │ 虚拟机             │
 └────────────────────┘      └────────────────────┘
```

- 它找到插在开发板上的麦克风，自己启用，在那台机器上新建一个 Agent 负责监测；在服务器上另建一个负责计算。40 秒内两件事都派了出去。
- 算到一半，我们强行结束了计算那台虚拟机。约 6 秒后它自动恢复，重新算完，监测的 Agent 和总管没有受影响。
- 8 分半钟后，总管回复：“孪生素数对共有 224,376,048 对，两种筛法结果一致；计算实例已收起。办公室响动监测仍在运行，且只记录时间戳和响度、不保存录音。”
- 之后随时可以问“刚才最响的那次是几点？”，或者说“再灵敏一点，降 5 dB”，由总管去找那个 Agent。
- 总管自己的虚拟机也被我们强行结束过，约 6 秒恢复后，它接着回答，之前交代的事都还记得。

以上都在真实机器上跑过，模型是 gpt-6-luna。响动用音箱放的提示音代替，两台机器在同一个局域网里。经过和限制见[验证记录](docs/implementation/main-agent.md#端到端只跟总管说话2026-12-26)。

### 第二个例子：跟设备说话

开发板上除了麦克风，还有音箱和一盏灯，Agent 在另一台服务器的虚拟机里。你写信说：“一直听麦克风，听懂我说的话，由你判断该做什么，再用音箱回答我。”它自己装好语音识别和合成，写好等待声音的程序。之后你就可以对着开发板说话：

- 你说“天黑了，我看不清书上的字了”，灯亮了，它回答：“我帮你把灯打开了，现在应该能看清书上的字。”
- 你说“以后睡觉前我说晚安，你就把灯关掉”，它记进自己的记忆。之后你只说“晚安”，灯就灭了。
- 没人说话时，它一直等着，不调用模型。

这里没有用 Agent OS 的语音通话功能，也没有控制灯的代码，这些都是 Agent 在自己的电脑上做出来的，前后一共 7 封信。灯用的是开发板自带的 LED，说话的声音是合成的，见[验证记录](docs/implementation/hardware.md#端到端用另一台机器的麦克风音箱和灯)。

## 为什么需要 Agent OS？

- **你只说要什么。** 机器有几台、设备插在哪、活该给谁，都由总管去管。想看细节时，每个 Agent 的会话、脚本和输出都在管理页里。
- **机器在哪里都一样。** 设备留在插着它的机器上，用它的 Agent 可以在另一台。对 Agent 来说，它们就是 `/dev/aos/` 下的普通设备，用现成的 Linux 工具操作，不需要为每种设备写插件。
- **一个坏了，不牵连其他。** 每个 Agent 有自己的虚拟机或容器，程序崩溃、系统装坏都只在它自己那里。电脑意外退出会自动恢复，系统装坏了可以重置。
- **电脑是长期的，也是你的。** 装过的软件、写过的程序、你纠正过的做法都会留下来。一切运行在你自己的机器上，用你选的模型接口。

## 功能

**总管**

- **管机器和 Agent。** 用 `agent admin` 查看各台机器的资源和延迟，新建、配置、启停和归档其他 Agent，查看它们的会话和作业。
- **管设备。** 新设备插上后，它自己扫描、启用并授权，再告诉你一声。宿主自己正在用的设备不能启用。
- **派活和汇报。** Agent 之间用 `agent send` 传话，对方停机也能收到。每个操作都有审计记录，配置可以恢复到旧版本。
- **不是必须的。** 不开启管理权，也可以在管理页自己新建 Agent、直接给它们写信。

**每个 Agent 的电脑**

- **一人一台。** 有 KVM 的机器上是虚拟机（Cloud Hypervisor），没有时是容器（runc 加用户命名空间）。里面有 root、自己的 `/workspace`、后台作业和提醒。
- **用 Bash 做事。** Chat Completions 和 Responses 默认用一个 `bash` 工具运行脚本。模型直接写出的最终答案会回给用户或派发任务的 Agent。要回复指定来信，可用 `agent reply`。
- **长期记忆。** 偏好和纠正记在工作区的 `AGENTS.md` 和 `MEMORY.md` 里，上下文压缩或系统重置后仍然有效，你可以查看和修改。
- **不怕重启和重置。** 重启宿主服务不会停止正在运行的程序。`agent reset` 从干净的系统重建电脑，工作区、消息和记忆会留下。

**设备和机器**

- **USB 设备整台交给 Agent**：声卡、串口、通信模块、U 盘、网卡、键盘和扫码枪等，不按类型限制。
- **没有 USB 的也能接**：板载串口、I²C 传感器和 GPIO 引脚。
- **多台机器。** 其他 Linux 机器作为[执行节点](docs/implementation/nodes.md)加入，主动连回来，既能运行 Agent，也能只提供设备。不同机器上的 Agent 可以互相访问。

**入口和模型**

- **即时消息和语音通话。** 绑定飞书或企业微信机器人，在管理页直接呼叫 Agent，或者对着接在任一台机器上的麦克风喊一声唤醒词，跟它说话（[说明](docs/implementation/live.md#从设备上通话)）。
- **Agent 做的网页，点开就能看。** 它用一条命令申请网址，登录过管理页的浏览器就能打开，不管它在哪台机器上（[说明](docs/implementation/pages.md)）。
- **自选模型。** OpenAI 或 Anthropic 风格的接口都可以，密钥来自环境变量或文件。
- **省着用。** 没有事情发生时不调用模型。对话只在末尾追加，压缩上下文也沿用同一个前缀，提供方的提示词缓存能一直命中（[实测](docs/implementation/runtime.md#提示词缓存与压缩2026-12-26)为 80% 至 97%）。

## 目前的状态

**早期、实验性，接口仍可能变化。** 上面说的功能都在 [v0.4.1](https://github.com/zsy5172/agent-os/releases/tag/v0.4.1) 里。

- **在真实环境里测过**：只给总管写信，由它选机器、启用设备、派活和汇报；x86_64 机器上的虚拟机和容器；用真实 Codex 账号运行的 Agent；在浏览器里打开两台机器上的 Agent 做的网页；从 ARM64 开发板把 USB 声卡、通信模块（含它的网卡）、USB 转串口、U 盘、I²C 和 GPIO 交给另一台机器上的 Agent。
- **只在模拟设备上测过**：键盘、无线网卡。板载串口只接过芯片内部的回环，没有接外面的设备。
- **做好了，还没有接真实的服务试过**：飞书和企业微信机器人、GPT-Live 语音通话（包括麦克风唤醒）、Claude 官方接口、手机推送。
- **还没有测过**：跨公网传递设备、摄像头、ARM64 上的虚拟机、长时间运行。

每一部分的测试和限制都写在[实现记录](#文档)里。欢迎反馈和参与。

## 工作原理

```text
             Linux 宿主（x86_64 / ARM64）
 ┌────────────────────────────────────────────────┐
 │  agent-os（一个 Rust 服务）                    │
 │   ├─ 管理端接口（HTTPS :7700，密码登录）       │
 │   ├─ 模型循环  ──► 你的模型接口                │
 │   ├─ 存储      （SQLite 或 PostgreSQL）        │
 │   ├─ 硬件      （节点之间走 USB/IP）           │
 │   └─ 启动器    （虚拟机 · 容器）               │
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

每个节点上报自己支持的运行方式，新建实例默认用其中的第一项：**KVM 虚拟机**（Cloud Hypervisor，独立内核，隔离最强，每个约 150 MiB 起），没有 KVM 时用 **runc 容器**（与宿主共用内核，用户命名空间把里面的 root 映射成外面的普通编号，每个约 30 MiB 起）。切换运行方式要重建系统，工作区和会话保留。见[运行方式实现记录](docs/implementation/isolation.md)。

每个 Debian 13 系统由 systemd 启动。用 `systemctl` 管理服务，`journalctl` 查看日志。运行过久或被来信打断的脚本会转到后台，用 `agent job` 查看，结束时会叫醒 Agent。等声音、按键或传感器的变化也用这个办法，没有动静时不调用模型。实例内的 `agent.service` 运行 `agent daemon`，经 bridge 与宿主通信（虚拟机里走 vsock）。它不会被单独重启：daemon 退出时实例关机，宿主开始新一代。

硬件留在插着它的机器上。硬件所在的节点经加密的节点连接用 USB/IP 导出，实例所在的节点挂入：虚拟机由它自己的内核接管，容器里只放进授权的设备文件和网卡。板载串口、I²C 地址和 GPIO 引脚由节点模拟成 USB 适配器。见[硬件实现记录](docs/implementation/hardware.md)。

## 快速开始

### 环境要求

- x86_64 或 ARM64 Linux，有 systemd 和 root
- 用于联网的 CNI 插件（Debian 的 `containernetworking-plugins`）和 iptables，以及以下两者之一
  - **虚拟机**：可读写的 `/dev/kvm`（ARM64 须是 GICv3）、cgroup v2、`mkfs.ext4`
  - **容器**：`runc`、用户命名空间、cgroup v2（或带 v2 层的混合挂载），内核支持映射挂载
- 使用硬件：相关节点上有 `usbip-host` 和 `vhci-hcd` 内核模块

### 安装

```sh
v=v0.4.1; arch=$(uname -m)
for f in agent-os-$v-$arch.tar.gz rootfs-debian-13-$arch.tar.zst vm-$arch.tar.zst SHA256SUMS; do
  curl -fLO https://github.com/zsy5172/agent-os/releases/download/$v/$f
done
sha256sum --ignore-missing -c SHA256SUMS
tar -xzf agent-os-$v-$arch.tar.gz
sudo agent-os-$v-$arch/install.sh --rootfs rootfs-debian-13-$arch.tar.zst --rootfs-name debian-13 --vm vm-$arch.tar.zst
agent-os admin hash-password        # 把输出的哈希填进 [admin] password_hash
sudoedit /etc/agent-os/agent-os.toml
sudo systemctl enable --now agent-os
```

配置里要改三处：`[runtime] driver = "real"`（运行真实实例，按节点选用虚拟机或容器）、密码哈希、至少一个 `[[model_connections]]`（密钥写进 0600 的文件，用 `api_key_file` 指过去）。没有 KVM 的机器不需要虚拟机文件，去掉 `--vm`。

打开 `https://<这台机器>:7700`，证书是自签名的，`sudo agent-os admin tls-fingerprint` 显示指纹。新建一个实例，在它的设置里开启“管理权”，它就是总管，之后直接给它写信。其他机器在节点页邀请加入。

### 从源码构建

需要通过 `rustup` 安装的 Rust，会自动使用 `rust-toolchain.toml` 中固定的版本。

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

### 用自己构建的文件运行真实实例

把 `[runtime] driver` 改为 `"real"`，再构建实例需要的文件：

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
scripts/package.sh v0.4.1          # dist/agent-os-v0.4.1-<架构>.tar.gz（需要 musl-tools、bash-static）
scripts/check-package.sh dist/agent-os-v0.4.1-$(uname -m).tar.gz
tar -xzf dist/agent-os-v0.4.1-$(uname -m).tar.gz && cd agent-os-v0.4.1-$(uname -m)
sudo ./install.sh                  # 宿主服务、/opt/agent-os 工具目录、缺少时新建配置、systemd unit
sudo systemctl enable --now agent-os
```

更新时运行新包的 `install.sh`，再 `systemctl restart agent-os`。运行中的实例不停，服务启动后接回；实例停启后换用新工具。详见[发行包实现记录](docs/implementation/release.md)。

备份实例时先在管理页停止它，再运行 `agent-os backup --instance <ID> --out inst.tar.zst`；用 `agent-os restore --instance <ID> --from inst.tar.zst` 恢复。符号链接只归档链接文本，不跟随；其中的挂载点跳过。数据库另行备份（SQLite 文件或 `pg_dump`）。详见[备份与恢复实现记录](docs/implementation/backup.md)。

## 配置

所有配置在一个 TOML 文件里，默认是 `/etc/agent-os/agent-os.toml`。从 [`configs/agent-os.example.toml`](configs/agent-os.example.toml) 开始，其中逐项说明了每个字段。

| 配置节 | 作用 |
| --- | --- |
| `[runtime]` | 数据目录、驱动（`sim` 或 `real`）、允许的运行方式（`isolation`）、基础系统、超时、实例网络 |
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
- 实现记录：[管理端后端](docs/implementation/admin-backend.md) · [Runtime](docs/implementation/runtime.md) · [运行方式](docs/implementation/isolation.md) · [执行节点](docs/implementation/nodes.md) · [硬件](docs/implementation/hardware.md) · [即时消息入口](docs/implementation/im-entry.md) · [存储](docs/implementation/storage.md) · [管理 Agent 与实例间消息](docs/implementation/main-agent.md) · [Codex 后端](docs/implementation/agent-backends.md) · [发行包与安装](docs/implementation/release.md) · [备份与恢复](docs/implementation/backup.md) · [确定性回放](docs/implementation/replay.md) · [管理端前端](docs/implementation/admin-frontend.md)

## 发布与验证

[GitHub Releases](https://github.com/zsy5172/agent-os/releases) 提供两种架构的 Linux 发行包、Debian 13 基础系统、虚拟机文件及 SHA256SUMS。使用 Codex 时，CLI 和 code-mode 辅助程序留在宿主。每台执行主机安装时传入 `--codex-exec-server /path/to/codex-exec-server`，各组件版本须一致。

## 路线图

- 在不同网络的机器之间测试设备传递。
- 用真实的摄像头和接在板载串口上的设备补完设备传递的测试。
- 在 ARM64 的 KVM 机器上启动虚拟机。
- 验证 Codex 官方 API 密钥登录和真实限流，继续调研 Claude Code 等后端。
- 用真实接口测试 Anthropic 适配器，扩展双架构沙箱的常规测试范围。

## 参与贡献

欢迎任何规模的贡献：问题报告、提问、文档修正和代码。

- **有一个希望 Agent 长期完成的任务？** 在 Issues 中分享。真实的使用场景会影响设计。
- **要改变行为？** 从相应的提案开始。代码要忠实反映文档；接口变化时，在同一个 PR 中更新引用它的示例和用例。
- **PR 提到 `dev` 分支。** `main` 是最新的正式版，新功能先进 `dev`。提交前运行与 CI 相同的检查：

  ```sh
  cargo fmt --all --check
  cargo clippy --all-targets --locked -- -D warnings
  cargo test --locked
  ```

- **文档**遵循[文档贡献指南](docs/CONTRIBUTING.md)的约定。只用合成数据：不要粘贴真实终端会话、私有路径、用户标识或密钥。

## 许可证

Agent OS 以 [GNU Affero General Public License v3.0](LICENSE) 授权。

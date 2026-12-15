# Agent OS

**给每个 AI Agent 一台可以长期使用的 Linux 电脑。**

把 Agent OS 安装在已有的 Linux 服务器上，就能为不同任务配置各自的 Agent。每个 Agent 都有自己的终端、文件、消息和工作习惯。你用自然语言交代任务，它用 Bash 操作自己的电脑。

> 项目处于设计和原型验证阶段。已有双架构隔离实验、[管理端后端](docs/implementation/admin-backend.md)和 [Runtime](docs/implementation/runtime.md)（gVisor runsc 驱动、init、bridge、原生模型循环），尚无可安装的软件包和管理页面。

## 一台会积累工具的电脑

假设你说，“每天早上帮我汇总昨天的订单。如果有重复记录，单独列出来。”

第一天，Agent 可以检查文件格式，写一个小程序，用几份样本核对结果，再把程序和测试保存在 `/workspace`。第二天，它只需运行已有程序。数据源更换列名时，它可以补一个测试，再修好读取逻辑。

任务在后台运行时，你依然可以发消息追问进度。没有新事件时，Agent 可以等待，已有程序继续工作。

## 在一台服务器上运行多个 Agent

管理员在网页上添加实例，为每个实例选择模型、编辑系统提示词、分配资源和绑定消息入口。每个 Agent 都有自己的工作区和软件环境。联网的 Agent 可以像局域网里的电脑一样协作。例如，开发 Agent 可以提供一个数据清洗服务，日报 Agent 通过 HTTP 调用它，把结果存进自己的工作区。

Agent 拥有自己环境内的 root 权限。遇到难以修复的依赖冲突时，它可以运行 `agent reset`，从干净的系统环境继续工作。保存在 `/workspace` 的文件、消息和会话记录会留下。重置会终止正在运行的程序，无法恢复已经删除的文件或撤销外部操作。

## 运行环境

目标平台为 x86_64 和 ARM64 Linux。一个 Rust 服务直接调用 gVisor 的 `runsc`，为每个 Agent 启动独立的 Linux 环境。使用 Systrap，无需 KVM。依赖内核模块或特殊设备的软件可能无法运行。

[验证记录](docs/implementation/gvisor-systrap.md)包含一个 Rust 进程同时管理两个实例、单独重建其中一个并保留工作区的测试结果。欢迎从[项目文档](docs/README.md)了解使用方式，或在 Issues 中分享一个你希望 Agent 长期完成的任务。

## 许可证

[GNU Affero General Public License v3.0](LICENSE)

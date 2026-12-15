---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 06 · 最低系统要求与工作镜像

## 安装在现有 Linux 上

| 项目 | 首版要求 |
| --- | --- |
| 主机 | 原生 x86_64 或 ARM64 Linux，采用 [gVisor 要求](https://gvisor.dev/docs/user_guide/install/) 的 Linux 5.9 及以上内核，同时满足所选 Docker 和 runsc 版本要求 |
| 容器 | 本机 Docker Engine，已注册并验证使用 [Systrap](https://gvisor.dev/docs/architecture_guide/platforms/) 的 runsc。无需 KVM |
| 资源 | cgroup v2，可实施 CPU、内存和进程数限制。数据目录和每实例卷有足够空间 |
| 应用 | 一个 Rust 服务，内含管理页和 SQLite 支持。可通过发行版服务管理器启动 |
| 连接 | 本机 Docker API 与选定的模型、消息服务可达。离线测试可使用固定响应和本机消息入口 |

首次启动使用合成数据检查 Docker 连接、runtime 注册、测试容器的实际执行后端、工作卷读写和 Exec 双向流。报告每项结果与版本。失败时管理页保留诊断，不改写管理员的 Docker 配置，不改用普通容器执行模型脚本。最低兼容条件与实际测试过的版本分别列出。

## 一份可重复构建的工作镜像

从 Debian 13 用户空间开始，包含 Bash、包管理器、证书、Git、Python、轻量 init 和 `agent`。普通镜像只需维持 PID 1 和回收子进程，无需启动 systemd 或 dockerd。Docker 负责根目录写层。每个实例独占一个由宿主创建的持久卷，映射为 `/workspace`。从镜像构建阶段排除部署配置、登录信息和用户文件。

- 普通停启沿用同一容器和写层。重置时从管理员选定的镜像重新创建容器，接回原卷。卷缺失时停止并报告，禁止自动创建空卷冒充恢复。
- 使用容器 ID 与本次启动时间区分启动和重连。每次容器启动后，在环境内查找可执行的 `/workspace/.agent/boot`。存在时在工作区运行一次，记录输出与退出码，超时转后台。启动脚本失败仍提供终端，连续失败可由管理员跳过启动脚本。Runtime 仅重连现有容器时不重复执行。
- 运行中安装的程序可以自由使用。长期依赖用锁文件或启动脚本描述。管理员可以备份卷和数据库，重置本身不提供备份。

## 可选的 Docker 工作镜像

需要容器开发的实例可由管理员选用单独验证的 systemd 与 dockerd 镜像。内层 daemon 只管理本机容器，不能新建 Agent 实例。不可向实例挂入宿主 Docker socket。普通镜像不继承嵌套 Docker 所需的额外权限。未通过兼容性测试时仅提供普通镜像。

[实验记录](../implementation/gvisor-systrap.md)列出已测试的组合和失败样本。内层容器网络、端口映射、Compose 及持久卷需要分别验证。工作镜像的选择和重建时机见 [14](14-sandboxes.md)。

---

[上一篇](05-root-and-gateway.md) · [提案索引](README.md) · [下一篇](08-self-improvement.md)

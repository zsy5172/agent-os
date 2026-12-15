---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 06 · 最低系统要求与基础系统归档

## 安装在现有 Linux 上

| 项目 | 首版要求 |
| --- | --- |
| 主机 | x86_64 或 ARM64 Linux，满足 [gVisor 的安装要求](https://gvisor.dev/docs/user_guide/install/)（Linux 5.9 及以上）和所选版本的运行条件 |
| 运行环境 | 本机安装 `runsc` 及同版本配套文件，使用 [Systrap](https://gvisor.dev/docs/architecture_guide/platforms/)，无需 KVM |
| 资源 | cgroup v2，可为实例设置 CPU、内存和进程上限。磁盘可容纳每个实例的独立系统目录和工作区 |
| 应用 | 一个 Rust 服务，包含管理页和 SQLite 支持。模型和消息由宿主连接 |
| 网络 | 沙箱需要联网时才配置专属网络。离线测试可使用固定模型响应和本机消息入口 |

启动前以一次性目录测试 runsc、工作区读写、脚本执行和 CLI 双向流。报告版本和失败环节。检查未通过时保留管理页，禁止把脚本转到宿主执行。

## 一个基础系统，两类目录

每个架构发布一份 Debian 13 根文件系统归档，包含轻量 init、Bash、包管理器、证书、Git、Python 和 `agent`。宿主根据固定模板生成 OCI bundle。只从已安装的可信归档初始化新的系统目录，不提供任意镜像导入。

| 目录 | 创建与保留 |
| --- | --- |
| 实例系统目录 | 首次启动时解包为私有可写 rootfs。普通停启复用，重置时从归档生成全新目录 |
| 实例工作区 | 首次创建时单独分配，绑定到 `/workspace`。停启和重置都保留。身份不符或目录缺失时停止并报告 |

两者是互相独立的宿主目录，不能将工作区放在会被清理的 rootfs 之下。首版用独立副本换取简单的停启语义，磁盘占用随实例数量增加。拟用 `--overlay2=none` 直接写入副本，避免将安装的软件留在随进程消失的临时层。启动前核对目录归属和写权限。持久化 SQLite 和工作区需另行备份。

每次新启动时，若 `/workspace/.agent/boot` 存在且可执行，就在实例内运行一次。记录输出与退出码，超时转后台。失败时仍可操作终端。只重连运行中的实例时跳过该脚本。管理员可暂时跳过故障启动项。

## 联网和资源

离线实例使用 `--network=none`。联网实例由宿主准备独立的网络命名空间、接口和路由，可复用[现有 CNI 插件](https://gvisor.dev/docs/tutorials/cni/)。将网络命名空间写入 OCI 配置，使用 `--network=sandbox`，按 [05](05-root-and-gateway.md) 验证访问边界。停止后清理该代网络。配置失败时不借用宿主网络。

每代实例独立设置 cgroup，核对限制和所属进程。早期[实验](../implementation/gvisor-systrap.md)使用只读根、关闭网络并跳过 cgroup。完整的可写系统、网络和限额仍需实测。

---

[上一篇](05-root-and-gateway.md) · [提案索引](README.md) · [下一篇](08-self-improvement.md)

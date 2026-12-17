---
doc_status: reference
doc_owner: agent-os
status_reviewed: 2026-12-17
---

# gVisor Systrap 验证记录

## Runtime 直接启动 systemd

2026-12-17 在 x86_64 和 ARM64 上用项目的 Rust Runtime 直接启动 Debian 13。OCI 入口为 `/sbin/init`，runsc 使用 Systrap 和实例内的 cgroup v2，无需 Docker 或 KVM。沿用原有 14 项 capability。为 `/run/lock` 提供私有 tmpfs，屏蔽 `systemd-sysctl.service` 后，启动检查未发现失败单元。

[直接启动探针](https://github.com/zsy5172/agent-os/actions/runs/49968167880) · [调试构建](https://github.com/zsy5172/agent-os/actions/runs/49969459446) · [静态工具和恢复测试](runtime.md#systemd-版验收)

## 早期独立实验

2026-12-15 在 Linux 测试环境运行独立探针。目标是验证一个进程能否管理多个沙箱，以及沙箱内的 Docker 能否真正构建和运行子容器。测试程序与工作流保留在独立实验分支，以下链接固定到对应提交。第一项验证直接调用 runsc 的方式。后两项仅记录独立兼容性实验。

## 单进程管理两个实例

[测试源码](https://github.com/zsy5172/agent-os/tree/da5c7fea1411f9d90725f28c4f8ba8c63a0bcd97/tests/gvisor) · [双架构四组结果](https://github.com/zsy5172/agent-os/actions/runs/49558608323)

- GitHub 托管的 Ubuntu 24.04 x86_64 和 ARM64 runner，Linux 7.0.0-1020-azure。另在 QEMU TCG 下的 x86_64 Debian 6.12.117 云内核上复现了双实例测试。均固定 runsc `release-20261207.4`、`--platform=systrap`，未使用 KVM。
- `prepare.py` 生成两个独立 OCI bundle。一个 Rust 进程直接调用 runsc 启动两个根容器，在两个线程分别执行 BusyBox sh。两边 UID 均为 0，只读根、独立 tmpfs 和工作区，未看到宿主的测试标记。
- 向同名路径写入不同内容并各自回读。销毁 A 时仍能访问 B。重新创建 A 后工作区内容保留，临时文件消失，B 的临时文件仍在。两种架构均通过。
- 最小探针为便于复现跳过宿主 cgroup 配置，网络关闭。它验证路径可见性与生命周期，未验证资源上限或抵御恶意代码的能力。

## 兼容性实验一 · systemd 和嵌套 Docker

在另一项测试中，runner 的 Docker 以 runsc 为运行时启动系统容器。容器内 PID 1 是 systemd，由它启动独立的 Docker daemon。未向容器挂载宿主 Docker socket。内外层运行时都关闭外网，制作外层镜像时需要联网。

| 沙箱用户空间 | systemd | 内层 Docker / runc | x86_64 | ARM64 |
| --- | --- | --- | --- | --- |
| Debian 13 | 257 | Docker CE 29.10.2 / 1.5.3 | [通过](https://github.com/zsy5172/agent-os/actions/runs/49558608323/job/152591831570) | [通过](https://github.com/zsy5172/agent-os/actions/runs/49558608323/job/152591831401) |
| Ubuntu 26.04 | 259 | Docker 29.1.3 / 1.4.0 | [通过](https://github.com/zsy5172/agent-os/actions/runs/49558608323/job/152591831524) | [通过](https://github.com/zsy5172/agent-os/actions/runs/49558608323/job/152591830864) |

内层从 scratch 复制静态 BusyBox，执行 Dockerfile 的 RUN，再运行子容器并检查输出。随后启动一个后台容器，验证暂停状态、恢复、exec 和删除。Debian 走 BuildKit，Ubuntu 走传统构建器。使用私有 cgroup 命名空间、沙箱内 cgroup v2、systemd 驱动、overlayfs 和可执行的临时存储。镜像与包来自测试当天的软件源，复测时需检查实际版本。

## 兼容性实验二 · 同时管理两个带 Docker 的环境

[组合测试源码](https://github.com/zsy5172/agent-os/blob/e8545bd4da3e8e409674fea514a7782f8ebfea80/tests/gvisor/pair.rs) · [工作流](https://github.com/zsy5172/agent-os/blob/e8545bd4da3e8e409674fea514a7782f8ebfea80/.github/workflows/gvisor-lab.yml) · [双架构结果](https://github.com/zsy5172/agent-os/actions/runs/49559085239)

一个 Rust 进程用两个线程并行启动 Debian 13 环境 `alpha` 与 `beta`。每个环境都有自己的 systemd、dockerd、临时存储和工作区。两种架构均通过下列检查。

1. 两边分别执行上述离线构建和运行测试，各自启动名为 `shared` 的子容器，分别把本环境的名字写到同一路径 `/out/marker`，对应各自的 `/workspace/marker`。两个子容器各自读回预期值。
2. 记录 `beta` 的子容器 ID，销毁并重建 `alpha`。新 `alpha` 的 `/tmp` 标记消失，Docker 容器清单为空，工作区仍读到 `alpha`。
3. `beta` 的子容器 ID 保持不变，再次执行 `docker exec` 仍读到 `beta`。未测量重建期间的请求延迟或连续可用性。

组合测试通过外层 Docker 调用 runsc，并为系统容器配置了额外的 capabilities、可写的私有 cgroup 和 `seccomp=unconfined`。这些设置仅用于一次性兼容性实验。产品模板的默认能力集见 [05](../proposals/05-root-and-gateway.md)，单独安装 Docker 软件包未必能够复现实验结果。

## 重现与失败样本

如只复现主线探针，准备对应架构的 runsc、Rust、Python 和静态 BusyBox，按工作流的准备与双实例步骤运行，跳过嵌套测试。完整兼容性实验在一次性 runner 上按[固定的工作流](https://github.com/zsy5172/agent-os/blob/da5c7fea1411f9d90725f28c4f8ba8c63a0bcd97/.github/workflows/gvisor-lab.yml)执行。它为测试注册临时 Docker runtime 并重启外层 Docker 服务，不应直接套用到已有业务的主机。runsc 按架构核对 SHA-512，辅助程序与可执行文件保持同一版本。

| 观察 | 对实现的影响 |
| --- | --- |
| 相对 bundle 路径曾重复解析，外层只报网络初始化断开 | 使用绝对路径，保留独立的 gofer 与 Sentry 启动诊断 |
| [工作区写入失败](https://github.com/zsy5172/agent-os/actions/runs/49556920559) | 创建时校验实际挂载权限，不能只检查沙箱内 UID |
| [Docker 26](https://github.com/zsy5172/agent-os/actions/runs/49557239937) 和 [Docker 28](https://github.com/zsy5172/agent-os/actions/runs/49557571646) 在所测组合中遇到 cgroup 程序查询错误 | 仅启动 daemon 或成功构建镜像不算验收通过。版本、驱动和挂载有多处差异，不能单独归因于 Docker 主版本 |
| [子容器入口执行被拒](https://github.com/zsy5172/agent-os/actions/runs/49557941002/job/152589474414) | 核对构建上下文中的文件模式、沙箱内 Docker 与 containerd 临时层的执行权限 |

## 与当前设计的关系

主线由宿主 Rust 服务直接调用 runsc。Docker 不作为宿主依赖，也不随系统归档交付。嵌套 Docker 的测试结果不构成产品支持承诺或发布条件。

主线探针使用 BusyBox sh 和只读根。可写根目录跨停启保留、完整 Bash 传输、通过 `runsc exec` 建立的长期 bridge、init 作业托管与断线续读、`agent reset`、资源限额和联网仍需单独验证。详见 [12](../proposals/12-implementation-plan.md) 和 [14](../proposals/14-sandboxes.md)。

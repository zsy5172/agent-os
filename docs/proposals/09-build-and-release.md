---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-27
---

# 09 · 常规构建、安装与更新

## 交付物

一个源码仓库，两个 Rust 二进制，每种架构一份基础系统归档。宿主发行包内含 `agent-os`、实例工具目录（`agent` 与静态 Bash）、静态管理页、示例配置和可选的 systemd unit。CI 用固定的软件包清单构建 Debian 根目录，把 `/usr/bin/agent` 设为指向 `/opt/agent-os/bin/agent` 的链接，保留文件权限和属主，打包为 `rootfs-<arch>.tar.zst`。归档不含 `agent` 本身。打包前移除构建凭据、缓存和机器身份。

[构建脚本](../../scripts/build-rootfs.sh) 安装 systemd 并启用实例内的 [agent.service](../../scripts/agent.service)。移除构建期的 `policy-rc.d`，软件包按 Debian 的默认策略管理服务。宿主上的 systemd 只管理宿主服务。

## GitHub Actions

| 触发 | 工作内容 |
| --- | --- |
| PR，以及 `main`、`dev` 和 `wip/**` 的提交 | 以只读权限执行格式检查、静态检查、单元测试、无模型回放和[文档检查](../CONTRIBUTING.md) |
| 涉及隔离与执行的变更 | 在一次性 Linux runner 上按架构启动真实的容器和虚拟机，验证工作区、真实 Bash、独立停启与重置 |
| 维护者发布版本标签 | 从同一提交构建 x86_64 和 ARM64 软件包、基础系统归档及摘要，核对测试结果后发布 |

只有发布作业取得发布权限。第三方 Action 固定到审核过的版本，使用锁文件构建。PR 检查不读取发布凭据、管理员配置或真实用户样本。

## 服务管理

管理员按 [06](06-system-images.md) 准备运行环境，安装发行包（见[发布与安装](../implementation/release.md)），使用操作系统的服务管理器启动。

```bash
systemctl enable --now agent-os
systemctl status agent-os
journalctl -u agent-os
```

同一个 `agent-os` 二进制也提供 [19](19-node-connection.md) 的 `node join` 和 `node serve`。加入只启用本机的 `agent-os-node.service`，不启用管理 Web。常规安装仍可先安装文件再由管理员决定启动方式。发行包不内置 VPN 客户端。

Main 和 Node 各自由机器所有者更新，先[协商节点协议](../implementation/nodes.md#协议版本)，再核对实例 IPC 和执行工具版本。不兼容时保留已有数据和进程，报告具体缺项，禁止绕过节点执行。

更新使用发行包的常规流程。管理员备份本地数据（使用远端 PostgreSQL 时同时备份该数据库），替换软件包并重启服务。启动时检查数据库格式，按 [03](03-rust-runtime.md) 与每个运行中的 daemon 协商 IPC 协议版本。协议兼容时恢复连接，继续读取作业结果。协议无交集时只暂停受影响实例的新派发，显示双方支持的范围，保留作业供管理员安排停启。实例停启时换用新工具目录并保留已安装的软件。

从直接运行 `agent init` 的原型迁移到 systemd 需要重建系统。先用旧版停用实例，备份数据库、工作区和系统目录。新版本不再执行 `/workspace/.agent/boot`，也没有 `agent job start`。把需要长期运行的程序改成 systemd unit，安装步骤保存在工作区，并从提示词中删去旧用法。更新宿主、工具和 Debian 归档后，重建实例系统并恢复服务。旧系统目录缺少 systemd 和 `agent.service`，仅替换二进制或重启无法完成迁移。

新归档供新建实例使用。既有实例继续使用已绑定的版本，管理员明确应用新版本并重建系统后才切换。仍被实例引用的归档应保留，供其自行重置。Runtime 不检查远端版本，不下载或替换自身。

---

[上一篇](08-self-improvement.md) · [提案索引](README.md) · [下一篇](12-implementation-plan.md)

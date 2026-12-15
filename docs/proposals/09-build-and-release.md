---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 09 · 常规构建、安装与更新

## 交付物

一个源码仓库，两个 Rust 二进制，每种架构一份基础系统归档。宿主发行包内含 `agent-os`、实例工具目录（`agent` 与静态 Bash）、静态管理页、示例配置和可选的 systemd unit。CI 用固定的软件包清单构建 Debian 根目录，把 `/usr/bin/agent` 设为指向 `/opt/agent-os/bin/agent` 的链接，保留文件权限和属主，打包为 `rootfs-<arch>.tar.zst`。归档不含 `agent` 本身。打包前移除构建凭据、缓存和机器身份。

## GitHub Actions

| 触发 | 工作内容 |
| --- | --- |
| PR 与主分支提交 | 以只读权限执行格式检查、静态检查、单元测试、无模型回放和文档检查 |
| 涉及隔离与执行的变更 | 在一次性 Linux runner 上按架构直接调用 runsc，验证工作区、真实 Bash、独立停启与重置 |
| 维护者发布版本标签 | 从同一提交构建 x86_64 和 ARM64 软件包、基础系统归档及摘要，核对测试结果后发布 |

只有发布作业取得发布权限。第三方 Action 固定到审核过的版本，使用锁文件构建。PR 检查不读取发布凭据、管理员配置或真实用户样本。

## 服务管理

管理员按 [06](06-system-images.md) 准备运行环境，安装发行包，使用操作系统的服务管理器启动。以下为拟议的 systemd 用法，当前仓库尚未发布该软件包。

```bash
systemctl enable --now agent-os
systemctl status agent-os
journalctl -u agent-os
```

更新遵循发行包的常规流程。管理员备份本地数据，替换软件包并重启服务，运行中的作业不受影响，见 [03](03-rust-runtime.md)。启动时检查数据库格式和运行中实例的 init 协议版本。运行中的实例继续使用启动时的工具目录，停启或重置后换用新版本，停启会保留已安装的软件。超出兼容范围时报告受影响的实例，由管理员安排停启，不擅自重置实例或替换工作区。

新归档供新建实例使用。既有实例继续使用已绑定的版本，管理员明确应用新版本并重建系统后才切换。仍被实例引用的归档应保留，供其自行重置。Runtime 不检查远端版本，不下载或替换自身。

---

[上一篇](08-self-improvement.md) · [提案索引](README.md) · [下一篇](12-implementation-plan.md)

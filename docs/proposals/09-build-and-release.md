---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 09 · 常规构建、安装与更新

## 交付物

一个源码仓库，两个 Rust 二进制，一份默认工作镜像。宿主发行包内含 `agent-os`、静态管理页、示例配置和可选的 systemd unit。`agent` 编入工作镜像。软件包版本与镜像摘要可独立选择。嵌套 Docker 镜像作为可选产物。

## GitHub Actions

| 触发 | 工作内容 |
| --- | --- |
| PR 与主分支提交 | 以只读权限执行格式检查、静态检查、单元测试、无模型回放和文档检查 |
| 涉及隔离与执行的变更 | 在一次性 Linux runner 上按架构验证 runsc、容器生命周期、真实 Bash 与工作区，选配镜像单独验收 |
| 维护者发布版本标签 | 从同一提交构建 x86_64 和 ARM64 软件包、工作镜像及摘要，核对测试结果后发布 |

只有发布作业取得发布权限。第三方 Action 固定到审核过的版本，使用锁文件构建。PR 检查不读取发布凭据、管理员配置或真实用户样本。

## 服务管理

管理员按 [06](06-system-images.md) 准备运行环境，安装发行包，使用操作系统的服务管理器启动。以下为拟议的 systemd 用法，当前仓库尚未发布该软件包。

```bash
systemctl enable --now agent-os
systemctl status agent-os
journalctl -u agent-os
```

更新遵循发行包的常规流程。管理员备份本地数据，替换软件包并重启服务。启动时检查数据库格式及现有容器 CLI 兼容性。遇到不兼容时报告受影响的实例和处理办法，不擅自销毁容器或重建卷。

管理员更改某实例的工作镜像后，明确执行重建才应用。普通服务重启保持现有容器。Runtime 不检查远端版本，不下载或替换自身。

---

[上一篇](08-self-improvement.md) · [提案索引](README.md) · [下一篇](12-implementation-plan.md)

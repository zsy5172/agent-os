---
doc_status: canonical
doc_owner: agent-os
status_reviewed: 2026-12-27
---

# Agent OS 提案索引

Agent OS 是安装在现有 Linux 上的 Rust 应用。管理员在同一服务中配置多个独立 Agent。每个 Agent 通过 Bash 使用自己的电脑，可以通过网络与其他电脑协作，必要时可重置本机。

## 使用体验和模型协议

- [00 · 完全自由的 Agent Shell 开放世界](00-open-world-shell.md)
- [01 · 纯 Bash 协议与模型适配](01-shell-protocol.md)
- [02 · 终端消息、等待与并发作业](02-terminal-events.md)
- [15 · 工作约定与长期记忆](15-memory.md)
- [26 · 同一段对话换着型号用](26-switching-models.md)
- [21 · GPT-Live 语音对话与任务委派](21-gpt-live.md) · [实现与验证](../implementation/live.md)
- [22 · 即时消息入口：飞书、企业微信与附件](22-im-entry.md) · [实现计划](../implementation/im-entry.md)
- [23 · 读取图片、音频等二进制文件](23-media-input.md)

## 应用与隔离

- [03 · 一个 Rust 服务管理多个独立实例](03-rust-runtime.md)
- [04 · 数据库、上下文与崩溃恢复](04-state-and-replay.md)
- [05 · 沙箱 root、管理权限与外部授权](05-root-and-gateway.md)
- [06 · 最低系统要求与基础系统归档](06-system-images.md)
- [14 · 宿主管理多个 Agent，每个 Agent 只有一台电脑](14-sandboxes.md)
- [16 · 管理端：登录、实例、会话、记忆与通知](16-admin-console.md)
- [17 · 管理 Agent 与实例间消息](17-main-agent.md)
- [18 · 一个 Main，多台执行节点](18-execution-nodes.md)
- [19 · 节点邀请与反向连接](19-node-connection.md)
- [20 · 跨节点的实例网络](20-instance-network.md) · [用浏览器打开实例的网页](../implementation/pages.md)
- [24 · 给实例接硬件，并在节点之间传递](24-hardware-devices.md)
- [25 · 实例的运行方式：KVM 虚拟机与容器](25-instance-isolation.md)

## 开发、验证与扩展

- [08 · 从失败记录到自我改进 PR](08-self-improvement.md) · [流程与用例](../implementation/self-improvement.md)
- [09 · 常规构建、安装与更新](09-build-and-release.md)
- [12 · 执行计划与验收用例](12-implementation-plan.md)
- [13 · 第三方 Agent 后端](13-agent-backends.md)

执行节点和跨节点 TCP 见 [nodes](../implementation/nodes.md)。在浏览器里打开实例的网页见 [pages](../implementation/pages.md)。管理端后端的实现记录见 [admin-backend](../implementation/admin-backend.md)，管理端前端见 [admin-frontend](../implementation/admin-frontend.md)，Runtime 的实现记录见 [runtime](../implementation/runtime.md)，数据库（SQLite 与 PostgreSQL）见 [storage](../implementation/storage.md)。Codex 后端（13）见 [agent-backends](../implementation/agent-backends.md)。发行包、安装与更新（09）见 [release](../implementation/release.md)。实例备份与恢复（05、A21）见 [backup](../implementation/backup.md)。确定性回放（04、A20）见 [replay](../implementation/replay.md)，记录的保留与清理见 [retention](../implementation/retention.md)。实例运行方式（25，容器与虚拟机）见 [isolation](../implementation/isolation.md)。硬件（24）见 [hardware](../implementation/hardware.md)。每个验收用例由哪些测试检查、哪些还要在真机或真实账号上看，见 [acceptance](../implementation/acceptance.md)。

编号保留历史空位。设计与已实现行为分开记录。

[返回文档入口](../README.md)

---
doc_status: canonical
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# Agent OS 提案索引

从 00 开始按编号阅读。消息交付看 02，落盘顺序看 04，更新切换看 11。开发顺序和验收矩阵见 12。接入第三方 Agent 看 13。一个 Runtime 管理多个环境看 14。

## 行为与交互

- [00 · 完全自由的 Agent Shell 开放世界](00-open-world-shell.md) — 自由的范围、可丢弃的系统与长期身份
- [01 · 纯 Bash 协议与模型适配](01-shell-protocol.md) — 一次响应如何成为脚本，错误怎样原样返回
- [02 · 终端消息、等待与并发作业](02-terminal-events.md) — 新消息如何唤醒模型且不串入前台程序

## 运行环境与恢复

- [03 · Rust 运行时与进程边界](03-rust-runtime.md) — Cargo 工作区、进程所有权和 IPC
- [04 · SQLite、上下文与崩溃恢复](04-state-and-replay.md) — 写入顺序、等待恢复与不可重放的操作
- [05 · 沙箱 root、宿主与外部授权](05-root-and-gateway.md) — 沙箱边界、维护权限、凭据隔离与外部授权
- [06 · 系统镜像、分区与工作区](06-system-images.md) — 组件制品、启动配对、分区与持久化
- [07 · 启动必经 Recovery 与分层恢复](07-recovery-and-boot.md) — 每次开机的决策与恢复失败的终点

## 从提案到运行中的版本

- [08 · 从失败记录到自我改进 PR](08-self-improvement.md) — 如何产生可独立复现的公开变更
- [09 · 单仓库构建与 GitHub Release](09-build-and-release.md) — 从 master 构建、试启动并发布正式制品
- [10 · 后台下载与重启时机](10-background-update.md) — 更新与正常任务并行的调度规则
- [11 · 版本切换、健康检查与回退](11-activation-and-rollback.md) — 断电之后如何选出最后一个可用组合

## 落地与扩展

- [12 · 执行计划与验收用例](12-implementation-plan.md) — 逐步提交范围、测试输入与通过条件
- [13 · 第三方 Agent 的三层接入](13-agent-backends.md) — 从调用 CLI、管理独立会话到接替主 Agent
- [14 · 一个 Runtime 管理多个 gVisor 环境](14-sandboxes.md) — 环境代次、CLI、工作区、接管和嵌套 Docker

独立测试及适用范围见 [gVisor 验证记录](../implementation/gvisor-systrap.md)。

## 如何讨论一项改动

先给出一段可复现的终端交互，再指出变更涉及的进程、持久化记录和失败路径。涉及升级时，写清新旧版本怎样互相读取状态。更改核心约定需明确更新受影响的提案和对应验收项。

[返回文档入口](../README.md)

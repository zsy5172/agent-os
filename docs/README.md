# Agent OS 文档

---
doc_status: canonical
doc_owner: agent-os
status_reviewed: 2026-12-15
---

Agent OS 让一个长期运行的语言模型通过 Bash 使用一台 Linux 设备。模型可以在设备内安装软件、编写程序、运行服务，向项目提出修改，并在重启后继续工作。

当前阶段是**设计提案**。这里定义期望行为、取舍和验收方法。命令、路径、镜像与测试用例均为拟议接口，尚未交付可安装的系统。

## 从哪里读起

| 我关心的问题 | 入口 |
| --- | --- |
| 为什么只有一个 Shell | [00 · 完全自由的 Agent Shell 开放世界](proposals/00-open-world-shell.md) |
| 一次请求到底给模型看什么 | [01 · Bash 协议](proposals/01-shell-protocol.md) · [02 · 终端事件](proposals/02-terminal-events.md) |
| 进程重启后怎样接续任务 | [03 · 进程](proposals/03-rust-runtime.md) · [04 · 状态](proposals/04-state-and-replay.md) |
| 哪些数据可能丢失，谁有权发布 | [05 · 权限边界](proposals/05-root-and-gateway.md) · [06 · 镜像](proposals/06-system-images.md) · [07 · 启动](proposals/07-recovery-and-boot.md) |
| 一个改动如何从 PR 到达设备 | [08 · 自我改进](proposals/08-self-improvement.md) · [09 · 发布](proposals/09-build-and-release.md) · [10 · 下载](proposals/10-background-update.md) · [11 · 回退](proposals/11-activation-and-rollback.md) |
| 第一批代码从哪里开始 | [12 · 执行计划与验收用例](proposals/12-implementation-plan.md) |

[按编号浏览全部提案](proposals/README.md)

## 文档约定

每篇文档在标题下记录 `doc_status`、`doc_owner` 和 `status_reviewed`。负责方用项目或模块名。日期表示最近一次核对文档归类和适用范围的时间，验收结果另行记录。

| 状态 | 适用范围 |
| --- | --- |
| `canonical` | 阅读入口或现行规范。索引的状态不传递给其中的提案 |
| `proposal` | 待验证的设计、接口和计划 |
| `implemented` | 有代码、版本范围及可复核测试的实现记录 |
| `operations` | 在指定环境验证过的操作手册 |
| `reference` | 调研及背景材料 |
| `deprecated` | 已决定放弃的方案及理由 |

实现一部分就将相应行为移入主题文档，在 `implementation/` 记录提交、测试环境、结果和限制。剩余设计留在提案里。编号不复用，索引保留去向。若改变接口，同一次 PR 更新引用它的示例和用例。

公开材料只用合成数据。禁止粘贴真实终端会话、私有仓库路径、用户标识、密钥、设备唯一标识或未经脱敏的崩溃记录。

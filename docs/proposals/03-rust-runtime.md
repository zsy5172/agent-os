---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 03 · 一个 Rust 服务管理多个独立实例

## 单机结构

宿主启动一个 `agent-os` 进程。管理页面编译成静态资源，由同一进程提供。每个启用的实例有一个 Tokio 任务管理它的事件队列、当前决策和容器句柄。不同实例可以同时生成。单个实例等待模型时不持有数据库事务或全局锁。

```mermaid
flowchart TD
  M[管理员浏览器] --> R[Rust Runtime]
  R --> DB[本地 SQLite]
  R --> P[模型接口]
  R --> D[Docker Engine]
  D --> A[runsc 实例 A]
  D --> B[runsc 实例 B]
  A --> WA[工作区 A]
  B --> WB[工作区 B]
```

自研代码从两个 Rust 二进制开始。宿主 `agent-os` 内部分为管理页、实例循环、模型适配、存储和 Docker 客户端。镜像内 `agent` 同时提供用户 CLI、脚本执行入口和本机消息转发。沿用 Docker 的镜像、网络、卷、资源限制和容器生命周期接口，服务进程交给操作系统的服务管理器。

## 容器与命令

1. 通过 [bollard](https://docs.rs/bollard/latest/bollard/) 连接本机 Docker Engine。按管理员批准的镜像摘要与固定模板创建容器，明确指定已配置为 Systrap 的 `runsc`。工作区挂载独占卷。记录 Docker 返回的完整容器 ID，启动后核对实际 runtime、卷和归属。禁止退回默认 runtime。
2. [Docker Exec](https://docs.docker.com/reference/api/engine/version/v1.56/) 分为创建、启动和查询。每条脚本以固定 argv 启动镜像里的执行入口，工作目录为 `/workspace`，关闭 TTY。通过 stdin 发送脚本长度和原始字节，执行入口按长度读取，避免等待连接关闭。执行入口在实例内保存这份脚本并按 [01](01-shell-protocol.md) 检查和执行。宿主不解释脚本，不把正文拼进命令行。
3. 并发读取两条输出流，按作业保存有界记录。流结束后检查 Exec 终态。转后台时继续读取同一次执行。取消需要实例内进程组配合，可由执行入口登记本机作业号并处理停止请求。断开输出流不证明进程已终止。
4. 每个实例另用一个双向、无 TTY 的 Exec 连接启动 CLI 转发。转发程序只在实例内监听本地 Unix socket。`agent reply`、`agent wait`、`agent reset` 等操作经此连接提交。每帧为带长度的请求或回执，限制大小并按请求 ID 去重。普通脚本的 stdout 永远只作输出。
5. 宿主根据连接绑定的实例、容器 ID 和代次处理请求。实例内 root 有权代表本机发出请求。禁止从消息参数推导宿主路径、目标容器、Docker 参数或管理员身份。重连时废弃旧连接。请求中的作业 ID、消息 ID 和会话 ID 只能在绑定实例内查找。

## 重启与失联

同一数据目录只允许一个 Runtime 持有进程锁。重启后按数据库中的容器 ID 核对归属，保留正常容器，重开 CLI 通道。对仍有效的 Exec ID 查询状态，不承诺重新接回已断开的字节流。已退出但缺失输出时标出缺口。无法证实执行结果时记为 `unknown`，不重发脚本。Docker 暂时离线时等待重连，不能按“容器丢失”处理。

## 何时引入更多组件

[OpenSandbox execd](https://github.com/opensandbox-group/OpenSandbox/blob/main/docs/architecture/data-plane/execd.md) 提供沙箱内命令、文件和会话接口。首版使用 Docker Exec 验证普通命令与后台作业。若需要持续交互的终端、复杂会话或可靠补读，先实测候选组件的恢复语义，再决定是否替换执行入口。管理层和脚本协议保持独立。

---

[上一篇](02-terminal-events.md) · [提案索引](README.md) · [下一篇](04-state-and-replay.md)

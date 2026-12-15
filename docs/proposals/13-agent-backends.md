---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 13 · 第三方 Agent 的三层接入

## 从同一个任务看三层的区别

假设日报程序有一条测试失败。原生 Agent 可以直接运行 Codex 看一次诊断（L1），也可以请 Claude Code 在一个独立会话中修复测试，并在稍后追问进展（L2）。如果设备配置以 Antigravity 为主 Agent，来信从一开始就交给它，由它自行规划和执行（L3）。

层级描述 Agent OS 承担的责任。同一程序可按不同层级使用，设备不必预装任何第三方 CLI。默认主 Agent 始终是 `native`，安装程序或创建子会话都不会改变该配置。

| 层级 | 谁决定下一步 | 设备管理的对象 | 谁回复原始来信 |
| --- | --- | --- | --- |
| L1 · Shell 调用 | 原生 Agent | 普通进程、退出状态与输出 | 原生 Agent 通过 `agent reply` |
| L2 · 受管会话 | 当前主 Agent 分派任务，子 Agent 自行完成内部步骤 | 独立会话、进程、日志、取消与恢复 | 主 Agent 读取结果后回复 |
| L3 · 主 Agent | 被选中的第三方 Agent | 唯一主会话、收件箱、回复投递、交接和故障恢复 | Runtime 将主会话的最终回复写入出站队列 |

## 后端与执行环境

L1、L2、L3 都在选定的沙箱中运行。以 `(sandbox_id, epoch, backend_session_id)` 关联进程和日志。L1 在当前环境执行。L2 可选择独立环境，默认没有主会话回信权。L3 接替同一主会话的决策权，不接管宿主。环境数量和决策者数量分开管理。

## 两种接口

`ModelProvider` 完成一次推理。原生 Agent 负责上下文、循环、`bash -n` 和脚本执行。[01](01-shell-protocol.md) 的默认纯文本和可选单一 `bash` 工具都属于这条路径。

`AgentBackend` 驱动完整会话。第三方 Agent 持有自己的提示词、工具、上下文与内部循环。平台不重放它内部的工具调用。即使返回内容恰好是合法 Bash，也只能记录、显示或投递，绝不再次送进脚本执行器。

```mermaid
flowchart TD
  I[持久收件箱] --> R[Runtime 根据主会话路由]
  R -->|native| N[原生决策循环]
  N --> M[ModelProvider]
  M --> B[Bash 执行器]
  B -->|L1| C[普通 CLI 作业]
  N -->|L2 委派| S[受管子会话]
  S -->|结果事件| N
  R -->|L3| P[第三方主会话]
  P -->|最终回复| O[出站队列]
  N -->|agent reply| O
```

## L1 · 直接运行程序

实现顺序从 L1 开始。无需识别厂商品牌。模型自己发现程序、查看帮助、选择工作目录和执行参数。下例为三个独立的候选调用，实际使用前核对本机版本。

```bash
codex exec --json "解释这条测试为什么失败"
claude -p --verbose --output-format stream-json "检查这份补丁"
agy -p --output-format stream-json "总结测试结果"
```

短命令走普通 Bash，长任务可用 `agent job start -- …`。标准流、退出码、超时转后台、取消与输出截断沿用 [02](02-terminal-events.md)。CLI 缺失、未登录或命令不受支持时返回原始诊断，由主 Agent 决定下一步。L1 不承诺厂商会话恢复，不解析输出里的控制指令。

## L2 · 受管子会话

### CLI 合同

```bash
agent backend list
agent backend start codex --cwd /workspace/report <<'TASK'
检查失败的日报测试，给出最小修改。
TASK
```

返回本地会话 ID，例如 `s4`，随后可执行以下独立操作。

| 命令 | 作用 |
| --- | --- |
| `agent backend status s4` | 查看后端版本、状态、活动请求、作业和支持的操作 |
| `agent backend send s4` | 从 stdin 追加一条消息。忙时默认排队，只有显式请求且支持时才实时追加 |
| `agent backend events s4 --after 7` | 按本地事件序号增量读取。日志截断时返回缺失范围 |
| `agent backend interrupt s4` | 取消当前请求，等待后端确认。无法确认时报告结果未知 |
| `agent backend resume s4` | 重连现有进程或按厂商会话 ID 恢复。不能恢复时明确返回原因 |
| `agent backend close s4` | 停止接收新输入，收尾并关闭会话，保留历史 |

Runtime 生成本地 ID 并持久化第一次输入，Executor 托管子进程和标准流。适配器用 argv 启动进程，用户正文作为数据传入，不拼接为 Shell 命令。stdout 中的协议事件和 stderr 诊断分开处理。终态按请求 ID 投递一次 `backend.completed`、`backend.failed` 或 `backend.unknown`，普通进度只更新日志。父会话可在此期间继续处理用户来信。

并行修改同一项目时优先分配独立工作目录或 Git worktree。文件冲突由调用方处理，取消无法撤销已经写入的文件。子会话不能因打印了一段看似控制消息的内容而成为主会话。

### 最小 Rust 接口草案

```rust
trait AgentBackend {
    fn capabilities(&self) -> Capabilities;
    async fn open(&mut self, spec: SessionSpec) -> Result<Handle>;
    async fn send(&mut self, input: BackendInput) -> Result<Receipt>;
    async fn next_event(&mut self) -> Result<BackendEvent>;
    async fn interrupt(&mut self, request: RequestId) -> Result<()>;
    async fn resume(&mut self, saved: SavedSession) -> Result<Handle>;
    async fn close(&mut self) -> Result<()>;
}
```

一个适配器实例只管理一个会话。`open` 返回本地会话句柄，`send` 的回执表示已接收，完成与否由后续事件确定。事件至少区分 `started / progress / output / completed / failed / blocked / unknown`。用单独的读任务收取事件，等待输出不能阻塞取消和关闭。声明 `stream_events`、`follow_up`、`steer`、`interrupt` 和 `resume` 等能力。不支持时返回 `unsupported`，禁止通过悄悄新建会话并重发旧任务模拟恢复。

| 后端 | L2/L3 拟适配入口 | 首次验证重点 |
| --- | --- | --- |
| Codex | App Server，单次任务可读 `exec --json` | 区分 thread、turn 与 item，只有对应 turn 结束才结算 |
| Claude Code | print 模式的双向 stream-json，后续可接 SDK | 区分过程文本、工具事件与最终结果，避免重复投递同一回答 |
| Antigravity CLI（`agy`） | 双向 stream-json 或 ACP | 验证会话、终态和取消能力，协议取决于已安装版本 |

具体版本通过模拟协议和真实 CLI 测试后再声明支持。只支持单次执行的程序仍可走 L1。后端自己要求交互登录或授权时，记录 `blocked` 和可见原因，不伪造同意，不把它当作项目发布审批。

### 会话和日志如何恢复

| 记录 | 至少保存 |
| --- | --- |
| 会话 | 本地 ID、角色、父会话、后端名和版本、厂商会话 ID、工作目录、状态、作业 ID、启动 ID |
| 输入 | 本地请求 ID、源消息 ID、调度代号、提交阶段、可选厂商请求 ID |
| 事件 | 会话内递增序号、请求 ID、类型、厂商事件 ID 或执行器输出游标、内容引用 |

`completed`、`failed` 和 `unknown` 是请求终态。`blocked` 暂停接收新任务，条件恢复后先核对原请求状态。同一请求只接受一个终态。原始日志设容量上限，结构化结果单独保存。去重使用稳定事件 ID 或作业及输出位置，不能按文本相等去重。Runtime 重启先核对作业和最后游标，仍运行则重连。所在环境重建或整机重启后按后端能力恢复历史；若无法证实上次任务是否完成，记 `unknown` 并对账，不能自动重发。第三方会话 ID 不在不同厂商之间复用。

## L3 · 可替换的主 Agent

L3 复用 L2 的适配器。主后端必须能关联入站请求与终态、明确区分最终回答和日志、处理后续来信，并能报告连接中断。未达到要求的适配器不能升为主 Agent。

```toml
[agent]
primary = "native"   # 可选择已验证的 codex、claude-code 或 agy
workspace = "/workspace"
```

切换只改变对话决策者。Rust Runtime、Executor、Supervisor 和 Updater 继续工作，Recovery 仍只在引导时运行。固件、镜像和程序发布规则不随主后端变化。

1. **输入**。把用户消息和需要处理的设备事件按序交给唯一主会话，保存消息与请求 ID 对应关系。忙时默认排队，支持实时追加时也需记录追加回执。内部工具调用的终端输出由后端自己消费。
2. **输出**。适配器将进度和最终结果分开。最终文本按原来信写入 [04](04-state-and-replay.md) 的 outbox，以源消息 ID、请求 ID 和回复类型去重。已有明确回复回执时不再自动发送同一请求的最终文本。无来信的事件不猜测收件人。
3. **等待**。第三方回合完成且队列为空即等待事件，不强制输出 Bash 或调用 `agent wait`。进程退出和回合完成单独记录。模型用量无法获得时标为未知。
4. **交接**。配置变更先预检新后端，再停发旧请求，继续持久化来信。待当前操作结束或明确中断后，保存工作目录、目标、未决动作和结果引用。在同一事务切换主会话 ID 和调度代号，旧代号的迟到事件只能归档。新后端只接收可移交的摘要、工作区和未消费来信，不转移厂商内部状态。
5. **失败**。预检失败保留原主会话。接管后连接丢失先尝试重连，不能确认原操作终态时暂停相关派发，保留来信和诊断。显式切回 `native` 走同一交接流程，不自动让第二个 Agent 重做任务。后端不可用不触发设备版本回退。

单主约束只适用于平台调度和自动回复。L1、L2、L3 的凭据规则相同。

- 支持自定义 API 端点的 CLI 可使用显式开启的沙箱内回环转发口，经桥接调用宿主 Vault。占位令牌只用于客户端兼容。同一沙箱内其他进程也可以调用同一入口，所有入口共享提供方限制。真实密钥不进入 CLI 的参数、环境、工作区或日志。
- 自行交互登录的 CLI 可能把会话文件留在工作区或主目录。本环境 root 可以读取这些文件，Vault 无法保护第三方自行保存的凭据。不得将这一模式标为已隔离。详见 [05](05-root-and-gateway.md)。

## 交付顺序

L1 随原生 Shell 落地。L2 先用模拟子进程验证协议、事件和恢复，再逐个适配真实 CLI。L3 在 L2 的基础上验证唯一主会话、交接和回切。能力按后端及版本分别发布，未安装可选 CLI 的设备仍能跑完原生闭环。验收见 [12](12-implementation-plan.md)。

---

[上一篇](12-implementation-plan.md) · [提案索引](README.md) · [下一篇](14-sandboxes.md)

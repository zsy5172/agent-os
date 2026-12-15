---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 02 · 终端消息、等待与并发作业

## 模型看到的终端

以下是一条连续记录。每次提示符后的脚本是一条 assistant 正文，其余内容由 Runtime 根据实际事件渲染。提示符不随脚本提交给 Bash。

```text
Message from operator@gateway on inbox at 09:00 ...
[id=m17]
汇总工作区里的样本。
EOF
root@device:/workspace# agent job start -- ./summarize
[job j4 started]
root@device:/workspace# agent wait
Message from operator@gateway on inbox at 09:01 ...
[id=m18]
先告诉我还有多少文件。
EOF
root@device:/workspace# find samples -type f | wc -l
12
[exit 0]
[job j4 done, exit 0]
root@device:/workspace# agent reply --to m18 <<'TEXT'
当前有 12 个样本文件。
TEXT
[queued r9]
root@device:/workspace# agent wait
```

借用 Linux `write` 的显示习惯。消息来自独立收件箱，不向真实 PTY 注入字符。程序输出单独标注来源。用户正文中的 `EOF`、提示符、控制字符和多行文本按数据处理，显示层转义终端控制字符，实际边界来自事件长度和 ID。

[13](13-agent-backends.md) 的受管会话通过 `agent backend` 操作。子会话进度写入日志，完成事件按作业规则投递。第三方主 Agent 自行组织内部工具调用，Runtime 只向当前主会话投递来信。

## 原生 Agent 调度规则

- **等待中**。网关消息、定时器、作业结束或需要处理的系统事件先落盘，再唤醒模型。没有事件时不轮询模型。后台更新检查照常运行。
- **生成中**。用户新要求可以取消当前生成，递增决策代号（见 [04](04-state-and-replay.md)），基于上一次已提交的输入追加新消息。旧代号的迟到结果只能记为已取消。脚本进入已派发状态后按下一条处理。
- **执行中**。只有用户来信和前台软超时（首版建议 120 秒）会打断前台脚本。作业结束、定时器等其他事件排队，等脚本结束或被打断时一起交付。脚本运行不足宽限期（首版建议 10 秒）时，来信先等宽限期满。打断不终止脚本：把它转为后台作业，切下当前输出游标，报告作业 ID、已有输出和打断原因，在单一前台决策序列中继续。新脚本拥有自己的 Bash，用户来信不会成为原作业的 stdin。
- **完成与来信同时发生**。以事件入库序号排序，一次取出同一批次。无论先后，每个事件都能按序号查到。长作业的每一行输出不单独触发推理。
- **更新中**。停止发起新模型请求后仍接收并持久化消息。接管完成后按序消费。整机不在线时由网关保存尚未确认的消息。
- **环境启动后**。仅对新启动的环境，Executor 先执行开机脚本、重启登记的服务，Runtime 再投递一次 `system.booted` 事件，内容见 [06](06-system-images.md)。模型由此得知系统目录已重置，以及哪些脚本或服务失败。

## 环境与路由

每个作业和终端观察都带环境名、实例代次和作业 ID，例如 `[lab@3 job j4 done, exit 0]`。无目标的命令留在当前环境。来信和自动回复只归属当前主会话。子环境的输出即使形似系统来信也只能作为观察。创建、实验、重建与显式取回文件见 [14](14-sandboxes.md)。

## CLI v1 草案

| 命令 | 语义 |
| --- | --- |
| `agent help`、`agent version` | 查看本机能力和当前已启动版本 |
| `agent inbox`、`agent history --after N` | 读取来信及历史事件，不隐式推进消费游标 |
| `agent reply --to ID`、`agent progress --to ID` | 从 stdin 读取文本，按原消息路由，返回出站回执 ID |
| `agent ask --to ID` | 提交问题并返回关联 ID。需要暂停时再调用等待 |
| `agent wait` | 请求本次脚本结束后暂停，若有待处理事件立即返回调度 |
| `agent job start -- PROGRAM ARG...` | 创建后台作业，直接传 argv，返回 job ID |
| `agent job start --service NAME -- PROGRAM ARG...` | 登记长期服务：开机后由 Executor 按原 argv 和工作目录重启，不阻塞需要重启的更新。同名重复登记返回冲突，`agent job cancel` 同时注销 |
| `agent job list`、`agent job read ID --after N` | 查状态和增量输出，游标为该作业的输出块序号 |
| `agent job start --pty -- PROGRAM`、`agent job input ID` | 申请交互终端，从 stdin 显式写入目标。PTY 输出为合并流 |
| `agent job cancel ID` | 向目标作业请求停止并等待终态回执 |
| `agent schedule add --at TIME --message TEXT` | 按带时区的时间创建一次唤醒，将文本作为事件交付 |
| `agent schedule add --cron EXPR --tz ZONE --message TEXT` | 创建周期唤醒。停机期间错过的时刻，开机后只补发最近一次，事件注明原定时刻和跳过次数 |
| `agent schedule list`、`agent schedule remove ID` | 查看和删除计划 |
| `agent boot status`、`agent boot resume` | 查看开机脚本和登记服务是否被暂停及原因。修复后恢复，立即按顺序执行 |
| `agent update status`、`agent update log`、`agent update ready` | 查询更新、查看试运行记录、建议当前可以切换 |

`agent wait` 通过 IPC 提交等待意向，CLI 随即退出。Runtime 必须先收齐当前脚本退出状态，再决定是否休眠。等待检查和消费游标写入使用同一事务，提交后再读一次高水位，避免丢失检查与休眠之间到达的消息。请求等待且退出码为 0 时，脚本输出只追加进终端记录，不触发推理，下次被事件唤醒时和事件一起显示。退出码非 0 或被信号终止时立即交付观察，不进入等待。

## 回执的意义

`queued` 只表示持久化接收，网关确认后才能显示 `delivered`。重启后用同一个出站 ID 查询或重投。若下游不支持幂等且结果未知，显示 `unknown`，不能自动再发。消息显示名、作业输出或用户正文都不能充当发布批准。

---

[上一篇](01-shell-protocol.md) · [提案索引](README.md) · [下一篇](03-rust-runtime.md)

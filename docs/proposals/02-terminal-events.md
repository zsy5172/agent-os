---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-17
---

# 02 · 终端消息、等待与并发作业

## 模型看到的终端

以下是一条连续记录。每次提示符后的脚本对应一次工具调用或文本模式的 assistant 正文，其余内容由 Runtime 根据实际事件渲染。提示符不随脚本提交给 Bash。工具模式直接发出的终答在会话视图和模型的 assistant 历史中显示，不进入终端。

```text
Message from operator@gateway on inbox at 09:00 ...
[id=m17]
汇总工作区里的样本。
EOF
root@device:/workspace# ./summarize
[moved to background as job j4: 有新来信]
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

模型只看得到文字，所以文字里的边界也不能让正文冒充（2026-12-26 补充）：

- **来信**。信头的姓名、来源、路径等字段中的换行符显示成 `^J`，Unicode 行分隔符和段落分隔符分别显示成 `<U+2028>` 和 `<U+2029>`，字段始终占一行。正文里有单独一行 `EOF`，或者有像信头的行时，结束标记换成正文里没有的 `EOF1`、`EOF2` 等，正文前用一行 `[body ends with EOF1]` 说明，和 Shell 的 here-document 换标记一样。正文不改动，粘贴的脚本可以照用。
- **脚本输出**。没有结束标记，其中像信头、系统通知、退出码或提示符的行前面加 `>`。

[13](13-agent-backends.md) 的受管会话通过 `agent backend` 操作。子会话进度写入日志，完成事件按作业规则投递。第三方主 Agent 自行组织内部工具调用，Runtime 将实例来信交给当前主会话。L3 的分批、实时追加、取消和自动回复按 [13](13-agent-backends.md) 执行，不套用下文的原生打断规则。

## 原生 Agent 调度规则

- **等待中**。网关消息、其他实例的消息、定时器、作业结束或需要处理的系统事件先落盘，再唤醒模型。没有事件时不轮询模型。
- **生成中**。用户新要求可以取消当前生成，递增本实例的决策代号（见 [04](04-state-and-replay.md)），基于上一次已提交的输入追加新消息。旧代号的迟到结果只能记为已取消。脚本进入已派发状态后按下一条处理。本条和下一条的用户来信指 `console` 和网关入口的来信，其他实例的来信不打断，见 [17](17-main-agent.md)。
- **执行中**。只有用户来信和前台软超时（首版建议 120 秒）会打断前台脚本。作业结束、定时器、其他实例的来信等事件排队，等脚本结束或被打断时一起交付。脚本运行不足宽限期（首版建议 10 秒）时，来信先等宽限期满。打断时保留脚本进程，把它转为后台作业，切下当前输出游标，报告作业 ID、已有输出和打断原因，在单一前台决策序列中继续。新脚本拥有自己的 Bash，用户来信不会成为原作业的 stdin。
- **完成与来信同时发生**。以事件入库序号排序，一次取出同一批次。无论先后，每个事件都能按序号查到。长作业的每一行输出不单独触发推理。顶层 Bash 退出即作业结束。之后后台进程的输出不保存，也不产生第二次完成事件，见 [01](01-shell-protocol.md#前台什么时候结束)。
- **停启或重置**。来信按原顺序保留。新一代就绪后，下一次请求包含本次 `system.booted` 通知、上一代未完成作业的处理结果和积压来信。启动原因见 [14](14-sandboxes.md)。
- **管理服务重启中**。脚本和作业由实例内的 daemon 继续运行。重连后按游标补读输出和终态，缺失块标出起止序号。输出缺失不改变已知退出状态。

## 实例与路由

由消息入口绑定实例。内部按实例 ID、环境代次和作业 ID 关联记录。模型看到本机作业号，例如 `[job j4 done, exit 0]`。消息正文和终端输出不能切换目标实例。`agent send` 按实例 ID 给其他实例发消息，发送方由宿主根据连接确定。只有被授予管理权的实例可以用 `agent admin` 操作其他实例。两者见 [17](17-main-agent.md)。程序可以正常访问其他电脑提供的网络服务。`agent reset` 只影响当前实例，见 [14](14-sandboxes.md)。

## CLI 草案

| 命令 | 语义 |
| --- | --- |
| `agent help`、`agent version` | 查看本机能力和 CLI 版本 |
| `agent inbox`、`agent history --after N` | 读取来信及历史事件，不隐式推进消费游标 |
| `agent reply --to ID`、`agent progress --to ID` | 从 stdin 读取文本，按原消息路由，返回出站回执 ID |
| `agent peers`、`agent send ID` | 列出其他实例；从 stdin 读取文本发给指定实例，返回出站回执 ID，见 [17](17-main-agent.md) |
| `agent ask --to ID` | 提交问题并返回关联 ID。需要暂停时再调用等待 |
| `agent wait` | 请求本次脚本结束后暂停，若有待处理事件立即返回调度。Codex 主后端结束回合就是等待，不需要它 |
| `agent notify` | 从 stdin 读取文本，叫醒本机的 Agent。给后台程序用：等到了事情（按键、声音、任务完成）就执行一次。文本按程序输出交付，不当作来信 |
| `agent job list`、`agent job read ID --after N` | 查看转到后台的脚本的状态和增量输出，游标为该作业的输出块序号 |
| `agent job cancel ID` | 停止作业的进程组。重复取消返回当前状态 |
| `agent schedule add --at TIME --message TEXT` | 按带时区的时间创建一次唤醒，将文本作为事件交付 |
| `agent schedule add --cron EXPR --tz ZONE --message TEXT` | 创建周期唤醒。停机期间错过的时刻，开机后只补发最近一次，事件注明原定时刻和跳过次数 |
| `agent schedule list`、`agent schedule remove ID` | 查看和删除计划 |
| `agent port open PORT [--as PORT2] [--name N]`、`agent port list`、`agent port close PORT` | 申请、列出、收回网址，让用户的浏览器打开本机的网页，见[网页端口](../implementation/pages.md) |
| `agent call [--idle SECS] [--full-duplex] [--captions]`、`agent call --wake-script` | 用本机的麦克风和音箱让用户直接说话，输出唤醒词程序，见[从设备上通话](../implementation/live.md#从设备上通话) |
| `agent reset` | 请求重置本机，无参数。先保存请求，当前脚本应在此结束。重建后由启动事件报告结果 |
| `agent admin …` | 只在管理实例中可用，管理其他实例，见 [17](17-main-agent.md) |

CLI 只连接本机 daemon。管理服务离线时，作业仍可查询或取消，查看输出时仅能读取本机暂存部分。读取历史、回信、等待和重置需要宿主确认。连接中断时区分请求未发出和结果未知，见 [03](03-rust-runtime.md)。

`agent wait` 通过 IPC 提交等待意向，CLI 随即退出。Runtime 收到顶层 Bash 的退出状态即可决定是否休眠，无需等待继承管道的后台程序。等待检查和消费游标写入使用同一事务，提交后再读一次高水位，避免丢失检查与休眠之间到达的消息。请求等待且退出码为 0 时，脚本输出只追加进终端记录，不触发推理，下次被事件唤醒时和事件一起显示。退出码非 0 或被信号终止时立即交付观察，不进入等待。

## 回执的意义

`queued` 只表示持久化接收，网关确认后才能显示 `delivered`。重启后用同一个出站 ID 查询或重投。若下游不支持幂等且结果未知，显示 `unknown`，不能自动再发。

---

[上一篇](01-shell-protocol.md) · [提案索引](README.md) · [下一篇](03-rust-runtime.md)

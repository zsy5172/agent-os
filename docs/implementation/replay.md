# 确定性回放（04、A20）

本文记录 [04 两种回放](../proposals/04-state-and-replay.md#两种回放) 里“确定性回放”的实现：用合成数据固定输入、记忆快照、模型回答、模型看到的时刻和作业回执，让原生模型循环完整跑一遍，比较下一次上下文、脚本字节、事件顺序、等待状态和出站内容。对应验收项 A20，也是 [09](../proposals/09-build-and-release.md) 里 CI 的“无模型回放”。“执行回放”（真实 Bash）由 `a44_model_loop`、`a121_vm` 和 `a122_container` 承担，不在本篇。

提案只规定固定什么、比较什么，没有规定用例格式、命令形式和比较方式。以下凡标“（自定）”的都是实现时的选择。

## 范围

- 宿主命令 `agent-os replay`：读一个用例，在临时目录里运行，输出轨迹，可与期望轨迹比较。
- 模块 `replay`：用例、回放驱动、轨迹和比较。命令与测试共用。
- 用例和期望轨迹放在 `crates/agent-os/tests/replay/`，测试 `a20_replay` 逐个回放、比较，并把同一用例连跑两次确认轨迹相同。

## 跑的是什么

回放直接运行生产代码里的原生模型循环（`AgentLoop`）、上下文构造、模型适配器、派发事务、作业记录和实例内 CLI 的宿主接口（`host_api`），只替换三样东西：

| 替换 | 做法 |
| --- | --- |
| 数据库 | 临时目录里新建的 SQLite（自定：回放不连 PostgreSQL；两种后端的一致性由 `db_backends` 和全套测试在 PostgreSQL 上运行覆盖） |
| 模型 | 本机回环地址上的回放服务，按用例顺序给出回答。连接的 `base_url` 指向它，所以不会访问任何真实模型；轨迹记录模型调用次数，测试断言它等于用例里的回答数 |
| 驱动 | 回放驱动：收到派发后按顺序取一条作业回执，把其中的 CLI 调用交给真实的宿主接口执行，再把输出和退出码按 daemon 的方式写入（`append_job_output`、`job_top_exit`）。在派发调用里同步完成：标准输出（调用输出加回执的 `stdout`）一块、标准错误一块，块号从 1 开始，游标是块数（自定） |

记忆快照按用例给出的工作区文件生成，和正式运行一样保存并在窗口内复用。

## 用例

一个 JSON 文件（自定）：

```json
{
  "name": "reply-and-wait",
  "description": "来信得到回复后等待",
  "connection": {"kind": "openai", "bash_tool": false},
  "workspace": {"AGENTS.md": "示例说明\n"},
  "events": [
    {"boot": {}},
    {"message": {"body": "请记下示例任务", "at": "2026-12-15T09:12:00.000Z"}}
  ],
  "responses": [
    {"text": "agent wait"},
    {"text": "agent reply --to {m1} <<'EOF'\n收到\nEOF\nagent wait"}
  ],
  "receipts": [
    {"calls": [{"args": ["wait"]}]},
    {"calls": [{"args": ["reply", "--to", "{m1}"], "stdin": "收到\n"}, {"args": ["wait"]}]}
  ]
}
```

- `connection`：`kind` 为 `openai`、`anthropic` 或 `responses`，默认 `openai`。`bash_tool` 为 `true` 或 `false` 时对应 `bash_tool_models`、`bash_text_models`，不写时用接口的默认值。`media` 是型号接受的附件类型（[23](native-media.md)），默认为空。
- `connections`：中途可以换到的其他连接（[26](../proposals/26-switching-models.md)），名字到上面同样内容的映射。`connection` 的名字固定是 `replay`。每个连接的型号名是“连接名 + `-model`”，从请求里的 `model` 就能看出发给了谁（自定）。
- `prompt`、`workspace`：实例提示词和工作区里的文件（相对路径，只能是普通文件）。`prompt` 不写时用默认提示词，自动记忆开启，与管理端新建实例的默认值相同（自定）。
- `events`：按顺序执行，每个事件之后一直运行到循环空闲（见下文）。`boot` 只能是第一个事件，表示实例首次启动（写 `system.booted`）；不写时第一个事件之前自动加上（自定）。`message` 是一条管理端来信（来源 `console`），`at` 是来信时刻，默认 `2026-12-15T09:00:00.000Z`，`from` 是发信人，默认 `admin`。`{"switch": {"connection": "claude"}}` 把实例换到另一个连接和它的型号，和管理员保存实例配置走同一个函数；它不叫醒模型，下一条来信的请求用新连接。
- `responses`：模型的回答，按请求顺序使用，用量记为 0。`text` 按收到请求的接口包装成普通文本回答。`script` 按接口和传送方式包装成可执行的回答：请求带工具时是一次 `bash` 调用，否则是正文；`openai` 和 `responses` 的调用 ID 带 `:`，用来检查换到 `anthropic` 时的替换。`script` 旁边写 `think` 时附上只有这家认得的推理：`reasoning_content`、带签名的 `thinking` 块或 `encrypted_content`（自定）。`raw` 原样作为响应正文，用来构造截断、拒绝、消息阶段、工具调用等回答。
- `receipts`：作业回执，按派发顺序使用。`attachments` 是这条脚本附带的合成附件（路径和 Base64），见[原生媒体输入](native-media.md#回放)。`calls` 是脚本里依次执行的 `agent` 子命令（参数和标准输入），由宿主接口真实处理；它们的输出依次进入观察，后面接 `stdout`、`stderr`；`exit` 不写时取最后一个调用的退出码，没有调用时为 0，和 Bash 一样（自定）。

文本里的 `{m1}`、`{m2}`……代表第 1、2 条来信的消息 ID，在回答和回执里替换。消息 ID 是 `m` 加事件序号，启动通知占第一个事件序号，所以第 1 条来信的 ID 是 `m2`。

回执里的 CLI 调用只经过宿主接口本身，不经过管理端的实例间消息和管理命令（`agent send`、`agent admin`、`agent peers` 在回放里返回“宿主暂时不可用”，自定）。

## 固定的输入

| 04 要求固定的 | 做法 |
| --- | --- |
| 输入 | 用例里的事件按顺序写入，前一个事件处理完才写下一个 |
| 记忆快照 | 用例里的工作区文件 |
| 模型可见输出 | 用例里的回答 |
| 时钟 | 模型能看到的时刻只有来信头里的 `HH:MM`，回放写入来信时带上用例给出的时刻（`sent_at`）。数据库里的记录时间、生成耗时不进入请求，也不进入轨迹（自定） |
| 网关与作业回执 | 用例里的回执；回复写到 `console`，提交即送达，不经外部网关 |

## 空闲的判断

写入一个事件后，回放每 20 毫秒检查一次，连续两次满足以下全部条件才算空闲（自定）：

- 实例状态是 `waiting`；
- 没有前台脚本，回放驱动没有正在处理的派发，回放服务没有未回答的请求；
- 循环不会立刻再发请求：交付位置之后没有唤醒记录，最后一个观察不要求继续（与循环本身用同一个判断）。

10 秒内没有空闲时回放失败，报告卡在哪个状态。回答或回执不够用时也失败：缺回答时回放服务返回 HTTP 400，循环按请求失败处理，轨迹里会出现失败的生成记录，命令报告“回答用完”；缺回执时派发按失败取消，报告“回执用完”（两者都发生时先报回执）。全部事件结束后，剩余的回答或回执也算失败。

## 轨迹

回放结束后输出一个 JSON 对象：

| 字段 | 内容 |
| --- | --- |
| `case` | 用例名 |
| `model_calls` | 回放服务收到的请求数 |
| `requests` | 每次请求的完整正文（适配器的输出，含工具定义、调用 ID、阶段），其中系统提示词换成 SHA-256 摘要（自定：提示词很长且与实现绑定，只比较是否变化；摘要在替换易变 ID 之后计算） |
| `scripts` | 每次派发：作业号、脚本字节、回执里每个调用的参数、标准输入、宿主接口的退出码和输出，以及作业退出码 |
| `timeline` | 会话记录按序号排列，每条是类型和去掉易变字段后的内容 |
| `states` | 启动和每个事件处理完后的实例状态、交付位置和连续轮数 |
| `outbound` | 出站记录：出站 ID、类型、回复对象、路由、正文、状态 |

易变的值统一替换（自定）：脚本 ID 依次换成 `<s1>`、`<s2>`……，实例 ID、工作区 ID 换成 `<instance>`、`<workspace>`（沙箱 ID 含实例 ID，随之替换）；记录时间、耗时字段（`at`、`started_at`、`ended_at`、`duration_ms`、`elapsed_ms`）去掉。消息 ID（`m` 加事件序号）、作业号（`j` 加序号）、出站 ID（`r` 加序号）在新数据库里本来就是确定的，保持原样。

比较时逐字段比较两份轨迹，报告第一个不同之处的路径和两边的值。

## 命令

```bash
agent-os replay crates/agent-os/tests/replay/reply-and-wait.json
agent-os replay case.json --expect case.trace.json   # 不同时退出码 1，打印第一个不同之处
agent-os replay case.json --write case.trace.json    # 写出轨迹
```

命令不读取配置文件，不需要 root，不访问网络（只监听本机回环地址），结束时删除临时目录。

## 测试

`a20_replay` 对 `tests/replay/` 下的每个 `*.json`（不含 `.trace.json`）回放两次：两次轨迹必须相同，且与同名的 `.trace.json` 相同。设置 `AGENT_OS_REPLAY_UPDATE=1` 时改为写出期望轨迹，用于有意改变行为之后更新；更新后的差异要在提交里审阅。

用例：

| 用例 | 覆盖 |
| --- | --- |
| `reply-and-wait` | 启动通知、来信、回复、`agent wait` 后零推理 |
| `continue-until-wait` | 脚本不等待时循环继续，观察（标准输出、标准错误、退出码）进入下一次上下文；记忆快照在窗口开头 |
| `not-executed` | 截断和拒绝的回答不派发、不执行，之后没有新事件就不再请求；新来信照常处理（`anthropic` 连接） |
| `responses-phase` | `responses` 带阶段回答：commentary 只记录，`final_answer` 是脚本，下一次请求原样重放整段输出，含加密推理 |
| `bash-tool` | `openai` 的单一 `bash` 工具：脚本记录带调用 ID，下一次请求按工具调用和调用结果重放 |
| `switch-tools` | 三种接口都用工具模式，按 `openai`、`anthropic`、`responses`、`anthropic`、`openai`、`responses`、`openai` 的顺序换，两两切换都经过，也都换回来过 |
| `native-media` | 图片、音频和 PDF 在三种接口的请求里按摘要比较；换到不接受音频的连接只留说明行，换回来恢复 |
| `switch-default` | 同样的顺序，传送方式用各接口的默认值：`responses` 的工具调用在另外两家的请求里是普通文本，换回来仍是调用 |

## 实现记录

- `src/replay.rs`：用例（`load_case`）、回放服务、回放驱动（`ReplaySup`，实现 `Supervisor`，`dispatch` 同步写回执）、空闲判断、轨迹规范化、`diff` 和命令入口 `run_cli`。
- `Store::insert_inbound_at`：与 `insert_inbound` 相同，另把来信时刻写进记录的 `sent_at`；渲染本来就优先用 `sent_at`（实例间消息的原发送时间，17）。
- `main.rs`：子命令 `replay`。
- `tests/replay/`：8 个用例和期望轨迹；`tests/a20_replay.rs`：逐个回放两次并与期望比较，另测回答用完、回执用完和回答剩余三种失败。两个换连接的用例另外逐个检查请求：工具调用和结果成对相邻，`anthropic` 的调用 ID 只含它接受的字符，每份推理只出现在产生它的连接的请求里，并且一份不少（A128）。
- 回放只用 SQLite，并且不需要沙箱、root 或网络，CI 的普通测试步骤就会运行它。

## 限制

- 不覆盖提醒：提醒的到期依赖真实时钟和计时任务，回放不驱动它们。
- 不覆盖压缩：压缩由上下文长度触发，回放用例的上下文远低于阈值。
- 回执里的调用不经过实例间消息和管理命令。
- 期望轨迹记录的是当前实现的行为。提示词、渲染格式改变后需要更新期望轨迹，系统提示词只记摘要，所以提示词改动只表现为摘要变化。

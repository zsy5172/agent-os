---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-27
---

# 管理端前端实现

本篇记录 [16](../proposals/16-admin-console.md) 管理端网页的实现：目录、构建、页面与接口的对应、实时更新、安全约束、测试，以及与提案的差别。接口本身见[管理端后端](admin-backend.md)，管理 Agent 相关的页面行为见 [17](../proposals/17-main-agent.md)，Codex 账号见 [13](../proposals/13-agent-backends.md)。

## 范围

| 16 的界面 | 实现 |
| --- | --- |
| 登录页 | 用户名、密码、统一的失败提示，限速时显示剩余秒数，未配置管理员时显示生成哈希的步骤 |
| 布局 | 顶栏、实例侧栏、实例工作区。宽度小于 768 像素时侧栏收进抽屉 |
| 会话 | 对话与终端两种视图、SSE 实时更新、向上分页、发消息、跳到最新 |
| 概览 | 状态卡片、启动通知、诊断、最近操作、待应用差异、Codex 主会话与子会话（请求在重试时“说明”列显示“正在重试：原因”） |
| 作业 | 作业表、增量输出抽屉、取消作业 |
| 记忆 | 文件列表、CodeMirror 编辑、版本冲突对比、新建与删除条目、整理记忆、自动记忆开关、对照快照、管理 Agent 改写前的旧版本 |
| 设置与新建 | 同一组表单分节，提示词编辑与预览，待应用差异与重建系统，管理权、配置修订与恢复 |
| 实例操作 | 启动、停止、强制停止、重启、重建系统、归档、恢复归档，带幂等键与确认 |
| 其他页面 | Codex 账号、审计记录、已归档实例。暂停的实例间往来在顶部横幅中显示并可恢复 |

## 目录与构建

```text
web/
  package.json          pnpm 脚本，packageManager 固定 pnpm 版本
  pnpm-lock.yaml
  index.html
  vite.config.ts        开发服务器把 /api 代理到 AGENT_OS_URL（默认 http://127.0.0.1:7700）
  vitest.config.ts
  playwright.config.ts
  src/
    main.ts             创建应用、路由、Pinia，应用主题
    App.vue
    router.ts
    api/                请求封装、接口类型、各组接口
    stores/             会话（登录）、实例列表、当前实例的会话记录
    lib/                状态文字与颜色、会话分组、Markdown、文字表、工具函数
    components/         通用组件与编辑器
    views/              页面
    styles/             CSS 变量与基础样式
  tests/unit/           Vitest
  tests/e2e/            Playwright，连真实的 agent-os（sim 驱动）
scripts/build-web.sh    pnpm install --frozen-lockfile 与 pnpm build，输出 web/dist
```

- 依赖版本见 `package.json`：Vue 3.5、vue-router 5、Pinia 4、Vite 8、TypeScript 6、vue-tsc 3、CodeMirror 6、markdown-it 15、Vitest 5、Playwright 1.66。TypeScript 7 的原生编译器还不能被 vue-tsc 调用，因此固定在 6。
- `pnpm build` 先运行 `vue-tsc --noEmit` 做类型检查，再由 Vite 输出 `web/dist`。产物只有 `index.html` 和 `assets/` 下带内容哈希的文件，与 [静态资源](admin-backend.md#静态资源) 的缓存规则一致。
- `cargo build --features embed-web` 把 `web/dist` 嵌入二进制，见[发行](release.md)。

## 页面与路由

路由用 history 模式，服务端对非 `/api` 路径回退到 `index.html`。

| 路径 | 页面 | 主要接口 |
| --- | --- | --- |
| `/login` | 登录 | `GET`、`POST /api/session` |
| `/open?port=N&path=…` | 登录后转到同一主机上实例的网页，见[网页端口](pages.md) | 无 |
| `/` | 无实例时的空状态，有实例时跳到第一个 | `GET /api/instances` |
| `/new` | 新建实例 | `GET /api/meta`、`POST /api/instances` |
| `/i/:id` | 会话（默认标签页） | `timeline`、`stream`、`messages` |
| `/i/:id/overview` | 概览，含实例申请的网页 | `GET /api/instances/{id}`、`backend`、`DELETE …/ports/{target}` |
| `/i/:id/jobs` | 作业 | `jobs`、`jobs/{job}/output`、`jobs/{job}/cancel` |
| `/i/:id/memory` | 记忆 | `memory`、`memory/*`、`memory/snapshot`、`memory/versions` |
| `/i/:id/settings` | 设置 | `PATCH /api/instances/{id}`、`prompt-preview`、`config-revisions`、`manage` |
| `/accounts` | Codex 账号 | `/api/codex/accounts*` |
| `/audit` | 审计记录 | `GET /api/audit` |
| `/archived` | 已归档实例 | `GET /api/instances?archived=true`、`unarchive` |

除登录页外，进入任何页面前先读 `GET /api/session`。未登录时跳到 `/login` 并记下原路径，登录后返回。任何接口返回 401 时清除本地登录状态并跳到登录页。

## 请求封装

- 所有请求经同一个 `request` 函数，带 `credentials: "same-origin"`，请求体为 JSON。
- 修改请求带 `X-CSRF-Token`，值取自 `GET /api/session` 或登录响应。`Origin` 由浏览器自动发送。
- 操作和新建带 `Idempotency-Key`。每次用户动作生成一个 `crypto.randomUUID()`，网络错误后重试沿用同一个键，因此同一次点击只执行一次。
- 改写配置带 `If-Match: <config_rev>`，改写记忆带 `If-Match: <sha256>`，新建条目带 `If-None-Match: *`。
- 错误响应统一转成 `ApiError`，带状态码、`error`、`message` 和其余字段（如冲突时的 `current`）。页面显示服务端的 `message`。

## 实例列表与状态

侧栏每 5 秒读取一次 `GET /api/instances`，页面隐藏时停止，重新可见时立即读取。后端只有按实例的推送，没有全局推送，轮询足够覆盖侧栏的状态和计数。当前打开的实例另由会话推送的 `state` 事件即时更新。

状态的文字和颜色集中在 `lib/states.ts`，与 16 的表一致。颜色之外始终显示文字。`paused` 和 `error` 在侧栏用 `▲` 标出，表示需要管理员处理，悬停或在概览中显示 `last_error`。

顶部横幅读取列表响应中的 `peer_pauses`，有暂停的实例间往来时显示双方和原因，提供“恢复往来”。

## 会话视图

### 数据流

1. 进入会话页时请求 `timeline?limit=200`，得到最近的项和 `latest_seq`。
2. 用 `EventSource` 打开 `stream?after=<latest_seq>`。初次连接用查询参数给出起点，断线后浏览器自动带 `Last-Event-ID` 重连，服务按序号续发。会话记录以 `seq` 为键存放，相同序号保留后到的版本。
3. `item` 事件追加一项，`update` 事件按 `seq` 改写出站回执状态，`state` 事件更新实例摘要。
4. 连接被关闭且浏览器不再重连时（例如会话过期），重新读取登录状态，未登录则跳到登录页，否则 3 秒后从当前最大序号重新连接。
5. 向上滚动到顶部时请求 `timeline?before=<最小 seq>`，`has_more` 为假时停止。首屏或历史分页读取失败时，可点击页面上的重试按钮。

### 对话视图

`lib/timeline.ts` 把会话项分组为显示块，分组函数是纯函数，单独测试。

| 会话项 | 显示 |
| --- | --- |
| `message.in` | 气泡靠右。即时消息附件写入工作区后状态为 `written`，显示缩略图或下载链接。若工作区写入失败而 Main 仍有原件，提供下载并注明原因。`console` 来信标“管理员”，其他入口标入口名，来自其他实例的消息标发送实例并可跳转 |
| `message.out` | 气泡靠左。`progress` 为浅色小气泡，`ask` 加“提问”标记。气泡下显示回复的消息、入口和回执状态。即时消息投递失败时显示原因或平台错误码 |
| `script`、`observation`、`job` | 两次气泡之间的连续项合并为一个“执行过程”块，标题写脚本数量和最后的退出码，默认折叠 |
| `generation` | 已取消或失败的生成显示为灰色一行和原因。原生直接回复进入发件箱后只显示对应的 `message.out`。未发出的终答在管理会话中单独注明原因，展开可查看原文。模型同时收到的提醒显示为下一行系统记录 |
| `system` | 居中分隔线，文字用该项的终端渲染结果去掉方括号。压缩标记可展开全文。写给模型的回复提醒只写“已提醒 Agent 重新发出回答”或“已提醒 Agent 回复来信”，原文在终端视图 |

实例处于 `thinking` 时，时间线末尾显示灰色占位块“生成中”和已用时间。展开的执行过程中，每段脚本是带行号的等宽代码块，输出跟在下面。退出码非 0 显示红色标签。观察带 `display_truncated` 时显示首尾片段和总字节数，“加载全部”按作业输出接口分页读取。没有作业号的超长输出只显示首尾。预览、展开后的输出和作业页都按终端规则转义控制字符。输出已被清理时，标出未保存的块范围。没有可读取的内容时保留原预览，可以重试。

来信和回复的正文用 markdown-it 渲染：关闭原始 HTML，打开链接识别，链接加 `target="_blank"` 和 `rel="noopener noreferrer"`，图片规则改为只输出替代文字，不加载任何图片。只有这两类正文渲染 Markdown，脚本、输出和系统事件一律按纯文本显示。

### 终端视图

把各项的 `terminal` 字段按 `seq` 依次拼接，放在一个 `<pre>` 中，文字由 Vue 以文本节点插入，不经过 HTML 解析。拼接结果与模型收到的终端记录逐字节一致（A40）。以提示符 `root@device:/workspace# ` 开头的行加粗显示。

### 发消息

- 输入框 `Ctrl+Enter` 或 `⌘+Enter` 发送，`Enter` 换行。超过 `limits.message_bytes` 时禁止发送并提示。
- 发送前生成 `client_msg_id`，失败后“重试”沿用同一个值。服务返回 `duplicate: true` 时视为已发送。等待响应时编辑的下一条草稿会保留，发送时使用新的 `client_msg_id`。
- 没发出的草稿按实例留在内存里，切换页签或实例后还在，没确认送达的回来重试仍用原来的 `client_msg_id`。刷新页面或退出登录后清空（自定）。
- 输入框上方的状态条按实例状态说明实际行为：等待中“立即唤醒”，生成中“会取消当前生成”，执行中“宽限期后打断前台脚本”，已停止“启动后送达”，Codex 主后端忙时“排队，当前回合结束后处理”。
- 不在底部时，新内容到达显示“有新内容，跳到最新”，不自动滚动。时间线容器带 `aria-live="polite"`。

## 记忆页

- 左侧列出 `AGENTS.md`、`MEMORY.md` 和按 `type` 分组的条目，读不出类型的归入“未分类”，组内按修改时间倒序。`problem` 不为空的文件显示原因，不可编辑。
- 右侧是 CodeMirror 编辑器，Markdown 高亮。有未保存的修改时，切换文件、载入旧版本、切换标签页或离开页面前确认。保存时继续输入的内容保留为未保存的修改。
- 保存带 `If-Match`。返回 409 时编辑器上方出现黄色横幅，下方切换为 `@codemirror/merge` 的左右对比：左侧是磁盘上的当前内容（只读），右侧是管理员的修改。合并后以当前内容的 `sha256` 再次保存。
- `AGENTS.md` 超过 32 KB、索引超过 200 行或 25 KB 的部分，用浅色背景标出，提示快照中会被截断。上限取自 `limits`。
- 新建条目：名称只允许小写字母、数字和连字符，编辑器填入 frontmatter 模板，用 `If-None-Match: *` 保存。删除条目确认后带 `If-Match` 删除。
- “整理记忆”发送固定的整理请求，“自动记忆”开关以 `PATCH auto_memory` 写入配置（带 `config_rev`）。
- “对照快照”并排显示当前窗口的快照和按磁盘现状生成的快照。“旧版本”列出管理 Agent 改写前保存的内容，可以载入编辑器后由管理员保存。

## 设置与新建

新建与设置共用 `InstanceForm`，分四节：基本信息（显示名、简介、消息入口）、模型（主后端、模型连接、模型名、Codex 账号）、提示词（原生提示词与 Codex 补充要求，各自有“恢复默认”，设置页另有“预览下一次请求”）、运行设置（基础系统、CPU、内存、进程上限、网络）。运行设置旁标注“重建后生效”。可选值都来自 `GET /api/meta`，页面不显示也不接受密钥。

保存带读取时的 `config_rev`。返回 409 时页面显示对方的修改与本地修改的差别，管理员选择保留哪些字段后以新的修订号重新保存，不自动覆盖。

设置页底部是管理 Agent 一节：授予或收回管理权（同时最多一个实例），配置修订列表，任一修订可“恢复为新修订”。

## 实例操作

- 主操作按钮按状态切换：运行中显示“停止”，停用时显示“启动”，其余操作在“更多”菜单。
- 每次点击生成新的幂等键，接口返回 202 后每秒读取 `GET /api/operations/{op}`，直到结束。返回 409 和在途操作时改为跟踪在途操作。
- 停止以 `stop_timed_out` 结束时提示并提供“强制停止”（`force: true`）。不强制停止时，实例自己退出后宿主会把原来的操作接着做完（[启动与停止](runtime.md#启动与停止)）。
- 重建系统的确认对话框列出会丢失的内容，提交 `confirm: true`。归档要求输入实例显示名，提交 `confirm_name`。
- 取消作业先确认，成功后作业表刷新。

## 安全与外观

- 不使用内联脚本、内联样式表、外部字体、CDN 和外部图片。Vite 产物只有同源的脚本和样式文件，满足 16 的内容安全策略。CodeMirror 的样式由 style-mod 注入：挂在普通文档里时它会插入 `<style>` 元素，被 `style-src 'self'` 拦下；挂在 shadow root 里时改用可构造样式表（`adoptedStyleSheets`），不受限制。因此编辑器和合并视图都挂在开放的 shadow root 中（`lib/shadowMount.ts`），CSS 变量穿过 shadow 边界继承，配色仍跟随主题。Vue 的样式绑定通过 CSSOM 设置，也不受限制。
- 所有服务端文字都以文本插入，只有 Markdown 渲染结果使用 `v-html`，且 markdown-it 已关闭原始 HTML。单元测试覆盖脚本标签、事件属性、`javascript:` 链接和图片。
- 主题跟随系统，顶栏可手动切换为浅色或深色，选择存于 `localStorage`。颜色全部是 CSS 变量，状态色在两种主题下都满足 WCAG 2.1 AA 对比度。
- 所有操作可用键盘完成，焦点样式可见，对话框打开时焦点移入，`Esc` 关闭并把焦点还给触发按钮。
- 界面是中文。几处共用的文字（状态名、操作名、错误说明）放在 `lib/states.ts`、`lib/format.ts` 等模块的表里，各页面自己的标签直接写在组件中。

## 测试

| 层次 | 内容 |
| --- | --- |
| 类型检查 | `vue-tsc --noEmit` |
| 单元（Vitest，jsdom） | 请求封装的 CSRF、幂等键与错误转换；会话分组；去重与按序合并；Markdown 的安全处理；状态文字；快照截断位置；记忆条目名称校验；消息组件的发送行为；配置表单的字段比较、冲突合并与浏览器原生校验 |
| 端到端（Playwright，Chromium） | 启动 `driver = "sim"`、`sim_echo = true` 的 `agent-os`（带 `embed-web`），走 A38–A43 的页面路径：登录失败与成功、新建并启动实例、发消息后看到已送达的回复、终端视图与 `timeline` 接口的拼接逐字节一致、HTML 和控制字符按文本显示、记忆条目新建、修改、冲突与删除、停止与归档的确认、页面没有内容安全策略违规和外部请求 |

CI 下载 Playwright 的 Chromium 运行端到端测试。本机已有 Chromium 时，在构建前端和带 `embed-web` 的后端后，可在 `web/` 执行 `AGENT_OS_E2E_CHROMIUM=/usr/bin/chromium pnpm run e2e`。

## CI 与发布

- `ci.yml` 增加 `web` 任务：安装 Node 22、按 `packageManager` 启用 pnpm、`pnpm install --frozen-lockfile`、类型检查、单元测试、构建。随后的 `e2e` 任务下载 `web/dist`，带 `embed-web` 构建 `agent-os`，安装 Playwright 的 Chromium 并运行端到端测试。
- `release.yml` 在打包前运行 `scripts/build-web.sh`，发行包中的 `agent-os` 因此带管理页，见[发行](release.md)。

## 与提案的差别

- 16 写的是 `cargo xtask build-web`。仓库的构建辅助都在 `scripts/` 下，这里改为 `scripts/build-web.sh`，作用相同。16 已同步。
- 侧栏状态用轮询更新，原因见上文。
- 概览页的“工作区用量”单独请求[工作区用量接口](admin-backend.md#工作区用量)，打开概览页时取一次，之后每 60 秒一次，不随详情每 5 秒刷新。卡片显示占用空间，小字显示文件数和统计时间。统计没有完成时数值后加“以上”，有跳过的挂载点时注明。节点离线或请求失败时显示“—”，鼠标悬停显示原因。16 的接口表里没有这个接口，已同步。
- 概览页另有一张“工具版本”卡片，显示本代挂载的工具版本和协商出的协议版本（[Runtime](runtime.md#工具版本)、A23），16 的卡片列表里没有它（自定）。
- 管理页使用[第三方后端](agent-backends.md)的 `/api/codex/accounts` 和[节点管理](nodes.md)的 `/api/node-invites`。服务也接受 [16 的接口表](../proposals/16-admin-console.md)中 `/api/accounts` 与 `/api/node-invitations` 的各项请求，退出登录和撤销邀请分别用 `DELETE .../{id}/login`、`DELETE .../{id}`。两套地址共用相同的登录、权限、审计和邀请状态。
- 计划中把界面文字集中到 `lib/strings.ts`，实际只把共用文字放在各模块的表里，见“安全与外观”。

## 实现记录

环境：Ubuntu 24.04 x86_64，Node 22，pnpm 10.28.0，Rust 1.97.0。

- `scripts/build-web.sh` 通过：`pnpm install --frozen-lockfile`、`vue-tsc` 类型检查、Vite 构建、Vitest 9 个文件 42 项单元测试。`tsconfig.node.json`（Vite、Vitest、Playwright 配置与端到端测试代码）也通过类型检查。
- 产物的 `index.html` 只引用同源的模块脚本和样式文件，没有内联脚本或样式。最大的分块是编辑器（CodeMirror 与合并视图），约 614 kB，按需加载，只在记忆页和设置页用到。
- `cargo build --features embed-web` 与 `cargo clippy --features embed-web --all-targets -- -D warnings` 通过。用 `sim` 驱动冒烟：`/` 返回 HTML、`Cache-Control: no-cache` 和 16 的内容安全策略头；`/assets/*.js` 为 `text/javascript` 并长期缓存；`/i/...` 等前端路径回退到 `index.html`；未知的 `/api/...` 仍返回 JSON 404。
- `tests/e2e/serve.sh` 的配置在本地能启动，管理员 `admin` / `secret123` 能登录。
- 第一次在 CI 跑端到端测试时，新建实例的“创建”按钮点了没有反应：CPU 和内存输入框的 `min`/`step` 让默认值（2 核、4096 MB）不满足浏览器的步长校验，表单被原生校验拦下。改为 CPU `min=0 step=any`、内存 `min=64 max=1048576 step=1`，与后端范围一致，并加了在 jsdom 中检查表单原生校验的单元测试。
- 第二次 CI 中发消息、看到回复、HTML 按文本显示都通过，但页面记录到一条内容安全策略违规：CodeMirror 挂在普通文档时往 `<head>` 插入 `<style>`（style-mod 只在 shadow root 中使用可构造样式表），编辑器的基础样式在正式页面里不会生效。改为挂在 shadow root 中，见“安全与外观”，并加了单元测试确认编辑器不再往文档插入样式。同一轮还修了端到端脚本中按钮名称的模糊匹配（“退出”也匹配到“最后退出码”）。
- 第三次 CI（提交 44f42b2）四个任务全部通过：Rust、PostgreSQL、前端，以及端到端 5 项（登录、新建并对话、终端拼接、记忆冲突合并、停止与归档），没有重试，页面没有内容安全策略违规和外部请求。
- 本环境无法下载 Playwright 的 Chromium，端到端测试只在 GitHub CI 的 `e2e` 任务中运行。为了在合并前跑 CI，`ci.yml` 的推送触发加上了 `wip/**` 分支。

限制：

- 本篇完成时没有在真实实例和真实 Codex 账号上用过页面，只用 `sim` 驱动联调。设备码登录流程只按接口约定实现，未与 OpenAI 实际走通（本环境无法访问）。
- 侧栏状态靠轮询，实例很多时请求量随之增加。

---

[管理端设计](../proposals/16-admin-console.md) · [管理端后端](admin-backend.md) · [提案索引](../proposals/README.md)


## 可选语音入口

启用 [GPT-Live](live.md) 后，顶栏显示“呼叫总管”，会话页显示“语音通话”。`LiveCall.vue` 展示接听实例、字幕和通话控制，`lib/live.ts` 管理麦克风、同源 WebSocket 和 PCM 播放。切换目标、挂断或离开页面时释放音频资源。

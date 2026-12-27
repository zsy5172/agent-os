---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-27
---

# 即时消息入口的实现

本篇记录 [22](../proposals/22-im-entry.md) 如何落到代码：入口和凭据、长连接任务、绑定、来信与附件、出站发送、飞书和企业微信两个适配器、管理端接口和页面。它建立在[管理端后端](admin-backend.md)、[管理 Agent 与实例间消息](main-agent.md)、[Runtime](runtime.md)、[存储](storage.md)和[执行节点](nodes.md)之上。提交、测试结果和限制在文末。

提案没有规定、由本实现自定的细节标了“（自定）”，汇总在[自定的默认值](#自定的默认值)。

## 范围

| 提案内容 | 本篇实现 |
| --- | --- |
| 入口和凭据 | `im_entries` 表，管理页增删改，密钥用本机密钥文件加密后入库 |
| 连接方式 | 每个启用的入口一个长连接任务，状态和停机区间供页面读取 |
| 绑定 | 复用 `instance_routes`，`im_chats` 记录发现的会话 |
| 谁能发消息 | 不设白名单。管理实例的绑定限定私聊和 `im_operators` 里的人，称呼放 `im_names` |
| 来信 | 先写 `events` 去重并确认，附件写进工作区后再写会话记录唤醒实例 |
| 附件 | 下载、按文件头判断格式、附件库、经节点写入 `/workspace/inbox/<消息 ID>/` |
| 能力声明与出站 | 适配器 trait 报告能力，出站发送任务按能力选择回复、直接发送和进度更新 |
| 飞书、企业微信 | 两个适配器，各自的长连接、收信映射、附件和发信 |
| 管理页 | 后端接口和“消息入口”页 |

不在本篇：回复里发文件、卡片和按钮、回调模式、个人微信，与提案的“暂不做”一致。

## 结构

```text
crates/agent-os/src/
├── im/
│   ├── mod.rs        # Gateway：按入口启动和停止连接任务，汇总状态
│   ├── adapter.rs    # Adapter trait、Capabilities、InboundMessage、SendRequest
│   ├── inbound.rs    # 绑定核对、管理实例限制、写 events、确认、附件流水线、发布会话记录
│   ├── attach.rs     # 下载、SHA-256、附件库、格式判断、文件名清理、留存清理
│   ├── outbound.rs   # 出站发送任务：按会话串行、限频、幂等、进度合并、状态结算
│   ├── secret.rs     # 本机密钥文件与 AES-256-GCM
│   ├── feishu/
│   │   ├── mod.rs    # 能力声明、收信和发信映射
│   │   ├── frame.rs  # 长连接帧 Frame 的手写 protobuf 编解码
│   │   ├── ws.rs     # 长连接：取地址、握手、心跳、重连、分包拼接、确认帧
│   │   └── api.rs    # tenant_access_token、回复、编辑、资源下载、错误分类
│   └── wecom/
│       ├── mod.rs    # 能力声明、收信和发信映射
│       ├── ws.rs     # 长连接：订阅、心跳、被踢处理、请求与回复帧
│       └── crypto.rs # 附件的 AES-256-CBC 解密
├── manage/im.rs      # Control 上的入口、绑定、指定人员和称呼操作，HTTP 共用
└── admin/im.rs       # HTTP 处理函数
web/src/views/ImView.vue  # “消息入口”页
```

`Gateway` 在服务启动时与 `Control` 一起创建，持有 `Store`、`Control` 和本机密钥。它读取 `im_entries` 中启用的入口，为每个入口启动一个连接任务和一个出站发送任务。管理页修改入口后，`Gateway` 停止旧任务再按新设置启动。

## 适配器接口

```rust
#[async_trait]
pub trait Adapter: Send + Sync {
    fn capabilities(&self) -> &Capabilities;
    /// 维持长连接，把收到的消息交给 sink。sink 返回后才向平台确认。
    async fn run(&self, sink: Arc<dyn InboundSink>, status: Arc<dyn StatusSink>) -> Result<(), AdapterError>;
    /// 按引用取回一个附件，写进 dest，返回平台给的文件名。
    async fn fetch(&self, msg_id: &str, r: &AttachmentRef, limit: i64, dest: &mut (dyn AsyncWrite + Unpin + Send)) -> Result<Option<String>, AdapterError>;
    async fn send(&self, req: &SendRequest) -> Result<SendOutcome, AdapterError>;
}
```

- `InboundMessage` 带入口名、会话键、会话类型、发送人 ID、是否机器人、是否 @ 了本机器人、正文、引用（平台消息 ID 或引用摘要）、附件引用列表、平台消息 ID。
- `SendRequest` 带出站记录 ID、会话键、原平台消息 ID、方式（回复原消息、直接发送、更新已发消息）、正文、请求键。
- `AdapterError` 分为几类：`RateLimited { retry_after }`、`Permanent { code }`（记 `failed`）、`UpdateExhausted`（编辑次数或时限用尽）、`Unknown`（发出后结果不明）、`Transient`（未发出，可以重试），以及连接任务用的 `Replaced`（被同一凭据的其他连接替换，不重连）和 `Auth`（凭据被拒，不重连）。入口层只按类别处理，不看平台错误码。
- `fetch` 返回平台在下载时给出的文件名（企业微信的 `Content-Disposition`），来信里已有文件名时以来信为准。
- 下载附件时适配器收到入口的单个附件上限，超过时返回 `Permanent { code: "too_large" }`；临时地址过期返回 `Permanent { code: "expired" }`。
- 适配器类型在 `im::Shared` 里注册。服务启动时注册内置类型，没有注册的类型在入口上显示“这个适配器在本版本中不可用”。测试注册模拟适配器 `mock`。

## 入口和密钥

- 表 `im_entries` 的密钥列存 `v1:` 加 Base64 的 `随机 12 字节 nonce ‖ 密文`，用 AES-256-GCM 加密，附加数据为入口名，防止把一个入口的密文挪到另一个入口（自定）。加密用 `ring::aead`，`ring` 已经随 rustls 进入依赖树，改为直接依赖。
- 密钥文件为 `<data_dir>/keys/im.key`，32 字节随机数，首次保存密钥时创建，权限 0600，目录 0700（自定）。启动时缺少或无法解密时，入口状态为“需要重新填写密钥”，不启动连接。
- 接口返回 `secret_set` 和 `secret_hint`（末 4 位），从不返回密钥。修改时整体替换，审计详情只记“密钥已更换”。
- 实例备份（[backup](backup.md)）不涉及数据库。数据库备份恢复到新机器时，需要同时恢复密钥文件，`agent-os admin` 的帮助和页面提示这一点。

## 收信流程

```mermaid
sequenceDiagram
    participant P as 平台
    participant A as 适配器
    participant I as inbound.rs
    participant S as Store
    participant W as 节点工作区
    P->>A: 事件
    A->>I: InboundMessage
    I->>S: 核对绑定和管理实例限制
    I->>S: 事务：写 events（去重）和 im_pending
    I-->>A: 返回
    A-->>P: 确认
    I->>A: fetch 附件
    I->>S: 存入附件库，记 event_attachments
    I->>W: inbox_put 写入工作区
    I->>S: 事务：写会话记录并唤醒，删除 im_pending
```

1. 会话不在 `im_chats` 时插入一行“未绑定”，丢弃消息。机器人发来的丢弃。绑定指向管理实例时，群消息丢弃，私聊发送人不在 `im_operators` 时更新 `im_rejections` 后丢弃。这些都不写 `events`，不下载附件。
2. 在一个事务里写 `events`（`source` 为入口名，`external_id` 为平台消息 ID，`ON CONFLICT DO NOTHING`）和 `im_pending`（事件序号、附件引用、正文、引用信息）。冲突说明是重推，直接返回成功，让适配器确认。事务失败时返回错误，适配器不确认，平台会重推。
3. `Store` 增加 `publish_inbound`，为已写入 `events` 的来信写会话记录（`timeline` 的 `message.in`）并唤醒，重复调用只写一次（自定）。现有的控制台和实例间消息仍用原来的 `insert_inbound`，行为不变。即时消息在第 2 步只写 `events`，附件就绪后才调用 `publish_inbound`，所以附件多的来信可能排在之后到达的来信后面。
4. 附件流水线按入口并发，每封来信内顺序处理。处理完或确定失败后写入会话记录。`message.in` 的负载增加 `route_label`（绑定名）、`quote`（引用摘要）、`attachments`（序号、平台类型、文件名、摘要、工作区路径、状态、说明、格式、大小）和 `im`（会话键、会话类型、平台消息 ID、回复令牌、收到时间、发送人 ID，出站发送用它找原消息）。每封来信写一条审计 `im.message.receive`，操作者为 `<入口名>:<用户 ID>`，只记字节数和附件数。
5. Main 或入口任务重启时扫描 `im_pending`，继续未完成的附件处理。同一 Main 内已在处理的来信只由原任务写入工作区。飞书凭消息 ID 可以补下，企业微信的一次性地址和密钥仅在内存中，Main 重启后未下载的记为过期。

`render.rs` 的 `message.in` 增加两处：`on` 之后优先用 `route_label`，没有时仍用来源；正文前按序输出附件行和引用摘要行，格式与提案相同。回放读取的是会话记录，附件行已在负载里，不读取文件。

补充：入站受理用 `im_inbound_receipts`，先按入口、适配器、平台应用或机器人 ID、平台消息 ID 查重，再读取当前绑定。受理凭据、来信和待处理附件记录同事务提交；平台重推不重新选路。迁移 11 为当前已配置入口从旧来信回填凭据：旧数据只记录入口名，回填假设这些来信来自该入口当前配置的应用或机器人。已有跨实例重复时用最早的一封建立凭据，不重写或撤销历史。每个机器人只支持一个启用的入口。新建、启用或更换机器人时，同一个 Main 检查适配器和 App ID 或 Bot ID，重复启用返回 409 `bot_already_enabled`。允许保留停用的备用入口。升级不自动停用旧入口，已有的重复配置或其他 Main 上的连接需要管理员自行停用。

## 附件

- **下载**。先写到附件库目录下的临时文件，边写边算 SHA-256 并累计大小，超过入口设置的上限立即中止并删除临时文件。完成后按摘要改名为 `<data_dir>/attachments/<前两位>/<摘要>`，已存在时删除临时文件。可重复读取的资源遇到临时错误会在 1、2 秒后重试，遇到限流优先使用平台指定的间隔。最多重试两次，单次等待超过 30 秒时直接报告失败（自定）。一次性临时地址不重试。
- **格式判断**（自定）。按文件头识别 PNG、JPEG、GIF、WebP、PDF、ZIP（含 Office 文档）、Ogg、MP4/MOV（`ftyp`）、WAV；前 8 KB 是合法 UTF-8 且没有 NUL 时记为 `text/plain`；其他记“未知类型”。只有前四种在页面上显示缩略图。
- **文件名**（自定）。取平台给的文件名，按 Unicode 去掉 `/`、`\`、NUL 和控制字符，去掉开头的点和空白，截到 120 字节（不切断字符）。结果为空或平台没给时用 `<序号>.<按格式推断的扩展名>`，判断不出格式时不加扩展名。同一目录已有同名文件时在扩展名前加 `-2`、`-3`。
- **写入工作区**。`WsOps` 增加 `inbox_put(message_id, name, offset, data, last)`，按 4 MiB 分块写入（自定）。本机实现从工作区句柄用 `openat2`（`RESOLVE_BENEATH`、`NO_SYMLINKS`、`NO_XDEV`）逐层打开或创建 `inbox/<消息 ID>/`，先写 `.<文件名>.part`，最后一块写完 `fsync` 后用 `renameat2(RENAME_NOREPLACE)` 改成正式文件名，已存在时依次试 `-2`、`-3`，不覆盖实例自己的文件。远端节点的 `Req::Workspace` 增加 `WsAction::InboxPut`，将每块继续分成最多 512 KiB 的小块，分别用 Base64 编码，确保加上 JSON 字段后每个请求都在节点的 1 MiB 帧上限内。仅最后一次请求带结束标记，节点端调用同一个函数（自定）。不升节点协议版本：旧节点不认识这个请求时返回错误，附件行按写入失败注明原因。
- **等待写入**。节点离线（工作区操作返回 `node_offline`）时，`im_pending` 保留，每 30 秒重试，期间来信不进入会话记录。本机工作区在实例停用时也能写，不必等启动（自定）。空间不足或安全写入拒绝时记下原因，按提案写附件行后发布来信。
- **留存**（自定）。网关每小时清理一次：按摘要自最近一次成功下载起满 30 天，且没有待处理来信或原生媒体引用时删除，`attachments.purged_at` 记删除时间。同一附件再次下载会刷新 `created_at`。读取已删除的原件返回 410。

## 出站发送

- 发送任务按入口轮询 `outbox` 中 `route` 等于入口名且状态为 `queued` 的记录，按来信里的会话键分队列串行发送，一批最多并行处理 16 个会话（自定）。机器人被移出群时，未发出的回复记为 `failed`，错误码为 `chat_unavailable`。新出站记录通过 `Store` 的进程内广播唤醒，不必等轮询。
- 方式选择：原来信的时间加 `reply_window` 未过期时回复原消息，否则直接发到会话并在正文前加“回复：<原消息开头 30 字>”（自定）。`proactive` 为 `none` 且窗口已过时，记录保留 `queued`，`im_deliveries.waiting_contact` 置真，收信流程在发布下一封来信前先触发这些记录发送。
- 进度：同一来信的 `progress` 在 10 秒窗口内只发最后一条，被合并的记录状态为 `delivered`、`im_deliveries.mode` 为 `merged`（自定）。第一条按回复发出并记下平台消息 ID，之后用“更新已发消息”。编辑次数或流式时限用尽，或适配器返回已用尽时，`im_deliveries.update_exhausted` 置真，后续进度记 `failed`（错误码 `update_exhausted`）不再发送。同批里已有最终回复时，前面仍在排队的进度也合并。平台是流式的时候，最终回复用同一条流式消息收尾。
- 请求键：`idempotent_send` 为真时用 `ao-<入口名>-<出站记录 ID>`，长度超过平台上限时用它的 SHA-256 前 32 位十六进制（自定）。每次交给适配器前先持久化 `im_deliveries.attempt_mode`。适配器明确未接受时可以退避重试。回执未知或重启后发现未结算尝试，只有非进度消息在请求键仍有效且原发送方式不变时才会重试。去重有效期从出站记录的时间起算，每次重试前重新判断，超期后记 `unknown`。投递状态和尝试清理在同一事务结算。
- 限流：同一会话在滚动窗口内，飞书每秒最多发送 5 次，企业微信每分钟 30 次且每小时 1000 次。达到上限只推迟该会话的发送。平台返回 `RateLimited` 按 `retry_after` 暂停该会话队列，没有时按 1、2、4、8 秒退避，最长 60 秒（自定）。
- 长度：超过 `max_text_bytes` 时在 UTF-8 字符边界截断并追加说明和会话页链接。
- `outbox.status` 允许 `failed`，`store.rs` 中出站状态的校验同步放开。会话分页和 SSE 的 `update` 事件向管理页提供已知的 `error_code`（平台数字码、HTTP 状态码或固定的错误名称），不展示适配器的原始错误文字。
- 不能主动发的平台：窗口外的回复记 `im_deliveries.waiting_contact = 1`。同一路由收到新信时，收信流程在发布新信前先按新信发出这些回复，`mode` 记为 `backlog`。

## 飞书适配器

- **令牌**。`POST https://open.feishu.cn/open-apis/auth/v3/tenant_access_token/internal`，剩余不足 30 分钟时刷新，HTTP 401 或令牌失效错误时立即刷新重试一次。
- **长连接**。按 [oapi-sdk-go `9e68d3f` 的 ws 包](https://github.com/larksuite/oapi-sdk-go/tree/9e68d3f/ws)：`POST https://open.feishu.cn/callback/ws/endpoint`，正文为 `AppID` 和 `AppSecret`，取得连接地址和 `ClientConfig`（重连次数、重连间隔、重连随机量、心跳间隔）。帧是 protobuf 消息 `Frame`（`SeqID`、`LogID`、`service`、`method`、`headers`、`payload_encoding`、`payload_type`、`payload`、`LogIDNew`）。字段少，在 `frame.rs` 里手写编解码，不引入 protobuf 依赖（自定）。
- **帧处理**。控制帧处理 `ping`/`pong`，按 `PingInterval` 发送 `ping`。数据帧按头部 `type` 区分 `event` 和 `card`，首版只处理 `event`，`card` 回 200 不处理。按 `message_id`、`sum`、`seq` 拼接分包。处理完把原帧的 `payload` 换成 `{"code":200}`，头部加 `biz_rt`，原样发回作为确认。处理出错时回 `{"code":500}`。
- **收信**。只处理 `im.message.receive_v1` 和机器人进群、退群事件。正文按 `message_type` 解析：`text` 取 `text` 并替换 `@_user_N`；`post` 优先读 `content_v2`，没有时读 `content`，转纯文本，`img`、`media` 转附件引用；`image`、`file`、`audio`、`media` 转附件引用；`sticker`、`merge_forward` 等写成说明。
- **附件**。`GET /open-apis/im/v1/messages/{message_id}/resources/{key}?type=image|file`，响应体流式写入。
- **发信**。回复用 `POST /open-apis/im/v1/messages/{message_id}/reply`，正文为富文本 `md` 段落，超过 30 KB 改 `text`；直接发送用 `POST /open-apis/im/v1/messages?receive_id_type=chat_id`；更新用 `PUT /open-apis/im/v1/messages/{message_id}`。请求键放 `uuid`。
- **基地址**。适配器工厂带开放平台基地址，服务启动时注册的 `feishu` 用 `https://open.feishu.cn`。测试用同名注册替换为指向本地模拟服务的工厂。国际版 Lark（`open.larksuite.com`）这一版不支持。
- **机器人身份**。连接前用令牌调 `GET /open-apis/bot/v3/info` 取机器人的 `open_id`，群消息的 `mentions` 里有这个 `open_id` 才算 @ 了机器人。
- **重连参数**（实现时确定）。适配器使用服务端下发的 `PingInterval`（秒，默认 120）和 `ReconnectNonce`（秒，默认 30）：连上后断开时，先等 0 到 `ReconnectNonce` 秒的随机时长再交回网关；之后的重连间隔和次数按网关的退避（1 秒起、最长 60 秒、不限次数），不使用服务端的 `ReconnectInterval` 和 `ReconnectCount`。两倍心跳间隔加 5 秒内没有收到任何帧时视为断线。`pong` 帧带新的 `ClientConfig` 时按新值调整心跳。
- **取地址和握手的错误**（实现时确定）。`/callback/ws/endpoint` 返回 HTTP 非 200、`code` 为 1（系统繁忙）或 1000040343（内部错误）时为暂时失败；1000040350（连接数达到上限）为暂时失败并在状态里写明原因；其他非 0 的 `code` 为凭据被拒，不再重连。握手失败时读响应头 `Handshake-Status`：403 为凭据被拒，其他为暂时失败。令牌接口返回非 0 的 `code` 也按凭据被拒处理。
- **分包缓存**。同一 `message_id` 的分包缓存 5 秒，超时没拼齐就丢弃且不确认，由平台重推。
- **正文长度**。能力里的 `max_text_bytes` 取 140,000 字节，比纯文本的 150 KB 上限留出 JSON 转义的余量。
- **令牌失效**。错误码 99991661、99991663 视为令牌失效，刷新后重试一次。
- **下载**。响应头 `Content-Length` 超过上限时不读正文，直接返回 `too_large`。接口错误码按发信的规则分类。
- **说明行**。`sticker` 写成一个注明“表情包不能下载”的附件；`merge_forward`、`interactive`、`share_chat`、`share_user`、`location` 等写成正文里的一行说明，例如“[合并转发的消息，内容不能读取]”。
- **错误分类**。230020、HTTP 429 和 99991400 为 `RateLimited`，`retry_after` 取 `x-ogw-ratelimit-reset`；230002、230013 为 `Permanent`；230072（编辑次数用尽）和 230075（超出可编辑时间）报告给出站任务停止更新；连接错误在请求发出前为 `Transient`，发出后为 `Unknown`。其他非 0 错误码为 `Permanent`，HTTP 5xx 为 `Unknown`。

## 企业微信适配器

- **长连接**。连接 `wss://openws.work.weixin.qq.com`，发送 `{"cmd":"aibot_subscribe","headers":{"req_id":…},"body":{"bot_id":…,"secret":…}}`，`errcode` 为 0 后进入正常状态。每 30 秒发送 `ping`。收到被踢事件时状态置为“被其他连接替换”，任务停止，不重连，等管理员在页面上重新启用。其他断线按 1 秒起、最长 60 秒退避重连（自定）。
- **收信**。处理 `aibot_msg_callback`。`chattype` 为 `single` 时会话键 `u:<from.userid>`，为 `group` 时 `g:<chatid>`。`text` 去掉开头的 `@机器人名`；`mixed` 的文字拼接为正文，图片转附件引用；`image`、`file`、`video` 转附件引用；`voice` 的转写文字作为正文，加“[语音转写]”；`quote` 转引用摘要。
- **附件**。下载地址只在内存中，收到消息后立即排队下载。用每项自带的 `aeskey` 做 AES-256-CBC 解密，IV 为 `aeskey` 前 16 字节，去除 PKCS#7 填充，填充不合法时记下载失败。解密用 RustCrypto 的 `aes` 和 `cbc` 两个 crate，是新增依赖（自定）。
- **发信**。回复用 `aibot_respond_msg`，带原回调的 `req_id`，正文为 Markdown。进度用同一 `req_id` 的流式消息，`stream.id` 取出站记录 ID 派生，10 分钟后不再更新。超过 24 小时或原 `req_id` 已失效时，用 `aibot_send_msg` 直接发到会话。`req_id` 在 `im_deliveries` 中保存，Main 重启后仍可回复。每条请求等待同一 `req_id` 的应答帧，超时为 `Unknown`。
- **限流**。能力声明每会话 30 条/分钟、1000 条/小时，由出站发送任务按能力在本地计数，达到时暂停该会话队列，不等平台报错（自定；第 2 批起计数放在出站任务，适配器不再重复计数）。平台回执的 45009（调用频率超限）为 `RateLimited`。
- **地址和心跳**（实现时确定）。适配器工厂带长连接地址和心跳间隔，服务启动时注册的 `wecom-bot` 用 `wss://openws.work.weixin.qq.com` 和 30 秒。测试用同名注册替换为本地模拟服务和更短的心跳。两倍心跳间隔加 5 秒内没有收到任何帧时视为断线。
- **订阅和回执**。帧格式按企业微信官方 Node.js SDK（`@wecom/aibot-node-sdk` 1.0.7，MIT）核对：请求帧为 `{"cmd","headers":{"req_id"},"body"}`，回执帧没有 `cmd`，按 `req_id` 对应。订阅、心跳和主动发送的 `req_id` 为 `<cmd>_<毫秒时间>_<随机串>`；回复用原回调的 `req_id`。订阅回执 `errcode` 非 0 按凭据被拒处理，不再重连。每个请求等 5 秒回执，超时为 `Unknown`；连接未建立时为 `Transient`。
- **被替换**。收到 `aibot_event_callback` 且 `event.eventtype` 为 `disconnected_event` 时返回 `Replaced`。`enter_chat` 事件让私聊会话出现在未绑定列表，不发欢迎语。群会话在第一次收到 @ 消息时出现。
- **收信细节**。群里只有 @ 机器人的消息才会推送，所以群消息都算 @ 了机器人；正文开头的 `@名字` 按“`@` 加到第一个空白为止”去掉。`mixed` 的图片在正文对应位置写“[附件 N]”。`quote` 按类型写成摘要：文字和语音取内容，图片、文件、视频写“[图片]”等，`mixed` 取其中的文字。带 `compat_info` 的消息照常处理。
- **附件解密**。`aeskey` 为 Base64 编码的 32 字节密钥。PKCS#7 填充按 32 字节块计算（官方 SDK 同样处理），填充值须在 1–32 之间且各填充字节相同。下载时边收边解密，留住末尾两块到最后再去填充。文件名取下载响应头 `Content-Disposition` 的 `filename*=UTF-8''…` 或 `filename=…`，没有时按格式推断。
- **流式回复**。进度的第一条用 `aibot_respond_msg` 发 `stream`，`stream.id` 为 `ao<出站记录 ID>`，`finish` 为假；之后的进度用同一 `stream.id` 刷新内容；最终回复在流式窗口内时用同一 `stream.id` 加 `finish` 为真收尾。没有进度时最终回复发 `markdown`。回复原消息失败（回执 `errcode` 非 0 且不是限流）时改用 `aibot_send_msg` 直接发到会话一次。
- **会话键和主动发送**。`u:<userid>` 对应 `chat_type` 1、`chatid` 为用户 ID；`g:<chatid>` 对应 `chat_type` 2。

## 管理端接口

| 方法与路径 | 作用 |
| --- | --- |
| `GET /api/im/entries`、`POST /api/im/entries` | 列出入口及连接状态；新增入口 |
| `PUT /api/im/entries/{name}`、`DELETE /api/im/entries/{name}` | 修改（含替换密钥、启停、附件上限）；删除（须先解除全部绑定） |
| `GET /api/im/chats?entry=` | 已绑定和未绑定的会话 |
| `PUT /api/im/chats/{entry}/{key}/binding`、`DELETE` 同一路径 | 绑定到实例并命名；解除绑定 |
| `GET`、`PUT /api/im/chats/{entry}/{key}/operators` | 管理实例绑定的指定人员，正文为 `{"user_ids": [...]}` |
| `GET /api/im/rejections?entry=` | 最近被拒绝的发送人 |
| `GET`、`PUT /api/im/names/{entry}` | 称呼，正文为 `{"names": {用户 ID: 称呼}}` |
| `GET /api/instances/{id}/attachments/{digest}` | 读取附件原件，图片返回缩略图用的原图和固定 MIME，其他类型以下载返回 |

都走 16 的登录、CSRF 和 Origin 检查，只接受网页管理员，按 `Control` 的操作者写审计。`PUT` 和 `DELETE` 本身幂等，指定人员和称呼都是整体替换；新增入口按入口名唯一，重复提交返回 `entry_exists`，所以不另用幂等键（自定）。只能绑定已发现的会话。绑定表单提示外部会话成员可见回复，附件会保存到实例工作区。绑定到管理实例时拒绝群会话。`agent admin` 不增加对应命令。

会话状态有三种：`unbound`、`bound`、`unavailable`（机器人被移出群，路由保留）。

即时消息路由与实例设置里的消息入口共用 `instance_routes`（自定）：

- 实例设置修改入口列表时，只替换不属于即时消息入口的路由（不以某个入口名加冒号开头）。手写以入口名加冒号开头的路由会被拒绝，须在消息入口页绑定。
- 归档实例时解除它的即时消息绑定，会话回到 `unbound`，指定人员一并删除。这些路由不写进 `archived_routes`，恢复归档时不还原。

“消息入口”页按入口分区：凭据和启停、连接状态与最近错误、未绑定会话（绑定按钮选实例）、已绑定会话、管理实例绑定的指定人员与被拒绝的发送人、称呼。会话视图的来信气泡列出附件，图片显示缩略图。

## 数据表

迁移 10（SQLite 与 PostgreSQL 同时增加）：

| 表或列 | 字段 |
| --- | --- |
| `im_entries` | `name` 主键、`adapter`、`public_id`（App ID 或 Bot ID）、`secret`、`max_attachment_bytes`、`enabled`、`updated_at`、`updated_by` |
| `im_chats` | `entry`、`chat_key`（联合主键）、`kind`、`label`、`first_seen`、`state` |
| `im_operators` | `route`、`user_id`、`added_at`、`added_by` |
| `im_names` | `entry`、`user_id`、`name` |
| `im_rejections` | `route`、`user_id`、`last_at`、`count` |
| `im_pending` | `event_seq` 主键、`entry`、`payload`（附件引用和引用信息，不含企业微信的临时下载地址和密钥）、`created_at` |
| `im_inbound_receipts` | 入口、适配器、平台应用或机器人 ID、平台消息 ID → 首次受理的 `events.seq` |
| `im_deliveries` | `outbox_id` 主键、`platform_msg_id`、`reply_token`（企业微信 `req_id`）、`mode`、`updates`、`update_exhausted`、`waiting_contact`、`error_code`、`attempt_mode` |
| `attachments` | `digest` 主键、`mime`、`size`、`created_at`、`purged_at` |
| `event_attachments` | `event_seq`、`idx`（联合主键）、`platform_kind`、`file_name`、`digest`、`workspace_path`、`state`、`note` |

企业微信附件的下载地址和 `aeskey` 是临时凭据，只在内存队列中，不写 `im_pending`（自定）。Main 在下载前重启时这些附件记为过期。

## 测试

| 验收 | 测试 |
| --- | --- |
| A91 | `tests/a91_im_entry.rs`：用实现 `Adapter` 的模拟适配器跑完整收信流程，检查密钥加密、接口不回显密钥、未绑定和机器人消息、去重和确认时机、正文不触发管理接口 |
| A92 | `tests/a92_im_bindings.rs`：重复启用机器人、绑定冲突、换绑、归档释放、管理实例绑定的群会话和指定人员、审计 |
| A93 | `tests/a93_im_outbound.rs`：三组能力的模拟适配器，覆盖回复、直接发送、进度合并和更新上限、请求键重发、`unknown`、`failed`、按会话限流、积压后发出、引用作答、截断 |
| A94 | `tests/a94_im_attach.rs`、`tests/a74_remote_execution.rs`：本机和模拟远端节点的写入、文件名清理、格式判断、上限、去重、节点离线和停用时的等待、空间不足、页面读取的响应头；检查模型请求不含文件字节 |
| A95 | `tests/a95_feishu.rs`：本地 WSS 模拟飞书长连接和 HTTP 接口，覆盖帧编解码、分包、心跳、重连参数、确认帧、各消息类型、资源下载、错误分类。真实应用的实测另记 |
| A96 | `tests/a96_wecom.rs`：本地 WSS 模拟智能机器人长连接，覆盖订阅、心跳、被踢、各消息类型、AES-256-CBC 解密、24 小时内外的发送方式、流式进度、本地限流。真实机器人的实测另记 |

前端的 `web/tests/e2e/im.spec.ts` 在窄屏下用拦截的接口走一遍“消息入口”页：新建和修改入口（密钥只写不回显，修改时留空不提交）、群会话绑定到普通实例（管理实例不出现在选项里）、私聊绑定到管理实例、从被拒记录加入指定人员、设置称呼、解除绑定。换绑没有单独的操作，用解除后再绑定完成。会话视图来信气泡的附件显示由 `web/tests/unit/imAttachments.test.ts` 覆盖判断规则（哪些显示缩略图、哪些可下载、说明行和地址），`web/tests/e2e/admin.spec.ts` 使用模拟的会话记录验证 `written` 附件的缩略图、下载链接和投递失败的原因。

## 自定的默认值

1. 密钥用 `<data_dir>/keys/im.key` 加 AES-256-GCM 加密，附加数据为入口名。
2. 来信在附件写入工作区后才进入会话记录，`insert_inbound` 拆成两步。
3. 附件库从同一内容最近一次成功下载起保留 30 天。
4. 文件名清理规则和 120 字节上限，同名加 `-2` 后缀。
5. 按文件头识别的格式清单。
6. 窗口外直接发送时正文前加“回复：<原消息开头 30 字>”。
7. 限流退避 1、2、4、8 秒，最长 60 秒；企业微信在本地按平台上限计数。
8. 飞书帧手写编解码，不引入 protobuf 依赖；企业微信解密新增 `aes`、`cbc` 依赖。
9. `WsAction::InboxPut` 的分块内容由 Base64 编码后随工作区请求发送。
10. 企业微信附件的临时地址和密钥只在内存中，Main 在下载前重启即记为过期。
11. 管理接口不用幂等键，靠 `PUT`、`DELETE` 的语义和入口名唯一。
12. 即时消息路由与实例设置的入口共用 `instance_routes`：实例设置只替换非即时消息路由，归档解除绑定且恢复时不还原。

## 实现进度

| 批次 | 内容 | 测试 |
| --- | --- | --- |
| 1 | 迁移 10、密钥加密（`im/secret.rs`）、入口与绑定的管理接口（`manage/im.rs`、`admin/im.rs`）、实例路由与即时消息路由的隔离 | `tests/a92_im_bindings.rs`，SQLite 和 PostgreSQL 16 本地通过 |
| 2 | 适配器接口、网关、收信与附件流水线、工作区分块写入（本机和节点）、出站发送、附件读取接口、附件行渲染 | `tests/a91_im_entry.rs`、`a93_im_outbound.rs`、`a94_im_attach.rs` 用模拟适配器，SQLite 和 PostgreSQL 16 本地通过。远端节点的分块写入和节点离线时的等待只有单元级代码路径，没有自动测试 |
| 3 | 飞书适配器：令牌、长连接帧编解码、心跳、分包、确认帧、收信映射、资源下载、发信与错误分类 | `tests/a95_feishu.rs` 用本地模拟的开放平台 HTTP 接口和长连接，SQLite 和 PostgreSQL 16 本地通过。真实飞书应用尚未实测 |
| 4 | 企业微信智能机器人适配器：订阅、心跳、被替换、收信映射、附件下载与 AES-256-CBC 解密、回复、流式进度、主动发送；`fetch` 返回平台文件名 | `tests/a96_wecom.rs` 用本地模拟的长连接和下载服务，SQLite 和 PostgreSQL 16 本地通过。真实机器人尚未实测。回归还验证了消息重推跨绑定，以及模拟平台收帧但不回执后停止与重建投递任务：未结算的任务变为未知，不重发。这不是强杀 Main 进程的实测 |
| 5 | 管理页“消息入口”（`web/src/views/ImView.vue`、`web/src/api/im.ts`，7cd1c6e）：入口与凭据、启停、连接状态、未绑定和已绑定会话、绑定与解除、管理实例的指定人员与被拒记录、称呼 | `web/tests/e2e/im.spec.ts`。2026-12-21 在云端跑过前端类型检查和单元测试（50 个）通过；端到端测试因环境不能下载测试浏览器未在云端运行。会话视图来信气泡的引用摘要、附件缩略图（PNG、JPEG、GIF、WebP）、其他附件的下载链接和失败说明，发送人后显示绑定名（`web/src/lib/imAttachments.ts`），2026-12-21 补上，类型检查、构建和单元测试（53 个）在云端通过 |

---

[返回提案 22](../proposals/22-im-entry.md)

---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-27
---

# 原生媒体输入实现 · 图片、音频和 PDF

按 [23 · 读取图片、音频等二进制文件](../proposals/23-media-input.md) 实现。原生实例里的 Agent 用 `agent attach` 把本机的图片、音频和 PDF 交给模型。入口收到的附件仍只给路径，不自动发给模型。Codex 使用自己的文件工具，不经过这里。标注“（自定）”的做法由本实现决定。

代码在 `crates/agent-os/src/media.rs`（类型判断、检查和规整，实例和宿主共用）、`guest/cli.rs`（`agent attach`）、`runtime/host_api.rs`（接收和入库）、`runtime/provider.rs`（请求里的媒体段）、`store/timeline.rs`（附件库）和 `admin/im.rs`（管理页读取附件）。

## 命令

```text
agent attach PATH...          最多 20 个文件
agent attach --id a<N>        再次附带已保存的附件，不读文件
```

每个成功的文件写一条 `attachment` 会话记录，输出它的说明行。记录和说明行里的路径是绝对路径：相对路径按命令所在目录补全，不解析符号链接（自定）。

```text
[image a7: /workspace/shots/login.png, image/png, 1.4 MB, 2048x1152（原图 3840x2160）]
[audio a8: /workspace/inbox/m42/2.mp3, audio/mpeg, 640 KB, 0:42]
[pdf a9: /workspace/inbox/m42/3.pdf, application/pdf, 1.2 MB]
```

一个文件失败时写一行原因，其他文件照常保存，退出码 1。主后端不是原生时退出码 3，宿主不可达时 75 或 76。

## 连接配置

```toml
[[model_connections]]
name = "default"
kind = "openai"
models = ["text-model", "vision-model", "omni-model"]
media = { "vision-model" = ["image", "pdf"], "omni-model" = ["image", "audio"] }
max_request_attachments = 50
max_request_attachment_bytes = "20MiB"

[model_connections.media_limits.image]
max_bytes = "5MiB"
tokens = 1600
[model_connections.media_limits.audio]
max_seconds = 120
max_bytes = "20MiB"
tokens_per_second = 25
[model_connections.media_limits.pdf]
max_bytes = "20MiB"
bytes_per_token = 100
```

- `media` 没有列出的型号不接受附件，`agent attach` 直接报错。声明了接口不能携带的类型时，配置校验报错：

  | 类型 | `openai` | `anthropic` | `responses` |
  | --- | --- | --- | --- |
  | `image` | 可以 | 可以 | 可以 |
  | `audio` | 可以 | 不可以 | 可以 |
  | `pdf` | 可以 | 可以 | 可以 |

- 上例的数值就是默认值。个数、字节数和秒数只能调低，不能是 0；估算 token 的三项可以调高或调低，不能是 0。没有写出的项用默认值。媒体上限对一个连接里的所有型号有效（自定）。
- 字节数写整数，或带 `KiB`、`MiB` 的字符串（自定）。
- `max_request_attachment_bytes` 比较的是完整的实际请求 JSON，含 Base64、文字和结构，不是原文件总长（自定：提供方限制的是请求大小）。没有附件的请求不受它限制。
- 连接已有的配置照常有效，只写过 `["image"]` 的不用改。
- 附带的文件会交给这个连接的模型服务。示例配置里写明了这一点；连接只在配置文件里设置，管理页没有对应的设置页，所以提示写在示例配置里（自定）。

## 从文件到附件库

1. CLI 先向宿主取当前型号接受的类型和上限（`attach limits`）。一种都不接受时报“当前模型不接受附件”，不读文件。
2. CLI 以 `O_NONBLOCK` 打开文件，只接受普通文件，不超过 32 MiB，按文件头判断类型，不看扩展名：

   | 类型 | 文件头 | 检查 |
   | --- | --- | --- |
   | 图片 | PNG、JPEG、GIF、WebP | 边长不超过 16384、总像素不超过 4000 万；解码后最长边缩到 2048，GIF 取第一帧，编码为 PNG，超过 2 MiB 改 JPEG（质量 85，透明处铺白底） |
   | 音频 | `RIFF…WAVE`；MP3 的 ID3 标签或连续两个有效的帧头 | 读出时长，不超过上限。不转码 |
   | PDF | `%PDF-` | 不渲染，不数页 |
   | 视频 | MP4、QuickTime、WebM、Matroska、AVI 的文件头 | 报“当前模型不接受 video” |
   | 其他音频 | Ogg、FLAC、M4A、AAC 的文件头 | 报“当前模型只接受 wav、mp3” |

   其他文件报“不支持的文件类型”，并提示文本用 `cat` 读。
3. 时长（自定的读法）：
   - WAV 取 `fmt ` 块的每秒字节数和 `data` 块的长度。`data` 的长度写成 0 或全 1（边录边写的文件）时，用文件剩下的长度。
   - MP3 跳过开头的 ID3v2 标签，从第一个有效帧起逐帧累加采样数，可变码率也准确。帧之间最多容忍 64 KiB 的杂项数据，一个有效帧都没有时按读不出时长失败。
4. 规整后的内容经 bridge 分块传回，每块 512 KiB。`attach begin` 带上类型和要素（图片的原图宽高、音频的秒数）。同一实例同时只能有一个上传，全部实例的在途上传合计不超过 64 MiB（自定），超出时请稍后再试。
5. 宿主不解码。它核对文件头和 `begin` 声明的类型一致、字节数不超过该类型的上限、当前型号接受这个类型。图片再核对 PNG、JPEG 头里的宽高；音频核对声明的秒数大于 0 且不超过上限。实例伪造秒数只影响它自己的长度估算。
6. 编码后已经超过每次请求上限的文件直接拒绝并说明原因（自定）：它永远不会被发送。
7. 内容按 SHA-256 写进 `attachments/`，文件与目录落盘后才提交会话记录。失败可能留下没有引用的文件，不会留下缺少文件的记录。

旧版 CLI 仍用 `attach check` 和不带类型的 `begin`，按图片处理，所以升级 Main 后还没重启的实例照常能附带图片。

原生记录引用的内容不受即时消息附件的留存清理影响。备份数据库时要同时备份 `attachments/`，工作区归档不包含它。内容丢失时不会重新读取实例里的原文件，模型收到“附件内容不可用”。

## 进入请求

说明行是终端文字的一部分，逐字节与管理端“终端”视图相同（A40）。含附件的 user 消息改为分段，在说明行之后插入：

| 类型 | `openai` | `anthropic` | `responses` |
| --- | --- | --- | --- |
| 图片 | `image_url`，`data:` URL | `image`，base64 | `input_image`，`data:` URL |
| 音频 | `input_audio`，`data` 为 base64，`format` 为 `wav` 或 `mp3` | 无 | `input_audio`，`audio_url` 为 `data:` URL |
| PDF | `file`，`file_data` 为 `data:` URL | `document`，base64 | `input_file`，`file_data` 为 `data:` URL |

- PDF 的 `filename` 取路径最后一段，不以 `.pdf` 结尾时补上（自定）。
- 工具模式下工具结果只放文字，附件放在其后的 user 内容里。
- 从最新的附件往前取，直到个数或请求大小用完。没有附带的，在说明行后加一行 `[a3 未附带（超出请求预算），重新附带: agent attach --id a3]`，只出现在请求里。
- 当前型号不接受的类型只留说明行，不加这一行。换回接受它的型号后恢复附带。
- 估算窗口占用时，本次会附带的附件按连接的设置计入：图片每张 1600 token，音频每秒 25 token（不足一秒按一秒），PDF 每 100 字节 1 token。
- 摘要请求沿用主请求时附件原样在内；单独的摘要请求只有文字。
- `media.attempt` 记录每次请求的位置、配置修订、附件摘要和处理结果（附带、超出预算、不接受、内容缺失、被拒），不含文件内容。

## 提供方拒绝附件

带附件的请求返回 400、413、415 或 422，并且错误是下面之一时，算作因附件被拒：

- 413，请求太大；
- 错误码是已知的图片或音频错误码；
- `invalid_request_error` 的说明里提到本次附带的类型（`image`、`audio`、`pdf`、`document`、`file`）以及格式、尺寸、时长、页数、解码、大小一类的词。提到上下文长度的按[上下文超长](runtime.md#请求失败)处理。

说明里提到附带的类型并且写着不支持时，5xx 也算（自定）：有的本地服务这样回答，退避重试没有用。

处理办法：

1. 从新附带的附件里去掉说明点名的类型，再重试（自定）。说明没有点名时每次去掉一类，按音频、PDF、图片的顺序：支持的型号越少，越可能是原因。“expected …”“supported values are …”后面列的是可以用的类型，不算点名。这样一起附带的几个文件里有一个不能用时，其余的仍能读到。413 是请求整体太大，新附带的一次全部去掉。
2. 同一个连接和型号之前成功带过的附件不算新的；换过型号、没有成功记录时，窗口里的附件都算新的。新的都去掉后仍因附件被拒，再按同样的顺序去掉带过的（自定）。每次重试至少少一个附件，最后的请求里没有附件，不会再因此失败。
3. 其他的 400、404、415、422 看不出是不是附件的问题：有新附带的附件时，把它们一起去掉再试一次（自定）。成功了才记为被拒；仍然失败就照常报告错误，附件不受影响。各家服务对不支持的附件写法不一，不试这一次，实例会停在同一个错误上。
4. 被拒的附件在这个窗口里不再发给这个连接和型号。请求里的说明行后加一行 `[a9 未附带（提供方拒绝：原因），重新附带: agent attach --id a9]`。预算省略的附件不在重试里补上来。

原因取提供方错误的说明，最多 200 个字符，去掉换行和 40 个字符以上的连续 Base64 片段，免得把文件内容写进记录（自定）。

## 管理页

会话的对话视图显示图片缩略图、音频播放控件和 PDF 的下载链接，下面是说明行；终端视图只有说明行。内容从 `GET /api/instances/{id}/attachments/{digest}` 读取，只能读到属于这个实例的附件。响应带固定的 MIME、`X-Content-Type-Options: nosniff`、`Content-Security-Policy: sandbox` 和 `Cache-Control: private, no-store`。图片和音频内联返回；PDF 用 `Content-Disposition: attachment`，文件名取最近一次附带的路径，浏览器不会在管理页的来源里打开它。

## 回放

用例的连接写 `media: ["image", "audio", "pdf"]`，作业回执写 `attachments: [{"path": "a.png", "base64": "…"}]`，内容用合成数据。回放按宿主同样的规则检查并建立附件记录；轨迹里的媒体内容换成 SHA-256 摘要后比较，不含 Base64。

## 验证

| 用例 | 覆盖 |
| --- | --- |
| `media.rs` 单元测试 | 各文件头的判断；WAV 普通和未写长度的文件、MP3 固定与可变码率、带 ID3 标签和夹带杂项数据的时长；截断、超长、伪造的头被拒绝；视频、其他音频和文本的说明 |
| `provider.rs` 单元测试 | 三种接口的三类媒体段、工具模式的位置、个数与大小预算、按类型估算 token、哪些错误算附件被拒、该去掉哪一类、原因去掉 Base64 |
| `agent_loop` 单元测试 | 点名录音时只去掉录音；看不出原因的 400 去掉新附带的后成功，才记为被拒；去掉后照样失败时报告原来的错误，不记为被拒 |
| `config.rs` 单元测试 | 接口不能携带的类型、上限只能调低、带单位的字节数 |
| `a97_media` | 真实 CLI、bridge、入库和请求。图片的预算与拒绝；音频和 PDF 经 `openai` 附带、PDF 因页数被拒后去掉重试并给出原因；型号不接受的类型不读完就报错；上传限制、管理页响应头和实例隔离 |
| `a20_replay` | 三类附件的请求与期望轨迹按摘要比较 |

2026-12-27 在 SQLite 与 PostgreSQL 16 上全部测试通过，`cargo fmt`、`clippy -D warnings` 干净，前端单元测试、类型检查和构建通过。

同一天用真实的 gpt-6-luna 核对，三个合成文件（中文 PDF、PNG、英文语音 WAV）一起附带：

| 接口 | 图片 | PDF | 音频 |
| --- | --- | --- | --- |
| `openai` | 读对 | 读对 | 这个型号不接受，中转的说明是“expected to be either text or image_url type” |
| `responses` | 读对 | 读对 | 这个型号不接受，说明是“Audio input is not supported by this model” |

当时的做法是一次去掉全部新附带的附件，录音被拒后图片和 PDF 也读不到，再附带一次还是一样。改为按类型去掉后，两种接口都只重试一次，Agent 正确回复了 PDF 和图片的内容，并说明录音为什么读不到。还没有用接受音频的型号试过。

在 Chromium 里看了对话视图，宽屏和手机宽度各一次：缩略图、播放控件和下载链接都正常，录音能播放，下载的 PDF 与原文件逐字节相同。下载的文件名原来是一段摘要，已改为原来的文件名。

接口的字段按 2026-12 的官方文档核对：[OpenAI 文件输入](https://developers.openai.com/api/docs/guides/file-inputs)、[Responses 的音频](https://developers.openai.com/api/docs/guides/audio-understanding)、[Chat Completions 的音频](https://developers.openai.com/api/docs/guides/audio-chat-completions)、[Claude 的 PDF](https://platform.claude.com/docs/en/build-with-claude/pdf-support)。

---

[Runtime 实现](runtime.md) · [提案索引](../proposals/README.md)

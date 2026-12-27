---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-27
---

# 备份与恢复（05、A21）

实例的系统目录和工作区由实例内 root 写入，在宿主上可能属于 uid 0，带 setuid 位，或包含指向任意位置的符号链接。本文记录宿主侧如何安全地遍历、归档、恢复和删除这两类目录，对应 [05 备份和恢复链接](../proposals/05-root-and-gateway.md#备份和恢复链接) 与验收项 A21。数据库另行备份，见 [06](../proposals/06-system-images.md) 和下文“数据库”。

## 范围

- 宿主命令 `agent-os backup` 和 `agent-os restore`，一次处理一个实例的工作区和系统目录。
- 安全遍历模块 `safefs`：备份、恢复和删除实例目录都经过它。
- 重建系统目录时删除旧目录、工具版本清理，也改用 `safefs` 的删除。

提案只规定遍历和恢复的规则，没有规定命令形式、归档格式和实例状态要求。以下凡标“（自定）”的都是实现时的选择。

## 安全遍历（safefs）

所有操作从一个已验证的目录句柄出发：

- **起点**。用 `O_RDONLY | O_DIRECTORY | O_NOFOLLOW` 打开工作区或系统目录本身。两者分别作为起点，不从数据目录一路走下去（05）。
- **逐层打开**。每一层只打开一个名字，用 [openat2](https://man7.org/linux/man-pages/man2/openat2.2.html) 加 `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV`，目录再加 `O_NOFOLLOW | O_DIRECTORY`，文件加 `O_NOFOLLOW | O_NONBLOCK`。条目类型先用 `fstatat(…, AT_SYMLINK_NOFOLLOW)` 判断，打开后再用 `fstat` 核对，不一致时报错。
- **挂载点**。`openat2` 返回 `EXDEV` 的条目是挂载点（包括同一文件系统的绑定挂载）。备份跳过它并写进清单的 `skipped`；删除不进入它，最后报告留下的挂载点。
- **符号链接**。用 `O_PATH | O_NOFOLLOW` 取得链接本身的句柄，以空路径调用 `readlinkat` 读出链接文本。只保存文本，不读取目标；相对链接、绝对链接和失效链接都原样保留。删除时只 `unlinkat` 链接条目。
- **其他类型**。管道、设备文件和套接字不进归档，计入清单的 `skipped`（自定）。Debian 基础系统归档的 `/dev` 下有几个设备节点，备份时会跳过；实例运行时 `/dev` 由 OCI 模板挂载，恢复后不受影响。
- **硬链接**。按各自独立的文件归档，恢复后不再共享数据（自定）。

## 归档格式（自定）

- tar 格式（长名用 GNU 扩展头）。输出文件名以 `.zst` 结尾时用 zstd 压缩。新写的 zstd 流带校验和，确认压缩收尾成功后才发布。文件以 `0600` 新建，已存在时拒绝覆盖；先写同目录的临时名，完成后改名。
- 第一个条目是清单 `agent-os-backup.json`：

  ```json
  {"format": 1, "agent_os": "0.1.0", "created_at": "…",
   "instance": "inst-…", "name": "…", "workspace_id": "ws-…",
   "parts": ["workspace", "system"],
   "isolation": "container", "system_format": "directory",
   "skipped": [{"path": "workspace/mnt", "reason": "mount"}]}
  ```

- 其余条目名以 `workspace/` 或 `system/` 开头，后接相对路径；每部分的根目录自身也是一个条目，记录根目录的权限和属主。
- 保留权限位（含 setuid、setgid、粘滞位）、属主和修改时间。不保留扩展属性、ACL 和文件能力（自定）。系统目录需要保留 setuid，否则实例里的 `su`、`passwd` 等无法工作。

### 虚拟机的系统盘

- **清单**。`isolation` 是备份时实例的运行方式，节点没有记录时不写。`system_format` 是系统部分的格式：`directory` 是解开的系统目录（容器），`ext4-image` 是虚拟机的系统盘，这时归档里只有 `system/system.img`。没有系统部分时不写；旧备份没有这个字段，按 `directory` 处理。
- **格式号**。系统部分为 `ext4-image` 的备份 `format` 为 2，不认识系统盘的旧版本会拒绝，不会恢复到错误的位置。其余仍为 1。
- **恢复位置**。由 `system_format` 决定，`directory` 写到 `instances/<id>/system`，`ext4-image` 写到 `instances/<id>/disk`。目标机器上不需要有原来的系统，也不需要先启动过一次。
- **核对**。恢复系统部分前，备份的格式必须与实例的运行方式一致。节点从 `node/instances.json` 读最近一次启动的运行方式，没有记录时以实例目录里现有的系统为准，两者都没有时接受备份的格式。不一致时拒绝，提示加 `--only workspace`，或先改运行方式并重建。

## 恢复

恢复同样不沿链接写入，顺序固定：

1. 验证和解包共用同一次打开的归档。读清单（上限 1 MiB），拒绝未知或重复的部分，核对 `format`、实例 ID 和工作区 ID。任一不同时拒绝（自定）。
2. 把目标的上级目录（`workspaces/`、`instances/<id>/`）设为 `0700`，在其中新建 `0700` 的暂存目录 `.restore-<随机>`，从它的句柄出发写入。
3. 逐个读取条目。条目名必须以所选部分开头，其余部分不能为空，不能是 `.` 或 `..`，不能以 `/` 开头，不能含 NUL；任何一个不合格就放弃整次恢复并删除暂存目录。只接受普通文件、目录和符号链接；硬链接条目和设备等其他类型同样整次拒绝。
4. 目录用 `mkdirat` 建立（先给 `0700`），上级目录用 `openat2` 加上面三个标志逐层打开。文件用 `O_CREAT | O_EXCL | O_NOFOLLOW` 新建，写完后依次 `fchown`、`fchmod`、`futimens`；先改属主再改权限，否则 setuid 位会被清掉。重复条目因 `O_EXCL` 失败。
5. 核对文件长度、所选部分的根目录、tar 的两个结束块，并读完压缩流，检查解压或校验错误。虚拟机系统部分必须含有非空的普通文件 `system.img`。这些检查通过后，才用 `symlinkat` 创建符号链接，再用 `AT_SYMLINK_NOFOLLOW` 设置链接的属主和时间。这样恢复过程中暂存目录里没有链接可以跟随。
6. 最后按从深到浅的顺序设置目录的属主、权限和时间。
7. 把原目录改名为同级的 `.old-<随机>`，把暂存目录改名到原位置，再用安全删除清掉旧目录。旧目录删不干净（例如其中有挂载点）时，新目录已经就位，命令报告失败并给出留下的路径。

不是 root 运行时（只在单元测试中出现）跳过改属主。

## 删除

`safefs::remove_tree` 从目标的上级目录句柄出发，逐层用 `openat2` 打开子目录，自底向上 `unlinkat`。符号链接只删条目。遇到挂载点不进入、不删除，继续删其余条目，最后报告失败。

以下位置改用它（之前是 `std::fs::remove_dir_all`）：

- 重建系统目录时删除旧系统目录和解包失败的临时目录（`rootfs::install`）。
- 工具版本清理和固定失败时的临时目录（`supervisor/tools.rs`）。
- 恢复时的暂存目录和旧目录。

## 命令（自定）

```text
agent-os backup  --instance <ID> --out <文件>  [--only workspace|system]
agent-os restore --instance <ID> --from <文件> [--only workspace|system]
```

- 两个命令都读配置文件（`--config`）。先在管理页停止实例，再到实例所属的机器上执行。
- **执行节点**。远端实例由 Node 读取 `node/instances.json` 确认实例和工作区绑定。清单的名称字段填实例 ID。取得操作锁后确认没有活动沙箱（见下一条）。启动和远端工作区操作也使用这把锁。Node 无需访问 Main 数据库，Main 也不会跨机器传输归档。
- **本机实例**。在 Main 上运行，按配置读取数据库里的名称、工作区 ID 和状态。
  本机命令只处理已停用的实例：`enabled = false` 且状态为 `stopped` 或 `error`，或已归档。否则拒绝并说明当前状态。宿主服务可以在运行，管理页先停止实例即可。
- **活动沙箱**。两种情况都列出本机仍在运行的容器和虚拟机，其中有这个实例时拒绝。本机实例也要查：停止超时后状态为 `error`，沙箱可能还在运行。节点只能用其中一种时照常可用，见[运行方式](isolation.md#启动器分派)。
- **互斥**。命令执行期间独占 `instances/<id>/ops.lock`（`flock`）。启动实例时在准备目录前以非阻塞方式取同一把锁，取不到就报错“实例正在备份或恢复”，不会和恢复同时写系统目录。
- 不带 `--only` 时备份两部分，恢复归档中包含的全部部分。
- 完成后在标准输出打印一行 JSON：写入或恢复的部分、条目数、字节数和跳过的条目。跳过的条目逐条打到标准错误。

## 数据库

命令不备份数据库，按 [06](../proposals/06-system-images.md) 另行处理：本地 SQLite 备份数据目录中的 `agent-os.db`（服务停止时直接复制，运行时用 `sqlite3 agent-os.db ".backup 目标"`）；远端 PostgreSQL 用 `pg_dump`。Codex 账号目录（`<data_dir>/codex/`）和线程记录与数据库配套备份，按敏感数据保护（[13](../proposals/13-agent-backends.md#凭据与备份)），不能放进实例工作区，也不在实例归档里。

对 22／23 的持久附件，应把 Main 的 `<data_dir>/attachments/` 和数据库作为一组备份与恢复。建议先停止 Main，再取得数据库与该目录的同一时点副本；恢复时先把二者放回并保护权限，再启动 Main。实例工作区归档不包含这个共享库。只恢复数据库时，UI 仍保留说明，丢失的媒体不会重新读取实例原件，回放也不能声称还原了附件输入。

## 宿主上的 setuid

归档和恢复都保留 setuid 位，它只对实例内有意义。宿主侧靠两点让它无效：恢复出的目录位于 `0700`、root 所有的上级目录之下（数据目录、`workspaces/`、`instances/<id>/`、暂存目录；恢复时把后两者重新设为 `0700`），非 root 用户走不到；实例里通过 `nosuid,nodev` 的绑定挂载使用工作区（见 [runtime](runtime.md#容器的-oci-模板)）。

## 测试（A21）

`tests/a21_backup.rs` 构造合成工作区：

- `venv/bin/python3 -> python`（相对）、`dangling -> missing/file`（失效）、`escape -> <外部样本目录>/secret`（指向外部）、`abs -> /etc/hostname`（绝对）；
- 一个 `04755` 的文件；
- 嵌套绑定挂载 `mnt`（只在 root 下建立，否则跳过这一项）。

核对：

- 备份后外部样本内容和时间不变；归档里链接是文本，挂载点内容不在归档中并记入 `skipped`；setuid 位在归档里。
- 恢复到同一实例：链接文本一致、外部样本不变、setuid 位保留、普通文件内容一致；构造一个条目名含 `..` 的归档、一个先放链接再放同名下文件的归档，恢复都被拒绝，原目录不变。
- `remove_tree` 删除工作区时外部样本不变，挂载点内容不变，并报告留下的挂载点。
- 恢复出的目录的上级目录是 `0700`。
- 实例未停用时命令拒绝；持锁期间启动实例报错。
- 虚拟机的系统盘：删掉整个实例目录后恢复到 `disk`；实例改为容器后拒绝恢复系统部分，单独恢复工作区成功。

`safefs` 另有单元测试覆盖逐层打开、链接读取和删除。

## 实现记录

- 代码：`src/safefs.rs`（遍历、链接读取、删除、条目名检查）、`src/backup.rs`（归档、恢复、操作锁、命令）、`src/main.rs`（`backup`、`restore` 子命令）。`rootfs::install` 和 `supervisor/tools.rs` 改用 `safefs::remove_tree`，启动器启动实例时取操作锁。
- A21（`tests/a21_backup.rs`）在 root 下运行，包括嵌套绑定挂载：备份跳过挂载点并在清单记录；旧工作区含挂载点时恢复把新目录放好、旧目录留下挂载点并报错，挂载内容不变；链接文本（含 `./a//b/` 这种不规范写法）、setuid 位、外部样本都符合预期；异常归档（缺少或重复根目录、`..`、绝对路径、未知部分、硬链接、经链接写入、重复条目）都整次拒绝，原工作区不变，不留暂存目录。SQLite 和 PostgreSQL 各跑一遍。
- 另用测试环境的 Debian 13 基础系统归档（6740 个条目、约 207 MB）做了一次系统目录往返：除 `/dev` 下 8 个设备节点被跳过外，类型、权限（含 setuid）、属主、链接文本和修改时间全部一致。

`backup::tests::incomplete_archives_leave_original_in_place` 分别截断普通 tar 的条目和结束块、压缩包的末尾，检查恢复失败后原目录内容不变。

## 限制

- 不保留扩展属性、ACL、文件能力和硬链接关系。
- 只能整份恢复一个部分，不能挑选单个文件。
- 运行中的实例不能备份；需要一致性时先停止实例。

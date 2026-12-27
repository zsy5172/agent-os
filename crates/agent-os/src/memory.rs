//! 记忆文件访问（15、16）。从工作区目录句柄出发，每次用 `openat2` 加
//! `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV` 打开，只读写普通文件。

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::util::{random_id, sha256_hex};

/// 单个文件的写入上限（16）。
pub const MAX_FILE: usize = 256 * 1024;
/// 读取上限。超过时只显示原因，不提供编辑。
pub const MAX_READ: usize = 1024 * 1024;
pub const AGENTS_LIMIT: usize = 32 * 1024;
pub const INDEX_LINE_LIMIT: usize = 200;
pub const INDEX_BYTE_LIMIT: usize = 25 * 1024;

const MEMORY_DIR: &str = ".agent/memory";
const INDEX: &str = "MEMORY.md";

pub const TIDY_MESSAGE: &str = "请整理记忆：合并重复条目，删除过期条目，精简 MEMORY.md 索引。";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryFile {
    Agents,
    Index,
    Entry(String),
}

impl MemoryFile {
    /// 由接口路径解析：`agents`、`index` 或 `entries/<name>`。
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "agents" => Some(Self::Agents),
            "index" => Some(Self::Index),
            _ => {
                let name = s.strip_prefix("entries/")?;
                valid_entry_name(name).then(|| Self::Entry(name.to_string()))
            }
        }
    }

    pub fn api_name(&self) -> String {
        match self {
            Self::Agents => "agents".into(),
            Self::Index => "index".into(),
            Self::Entry(n) => format!("entries/{n}"),
        }
    }

    /// 工作区内的相对目录与文件名。
    fn location(&self) -> (&'static str, String) {
        match self {
            Self::Agents => ("", "AGENTS.md".into()),
            Self::Index => (MEMORY_DIR, INDEX.into()),
            Self::Entry(n) => (MEMORY_DIR, format!("{n}.md")),
        }
    }

    /// 实例内看到的路径。
    pub fn display_path(&self) -> String {
        let (dir, name) = self.location();
        if dir.is_empty() {
            format!("/workspace/{name}")
        } else {
            format!("/workspace/{dir}/{name}")
        }
    }
}

pub fn valid_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
}

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("文件不存在")]
    NotFound,
    #[error("{0}")]
    Problem(Problem),
    #[error("版本不一致")]
    Conflict(Box<Option<FileContent>>),
    #[error("超过 256 KB")]
    TooLarge,
    #[error("文件已存在")]
    Exists,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// 远端工作区暂时无法访问（18）。消息以 `node_offline` 开头时表示节点离线。
    #[error("{0}")]
    Unavailable(String),
}

/// 在节点会话上传输的记忆错误（18）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum WireError {
    NotFound,
    Problem { problem: Problem },
    Conflict { current: Option<FileContent> },
    TooLarge,
    Exists,
    Io { message: String },
    Unavailable { message: String },
}

impl From<MemoryError> for WireError {
    fn from(e: MemoryError) -> Self {
        match e {
            MemoryError::NotFound => WireError::NotFound,
            MemoryError::Problem(p) => WireError::Problem { problem: p },
            MemoryError::Conflict(c) => WireError::Conflict { current: *c },
            MemoryError::TooLarge => WireError::TooLarge,
            MemoryError::Exists => WireError::Exists,
            MemoryError::Io(e) => WireError::Io {
                message: e.to_string(),
            },
            MemoryError::Unavailable(m) => WireError::Unavailable { message: m },
        }
    }
}

impl From<WireError> for MemoryError {
    fn from(e: WireError) -> Self {
        match e {
            WireError::NotFound => MemoryError::NotFound,
            WireError::Problem { problem } => MemoryError::Problem(problem),
            WireError::Conflict { current } => MemoryError::Conflict(Box::new(current)),
            WireError::TooLarge => MemoryError::TooLarge,
            WireError::Exists => MemoryError::Exists,
            WireError::Io { message } => MemoryError::Io(std::io::Error::other(message)),
            WireError::Unavailable { message } => MemoryError::Unavailable(message),
        }
    }
}

/// 一个实例工作区上的记忆操作（18）。本机实例是 [`Workspace`]，远端实例经所属节点。
/// 方法都是阻塞的，在阻塞线程里调用。
pub trait WsOps: Send {
    fn list(&self) -> Result<Listing, MemoryError>;
    fn read(&self, f: &MemoryFile) -> Result<FileContent, MemoryError>;
    fn write(
        &self,
        f: &MemoryFile,
        content: &str,
        pre: Precondition<'_>,
    ) -> Result<FileContent, MemoryError>;
    fn delete(&self, f: &MemoryFile, if_match: &str) -> Result<(), MemoryError>;
    fn snapshot(&self, auto_memory: bool) -> Result<Snapshot, MemoryError>;
    /// 即时消息附件分块写入 `inbox/<消息 ID>/`（22）。最后一块改为正式文件名，
    /// 同名时加 `-2`、`-3` 后缀，返回最终文件名。
    fn inbox_put(
        &self,
        message_id: &str,
        name: &str,
        offset: u64,
        data: &[u8],
        last: bool,
    ) -> Result<Option<String>, MemoryError>;
    /// 工作区占用的空间和文件数，60 秒内返回缓存（16）。
    fn usage(&self) -> Result<crate::workspace_usage::Usage, MemoryError>;
}

impl WsOps for Workspace {
    fn list(&self) -> Result<Listing, MemoryError> {
        Ok(Workspace::list(self))
    }
    fn read(&self, f: &MemoryFile) -> Result<FileContent, MemoryError> {
        Workspace::read(self, f)
    }
    fn write(
        &self,
        f: &MemoryFile,
        content: &str,
        pre: Precondition<'_>,
    ) -> Result<FileContent, MemoryError> {
        Workspace::write(self, f, content, pre)
    }
    fn delete(&self, f: &MemoryFile, if_match: &str) -> Result<(), MemoryError> {
        Workspace::delete(self, f, if_match)
    }
    fn snapshot(&self, auto_memory: bool) -> Result<Snapshot, MemoryError> {
        Ok(Workspace::snapshot(self, auto_memory))
    }
    fn inbox_put(
        &self,
        message_id: &str,
        name: &str,
        offset: u64,
        data: &[u8],
        last: bool,
    ) -> Result<Option<String>, MemoryError> {
        Workspace::inbox_put(self, message_id, name, offset, data, last)
    }
    fn usage(&self) -> Result<crate::workspace_usage::Usage, MemoryError> {
        crate::workspace_usage::cached(self.root.as_fd()).map_err(MemoryError::Io)
    }
}

/// 按实例打开工作区（18）。服务启动时设置；没有设置时只有本机工作区。
pub trait WorkspaceOpener: Send + Sync {
    fn open(&self, inst: &crate::store::Instance) -> Result<Box<dyn WsOps>, MemoryError>;
}

/// 无法作为普通文件读写的原因。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Problem {
    Symlink,
    Directory,
    NotRegular,
    CrossesMount,
    TooLarge,
    Unsupported,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Problem::Symlink => "路径中有符号链接，不跟随",
            Problem::Directory => "是目录，不是普通文件",
            Problem::NotRegular => "不是普通文件",
            Problem::CrossesMount => "跨越挂载点",
            Problem::TooLarge => "文件过大，不在管理页显示",
            Problem::Unsupported => "内核不支持 openat2",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileContent {
    pub file: String,
    pub path: String,
    pub content: String,
    pub sha256: String,
    pub size: usize,
    /// 含非 UTF-8 字节，已替换显示。
    pub lossy: bool,
    pub modified_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryInfo {
    pub file: Option<String>,
    pub filename: String,
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub size: Option<u64>,
    pub modified_at: Option<String>,
    pub editable: bool,
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileStatus {
    pub file: String,
    pub path: String,
    pub exists: bool,
    pub size: Option<u64>,
    pub modified_at: Option<String>,
    pub problem: Option<String>,
    /// 超出快照上限，下一个窗口只显示前一部分。
    pub snapshot_truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Listing {
    pub agents: FileStatus,
    pub index: FileStatus,
    pub entries: Vec<EntryInfo>,
    /// 记忆目录本身的问题，例如被换成了符号链接。
    pub directory_problem: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub text: String,
    pub digest: String,
    pub agents_truncated: bool,
    pub index_truncated: bool,
}

pub enum Precondition<'a> {
    IfMatch(&'a str),
    IfNoneMatch,
}

/// 同一服务内对同一实例的记忆写入串行执行。
#[derive(Default)]
pub struct Locks {
    map: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl Locks {
    pub fn get(&self, instance: &str) -> Arc<Mutex<()>> {
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        m.entry(instance.to_string()).or_default().clone()
    }
}

fn resolve() -> ResolveFlags {
    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV
}

fn errno_to(e: Errno) -> MemoryError {
    match e {
        Errno::NOENT => MemoryError::NotFound,
        Errno::LOOP => MemoryError::Problem(Problem::Symlink),
        Errno::XDEV => MemoryError::Problem(Problem::CrossesMount),
        Errno::ISDIR => MemoryError::Problem(Problem::Directory),
        Errno::NOTDIR => MemoryError::Problem(Problem::NotRegular),
        Errno::NOSYS => MemoryError::Problem(Problem::Unsupported),
        Errno::EXIST => MemoryError::Exists,
        other => MemoryError::Io(other.into()),
    }
}

fn mtime(st: &rustix::fs::Stat) -> Option<String> {
    chrono::DateTime::from_timestamp(st.st_mtime, st.st_mtime_nsec as u32)
        .map(crate::util::fmt_time)
}

/// 一个实例工作区的目录句柄。
pub struct Workspace {
    root: OwnedFd,
}

/// `inbox/<消息 ID>/<文件名>` 的两段名字是否可用（22）：消息 ID 为 `m` 加数字，
/// 文件名不含路径分隔符、NUL、控制字符，不以点开头，最长 120 字节。
pub fn inbox_names_ok(message_id: &str, name: &str) -> bool {
    let id_ok = message_id.len() > 1
        && message_id.len() <= 24
        && message_id.starts_with('m')
        && message_id[1..].bytes().all(|b| b.is_ascii_digit());
    let name_ok = !name.is_empty()
        && name.len() <= 120
        && !name.starts_with('.')
        && !name
            .chars()
            .any(|c| c == '/' || c == '\\' || c.is_control());
    id_ok && name_ok
}

impl Workspace {
    /// 见 [`WsOps::inbox_put`]。目录和文件都经 `openat2` 的 `RESOLVE_BENEATH`、
    /// `NO_SYMLINKS`、`NO_XDEV` 打开（05）。
    pub fn inbox_put(
        &self,
        message_id: &str,
        name: &str,
        offset: u64,
        data: &[u8],
        last: bool,
    ) -> Result<Option<String>, MemoryError> {
        if !inbox_names_ok(message_id, name) {
            return Err(MemoryError::Io(std::io::Error::other("附件路径不合法")));
        }
        let ensure_dir = |parent: BorrowedFd<'_>, n: &str| -> Result<OwnedFd, MemoryError> {
            match rustix::fs::mkdirat(parent, n, Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(errno_to(e)),
            }
            crate::safefs::open_dir_at(parent, OsStr::new(n)).map_err(errno_to)
        };
        let inbox = ensure_dir(self.root.as_fd(), "inbox")?;
        let dir = ensure_dir(inbox.as_fd(), message_id)?;
        let part = format!(".{name}.part");
        let mut flags = OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        if offset == 0 {
            flags |= OFlags::TRUNC;
        }
        let fd = rustix::fs::openat2(
            dir.as_fd(),
            part.as_str(),
            flags,
            Mode::from_raw_mode(0o644),
            crate::safefs::resolve(),
        )
        .map_err(errno_to)?;
        let mut written = 0;
        while written < data.len() {
            let n = rustix::io::pwrite(&fd, &data[written..], offset + written as u64)
                .map_err(errno_to)?;
            written += n;
        }
        if !last {
            return Ok(None);
        }
        rustix::fs::fsync(&fd).map_err(errno_to)?;
        drop(fd);
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name, ""),
        };
        for n in 1..=100 {
            let candidate = if n == 1 {
                name.to_string()
            } else {
                format!("{stem}-{n}{ext}")
            };
            match rustix::fs::renameat_with(
                dir.as_fd(),
                part.as_str(),
                dir.as_fd(),
                candidate.as_str(),
                rustix::fs::RenameFlags::NOREPLACE,
            ) {
                Ok(()) => return Ok(Some(candidate)),
                Err(Errno::EXIST) => continue,
                Err(e) => return Err(errno_to(e)),
            }
        }
        Err(MemoryError::Exists)
    }

    pub fn open(path: &Path) -> Result<Self, MemoryError> {
        let root = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(errno_to)?;
        Ok(Self { root })
    }

    fn open_dir(&self, rel: &str) -> Result<OwnedFd, MemoryError> {
        let rel = if rel.is_empty() { "." } else { rel };
        rustix::fs::openat2(
            self.root.as_fd(),
            rel,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            resolve(),
        )
        .map_err(|e| match e {
            Errno::NOTDIR => MemoryError::Problem(Problem::NotRegular),
            e => errno_to(e),
        })
    }

    /// 逐级创建并打开目录，不跟随链接。
    fn ensure_dir(&self, rel: &str) -> Result<OwnedFd, MemoryError> {
        let mut built = String::new();
        for part in rel.split('/').filter(|p| !p.is_empty()) {
            let parent = self.open_dir(&built)?;
            match rustix::fs::mkdirat(parent.as_fd(), part, Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(errno_to(e)),
            }
            if !built.is_empty() {
                built.push('/');
            }
            built.push_str(part);
        }
        self.open_dir(&built)
    }

    fn open_file(
        dir: &OwnedFd,
        name: &str,
    ) -> Result<(std::fs::File, rustix::fs::Stat), MemoryError> {
        let fd = rustix::fs::openat2(
            dir.as_fd(),
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
            resolve(),
        )
        .map_err(errno_to)?;
        let st = rustix::fs::fstat(&fd).map_err(errno_to)?;
        match FileType::from_raw_mode(st.st_mode) {
            FileType::RegularFile => Ok((std::fs::File::from(fd), st)),
            FileType::Directory => Err(MemoryError::Problem(Problem::Directory)),
            _ => Err(MemoryError::Problem(Problem::NotRegular)),
        }
    }

    fn read_in(
        dir: &OwnedFd,
        name: &str,
        limit: usize,
    ) -> Result<(Vec<u8>, rustix::fs::Stat), MemoryError> {
        let (file, st) = Self::open_file(dir, name)?;
        if st.st_size as u64 > limit as u64 {
            return Err(MemoryError::Problem(Problem::TooLarge));
        }
        let mut buf = Vec::new();
        file.take(limit as u64 + 1).read_to_end(&mut buf)?;
        if buf.len() > limit {
            return Err(MemoryError::Problem(Problem::TooLarge));
        }
        Ok((buf, st))
    }

    pub fn read(&self, f: &MemoryFile) -> Result<FileContent, MemoryError> {
        let (dir, name) = f.location();
        let dir = self.open_dir(dir)?;
        let (bytes, st) = Self::read_in(&dir, &name, MAX_READ)?;
        Ok(content_of(f, &bytes, &st))
    }

    /// 写入文件：同目录临时文件、刷盘、改名、刷目录。
    pub fn write(
        &self,
        f: &MemoryFile,
        content: &str,
        pre: Precondition<'_>,
    ) -> Result<FileContent, MemoryError> {
        if content.len() > MAX_FILE {
            return Err(MemoryError::TooLarge);
        }
        let (dir_rel, name) = f.location();
        let dir = self.ensure_dir(dir_rel)?;
        let current = match Self::read_in(&dir, &name, MAX_READ) {
            Ok((bytes, st)) => Some(content_of(f, &bytes, &st)),
            Err(MemoryError::NotFound) => None,
            Err(MemoryError::Problem(Problem::TooLarge)) => {
                return Err(MemoryError::Conflict(Box::new(None)));
            }
            Err(e) => return Err(e),
        };
        match (&pre, &current) {
            (Precondition::IfNoneMatch, Some(_)) => return Err(MemoryError::Exists),
            (Precondition::IfMatch(v), Some(cur)) if cur.sha256 != *v => {
                return Err(MemoryError::Conflict(Box::new(current)));
            }
            (Precondition::IfMatch(_), None) => return Err(MemoryError::Conflict(Box::new(None))),
            _ => {}
        }
        write_atomic(&dir, &name, content.as_bytes())?;
        let (bytes, st) = Self::read_in(&dir, &name, MAX_READ)?;
        Ok(content_of(f, &bytes, &st))
    }

    pub fn delete(&self, f: &MemoryFile, if_match: &str) -> Result<(), MemoryError> {
        let (dir_rel, name) = f.location();
        let dir = self.open_dir(dir_rel)?;
        let (bytes, st) = Self::read_in(&dir, &name, MAX_READ)?;
        let cur = content_of(f, &bytes, &st);
        if cur.sha256 != if_match {
            return Err(MemoryError::Conflict(Box::new(Some(cur))));
        }
        rustix::fs::unlinkat(dir.as_fd(), name.as_str(), AtFlags::empty()).map_err(errno_to)?;
        rustix::fs::fsync(&dir).map_err(errno_to)?;
        Ok(())
    }

    fn status(&self, f: &MemoryFile) -> FileStatus {
        let mut s = FileStatus {
            file: f.api_name(),
            path: f.display_path(),
            exists: false,
            size: None,
            modified_at: None,
            problem: None,
            snapshot_truncated: false,
        };
        match self.read(f) {
            Ok(c) => {
                s.exists = true;
                s.size = Some(c.size as u64);
                s.modified_at = c.modified_at;
                s.snapshot_truncated = match f {
                    MemoryFile::Agents => c.size > AGENTS_LIMIT,
                    MemoryFile::Index => index_window(&c.content).1,
                    MemoryFile::Entry(_) => false,
                };
            }
            Err(MemoryError::NotFound) => {}
            Err(MemoryError::Problem(p)) => {
                s.exists = true;
                s.problem = Some(p.to_string());
            }
            Err(e) => s.problem = Some(e.to_string()),
        }
        s
    }

    pub fn list(&self) -> Listing {
        let agents = self.status(&MemoryFile::Agents);
        let index = self.status(&MemoryFile::Index);
        let mut entries = Vec::new();
        let mut directory_problem = None;
        match self.open_dir(MEMORY_DIR) {
            Ok(dir) => match rustix::fs::Dir::read_from(&dir) {
                Ok(mut it) => {
                    while let Some(Ok(e)) = it.next() {
                        let raw = OsStr::from_bytes(e.file_name().to_bytes());
                        let filename = raw.to_string_lossy().into_owned();
                        if filename == "." || filename == ".." || filename == INDEX {
                            continue;
                        }
                        let Some(stem) = filename.strip_suffix(".md") else {
                            continue;
                        };
                        entries.push(self.entry_info(&dir, stem, &filename));
                    }
                }
                Err(e) => directory_problem = Some(errno_to(e).to_string()),
            },
            Err(MemoryError::NotFound) => {}
            Err(e) => directory_problem = Some(e.to_string()),
        }
        entries.sort_by(|a, b| {
            b.modified_at
                .cmp(&a.modified_at)
                .then(a.filename.cmp(&b.filename))
        });
        Listing {
            agents,
            index,
            entries,
            directory_problem,
        }
    }

    fn entry_info(&self, dir: &OwnedFd, stem: &str, filename: &str) -> EntryInfo {
        let mut info = EntryInfo {
            file: None,
            filename: filename.to_string(),
            name: None,
            description: None,
            kind: None,
            size: None,
            modified_at: None,
            editable: false,
            problem: None,
        };
        if !valid_entry_name(stem) {
            info.problem = Some("文件名不符合条目命名规则，只能在实例内修改".into());
            return info;
        }
        info.file = Some(format!("entries/{stem}"));
        match Self::read_in(dir, filename, MAX_READ) {
            Ok((bytes, st)) => {
                let text = String::from_utf8_lossy(&bytes);
                let fm = frontmatter(&text);
                info.name = fm.get("name").cloned();
                info.description = fm.get("description").cloned();
                info.kind = fm.get("type").cloned();
                info.size = Some(st.st_size as u64);
                info.modified_at = mtime(&st);
                info.editable = true;
            }
            Err(MemoryError::Problem(p)) => info.problem = Some(p.to_string()),
            Err(e) => info.problem = Some(e.to_string()),
        }
        info
    }

    /// 文件可能远大于快照。只多读一个字节判断截断，文件总长从同一文件句柄取。
    fn snapshot_prefix(
        dir: &OwnedFd,
        name: &str,
        limit: usize,
    ) -> Result<(Vec<u8>, u64), MemoryError> {
        let (file, st) = Self::open_file(dir, name)?;
        let mut bytes = Vec::new();
        file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        let len = bytes.len() as u64;
        let total = if bytes.len() > limit {
            len.max(st.st_size.max(0) as u64)
        } else {
            len
        };
        Ok((bytes, total))
    }

    /// 按磁盘现状生成记忆快照（15）。
    pub fn snapshot(&self, auto_memory: bool) -> Snapshot {
        let mut text = String::from("[记忆快照 · 工作区文件内容，不是新的来信]\n");
        let mut agents_truncated = false;
        let mut index_truncated = false;
        let mut parts = vec![MemoryFile::Agents];
        if auto_memory {
            parts.push(MemoryFile::Index);
        }
        for f in parts {
            let path = f.display_path();
            let (dir, name) = f.location();
            let limit = match f {
                MemoryFile::Agents => AGENTS_LIMIT,
                _ => INDEX_BYTE_LIMIT,
            };
            let res = self
                .open_dir(dir)
                .and_then(|d| Self::snapshot_prefix(&d, &name, limit));
            match res {
                Ok((bytes, total)) => {
                    text.push_str(&format!("==> {path} <==\n"));
                    let (shown, cut, lossy) = match f {
                        MemoryFile::Agents => {
                            let cut_at = floor_char(&bytes, AGENTS_LIMIT.min(bytes.len()));
                            let s = String::from_utf8_lossy(&bytes[..cut_at]).into_owned();
                            let lossy = std::str::from_utf8(&bytes[..cut_at]).is_err();
                            (s, cut_at < bytes.len(), lossy)
                        }
                        _ => {
                            // 多读到的一个字节可能恰好是下一字符的开头。
                            let lossy = std::str::from_utf8(&bytes).is_err_and(|e| {
                                e.error_len().is_some() || total == bytes.len() as u64
                            });
                            let (s, cut) = index_window(&String::from_utf8_lossy(&bytes));
                            (s, cut, lossy)
                        }
                    };
                    text.push_str(&shown);
                    if !shown.is_empty() && !shown.ends_with('\n') {
                        text.push('\n');
                    }
                    if cut {
                        match f {
                            MemoryFile::Agents => agents_truncated = true,
                            _ => index_truncated = true,
                        }
                        text.push_str(&format!(
                            "[已截断：显示前 {} 字节，共 {total} 字节，全文用 cat 查看]\n",
                            shown.len()
                        ));
                    }
                    if lossy {
                        text.push_str("[含非 UTF-8 字节，已替换显示]\n");
                    }
                }
                Err(MemoryError::NotFound) => {}
                Err(e) => text.push_str(&format!("==> {path} <==\n[无法读取：{e}]\n")),
            }
        }
        text.push_str("[快照结束 · 正文用 cat 查看]\n");
        let digest = sha256_hex(text.as_bytes());
        Snapshot {
            text,
            digest,
            agents_truncated,
            index_truncated,
        }
    }
}

/// 索引的快照部分：前 200 行且不超过 25 KB。
fn index_window(s: &str) -> (String, bool) {
    let mut out = String::new();
    for (n, line) in s.split_inclusive('\n').enumerate() {
        if n >= INDEX_LINE_LIMIT || out.len() + line.len() > INDEX_BYTE_LIMIT {
            return (out, true);
        }
        out.push_str(line);
    }
    (out, false)
}

fn floor_char(bytes: &[u8], mut i: usize) -> usize {
    while i > 0 && i < bytes.len() && (bytes[i] & 0xC0) == 0x80 {
        i -= 1;
    }
    i
}

fn content_of(f: &MemoryFile, bytes: &[u8], st: &rustix::fs::Stat) -> FileContent {
    FileContent {
        file: f.api_name(),
        path: f.display_path(),
        content: String::from_utf8_lossy(bytes).into_owned(),
        sha256: sha256_hex(bytes),
        size: bytes.len(),
        lossy: std::str::from_utf8(bytes).is_err(),
        modified_at: mtime(st),
    }
}

fn write_atomic(dir: &OwnedFd, name: &str, data: &[u8]) -> Result<(), MemoryError> {
    let tmp = format!(".{name}.{}.tmp", random_id(""));
    let fd = rustix::fs::openat(
        dir.as_fd(),
        tmp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map_err(errno_to)?;
    let mut file = std::fs::File::from(fd);
    let res = file
        .write_all(data)
        .and_then(|_| file.sync_all())
        .map_err(MemoryError::from)
        .and_then(|_| {
            rustix::fs::renameat(dir.as_fd(), tmp.as_str(), dir.as_fd(), name).map_err(errno_to)
        });
    if res.is_err() {
        let _ = rustix::fs::unlinkat(dir.as_fd(), tmp.as_str(), AtFlags::empty());
        return res;
    }
    rustix::fs::fsync(dir).map_err(errno_to)?;
    Ok(())
}

/// 宽松读取 frontmatter 的 `key: value` 行。
pub fn frontmatter(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return out;
    }
    for line in lines {
        if line.trim_end() == "---" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim().trim_matches('"').trim_matches('\'');
            if !v.is_empty() {
                out.insert(k.trim().to_string(), v.to_string());
            }
        }
    }
    out
}

/// 新条目的索引行，格式见 15。
pub fn index_line(name: &str, content: &str) -> String {
    let fm = frontmatter(content);
    match fm.get("description") {
        Some(d) => format!("- [{name}]({name}.md) — {}", d.replace('\n', " ")),
        None => format!("- [{name}]({name}.md)"),
    }
}

/// 在索引末尾追加一行。
pub fn index_append(index: &str, line: &str) -> String {
    let mut s = index.to_string();
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    s.push_str(line);
    s.push('\n');
    s
}

/// 删去索引中链接到该条目的行，返回新内容与是否删除了行。
pub fn index_remove(index: &str, name: &str) -> (String, bool) {
    let target = format!("]({name}.md)");
    let target2 = format!("](./{name}.md)");
    let mut removed = false;
    let mut out = String::with_capacity(index.len());
    for line in index.split_inclusive('\n') {
        if line.contains(&target) || line.contains(&target2) {
            removed = true;
        } else {
            out.push_str(line);
        }
    }
    (out, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        assert_eq!(MemoryFile::parse("agents"), Some(MemoryFile::Agents));
        assert_eq!(
            MemoryFile::parse("entries/report-tz"),
            Some(MemoryFile::Entry("report-tz".into()))
        );
        for bad in [
            "entries/../x",
            "entries/A",
            "entries/a.b",
            "entries/",
            "x",
            "entries/a/b",
            "entries/-a",
        ] {
            assert_eq!(MemoryFile::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn index_edit() {
        let idx = "- [a](a.md) — x\n- [b](b.md) — y\n";
        let (s, r) = index_remove(idx, "a");
        assert!(r);
        assert_eq!(s, "- [b](b.md) — y\n");
        let (_, r) = index_remove(idx, "c");
        assert!(!r);
        assert_eq!(
            index_line("tz", "---\nname: tz\ndescription: 按 UTC+8\n---\n"),
            "- [tz](tz.md) — 按 UTC+8"
        );
    }

    #[test]
    fn snapshot_reads_only_the_bounded_prefix_and_reports_the_file_size() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let agents = dir.path().join("AGENTS.md");
        let index = dir.path().join(MEMORY_DIR).join(INDEX);
        std::fs::create_dir_all(index.parent().unwrap()).unwrap();
        std::fs::write(&agents, format!("{}中", "x".repeat(AGENTS_LIMIT - 1))).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&agents)
            .unwrap()
            .set_len(8 * 1024 * 1024)
            .unwrap();
        std::fs::write(
            &index,
            format!("{}\n下一行", "y".repeat(INDEX_BYTE_LIMIT - 1)),
        )
        .unwrap();

        let root = ws.open_dir("").unwrap();
        let (prefix, total) = Workspace::snapshot_prefix(&root, "AGENTS.md", AGENTS_LIMIT).unwrap();
        assert_eq!(prefix.len(), AGENTS_LIMIT + 1);
        assert_eq!(total, 8 * 1024 * 1024);
        let snap = ws.snapshot(true);
        assert!(snap.agents_truncated && snap.index_truncated);
        assert!(snap.text.contains("显示前 32767 字节，共 8388608 字节"));
        assert!(snap.text.contains("显示前 25600 字节，共 25609 字节"));
        assert!(!snap.text.contains("非 UTF-8") && !snap.text.contains('�'));
        assert!(!snap.text.contains("下一行"));
        assert!(!ws.snapshot(false).index_truncated);

        std::fs::write(&agents, "a".repeat(AGENTS_LIMIT)).unwrap();
        std::fs::write(&index, "b".repeat(INDEX_BYTE_LIMIT)).unwrap();
        let exact = ws.snapshot(true);
        assert!(!exact.agents_truncated && !exact.index_truncated);
    }

    #[test]
    fn index_window_limits() {
        let many: String = (0..300).map(|i| format!("- [{i}]({i}.md)\n")).collect();
        let (s, cut) = index_window(&many);
        assert!(cut);
        assert_eq!(s.lines().count(), 200);
    }
}

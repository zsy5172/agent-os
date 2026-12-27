//! 实例工作区与系统目录的备份和恢复（05、A21），见 docs/implementation/backup.md。

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rustix::fs::{AtFlags, Mode, OFlags, Stat, Timespec, Timestamps};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use tar::{EntryType, Header};

use crate::safefs::{self, Item};
use crate::store::Isolation;
use crate::supervisor::rootfs;
use crate::util::{now, random_token};

pub const MANIFEST: &str = "agent-os-backup.json";
pub const FORMAT: u32 = 1;
const MAX_MANIFEST: usize = 1 << 20;
/// 系统部分是虚拟机系统盘的备份（25）。单独编号，不认识系统盘的旧版本会拒绝，不会把它
/// 恢复到错误的位置。
pub const FORMAT_IMAGE: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Workspace,
    System,
}

impl Part {
    pub fn name(self) -> &'static str {
        match self {
            Part::Workspace => "workspace",
            Part::System => "system",
        }
    }

    pub fn parse(s: &str) -> Option<Part> {
        match s {
            "workspace" => Some(Part::Workspace),
            "system" => Some(Part::System),
            _ => None,
        }
    }
}

/// 系统部分的格式（25）：虚拟机是一个 ext4 系统盘，容器是解开的目录。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SystemFormat {
    Directory,
    Ext4Image,
}

impl SystemFormat {
    pub fn of(i: Isolation) -> Self {
        match i {
            Isolation::Kvm => SystemFormat::Ext4Image,
            Isolation::Container => SystemFormat::Directory,
        }
    }

    /// 系统部分在实例目录里的位置。
    pub fn dir(self, inst_dir: &Path) -> PathBuf {
        inst_dir.join(match self {
            SystemFormat::Directory => "system",
            SystemFormat::Ext4Image => "disk",
        })
    }

    fn exists(self, inst_dir: &Path) -> bool {
        match self {
            SystemFormat::Directory => !rootfs::missing(&inst_dir.join("system")),
            SystemFormat::Ext4Image => inst_dir.join(rootfs::DISK_IMAGE).exists(),
        }
    }

    fn label(self) -> &'static str {
        match self {
            SystemFormat::Directory => "容器用的系统目录",
            SystemFormat::Ext4Image => "虚拟机的系统盘",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Skipped {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub agent_os: String,
    pub created_at: String,
    pub instance: String,
    pub name: String,
    pub workspace_id: String,
    pub parts: Vec<String>,
    /// 备份时实例的运行方式。节点没有记录时为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<Isolation>,
    /// 系统部分的格式。没有系统部分时为空；有系统部分而没写的是旧备份，为目录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_format: Option<SystemFormat>,
    #[serde(default)]
    pub skipped: Vec<Skipped>,
}

#[derive(Debug, Default, Serialize)]
pub struct Summary {
    pub parts: Vec<String>,
    pub entries: u64,
    pub bytes: u64,
    pub skipped: Vec<Skipped>,
}

/// 实例的身份信息，写进清单。
pub struct Identity<'a> {
    pub instance: &'a str,
    pub name: &'a str,
    pub workspace_id: &'a str,
    pub isolation: Option<Isolation>,
    /// 系统部分的格式，备份含系统部分时使用。
    pub system_format: SystemFormat,
}

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

fn entry_path(part: Part, rel: &Path) -> PathBuf {
    Path::new(part.name()).join(rel)
}

// ---- 备份 ----

/// 只记录跳过的条目，不读内容。
fn prescan(part: Part, dir: &Path, skipped: &mut Vec<Skipped>) -> Result<()> {
    safefs::walk(dir, &mut |it| {
        match it {
            Item::Mount { rel } => skipped.push(Skipped {
                path: entry_path(part, rel).display().to_string(),
                reason: "mount".into(),
            }),
            Item::Other { rel, kind } => skipped.push(Skipped {
                path: entry_path(part, rel).display().to_string(),
                reason: kind.into(),
            }),
            _ => {}
        }
        Ok(())
    })
}

fn header(st: &Stat, ty: EntryType) -> Header {
    let mut h = Header::new_gnu();
    h.set_entry_type(ty);
    h.set_mode(st.st_mode & 0o7777);
    h.set_uid(st.st_uid as u64);
    h.set_gid(st.st_gid as u64);
    h.set_mtime(st.st_mtime.max(0) as u64);
    h.set_size(0);
    h
}

/// 按头部声明的长度读完，文件变短时报错，避免写出损坏的归档。
struct Exact {
    inner: io::Take<File>,
    left: u64,
}

impl Read for Exact {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "文件在备份时变短",
            ));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// 链接文本原样写进 GNU 长链接条目，不经路径规范化，保留 `./`、`//` 和末尾的 `/`。
fn append_symlink<W: Write>(
    b: &mut tar::Builder<W>,
    st: &Stat,
    path: &Path,
    target: &[u8],
) -> io::Result<()> {
    let mut long = Header::new_gnu();
    {
        let gnu = long.as_gnu_mut().expect("gnu header");
        let name = b"././@LongLink";
        gnu.name[..name.len()].copy_from_slice(name);
    }
    long.set_mode(0o644);
    long.set_uid(0);
    long.set_gid(0);
    long.set_mtime(0);
    long.set_size(target.len() as u64 + 1);
    long.set_entry_type(EntryType::GNULongLink);
    long.set_cksum();
    b.append(&long, target.chain(&[0u8][..]))?;
    let mut h = header(st, EntryType::Symlink);
    b.append_data(&mut h, path, io::empty())
}

fn write_part<W: Write>(
    b: &mut tar::Builder<W>,
    part: Part,
    dir: &Path,
    sum: &mut Summary,
) -> Result<()> {
    safefs::walk(dir, &mut |it| {
        match it {
            Item::Dir { rel, stat } => {
                let mut h = header(stat, EntryType::Directory);
                b.append_data(&mut h, entry_path(part, rel), io::empty())?;
            }
            Item::File { rel, stat, file } => {
                let size = stat.st_size as u64;
                let mut h = header(stat, EntryType::Regular);
                h.set_size(size);
                let r = Exact {
                    inner: file.take(size),
                    left: size,
                };
                b.append_data(&mut h, entry_path(part, rel), r)
                    .with_context(|| format!("归档 {}", entry_path(part, rel).display()))?;
                sum.bytes += size;
            }
            Item::Symlink { rel, stat, target } => {
                append_symlink(b, stat, &entry_path(part, rel), &target)?;
            }
            Item::Mount { .. } | Item::Other { .. } => return Ok(()),
        }
        sum.entries += 1;
        Ok(())
    })
}

fn check_disk(dir: &Path) -> Result<()> {
    let disk = dir.join("system.img");
    if !std::fs::symlink_metadata(&disk).is_ok_and(|m| m.is_file() && m.len() > 0) {
        bail!("缺少虚拟机系统盘或文件为空：{}", disk.display());
    }
    Ok(())
}

/// 把各部分写进 `out`。`out` 已存在时拒绝；先写同目录的临时文件，完成后改名。
pub fn write_archive(out: &Path, id: &Identity, parts: &[(Part, PathBuf)]) -> Result<Summary> {
    if parts.is_empty() {
        bail!("没有可备份的内容");
    }
    if std::fs::symlink_metadata(out).is_ok() {
        bail!("{} 已存在，不覆盖", out.display());
    }
    let mut sum = Summary {
        parts: parts.iter().map(|(p, _)| p.name().to_string()).collect(),
        ..Default::default()
    };
    for (n, (part, dir)) in parts.iter().enumerate() {
        if parts[..n].iter().any(|(p, _)| p == part) {
            bail!("重复的备份部分 {}", part.name());
        }
        if *part == Part::System && id.system_format == SystemFormat::Ext4Image {
            check_disk(dir)?;
        }
        prescan(*part, dir, &mut sum.skipped)?;
    }
    let system_format = parts
        .iter()
        .any(|(p, _)| *p == Part::System)
        .then_some(id.system_format);
    let manifest = Manifest {
        format: match system_format {
            Some(SystemFormat::Ext4Image) => FORMAT_IMAGE,
            _ => FORMAT,
        },
        agent_os: crate::node::version().into(),
        created_at: now(),
        instance: id.instance.into(),
        name: id.name.into(),
        workspace_id: id.workspace_id.into(),
        parts: sum.parts.clone(),
        isolation: id.isolation,
        system_format,
        skipped: sum.skipped.clone(),
    };
    let dir = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let fname = out.file_name().context("输出路径没有文件名")?;
    let tmp = dir.join(format!(
        ".{}.partial-{}",
        fname.to_string_lossy(),
        random_token(6)
    ));
    let res = (|| -> Result<()> {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc_nofollow())
            .open(&tmp)
            .with_context(|| format!("创建 {}", tmp.display()))?;
        let mut write = |w: &mut dyn Write| -> Result<()> {
            let mut b = tar::Builder::new(w);
            let body = serde_json::to_vec_pretty(&manifest)?;
            if body.len() > MAX_MANIFEST {
                bail!("备份清单超过 1 MiB");
            }
            let mut h = Header::new_gnu();
            h.set_entry_type(EntryType::Regular);
            h.set_mode(0o600);
            h.set_size(body.len() as u64);
            h.set_mtime(0);
            b.append_data(&mut h, MANIFEST, &body[..])?;
            for (part, dir) in parts {
                write_part(&mut b, *part, dir, &mut sum)?;
            }
            b.finish()?;
            Ok(())
        };
        if out.extension().is_some_and(|e| e == "zst") {
            // 析构时自动收尾会丢掉最后写入的错误，损坏的文件不能改名为正式备份。
            let mut encoder = zstd::stream::write::Encoder::new(&f, 3)?;
            encoder.include_checksum(true)?;
            write(&mut encoder)?;
            encoder.finish()?;
        } else {
            write(&mut &f)?;
        }
        f.sync_all()?;
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            &tmp,
            rustix::fs::CWD,
            out,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .with_context(|| format!("改名为 {}", out.display()))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res.map(|()| sum)
}

fn libc_nofollow() -> i32 {
    OFlags::NOFOLLOW.bits() as i32
}

// ---- 恢复 ----

fn open_archive(from: &Path) -> Result<tar::Archive<Box<dyn Read>>> {
    let f = File::open(from).with_context(|| format!("打开 {}", from.display()))?;
    let r: Box<dyn Read> = if from.extension().is_some_and(|e| e == "zst") {
        Box::new(zstd::stream::read::Decoder::new(f)?)
    } else {
        Box::new(f)
    };
    Ok(tar::Archive::new(r))
}

fn take_manifest<R: Read>(entry: Option<io::Result<tar::Entry<'_, R>>>) -> Result<Manifest> {
    let mut e = entry.context("归档是空的")??;
    if e.path_bytes().as_ref() != MANIFEST.as_bytes()
        || e.header().entry_type() != EntryType::Regular
    {
        bail!("归档的第一个条目不是 {MANIFEST}，不是 agent-os 备份");
    }
    if e.size() > MAX_MANIFEST as u64 {
        bail!("备份清单超过 1 MiB");
    }
    let mut buf = Vec::new();
    e.read_to_end(&mut buf)?;
    let m: Manifest = serde_json::from_slice(&buf).context("清单格式不对")?;
    if !matches!(m.format, FORMAT | FORMAT_IMAGE) {
        bail!("不支持的备份格式 {}", m.format);
    }
    if (m.format == FORMAT_IMAGE) != (m.system_format == Some(SystemFormat::Ext4Image)) {
        bail!("系统盘格式与备份格式号不符");
    }
    for (n, part) in m.parts.iter().enumerate() {
        if Part::parse(part).is_none() || m.parts[..n].contains(part) {
            bail!("未知或重复的备份部分 {part}");
        }
    }
    Ok(m)
}

/// 只读清单。
pub fn read_manifest(from: &Path) -> Result<Manifest> {
    let mut ar = open_archive(from)?;
    let mut entries = ar.entries()?;
    take_manifest(entries.next())
}

struct Meta {
    rel: PathBuf,
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: i64,
}

struct Link {
    meta: Meta,
    target: Vec<u8>,
}

struct Stage {
    part: Part,
    target: PathBuf,
    dir: PathBuf,
    fd: Option<OwnedFd>,
    root: Option<Meta>,
    dirs: Vec<Meta>,
    links: Vec<Link>,
}

fn times(mtime: i64) -> Timestamps {
    let t = Timespec {
        tv_sec: mtime,
        tv_nsec: 0,
    };
    Timestamps {
        last_access: t,
        last_modification: t,
    }
}

fn meta_of<R: Read>(e: &tar::Entry<'_, R>, rel: PathBuf) -> Result<Meta> {
    let h = e.header();
    let id = |v: u64| u32::try_from(v).context("属主编号过大");
    Ok(Meta {
        rel,
        mode: h.mode()? & 0o7777,
        uid: id(h.uid()?)?,
        gid: id(h.gid()?)?,
        mtime: h.mtime()? as i64,
    })
}

/// 应用属主、权限和时间：先改属主再改权限，否则 setuid 位会被清掉。
fn apply_fd(fd: BorrowedFd<'_>, m: &Meta) -> io::Result<()> {
    if is_root() {
        rustix::fs::fchown(
            fd,
            Some(rustix::process::Uid::from_raw(m.uid)),
            Some(rustix::process::Gid::from_raw(m.gid)),
        )?;
    }
    rustix::fs::fchmod(fd, Mode::from_raw_mode(m.mode))?;
    rustix::fs::futimens(fd, &times(m.mtime))?;
    Ok(())
}

/// 逐级建立并打开 `rel` 指向的目录（新建的先给 `0700`），不跟随链接。
fn ensure_dirs(root: BorrowedFd<'_>, rel: &[&std::ffi::OsStr]) -> Result<OwnedFd, Errno> {
    let mut cur = safefs::open_dir_path(root, Path::new(""))?;
    for part in rel {
        match rustix::fs::mkdirat(&cur, *part, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(e),
        }
        cur = safefs::open_dir_at(cur.as_fd(), part)?;
    }
    Ok(cur)
}

fn restore_entries<R: Read>(
    entries: tar::Entries<'_, R>,
    stages: &mut [Stage],
    available: &[Part],
    sum: &mut Summary,
) -> Result<()> {
    for e in entries {
        let mut e = e?;
        let raw = e.path_bytes().into_owned();
        let shown = String::from_utf8_lossy(&raw).to_string();
        let comps =
            safefs::safe_components(&raw).with_context(|| format!("归档条目名越界：{shown}"))?;
        let part = Part::parse(&comps[0].to_string_lossy())
            .with_context(|| format!("归档条目不属于任何部分：{shown}"))?;
        if !available.contains(&part) {
            bail!("归档条目不在清单中：{shown}");
        }
        let rel_comps = &comps[1..];
        let rel: PathBuf = rel_comps.iter().collect();
        let ty = e.header().entry_type();
        if !matches!(
            ty,
            EntryType::Regular | EntryType::Continuous | EntryType::Directory | EntryType::Symlink
        ) {
            bail!("归档条目 {shown} 的类型不受支持（{:?}）", ty);
        }
        let Some(stage) = stages.iter_mut().find(|s| s.part == part) else {
            continue;
        };
        let root = stage.fd.as_ref().expect("stage open").as_fd();
        let meta = meta_of(&e, rel.clone())?;
        let ctx = || format!("恢复 {shown}");
        match ty {
            EntryType::Directory => {
                if rel_comps.is_empty() {
                    if stage.root.replace(meta).is_some() {
                        bail!("{shown}：重复的根目录");
                    }
                } else {
                    ensure_dirs(root, rel_comps).with_context(ctx)?;
                    stage.dirs.push(meta);
                }
            }
            EntryType::Symlink => {
                if rel_comps.is_empty() {
                    bail!("{shown}：部分的根不能是链接");
                }
                let target = e
                    .link_name_bytes()
                    .map(|c| c.into_owned())
                    .filter(|t| !t.is_empty() && !t.contains(&0))
                    .with_context(|| format!("{shown}：链接文本无效"))?;
                stage.links.push(Link { meta, target });
            }
            _ => {
                if rel_comps.is_empty() {
                    bail!("{shown}：部分的根不能是文件");
                }
                let (name, parent) = rel_comps.split_last().expect("non-empty");
                let dir = ensure_dirs(root, parent).with_context(ctx)?;
                let fd = rustix::fs::openat2(
                    &dir,
                    *name,
                    OFlags::WRONLY
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC,
                    Mode::from_raw_mode(0o600),
                    safefs::resolve(),
                )
                .with_context(ctx)?;
                let mut f = File::from(fd);
                let n = copy_sparse(&mut e, &mut f).with_context(ctx)?;
                if n != e.size() {
                    bail!("{shown}：文件未写完整");
                }
                apply_fd(f.as_fd(), &meta).with_context(ctx)?;
                sum.bytes += n;
            }
        }
        sum.entries += 1;
    }
    Ok(())
}

/// 复制文件内容，整块为零的部分留成空洞（虚拟机的系统盘是稀疏文件，25）。
fn copy_sparse<R: Read>(r: &mut R, f: &mut File) -> io::Result<u64> {
    use std::io::{Seek, SeekFrom};
    const BLOCK: usize = 64 * 1024;
    let mut buf = vec![0u8; BLOCK];
    let mut total = 0u64;
    loop {
        // 读满一块（最后一块可能不满）。
        let mut n = 0;
        while n < BLOCK {
            match r.read(&mut buf[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if n == 0 {
            break;
        }
        if buf[..n].iter().all(|&b| b == 0) {
            f.seek(SeekFrom::Current(n as i64))?;
        } else {
            f.write_all(&buf[..n])?;
        }
        total += n as u64;
        if n < BLOCK {
            break;
        }
    }
    f.set_len(total)?;
    Ok(total)
}

/// 所有文件和目录写完后才建链接，再从深到浅设置目录属性。
fn finish_stage(stage: &mut Stage) -> Result<()> {
    let root = stage.fd.as_ref().expect("stage open").as_fd();
    for l in &stage.links {
        let comps: Vec<&std::ffi::OsStr> = l.meta.rel.iter().collect();
        let (name, parent) = comps.split_last().expect("non-empty");
        let ctx = || format!("建立链接 {}/{}", stage.part.name(), l.meta.rel.display());
        let dir = ensure_dirs(root, parent).with_context(ctx)?;
        rustix::fs::symlinkat(&l.target[..], &dir, *name).with_context(ctx)?;
        if is_root() {
            rustix::fs::chownat(
                &dir,
                *name,
                Some(rustix::process::Uid::from_raw(l.meta.uid)),
                Some(rustix::process::Gid::from_raw(l.meta.gid)),
                AtFlags::SYMLINK_NOFOLLOW,
            )
            .with_context(ctx)?;
        }
        rustix::fs::utimensat(&dir, *name, &times(l.meta.mtime), AtFlags::SYMLINK_NOFOLLOW)
            .with_context(ctx)?;
    }
    stage
        .dirs
        .sort_by_key(|m| std::cmp::Reverse(m.rel.components().count()));
    for m in &stage.dirs {
        let ctx = || format!("设置目录 {}/{}", stage.part.name(), m.rel.display());
        let fd = safefs::open_dir_path(root, &m.rel).with_context(ctx)?;
        apply_fd(fd.as_fd(), m).with_context(ctx)?;
    }
    if let Some(m) = &stage.root {
        apply_fd(root, m).with_context(|| format!("设置 {} 的根目录", stage.part.name()))?;
    }
    Ok(())
}

/// 从归档恢复所选部分到各自的目标目录。`parts` 为空时恢复清单中的全部部分。
/// `targets` 给出每个部分的目标目录。返回前目标目录已被替换。
pub fn restore(
    from: &Path,
    instance: &str,
    parts: &[Part],
    targets: &dyn Fn(Part) -> PathBuf,
) -> Result<Summary> {
    restore_checked(from, instance, parts, |_| Ok(()), |p, _| targets(p))
}

fn restore_checked(
    from: &Path,
    instance: &str,
    parts: &[Part],
    check: impl FnOnce(&Manifest) -> Result<()>,
    targets: impl Fn(Part, SystemFormat) -> PathBuf,
) -> Result<Summary> {
    // 验证和解包共用一次打开的文件，保证读到的是同一份备份。
    let mut stages = Vec::new();
    let res = (|| -> Result<Summary> {
        let mut ar = open_archive(from)?;
        let mut entries = ar.entries()?;
        let manifest = take_manifest(entries.next())?;
        check(&manifest)?;
        let format = manifest.system_format.unwrap_or(SystemFormat::Directory);
        if manifest.instance != instance {
            bail!("备份属于实例 {}，不是 {instance}", manifest.instance);
        }
        let available: Vec<Part> = manifest
            .parts
            .iter()
            .filter_map(|p| Part::parse(p))
            .collect();
        let chosen: Vec<Part> = if parts.is_empty() {
            available.clone()
        } else {
            for (n, p) in parts.iter().enumerate() {
                if parts[..n].contains(p) {
                    bail!("重复的恢复部分 {}", p.name());
                }
                if !available.contains(p) {
                    bail!("备份中没有 {}", p.name());
                }
            }
            parts.to_vec()
        };
        if chosen.is_empty() {
            bail!("备份中没有可恢复的内容");
        }
        for part in &chosen {
            let target = targets(*part, format);
            let parent = target
                .parent()
                .context("目标目录没有上级目录")?
                .to_path_buf();
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode_private()
                .create(&parent)
                .with_context(|| format!("创建 {}", parent.display()))?;
            // 上级目录只给宿主服务访问，实例里的 setuid 文件在宿主上走不到（05）。
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700))
                .with_context(|| format!("设置 {} 的权限", parent.display()))?;
            let dir = parent.join(format!(".restore-{}", random_token(8)));
            rustix::fs::mkdir(&dir, Mode::from_raw_mode(0o700))
                .with_context(|| format!("创建 {}", dir.display()))?;
            let fd = safefs::open_root(&dir)?;
            stages.push(Stage {
                part: *part,
                target,
                dir,
                fd: Some(fd),
                root: None,
                dirs: Vec::new(),
                links: Vec::new(),
            });
        }
        let mut sum = Summary {
            parts: chosen.iter().map(|p| p.name().to_string()).collect(),
            skipped: manifest.skipped.clone(),
            ..Default::default()
        };
        restore_entries(entries, &mut stages, &available, &mut sum)?;
        // tar 遇到第一个全零块或 EOF 都会停止。核对第二个结束块并读完压缩流，
        // 否则在两个条目之间截断的备份也会替换原目录。
        let mut reader = ar.into_inner();
        let mut block = [0; 512];
        reader.read_exact(&mut block).context("缺少备份结束块")?;
        if block != [0; 512] {
            bail!("备份结束块无效");
        }
        while let n @ 1.. = reader.read(&mut block)? {
            if block[..n].iter().any(|b| *b != 0) {
                bail!("备份结束后仍有数据");
            }
        }
        for s in &mut stages {
            if s.root.is_none() {
                bail!("备份缺少 {} 的根目录", s.part.name());
            }
            if s.part == Part::System && format == SystemFormat::Ext4Image {
                check_disk(&s.dir)?;
            }
            finish_stage(s)?;
        }
        Ok(sum)
    })();
    let sum = match res {
        Ok(sum) => sum,
        Err(e) => {
            for s in &mut stages {
                s.fd = None;
                let _ = safefs::remove_tree(&s.dir);
            }
            return Err(e);
        }
    };
    // 替换：旧目录改名后删除。新目录先就位，旧目录删不干净时只报告。
    let mut leftovers = Vec::new();
    for s in &mut stages {
        s.fd = None;
        let parent = s.target.parent().expect("checked");
        if std::fs::symlink_metadata(&s.target).is_ok() {
            let old = parent.join(format!(".old-{}", random_token(8)));
            std::fs::rename(&s.target, &old)
                .with_context(|| format!("移开 {}", s.target.display()))?;
            std::fs::rename(&s.dir, &s.target)
                .with_context(|| format!("放置 {}", s.target.display()))?;
            if let Err(e) = safefs::remove_tree(&old) {
                leftovers.push(format!("{e:#}"));
            }
        } else {
            std::fs::rename(&s.dir, &s.target)
                .with_context(|| format!("放置 {}", s.target.display()))?;
        }
    }
    if !leftovers.is_empty() {
        bail!("已恢复，但旧目录没有删干净：{}", leftovers.join("；"));
    }
    Ok(sum)
}

trait PrivateMode {
    fn mode_private(&mut self) -> &mut Self;
}

impl PrivateMode for std::fs::DirBuilder {
    fn mode_private(&mut self) -> &mut Self {
        use std::os::unix::fs::DirBuilderExt;
        self.mode(0o700)
    }
}

// ---- 实例操作锁 ----

/// 持有中的操作锁，释放时主动解锁。只关闭文件不够：别的线程正在启动子进程时，子进程在执行
/// 新程序之前仍带着这个文件，锁会晚一会儿才放，别人就误以为正在备份。
#[derive(Debug)]
pub struct OpsLock(File);

impl Drop for OpsLock {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.0, rustix::fs::FlockOperation::Unlock);
    }
}

/// 实例目录下的操作锁。备份、恢复和启动实例互斥（自定）。
pub fn lock_instance(inst_dir: &Path) -> Result<OpsLock> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode_private()
        .create(inst_dir)?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc_nofollow())
        .open(inst_dir.join("ops.lock"))?;
    rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .map_err(|_| anyhow::anyhow!("实例正在备份或恢复"))?;
    Ok(OpsLock(f))
}

// ---- 命令 ----

/// 允许备份和恢复的实例：已停用且已停止（或出错），或已归档（自定）。
pub fn check_idle(inst: &crate::store::Instance) -> Result<()> {
    if inst.archived {
        return Ok(());
    }
    if inst.enabled || !matches!(inst.state.as_str(), "stopped" | "error") {
        bail!(
            "实例 {} 当前为 {}{}，先在管理页停止实例",
            inst.id,
            inst.state,
            if inst.enabled { "（已启用）" } else { "" }
        );
    }
    Ok(())
}

/// 实例目录里现有系统的格式。两种都有时取运行方式对应的一种。
fn current_format(inst_dir: &Path, isolation: Option<Isolation>) -> Option<SystemFormat> {
    let wanted = isolation.map(SystemFormat::of);
    wanted.filter(|f| f.exists(inst_dir)).or_else(|| {
        [SystemFormat::Ext4Image, SystemFormat::Directory]
            .into_iter()
            .find(|f| f.exists(inst_dir))
    })
}

/// 恢复系统部分前核对格式：以实例的运行方式为准，节点没有记录运行方式时以实例目录里现有
/// 的系统为准，两者都没有（例如在新机器上恢复）时按备份的格式写入。
fn check_target(
    instance: &str,
    inst_dir: &Path,
    isolation: Option<Isolation>,
    from: SystemFormat,
) -> Result<()> {
    let want = isolation
        .map(SystemFormat::of)
        .or_else(|| current_format(inst_dir, None));
    match want {
        Some(w) if w != from => bail!(
            "备份里是{}，实例 {instance} 用的是{}，不能恢复系统部分。可以加 --only workspace 只恢复工作区，或先把实例的运行方式改成与备份一致并重建系统",
            from.label(),
            w.label()
        ),
        _ => Ok(()),
    }
}

struct Ctx {
    id: String,
    name: String,
    workspace_id: String,
    workspace: PathBuf,
    dir: PathBuf,
    /// 实例的运行方式。节点上没有启动过时为空。
    isolation: Option<Isolation>,
    _lock: OpsLock,
}

fn context(config: &Path, instance: &str) -> Result<Ctx> {
    use crate::node::{agent, rpc, serve};
    use crate::supervisor::multi;
    let rt = agent::load_runtime(config)?;
    let data = &rt.data_dir;
    let mut bindings = serve::load_bindings(data)?;
    let bound = bindings.remove(instance);
    if bound.is_none() && (!bindings.is_empty() || data.join("node/binding.json").exists()) {
        bail!("节点上找不到实例 {instance}");
    }
    let (name, workspace_id, isolation) = if let Some(b) = &bound {
        if !rpc::valid_id("inst-", instance) || !rpc::valid_id("ws-", &b.workspace_id) {
            bail!("节点实例绑定无效");
        }
        // 实例的显示名只在 Main 上，节点的备份清单以实例 ID 标识。
        (instance.to_owned(), b.workspace_id.clone(), b.isolation)
    } else {
        let cfg = crate::config::Config::load(config)?;
        let conn = crate::db::open(&cfg.database.target(data)?)?;
        let store = crate::store::Store::new(conn, data);
        let inst = store
            .get_instance(instance)
            .map_err(|e| anyhow::anyhow!("找不到实例 {instance}：{e}"))?;
        if inst.node_id != crate::supervisor::nodes::LOCAL {
            bail!("请在实例所属的执行节点 {} 上运行该命令", inst.node_id);
        }
        check_idle(&inst)?;
        (
            inst.name,
            inst.workspace_id,
            Some(inst.runtime_applied.isolation),
        )
    };
    let dir = data.join("instances").join(instance);
    let lock = lock_instance(&dir)?;
    // 与 launch 持同一把锁，先锁再查询，避免检查结束后又开机。本机实例也要查：停止超时后
    // 状态为 `error`，沙箱可能还在运行。
    if multi::running(&rt)?
        .iter()
        .any(|id| rpc::runtime_epoch(instance, id).is_some())
    {
        bail!("实例 {instance} 的沙箱仍在运行，请先在 Main 的管理页停止，停不下来时用强制停止");
    }
    Ok(Ctx {
        id: instance.to_owned(),
        name,
        workspace: data.join("workspaces").join(&workspace_id),
        workspace_id,
        dir,
        isolation,
        _lock: lock,
    })
}

fn print_summary(file: &Path, sum: &Summary) -> Result<()> {
    for s in &sum.skipped {
        eprintln!("跳过 {}（{}）", s.path, s.reason);
    }
    println!(
        "{}",
        serde_json::json!({
            "file": file,
            "parts": sum.parts,
            "entries": sum.entries,
            "bytes": sum.bytes,
            "skipped": sum.skipped.len(),
        })
    );
    Ok(())
}

/// `agent-os backup`。
pub fn run_backup(config: &Path, instance: &str, out: &Path, only: Option<Part>) -> Result<()> {
    let c = context(config, instance)?;
    let format = current_format(&c.dir, c.isolation)
        .or(c.isolation.map(SystemFormat::of))
        .unwrap_or(SystemFormat::Directory);
    let system = format.dir(&c.dir);
    let mut parts = Vec::new();
    for p in [Part::Workspace, Part::System] {
        if only.is_some_and(|o| o != p) {
            continue;
        }
        let dir = match p {
            Part::Workspace => &c.workspace,
            Part::System => &system,
        };
        if std::fs::symlink_metadata(dir).is_err() {
            if only.is_some() {
                bail!("{} 不存在：{}", p.name(), dir.display());
            }
            eprintln!("{} 不存在，不备份：{}", p.name(), dir.display());
            continue;
        }
        parts.push((p, dir.clone()));
    }
    let sum = write_archive(
        out,
        &Identity {
            instance: &c.id,
            name: &c.name,
            workspace_id: &c.workspace_id,
            isolation: c.isolation,
            system_format: format,
        },
        &parts,
    )?;
    print_summary(out, &sum)
}

/// `agent-os restore`。
pub fn run_restore(config: &Path, instance: &str, from: &Path, only: Option<Part>) -> Result<()> {
    let c = context(config, instance)?;
    let parts: Vec<Part> = only.into_iter().collect();
    let sum = restore_checked(
        from,
        &c.id,
        &parts,
        |m| {
            if m.workspace_id != c.workspace_id {
                bail!(
                    "备份的工作区 {} 与实例当前的工作区 {} 不同",
                    m.workspace_id,
                    c.workspace_id
                );
            }
            if only != Some(Part::Workspace) && m.parts.iter().any(|p| p == Part::System.name()) {
                check_target(
                    &c.id,
                    &c.dir,
                    c.isolation,
                    m.system_format.unwrap_or(SystemFormat::Directory),
                )?;
            }
            Ok(())
        },
        |p, format| match p {
            Part::Workspace => c.workspace.clone(),
            Part::System => format.dir(&c.dir),
        },
    )?;
    print_summary(from, &sum)
}

#[cfg(test)]
mod sparse_tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn copy_keeps_zero_blocks_as_holes() {
        let dir = tempfile::tempdir().unwrap();
        let mut data = vec![0u8; 8 * 1024 * 1024];
        data[10] = 1;
        data[8 * 1024 * 1024 - 1] = 2;
        let p = dir.path().join("img");
        let mut f = File::create(&p).unwrap();
        let n = copy_sparse(&mut &data[..], &mut f).unwrap();
        drop(f);
        assert_eq!(n, data.len() as u64);
        assert_eq!(std::fs::read(&p).unwrap(), data);
        let m = std::fs::metadata(&p).unwrap();
        assert!(
            m.blocks() * 512 < m.len() / 4,
            "中间的零留成空洞：{}",
            m.blocks()
        );
        // 末尾全零也保持长度。
        let p2 = dir.path().join("img2");
        let mut f = File::create(&p2).unwrap();
        copy_sparse(&mut &[7u8, 0, 0][..], &mut f).unwrap();
        assert_eq!(std::fs::read(&p2).unwrap(), vec![7, 0, 0]);
    }

    #[test]
    fn system_format_follows_the_instance_then_the_layout() {
        use SystemFormat::*;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let check = |i, f| check_target("inst-a", dir, i, f).is_ok();
        // 全新的机器：以运行方式为准，节点没有记录时按备份的格式。
        assert_eq!(current_format(dir, Some(Isolation::Kvm)), None);
        assert!(check(Some(Isolation::Kvm), Ext4Image));
        assert!(!check(Some(Isolation::Kvm), Directory));
        assert!(!check(Some(Isolation::Container), Ext4Image));
        assert!(check(Some(Isolation::Container), Directory));
        assert!(check(None, Ext4Image) && check(None, Directory));
        // 节点没有记录运行方式，但实例目录里已有系统。
        std::fs::create_dir_all(dir.join("system/etc")).unwrap();
        assert_eq!(current_format(dir, None), Some(Directory));
        assert!(check(None, Directory) && !check(None, Ext4Image));
        // 两种都有时取运行方式对应的一种。
        std::fs::create_dir(dir.join("disk")).unwrap();
        std::fs::write(dir.join("disk/system.img"), b"").unwrap();
        assert_eq!(
            current_format(dir, Some(Isolation::Container)),
            Some(Directory)
        );
        assert_eq!(current_format(dir, Some(Isolation::Kvm)), Some(Ext4Image));
        assert_eq!(Ext4Image.dir(dir), dir.join("disk"));
    }

    #[test]
    fn incomplete_archives_leave_original_in_place() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("workspace");
        std::fs::create_dir(&ws).unwrap();
        std::fs::write(ws.join("data"), b"old").unwrap();
        let id = Identity {
            instance: "inst-a",
            name: "a",
            workspace_id: "ws-a",
            isolation: None,
            system_format: SystemFormat::Directory,
        };
        for name in ["full.tar", "full.tar.zst"] {
            let full = d.path().join(name);
            write_archive(&full, &id, &[(Part::Workspace, ws.clone())]).unwrap();
            let bytes = std::fs::read(&full).unwrap();
            std::fs::write(ws.join("data"), b"current").unwrap();
            let cuts = if name.ends_with(".zst") {
                vec![bytes.len() - 1]
            } else {
                // 文件条目前、文件中间、两个结束块之间。
                vec![bytes.len() - 2048, bytes.len() - 1535, bytes.len() - 512]
            };
            for len in cuts {
                std::fs::write(&full, &bytes[..len]).unwrap();
                assert!(restore(&full, id.instance, &[], &|_| ws.clone()).is_err());
                assert_eq!(std::fs::read(ws.join("data")).unwrap(), b"current");
            }
            std::fs::write(&full, &bytes).unwrap();
            restore(&full, id.instance, &[], &|_| ws.clone()).unwrap();
            assert_eq!(std::fs::read(ws.join("data")).unwrap(), b"old");
        }
    }

    #[test]
    fn manifest_records_the_system_format() {
        let d = tempfile::tempdir().unwrap();
        let disk = d.path().join("disk");
        std::fs::create_dir(&disk).unwrap();
        std::fs::write(disk.join("system.img"), b"image").unwrap();
        let id = Identity {
            instance: "inst-a",
            name: "a",
            workspace_id: "ws-a",
            isolation: Some(Isolation::Kvm),
            system_format: SystemFormat::Ext4Image,
        };
        let full = d.path().join("full.tar");
        write_archive(&full, &id, &[(Part::System, disk.clone())]).unwrap();
        let m = read_manifest(&full).unwrap();
        assert_eq!(m.format, FORMAT_IMAGE, "旧版本据此拒绝");
        assert_eq!(m.isolation, Some(Isolation::Kvm));
        assert_eq!(m.system_format, Some(SystemFormat::Ext4Image));
        let text = serde_json::to_string(&m).unwrap();
        assert!(
            text.contains(r#""isolation":"kvm","system_format":"ext4-image""#),
            "{text}"
        );
        // 只有工作区时不写系统格式，旧版本照常能恢复。
        let ws = d.path().join("ws.tar");
        write_archive(&ws, &id, &[(Part::Workspace, disk)]).unwrap();
        let m = read_manifest(&ws).unwrap();
        assert_eq!((m.format, m.system_format), (FORMAT, None));
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    /// 子进程还带着锁文件时，放掉的锁也能马上再拿。
    #[test]
    fn a_released_lock_is_free_even_if_a_child_still_has_the_file() {
        let t = tempfile::tempdir().unwrap();
        let held = lock_instance(t.path()).unwrap();
        assert!(lock_instance(t.path()).is_err());
        let child = held.0.try_clone().unwrap();
        drop(held);
        lock_instance(t.path()).unwrap();
        drop(child);
    }
}

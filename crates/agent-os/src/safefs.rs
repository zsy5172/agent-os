//! 从已验证的目录句柄出发遍历、创建和删除实例目录（05、A21）。
//!
//! 实例内 root 写入的文件在宿主上可能属于 uid 0，带 setuid 位，或是指向任意位置的
//! 符号链接。这里的每一步只打开一个名字，用 `openat2` 加 `RESOLVE_BENEATH`、
//! `RESOLVE_NO_SYMLINKS` 和 `RESOLVE_NO_XDEV`，不跟随链接，不跨挂载点。

use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, Stat};
use rustix::io::Errno;

pub fn resolve() -> ResolveFlags {
    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV
}

/// 打开遍历起点：必须是真实目录，不跟随末级链接。
pub fn open_root(path: &Path) -> std::io::Result<OwnedFd> {
    Ok(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

/// 打开某个目录下的子目录。`EXDEV` 表示它是挂载点。
pub fn open_dir_at(dir: BorrowedFd<'_>, name: &OsStr) -> Result<OwnedFd, Errno> {
    rustix::fs::openat2(
        dir,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        resolve(),
    )
}

/// 按相对路径逐层打开子目录（`""` 为起点本身）。
pub fn open_dir_path(root: BorrowedFd<'_>, rel: &Path) -> Result<OwnedFd, Errno> {
    let rel = if rel.as_os_str().is_empty() {
        Path::new(".")
    } else {
        rel
    };
    rustix::fs::openat2(
        root,
        rel,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        resolve(),
    )
}

fn open_file_at(dir: BorrowedFd<'_>, name: &OsStr) -> Result<OwnedFd, Errno> {
    rustix::fs::openat2(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
        resolve(),
    )
}

/// 读取符号链接本身的文本：`O_PATH | O_NOFOLLOW` 取得链接句柄，再以空路径 `readlinkat`。
pub fn read_link_at(dir: BorrowedFd<'_>, name: &OsStr) -> Result<Vec<u8>, Errno> {
    let fd = open_file_or_path(dir, name)?;
    let st = rustix::fs::fstat(&fd)?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Symlink {
        return Err(Errno::INVAL);
    }
    Ok(rustix::fs::readlinkat(&fd, "", Vec::new())?.into_bytes())
}

/// 目录下的名字，排序后返回，不含 `.` 和 `..`。
pub fn list(dir: BorrowedFd<'_>) -> Result<Vec<OsString>, Errno> {
    let mut d = Dir::read_from(dir)?;
    let mut names = Vec::new();
    while let Some(e) = d.read() {
        let e = e?;
        let n = e.file_name().to_bytes();
        if n == b"." || n == b".." {
            continue;
        }
        names.push(OsString::from_vec(n.to_vec()));
    }
    names.sort();
    Ok(names)
}

fn lstat_at(dir: BorrowedFd<'_>, name: &OsStr) -> Result<Stat, Errno> {
    rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
}

/// 遍历时交给调用方的一项。路径相对起点，起点自身为空路径。
pub enum Item<'a> {
    Dir {
        rel: &'a Path,
        stat: &'a Stat,
    },
    File {
        rel: &'a Path,
        stat: &'a Stat,
        file: std::fs::File,
    },
    Symlink {
        rel: &'a Path,
        stat: &'a Stat,
        target: Vec<u8>,
    },
    /// 挂载点，不进入。
    Mount {
        rel: &'a Path,
    },
    /// 管道、设备、套接字。
    Other {
        rel: &'a Path,
        kind: &'static str,
    },
}

pub fn kind_name(t: FileType) -> &'static str {
    match t {
        FileType::Fifo => "fifo",
        FileType::CharacterDevice => "char-device",
        FileType::BlockDevice => "block-device",
        FileType::Socket => "socket",
        _ => "unknown",
    }
}

/// 先序遍历，目录先于其内容，同级按名字排序。
pub fn walk(root: &Path, f: &mut dyn FnMut(Item<'_>) -> Result<()>) -> Result<()> {
    let fd = open_root(root).with_context(|| format!("打开 {}", root.display()))?;
    let st = rustix::fs::fstat(&fd)?;
    f(Item::Dir {
        rel: Path::new(""),
        stat: &st,
    })?;
    walk_dir(fd.as_fd(), &PathBuf::new(), f)
}

fn walk_dir(
    dir: BorrowedFd<'_>,
    rel: &Path,
    f: &mut dyn FnMut(Item<'_>) -> Result<()>,
) -> Result<()> {
    let names = list(dir).with_context(|| format!("读取目录 {}", show(rel)))?;
    for name in names {
        let child = rel.join(&name);
        let st = match lstat_at(dir, &name) {
            Ok(st) => st,
            Err(Errno::NOENT) => continue,
            Err(e) => return Err(e).with_context(|| format!("查看 {}", show(&child))),
        };
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory => match open_dir_at(dir, &name) {
                Ok(sub) => {
                    let st = check_same(&sub, FileType::Directory, &child)?;
                    f(Item::Dir {
                        rel: &child,
                        stat: &st,
                    })?;
                    walk_dir(sub.as_fd(), &child, f)?;
                }
                Err(Errno::XDEV) => f(Item::Mount { rel: &child })?,
                Err(e) => return Err(e).with_context(|| format!("打开目录 {}", show(&child))),
            },
            FileType::RegularFile => match open_file_at(dir, &name) {
                Ok(fd) => {
                    let st = check_same(&fd, FileType::RegularFile, &child)?;
                    f(Item::File {
                        rel: &child,
                        stat: &st,
                        file: std::fs::File::from(fd),
                    })?;
                }
                Err(Errno::XDEV) => f(Item::Mount { rel: &child })?,
                Err(e) => return Err(e).with_context(|| format!("打开文件 {}", show(&child))),
            },
            FileType::Symlink => {
                let target = read_link_at(dir, &name)
                    .with_context(|| format!("读取链接 {}", show(&child)))?;
                f(Item::Symlink {
                    rel: &child,
                    stat: &st,
                    target,
                })?;
            }
            t => f(Item::Other {
                rel: &child,
                kind: kind_name(t),
            })?,
        }
    }
    Ok(())
}

fn check_same(fd: &OwnedFd, want: FileType, rel: &Path) -> Result<Stat> {
    let st = rustix::fs::fstat(fd)?;
    if FileType::from_raw_mode(st.st_mode) != want {
        bail!("{} 在遍历时改变了类型", show(rel));
    }
    Ok(st)
}

pub fn show(rel: &Path) -> String {
    if rel.as_os_str().is_empty() {
        ".".into()
    } else {
        rel.display().to_string()
    }
}

/// 删除 `path` 指向的条目及其内容。符号链接只删条目；挂载点不进入、不删除，
/// 其余内容照常删除，最后报告留下的挂载点。上级目录按普通路径打开，必须是
/// 宿主自己的目录。`path` 不存在时什么也不做。
pub fn remove_tree(path: &Path) -> Result<()> {
    let parent = path.parent().context("路径没有上级目录")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let name = path.file_name().context("路径没有文件名")?;
    let pfd = match open_root(parent) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("打开 {}", parent.display())),
    };
    let mut mounts = Vec::new();
    remove_entry(pfd.as_fd(), name, Path::new(name), &mut mounts)
        .with_context(|| format!("删除 {}", path.display()))?;
    if !mounts.is_empty() {
        let list: Vec<String> = mounts
            .iter()
            .map(|p| parent.join(p).display().to_string())
            .collect();
        bail!(
            "删除 {} 时遇到挂载点，没有进入：{}",
            path.display(),
            list.join("、")
        );
    }
    Ok(())
}

fn remove_entry(
    dir: BorrowedFd<'_>,
    name: &OsStr,
    rel: &Path,
    mounts: &mut Vec<PathBuf>,
) -> Result<()> {
    let st = match lstat_at(dir, name) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("查看 {}", rel.display())),
    };
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return match open_file_or_path(dir, name) {
            Err(Errno::XDEV) => {
                mounts.push(rel.to_path_buf());
                Ok(())
            }
            _ => match rustix::fs::unlinkat(dir, name, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => Ok(()),
                Err(e) => Err(e).with_context(|| format!("删除 {}", rel.display())),
            },
        };
    }
    let sub = match open_dir_at(dir, name) {
        Ok(fd) => fd,
        Err(Errno::XDEV) => {
            mounts.push(rel.to_path_buf());
            return Ok(());
        }
        Err(e) => return Err(e).with_context(|| format!("打开目录 {}", rel.display())),
    };
    let before = mounts.len();
    for child in list(sub.as_fd()).with_context(|| format!("读取目录 {}", rel.display()))? {
        remove_entry(sub.as_fd(), &child, &rel.join(&child), mounts)?;
    }
    drop(sub);
    if mounts.len() > before {
        return Ok(());
    }
    match rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(e).with_context(|| format!("删除目录 {}", rel.display())),
    }
}

/// 用 `O_PATH` 取得条目本身的句柄，不读内容。跨挂载点时报 `EXDEV`。
fn open_file_or_path(dir: BorrowedFd<'_>, name: &OsStr) -> Result<OwnedFd, Errno> {
    rustix::fs::openat2(
        dir,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        resolve(),
    )
}

/// 相对路径的各段，拒绝空段、`.`、`..`、绝对路径和 NUL。
pub fn safe_components(rel: &[u8]) -> Option<Vec<&OsStr>> {
    if rel.is_empty() || rel[0] == b'/' || rel.contains(&0) {
        return None;
    }
    let trimmed = rel.strip_suffix(b"/").unwrap_or(rel);
    let mut out = Vec::new();
    for part in trimmed.split(|b| *b == b'/') {
        if part.is_empty() || part == b"." || part == b".." {
            return None;
        }
        out.push(OsStr::from_bytes(part));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("safefs-{}", crate::util::random_token(8)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn walk_reads_links_without_following() {
        let d = tmp();
        let outside = d.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"x").unwrap();
        let root = d.join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/file"), b"hello").unwrap();
        symlink("../outside", root.join("out")).unwrap();
        symlink("missing", root.join("sub/dangling")).unwrap();
        let mut seen = Vec::new();
        walk(&root, &mut |it| {
            seen.push(match it {
                Item::Dir { rel, .. } => format!("d {}", show(rel)),
                Item::File { rel, .. } => format!("f {}", show(rel)),
                Item::Symlink { rel, target, .. } => {
                    format!("l {} {}", show(rel), String::from_utf8_lossy(&target))
                }
                Item::Mount { rel } => format!("m {}", show(rel)),
                Item::Other { rel, .. } => format!("o {}", show(rel)),
            });
            Ok(())
        })
        .unwrap();
        assert_eq!(
            seen,
            [
                "d .",
                "l out ../outside",
                "d sub",
                "l sub/dangling missing",
                "f sub/file"
            ]
        );
        // 起点本身是链接时拒绝。
        symlink(&root, d.join("rootlink")).unwrap();
        assert!(walk(&d.join("rootlink"), &mut |_| Ok(())).is_err());
        remove_tree(&root).unwrap();
        assert!(!root.exists());
        assert_eq!(std::fs::read(outside.join("secret")).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn remove_tree_only_unlinks_symlink_entries() {
        let d = tmp();
        let target = d.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), b"1").unwrap();
        // 要删的路径本身是指向目录的链接：只删链接。
        symlink(&target, d.join("link")).unwrap();
        remove_tree(&d.join("link")).unwrap();
        assert!(target.join("keep").exists());
        assert!(std::fs::symlink_metadata(d.join("link")).is_err());
        // 不存在时成功。
        remove_tree(&d.join("none")).unwrap();
        remove_tree(&d.join("none/child")).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn components() {
        assert!(safe_components(b"a/b/c").is_some());
        assert_eq!(safe_components(b"a/b/").unwrap().len(), 2);
        for bad in [
            &b""[..],
            b"/a",
            b"a/../b",
            b"..",
            b"a//b",
            b"./a",
            b"a/.",
            b"a\0b",
        ] {
            assert!(safe_components(bad).is_none(), "{:?}", bad);
        }
    }
}

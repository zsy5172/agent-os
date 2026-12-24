//! 工作区用量（16，管理端后端实现的“工作区用量”）。
//!
//! 从工作区目录句柄出发逐层打开子目录，与记忆文件访问一样不跟随链接、不跨挂载点。
//! 按占用的块计，链接数大于 1 的文件只计一次。结果按目录的设备号和 inode 缓存 60 秒，
//! 同一工作区同时只统计一次。

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, FileType, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    /// 占用的空间，`st_blocks × 512`。
    pub bytes: u64,
    /// 目录以外的条目，含符号链接。
    pub files: u64,
    /// 子目录，不含工作区目录本身。
    pub dirs: u64,
    pub measured_at: String,
    /// 到达条目数、深度或时间上限，数值只是已统计的部分。
    pub partial: bool,
    /// 没有进入的挂载点。
    pub skipped_mounts: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub entries: u64,
    pub depth: u32,
    pub time: Duration,
}

/// 时间上限短于节点请求的 30 秒超时。
pub const LIMITS: Limits = Limits {
    entries: 2_000_000,
    depth: 256,
    time: Duration::from_secs(20),
};

pub const CACHE_TTL: Duration = Duration::from_secs(60);

struct Walk {
    lim: Limits,
    deadline: Instant,
    entries: u64,
    seen: HashSet<(u64, u64)>,
    u: Usage,
}

impl Walk {
    fn full(&mut self) -> bool {
        let full = self.entries >= self.lim.entries || Instant::now() >= self.deadline;
        if full {
            self.u.partial = true;
        }
        full
    }

    // `Stat` 字段的类型随平台不同，转换在部分平台上是多余的。
    #[allow(clippy::unnecessary_cast)]
    fn add(&mut self, st: &Stat) {
        if st.st_nlink > 1 && !self.seen.insert((st.st_dev as u64, st.st_ino as u64)) {
            return;
        }
        self.u.bytes = self
            .u
            .bytes
            .saturating_add((st.st_blocks as u64).saturating_mul(512));
    }

    fn dir(&mut self, fd: BorrowedFd<'_>, depth: u32) {
        // 先读完名字再进入子目录，每层只占一个句柄。
        let Ok(names) = crate::safefs::list(fd) else {
            return;
        };
        for name in names {
            if self.full() {
                return;
            }
            self.entries += 1;
            // 统计途中被删除或无法查看的条目跳过。
            let Ok(st) = rustix::fs::statat(fd, &name, AtFlags::SYMLINK_NOFOLLOW) else {
                continue;
            };
            if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
                self.u.files += 1;
                self.add(&st);
                continue;
            }
            match crate::safefs::open_dir_at(fd, &name) {
                Err(Errno::XDEV) => self.u.skipped_mounts += 1,
                Err(_) => {
                    self.u.dirs += 1;
                    self.add(&st);
                }
                Ok(child) => {
                    self.u.dirs += 1;
                    self.add(&st);
                    if depth >= self.lim.depth {
                        self.u.partial = true;
                    } else {
                        self.dir(child.as_fd(), depth + 1);
                    }
                }
            }
        }
    }
}

/// 不经缓存统计一次。
pub fn measure(root: BorrowedFd<'_>, lim: Limits) -> std::io::Result<Usage> {
    let st = rustix::fs::fstat(root)?;
    let mut w = Walk {
        lim,
        deadline: Instant::now() + lim.time,
        entries: 0,
        seen: HashSet::new(),
        u: Usage::default(),
    };
    w.add(&st);
    w.dir(root, 1);
    w.u.measured_at = crate::util::now();
    Ok(w.u)
}

type Slot = Arc<Mutex<Option<(Instant, Usage)>>>;

fn slots() -> &'static Mutex<HashMap<(u64, u64), Slot>> {
    static S: OnceLock<Mutex<HashMap<(u64, u64), Slot>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

/// 60 秒内返回上次的结果。同一工作区同时只统计一次，后到的调用等待同一结果。
#[allow(clippy::unnecessary_cast)]
pub fn cached(root: BorrowedFd<'_>) -> std::io::Result<Usage> {
    let st = rustix::fs::fstat(root)?;
    let key = (st.st_dev as u64, st.st_ino as u64);
    let slot = slots()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key)
        .or_default()
        .clone();
    let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, u)) = g.as_ref()
        && at.elapsed() < CACHE_TTL
    {
        return Ok(u.clone());
    }
    let u = measure(root, LIMITS)?;
    *g = Some((Instant::now(), u.clone()));
    Ok(u)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn open(p: &std::path::Path) -> std::os::fd::OwnedFd {
        crate::safefs::open_root(p).unwrap()
    }

    #[test]
    fn counts_blocks_once_and_skips_links() {
        let t = tempfile::tempdir().unwrap();
        let ws = t.path().join("ws");
        std::fs::create_dir_all(ws.join("a/b")).unwrap();
        std::fs::write(ws.join("a/b/big"), vec![7u8; 256 * 1024]).unwrap();
        std::fs::hard_link(ws.join("a/b/big"), ws.join("a/big-again")).unwrap();
        // 链接指向工作区外的大文件，不跟随。
        let outside = t.path().join("outside");
        std::fs::write(&outside, vec![1u8; 1024 * 1024]).unwrap();
        symlink(&outside, ws.join("link")).unwrap();
        symlink(t.path(), ws.join("dirlink")).unwrap();

        let u = measure(open(&ws).as_fd(), LIMITS).unwrap();
        assert_eq!(u.dirs, 2);
        assert_eq!(u.files, 4, "big、big-again、两个链接");
        assert!(!u.partial);
        assert_eq!(u.skipped_mounts, 0);
        assert!(u.bytes >= 256 * 1024, "{u:?}");
        assert!(
            u.bytes < 512 * 1024 + 64 * 1024,
            "硬链接只计一次，不跟随链接：{u:?}"
        );
        assert!(!u.measured_at.is_empty());
    }

    #[test]
    fn stops_at_limits() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..10 {
            std::fs::write(t.path().join(format!("f{i}")), b"x").unwrap();
        }
        let mut deep = t.path().to_path_buf();
        for i in 0..5 {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("bottom"), b"x").unwrap();

        let fd = open(t.path());
        let few = Limits {
            entries: 3,
            ..LIMITS
        };
        let u = measure(fd.as_fd(), few).unwrap();
        assert!(u.partial);
        assert_eq!(u.files + u.dirs, 3);

        let shallow = Limits { depth: 2, ..LIMITS };
        let u = measure(fd.as_fd(), shallow).unwrap();
        assert!(u.partial);
        assert_eq!(u.dirs, 2, "只进入两层：{u:?}");

        let u = measure(fd.as_fd(), LIMITS).unwrap();
        assert!(!u.partial);
        assert_eq!((u.files, u.dirs), (11, 5));
    }

    #[test]
    fn cache_returns_the_same_measurement() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("a"), b"x").unwrap();
        let fd = open(t.path());
        let first = cached(fd.as_fd()).unwrap();
        std::fs::write(t.path().join("b"), vec![0u8; 64 * 1024]).unwrap();
        let second = cached(fd.as_fd()).unwrap();
        assert_eq!(first, second, "60 秒内不重新统计");
        assert_eq!(measure(fd.as_fd(), LIMITS).unwrap().files, 2);
    }
}

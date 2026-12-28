//! U 盘（24 第 4 批，hardware.md 的“U 盘”）：挂入的一侧找分区、提高单次传输、挂到宿主，
//! 再放进容器的 `/media/<名称>`；弹出时先在容器里卸载。

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// 单次传输：2048 个扇区（1 MB）。
pub const MAX_SECTORS: &str = "2048";

/// 宿主上挂载 U 盘的目录。
pub fn host_dir(runtime_id: &str, name: &str) -> PathBuf {
    Path::new("/run/agent-os/media").join(runtime_id).join(name)
}

/// 一个沙箱在宿主上挂着的 U 盘的名称。
pub fn mounted(runtime_id: &str) -> Vec<String> {
    std::fs::read_dir(host_dir(runtime_id, ""))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

/// 把没落盘的内容写进 U 盘。要在硬件流断开之前调用。会阻塞。
pub fn flush(dir: &Path) -> io::Result<()> {
    rustix::fs::syncfs(std::fs::File::open(dir)?).map_err(io::Error::from)
}

/// 服务退出前，把本机挂着的 U 盘都写完。会阻塞。
pub fn flush_all() {
    let dirs: Vec<PathBuf> = table()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .filter_map(|m| m.host.clone())
        .collect();
    for d in dirs {
        if let Err(e) = flush(&d) {
            tracing::warn!("退出前没能写完 U 盘 {}：{e}", d.display());
        }
    }
}

/// 反复卸载 `dir`：上次运行留下的挂载可能有几层。
pub fn unmount_all(dir: &Path) {
    use rustix::mount::UnmountFlags;
    for _ in 0..16 {
        if rustix::mount::unmount(dir, UnmountFlags::DETACH | UnmountFlags::NOFOLLOW).is_err() {
            break;
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// 设备文件里的整盘（`sdX`）。
pub fn disks(nodes: &[String]) -> Vec<String> {
    nodes
        .iter()
        .filter(|n| {
            n.len() >= 3 && n.starts_with("sd") && n[2..].bytes().all(|b| b.is_ascii_lowercase())
        })
        .cloned()
        .collect()
}

/// 整盘的分区（`sdX1`、`sdX2`…），按编号排序。
pub fn partitions(sys: &Path, disk: &str) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(sys.join("class/block").join(disk))
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| {
            n.starts_with(disk)
                && n[disk.len()..].bytes().all(|b| b.is_ascii_digit())
                && n.len() > disk.len()
        })
        .collect();
    v.sort_by_key(|n| n[disk.len()..].parse::<u32>().unwrap_or(u32::MAX));
    v
}

/// 文件系统类型（`blkid -p`），没有时为 `None`。
pub fn fs_type(dev: &Path) -> Option<String> {
    let out = std::process::Command::new("blkid")
        .args(["-p", "-o", "value", "-s", "TYPE"])
        .arg(dev)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then_some(t)
}

/// 第一个有文件系统的分区，没有分区时用整盘。
pub fn volume(disk: &str) -> Option<(PathBuf, String)> {
    let parts = partitions(Path::new("/sys"), disk);
    let candidates: Vec<String> = if parts.is_empty() {
        vec![disk.to_string()]
    } else {
        parts
    };
    candidates.into_iter().find_map(|p| {
        let dev = Path::new("/dev").join(&p);
        fs_type(&dev).map(|t| (dev, t))
    })
}

/// 用 `uid=`/`gid=` 选项给出属主的文件系统。
pub fn owner_by_option(fs: &str) -> bool {
    matches!(fs, "vfat" | "exfat" | "ntfs3" | "ntfs" | "msdos")
}

/// 挂载选项。
pub fn options(fs: &str, host_base: u64) -> String {
    let mut o = "nosuid,nodev,noexec".to_string();
    if owner_by_option(fs) {
        o.push_str(&format!(",uid={host_base},gid={host_base}"));
    }
    // 文件名按 UTF-8 转换。有的内核对 FAT 默认用 iso8859-1，中文文件名会变成乱码。
    match fs {
        "vfat" => o.push_str(",utf8=1"),
        "ntfs3" => o.push_str(",iocharset=utf8"),
        _ => {}
    }
    o
}

/// 这个内核能不能放心地改 `max_sectors`。6.11 到 6.13 的 `usb-storage` 先冻结队列再取参数
/// 锁，磁盘驱动初始化时反过来，拿着锁发命令。撞上时两边互相等，磁盘再也用不了，只能重启。
/// 6.14 起修正。
pub fn can_raise(release: &str) -> bool {
    use super::host::kernel_at_least;
    !kernel_at_least(release, (6, 11)) || kernel_at_least(release, (6, 14))
}

/// 提高单次传输的上限，失败时保持默认。之后每 2 秒读一次 `ioerr_cnt`，比提高时多了就
/// 把上限写回原来的值，只退一次；盘断开时停止。`sys` 为 sysfs 的位置（测试用）。
pub fn raise_max_sectors(sys: &Path, disk: &str, every: std::time::Duration) {
    let dev = sys.join("block").join(disk).join("device");
    let Ok(orig) = std::fs::read_to_string(dev.join("max_sectors")) else {
        return;
    };
    let orig = orig.trim().to_string();
    if std::fs::write(dev.join("max_sectors"), MAX_SECTORS).is_err() {
        return;
    }
    let errors = |d: &Path| -> Option<u64> {
        let s = std::fs::read_to_string(d.join("ioerr_cnt")).ok()?;
        let s = s.trim();
        u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()
    };
    let start = errors(&dev).unwrap_or(0);
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(every);
            let Some(n) = errors(&dev) else {
                return;
            };
            if n > start {
                let _ = std::fs::write(dev.join("max_sectors"), &orig);
                tracing::warn!("U 盘读写出错，单次传输退回 {orig} 个扇区");
                return;
            }
        }
    });
}

/// 挂到宿主上的目录。
pub fn mount(dev: &Path, fs: &str, dir: &Path, host_base: u64) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let st = std::process::Command::new("mount")
        .args(["-t", fs, "-o", &options(fs, host_base)])
        .arg(dev)
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .status()?;
    if !st.success() {
        let _ = std::fs::remove_dir(dir);
        return Err(io::Error::other(format!(
            "无法挂载 {}（{fs}）",
            dev.display()
        )));
    }
    Ok(())
}

/// 卸载宿主上的目录。`lazy` 用于设备已经不在的情况。
pub fn unmount(dir: &Path, lazy: bool) -> io::Result<()> {
    let flags = if lazy {
        rustix::mount::UnmountFlags::DETACH
    } else {
        rustix::mount::UnmountFlags::empty()
    };
    rustix::mount::unmount(dir, flags).map_err(io::Error::from)?;
    let _ = std::fs::remove_dir(dir);
    Ok(())
}

/// 节点上挂着的 U 盘，按沙箱和名称记，供弹出使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    pub instance: String,
    /// 宿主上的挂载目录；模拟驱动为空。
    pub host: Option<PathBuf>,
}

fn table() -> &'static Mutex<HashMap<(String, String), Media>> {
    static T: OnceLock<Mutex<HashMap<(String, String), Media>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

pub fn remember(runtime_id: &str, name: &str, m: Media) {
    table()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((runtime_id.into(), name.into()), m);
}

pub fn find(runtime_id: &str, name: &str) -> Option<Media> {
    table()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(runtime_id.to_string(), name.to_string()))
        .cloned()
}

pub fn forget(runtime_id: &str, name: &str) -> Option<Media> {
    table()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(runtime_id.to_string(), name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_sectors_falls_back_after_errors() {
        let t = tempfile::tempdir().unwrap();
        let dev = t.path().join("block/sda/device");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(dev.join("max_sectors"), "240\n").unwrap();
        std::fs::write(dev.join("ioerr_cnt"), "0x2\n").unwrap();
        raise_max_sectors(t.path(), "sda", std::time::Duration::from_millis(20));
        assert_eq!(
            std::fs::read_to_string(dev.join("max_sectors")).unwrap(),
            MAX_SECTORS
        );
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(
            std::fs::read_to_string(dev.join("max_sectors")).unwrap(),
            MAX_SECTORS
        );
        // 改名替换：直接写会先清空文件，后台线程可能恰好读到空内容。
        std::fs::write(dev.join("new"), "0x3\n").unwrap();
        std::fs::rename(dev.join("new"), dev.join("ioerr_cnt")).unwrap();
        let t0 = std::time::Instant::now();
        while std::fs::read_to_string(dev.join("max_sectors")).unwrap() != "240"
            && t0.elapsed() < std::time::Duration::from_secs(2)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(dev.join("max_sectors")).unwrap(),
            "240"
        );
    }

    #[test]
    fn disks_partitions_and_options() {
        let nodes = vec!["ttyUSB0".into(), "sda".into(), "sdb1".into(), "sdab".into()];
        assert_eq!(disks(&nodes), vec!["sda", "sdab"]);
        let t = tempfile::tempdir().unwrap();
        for n in ["sda10", "sda2", "sda1", "queue", "sdab1"] {
            std::fs::create_dir_all(t.path().join("class/block/sda").join(n)).unwrap();
        }
        assert_eq!(partitions(t.path(), "sda"), vec!["sda1", "sda2", "sda10"]);
        assert_eq!(options("ext4", 5), "nosuid,nodev,noexec");
        assert_eq!(
            options("vfat", 1_073_807_360),
            "nosuid,nodev,noexec,uid=1073807360,gid=1073807360,utf8=1"
        );
        assert!(options("ntfs3", 5).ends_with(",iocharset=utf8"));
        remember(
            "r1",
            "disk",
            Media {
                instance: "inst-1".into(),
                host: None,
            },
        );
        assert_eq!(find("r1", "disk").unwrap().instance, "inst-1");
        assert!(forget("r1", "disk").is_some());
        assert!(find("r1", "disk").is_none());
    }

    #[test]
    fn raise_only_on_kernels_with_the_right_lock_order() {
        for v in ["6.1.31-orangepi", "6.10.14", "6.14.0-rc1", "7.0.3-amd64"] {
            assert!(can_raise(v), "{v}");
        }
        for v in ["6.11.0", "6.12.96+deb13-amd64", "6.13.12"] {
            assert!(!can_raise(v), "{v}");
        }
    }
}

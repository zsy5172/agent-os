//! 容器的用户命名空间编号段与映射挂载（25，isolation.md 的“用户命名空间”）。
//!
//! 每个实例独占一段 65536 个编号，宿主上的起点为 `BASE + 槽位 × SIZE`，槽位记在
//! `instances/<id>/idmap`。系统目录、工作区和工具目录用映射挂载交给容器，宿主上的
//! 文件属主不变。

use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

/// 编号段起点。
pub const BASE: u64 = 1_073_741_824;
/// 每个实例的编号数。
pub const SIZE: u64 = 65_536;
/// 槽位上限：编号不超过 32 位无符号数的范围。
const MAX_SLOTS: u64 = (u32::MAX as u64 - BASE) / SIZE;

/// 实例编号段在宿主上的起点。
pub fn host_base(slot: u64) -> u64 {
    BASE + slot * SIZE
}

fn read_slot(dir: &Path) -> Option<u64> {
    std::fs::read_to_string(dir.join("idmap"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .filter(|s| *s < MAX_SLOTS)
}

/// 实例的槽位。没有时在锁内扫描本机全部实例目录，取最小的空闲槽位并记下。
pub fn slot(data_dir: &Path, instance: &str) -> io::Result<u64> {
    let instances = data_dir.join("instances");
    let dir = instances.join(instance);
    if let Some(s) = read_slot(&dir) {
        return Ok(s);
    }
    std::fs::create_dir_all(&instances)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(instances.join(".idmap.lock"))?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive)?;
    if let Some(s) = read_slot(&dir) {
        return Ok(s);
    }
    let mut used = std::collections::BTreeSet::new();
    for e in std::fs::read_dir(&instances)?.flatten() {
        if e.file_name().to_str() == Some(instance) {
            continue;
        }
        if let Some(s) = read_slot(&e.path()) {
            used.insert(s);
        }
    }
    let free = (0..MAX_SLOTS)
        .find(|s| !used.contains(s))
        .ok_or_else(|| io::Error::other("用户命名空间编号段已用完"))?;
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(".idmap.tmp");
    std::fs::write(&tmp, free.to_string())?;
    std::fs::rename(&tmp, dir.join("idmap"))?;
    Ok(free)
}

/// 短暂承载命名空间的子进程：`enter` 在 `exec` 之前运行，只能用异步信号安全的调用。
fn holder(
    enter: impl FnMut() -> io::Result<()> + Send + Sync + 'static,
) -> io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new("/bin/sleep");
    cmd.arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: 由调用方保证 `enter` 不分配内存，只做系统调用。
    unsafe {
        cmd.pre_exec(enter);
    }
    cmd.spawn()
}

/// 把有效用户换成 `uid`，能力保留。换有效用户会清空生效能力，从许可集里取回。
fn become_owner(uid: u32) -> io::Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let mut head = Header {
        version: 0x2008_0522, // _LINUX_CAPABILITY_VERSION_3
        pid: 0,
    };
    let mut data = [Data {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    }; 2];
    // SAFETY: 按手册传参的系统调用，结构与内核的 v3 布局一致。
    unsafe {
        if libc::setresuid(u32::MAX, uid, u32::MAX) != 0
            || libc::syscall(libc::SYS_capget, &mut head, data.as_mut_ptr()) != 0
        {
            return Err(io::Error::last_os_error());
        }
        for d in &mut data {
            d.effective = d.permitted;
        }
        if libc::syscall(libc::SYS_capset, &mut head, data.as_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// 建一个映射为 `0 → base`、长度 `SIZE` 的用户命名空间，返回它的描述符。用一个短暂的
/// 子进程承载命名空间，打开 `/proc/<pid>/ns/user` 后结束它。
///
/// 命名空间归实例的编号所有，不归 root：inotify 等限额除了记在实例自己的编号上，还逐级
/// 记在命名空间的所有者上。归 root 时所有实例和宿主的 root 进程共用一份限额。
pub fn userns(base: u64) -> io::Result<OwnedFd> {
    let uid = u32::try_from(base).map_err(io::Error::other)?;
    let mut child = holder(move || {
        become_owner(uid)?;
        // SAFETY: 异步信号安全的系统调用。
        if unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })?;
    let res = (|| -> io::Result<OwnedFd> {
        let pid = child.id();
        let map = format!("0 {base} {SIZE}\n");
        std::fs::write(format!("/proc/{pid}/uid_map"), &map)?;
        std::fs::write(format!("/proc/{pid}/gid_map"), &map)?;
        let f = std::fs::File::open(format!("/proc/{pid}/ns/user"))?;
        Ok(OwnedFd::from(f))
    })();
    let _ = child.kill();
    let _ = child.wait();
    res
}

/// 在 `userns` 里建一个网络命名空间，绑定挂载到已存在的文件 `path`，环回网卡已启用。
/// 先加入用户命名空间再加入网络命名空间的 runc（1.1）要求后者归前者所有。进入用户命名
/// 空间要求单线程，所以在子进程里做。
pub fn netns_in(userns: BorrowedFd<'_>, path: &Path) -> io::Result<()> {
    let ns = userns.as_raw_fd();
    let mut child = holder(move || {
        // SAFETY: 异步信号安全的系统调用；`ns` 在父进程等待期间有效。
        unsafe {
            if libc::setns(ns, libc::CLONE_NEWUSER) != 0 || libc::unshare(libc::CLONE_NEWNET) != 0 {
                return Err(io::Error::last_os_error());
            }
            // 容器里没有 CAP_NET_ADMIN，环回网卡在这里启用。
            let s = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
            if s < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut req: libc::ifreq = std::mem::zeroed();
            req.ifr_name[0] = b'l' as libc::c_char;
            req.ifr_name[1] = b'o' as libc::c_char;
            req.ifr_ifru.ifru_flags = libc::IFF_UP as libc::c_short;
            let r = libc::ioctl(s, libc::SIOCSIFFLAGS as _, &req);
            let e = io::Error::last_os_error();
            libc::close(s);
            if r != 0 {
                return Err(e);
            }
        }
        Ok(())
    })?;
    let res = rustix::mount::mount_bind(format!("/proc/{}/ns/net", child.id()), path);
    let _ = child.kill();
    let _ = child.wait();
    res.map_err(io::Error::from)
}

#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
const MOUNT_ATTR_NOSUID: u64 = 0x0000_0002;
const MOUNT_ATTR_NODEV: u64 = 0x0000_0004;
const MOUNT_ATTR_IDMAP: u64 = 0x0010_0000;

fn cstr(p: &Path) -> io::Result<CString> {
    use std::os::unix::ffi::OsStrExt;
    CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other)
}

/// 把 `src` 克隆成带映射的挂载，放到 `dst`（须是已存在的空目录）。里面的设备文件一律不能打开。
pub fn bind(
    src: &Path,
    dst: &Path,
    userns: BorrowedFd<'_>,
    readonly: bool,
    nosuid: bool,
) -> io::Result<()> {
    let s = cstr(src)?;
    let d = cstr(dst)?;
    // SAFETY: 以下均为按手册传参的系统调用，返回值都检查。
    unsafe {
        let fd = libc::syscall(
            libc::SYS_open_tree,
            libc::AT_FDCWD,
            s.as_ptr(),
            (libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC) as libc::c_uint,
        );
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let tree = OwnedFd::from_raw_fd(fd as i32);
        let mut set = MOUNT_ATTR_IDMAP | MOUNT_ATTR_NODEV;
        if readonly {
            set |= MOUNT_ATTR_RDONLY;
        }
        if nosuid {
            set |= MOUNT_ATTR_NOSUID;
        }
        let attr = MountAttr {
            attr_set: set,
            attr_clr: 0,
            propagation: 0,
            userns_fd: userns.as_raw_fd() as u64,
        };
        let empty = c"";
        if libc::syscall(
            libc::SYS_mount_setattr,
            tree.as_raw_fd(),
            empty.as_ptr(),
            libc::AT_EMPTY_PATH as libc::c_uint,
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        if libc::syscall(
            libc::SYS_move_mount,
            tree.as_raw_fd(),
            empty.as_ptr(),
            libc::AT_FDCWD,
            d.as_ptr(),
            0x0000_0004 as libc::c_uint, // MOVE_MOUNT_F_EMPTY_PATH
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// 把 `src` 克隆成映射到 `userns` 的游离挂载，带 `nosuid,nodev,noexec`（24 第 4 批：U 盘）。
pub fn idmapped_tree(src: &Path, userns: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    let tree = clone_tree(src)?;
    let attr = MountAttr {
        attr_set: MOUNT_ATTR_IDMAP | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV | 0x0000_0008,
        attr_clr: 0,
        propagation: 0,
        userns_fd: userns.as_raw_fd() as u64,
    };
    let empty = c"";
    // SAFETY: 按手册传参，返回值检查。
    if unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            tree.as_raw_fd(),
            empty.as_ptr(),
            libc::AT_EMPTY_PATH as libc::c_uint,
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(tree)
}

/// 把 `src`（文件或目录）克隆成游离的挂载（24：设备文件进容器）。
pub fn clone_tree(src: &Path) -> io::Result<OwnedFd> {
    let s = cstr(src)?;
    // SAFETY: 按手册传参，返回值检查。
    let fd = unsafe {
        libc::syscall(
            libc::SYS_open_tree,
            libc::AT_FDCWD,
            s.as_ptr(),
            (libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC) as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: 刚由内核返回的描述符。
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// 把游离的挂载放到 `dst`（须已存在）。
pub fn move_tree(tree: BorrowedFd<'_>, dst: &Path) -> io::Result<()> {
    let d = cstr(dst)?;
    let empty = c"";
    // SAFETY: 按手册传参，返回值检查。
    let r = unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            tree.as_raw_fd(),
            empty.as_ptr(),
            libc::AT_FDCWD,
            d.as_ptr(),
            0x0000_0004 as libc::c_uint, // MOVE_MOUNT_F_EMPTY_PATH
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 在进程 `pid` 的挂载命名空间里运行 `f`：新开一个线程，先解除与其他线程共享的文件
/// 系统属性，再进入命名空间，根目录和当前目录随之变为命名空间的根。新建的文件归 `owner`
/// （实例编号段的起点）：宿主的 root 不在实例的映射里，以它的身份建文件会得到 `EOVERFLOW`。
pub fn in_mount_ns<T: Send + 'static>(
    pid: u32,
    owner: u32,
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let ns = std::fs::File::open(format!("/proc/{pid}/ns/mnt"))?;
    std::thread::spawn(move || {
        // SAFETY: 只影响这个线程。
        unsafe {
            if libc::unshare(libc::CLONE_FS) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNS) != 0 {
                return Err(io::Error::last_os_error());
            }
            // 只影响这个线程的文件访问，其余能力（挂载）不变。总是返回旧值，再读一次核对。
            libc::setfsgid(owner);
            libc::setfsuid(owner);
            if libc::setfsuid(owner) as u32 != owner || libc::setfsgid(owner) as u32 != owner {
                return Err(io::Error::other("无法换成实例的编号"));
            }
        }
        f()
    })
    .join()
    .map_err(|_| io::Error::other("进入挂载命名空间的线程异常结束"))?
}

/// 只在 [`in_mount_ns`] 里用：打开 `path` 的上级目录，把当前目录换过去，再对文件名运行 `f`。
/// 上级目录归容器的 root 管，不跟随里面的符号链接，否则卸载可能落到 `/proc` 的遮蔽上。
pub fn in_parent<T>(path: &Path, f: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    let dir = openat2(
        CWD,
        parent,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?;
    rustix::process::fchdir(&dir)?;
    let r = f(Path::new(name));
    rustix::process::chdir("/")?;
    r
}

/// 卸载 `dst` 上的挂载（分离方式，正在使用也会立即从目录树移除）。没有挂载时不报错。
pub fn unmount(dst: &Path) -> io::Result<()> {
    let d = cstr(dst)?;
    // SAFETY: 按手册传参。
    let r = unsafe { libc::umount2(d.as_ptr(), libc::MNT_DETACH | libc::UMOUNT_NOFOLLOW) };
    if r != 0 {
        let e = io::Error::last_os_error();
        if matches!(e.raw_os_error(), Some(libc::EINVAL) | Some(libc::ENOENT)) {
            return Ok(());
        }
        return Err(e);
    }
    Ok(())
}

/// 本机能否在 `dir` 所在的文件系统上建立映射挂载。用于 `isolation:container` 检查。
pub fn probe(dir: &Path) -> Result<(), String> {
    let base = dir.join(format!(".idmap-probe-{}", std::process::id()));
    let (src, dst) = (base.join("src"), base.join("dst"));
    let res = (|| -> io::Result<()> {
        std::fs::create_dir_all(&src)?;
        std::fs::create_dir_all(&dst)?;
        let ns = userns(host_base(0))?;
        bind(&src, &dst, ns.as_fd(), true, true)?;
        unmount(&dst)
    })();
    let _ = std::fs::remove_dir_all(&base);
    res.map_err(|e| format!("内核或文件系统不支持映射挂载：{e}"))
}

/// 容器挂载点所在目录：`/run/agent-os/mnt/<runtime_id>`。映射后的 root 要能逐级进入，
/// 所以不放在 `0700` 的数据目录里。
pub fn mount_dir(run_dir: &Path, runtime_id: &str) -> PathBuf {
    run_dir.join("mnt").join(runtime_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_are_distinct_and_stable() {
        let d = tempfile::tempdir().unwrap();
        let a = slot(d.path(), "inst-a").unwrap();
        let b = slot(d.path(), "inst-b").unwrap();
        assert_ne!(a, b);
        assert_eq!(slot(d.path(), "inst-a").unwrap(), a);
        std::fs::remove_dir_all(d.path().join("instances/inst-a")).unwrap();
        let c = slot(d.path(), "inst-c").unwrap();
        assert_eq!(c, a, "删除的实例释放槽位");
        assert_eq!(host_base(1) - host_base(0), SIZE);
    }
}

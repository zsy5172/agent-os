//! runc 容器启动器（25，isolation.md 的“容器”）。所有调用都用参数数组，全局参数固定为
//! `--root <data_dir>/runc`。实例用独立的用户命名空间编号段，系统目录、工作区和工具
//! 目录以映射挂载交给容器。

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;
use tokio::process::Command;

use super::idmap;
use super::launcher::{BridgeIo, ExecIo, Launched, Launcher, SandboxState};
use super::network::Network;
use super::oci::{self, OciParams, TOOLS_MOUNT};
use super::rootfs;
use super::tools::ToolStore;
use super::{DriverError, StartRequest, Stats};
use crate::config::RuntimeConfig;
use crate::hardware::{link, storage};
use crate::store::Network as NetMode;

/// inotify 限额的下限（isolation.md 的“启动前检查”）。
pub const MIN_INOTIFY_INSTANCES: u64 = 128;
pub const MIN_INOTIFY_WATCHES: u64 = 8192;

pub struct RuncLauncher {
    runc: PathBuf,
    tools_dir: PathBuf,
    images_dir: PathBuf,
    data_dir: PathBuf,
    /// 映射挂载点的上级目录，默认 `/run/agent-os`。
    run_dir: PathBuf,
    /// cgroup 文件系统的根，默认 `/sys/fs/cgroup`。
    cgroup_root: PathBuf,
    network: Network,
    tools: ToolStore,
    /// 启动时的检查结果，见 `problem`。
    problem: Mutex<Option<String>>,
    cpu: Mutex<HashMap<String, (u64, Instant)>>,
    /// 本次运行启动或清理过的容器，见 `clear_leftovers`。
    known: tokio::sync::Mutex<HashSet<String>>,
}

fn fail(e: impl std::fmt::Display) -> DriverError {
    DriverError::Failed(e.to_string())
}

fn mkdir_private(p: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
}

fn executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// 临时的设备节点。放进容器之后才能删名字，来源已删除的挂载移动不了；删了之后容器里的
/// 挂载仍然可用。
struct TempNode(PathBuf);

impl Drop for TempNode {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 删去放进容器的一个设备文件：`dst` 是内核给的路径，上面挂着设备节点。留下的空目录一并删去。
/// 在容器的挂载命名空间里运行。
fn drop_device(dst: &Path) {
    let _ = idmap::in_parent(dst, |n| {
        let _ = idmap::unmount(n);
        std::fs::remove_file(n)
    });
    let mut dir = dst.parent();
    while let Some(d) = dir.filter(|d| *d != Path::new("/dev") && d.starts_with("/dev")) {
        if idmap::in_parent(d, |n| std::fs::remove_dir(n)).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// 删去 `/dev/aos` 下目标已不在的链接，声卡的在下一层目录里。在容器的挂载命名空间里运行。
fn sweep_links(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => {
                sweep_links(&p);
                let _ = std::fs::remove_dir(&p);
            }
            Ok(t) if t.is_symlink() && !p.exists() => {
                let _ = std::fs::remove_file(&p);
            }
            _ => {}
        }
    }
}

/// `mountinfo` 里来自设备号为 `dev` 的文件系统的挂载点。
fn mounts_from(mountinfo: &str, dev: &str) -> Vec<PathBuf> {
    mountinfo
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            (f.len() > 5 && f[2] == dev).then(|| mount_path(f[4]))
        })
        .collect()
}

/// 挂在 `dir` 上的文件系统的设备号（`mountinfo` 的写法）。同一处挂了几层时取最上面的。
fn mount_dev(mountinfo: &str, dir: &Path) -> Option<String> {
    mountinfo
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            (f.len() > 5 && mount_path(f[4]) == dir).then(|| f[2].to_string())
        })
        .next_back()
}

/// `mountinfo` 里的路径：空格、制表符、换行和反斜杠写成三位八进制。
fn mount_path(s: &str) -> PathBuf {
    let mut out = Vec::with_capacity(s.len());
    let mut b = s.as_bytes();
    while let [c, rest @ ..] = b {
        if *c == b'\\'
            && let Some(n) = rest
                .get(..3)
                .and_then(|o| std::str::from_utf8(o).ok())
                .and_then(|o| u8::from_str_radix(o, 8).ok())
        {
            out.push(n);
            b = &rest[3..];
        } else {
            out.push(*c);
            b = rest;
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// 日志文件从 `start` 开始的本次输出，最多读 64 KiB（日志一直追加，不整个读进内存）。
fn log_since(path: &Path, start: u64) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    const CAP: u64 = 64 * 1024;
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    // 太长时只留结尾，失败原因在最后几行。
    let from = start.max(len.saturating_sub(CAP));
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(from)).is_ok() {
        let _ = f.take(CAP).read_to_end(&mut buf);
    }
    buf
}

fn read_u64(p: &str) -> Option<u64> {
    std::fs::read_to_string(p).ok()?.trim().parse().ok()
}

/// 启动前检查 inotify 限额。不足时给出原因和处理命令，不修改宿主设置。
pub fn inotify_problem(instances: Option<u64>, watches: Option<u64>) -> Option<String> {
    let mut out = Vec::new();
    if let Some(n) = instances
        && n < MIN_INOTIFY_INSTANCES
    {
        out.push(format!(
            "fs.inotify.max_user_instances 为 {n}，至少需要 {MIN_INOTIFY_INSTANCES}，可执行 sysctl -w fs.inotify.max_user_instances={MIN_INOTIFY_INSTANCES}"
        ));
    }
    if let Some(n) = watches
        && n < MIN_INOTIFY_WATCHES
    {
        out.push(format!(
            "fs.inotify.max_user_watches 为 {n}，至少需要 {MIN_INOTIFY_WATCHES}，可执行 sysctl -w fs.inotify.max_user_watches={MIN_INOTIFY_WATCHES}"
        ));
    }
    (!out.is_empty()).then(|| out.join("；"))
}

impl RuncLauncher {
    pub fn new(cfg: &RuntimeConfig) -> Self {
        Self::with_dirs(cfg, Path::new("/run/agent-os"), Path::new("/sys/fs/cgroup"))
    }

    pub fn with_dirs(cfg: &RuntimeConfig, run_dir: &Path, cgroup_root: &Path) -> Self {
        let me = Self {
            runc: cfg.runc.clone(),
            tools_dir: cfg.tools_dir.clone(),
            images_dir: cfg.images_dir.clone(),
            data_dir: cfg.data_dir.clone(),
            run_dir: run_dir.to_path_buf(),
            cgroup_root: cgroup_root.to_path_buf(),
            network: Network::new(&cfg.network, &cfg.data_dir),
            tools: ToolStore::new(&cfg.tools_dir, &cfg.data_dir),
            problem: Mutex::new(None),
            cpu: Mutex::new(HashMap::new()),
            known: Default::default(),
        };
        *me.problem.lock().unwrap() = me.check();
        me
    }

    fn check(&self) -> Option<String> {
        match std::process::Command::new(&self.runc)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                return Some(format!(
                    "runc 无法读取版本：{}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ));
            }
            Err(e) => return Some(format!("无法执行 runc（{}）：{e}", self.runc.display())),
        }
        for tool in ["bin/agent", "bin/bash"] {
            let p = self.tools_dir.join(tool);
            if !executable(&p) {
                return Some(format!("工具目录缺少可执行的 {}", p.display()));
            }
        }
        if let Err(e) = mkdir_private(&self.data_dir.join("runc")) {
            return Some(format!("无法创建 runc 状态目录：{e}"));
        }
        None
    }

    fn instance_dir(&self, instance: &str) -> PathBuf {
        self.data_dir.join("instances").join(instance)
    }

    fn bundle_dir(&self, instance: &str, runtime_id: &str) -> PathBuf {
        self.instance_dir(instance).join("bundles").join(runtime_id)
    }

    /// 实例的 root 在宿主上的编号。
    fn owner(&self, instance: &str) -> Result<u32, DriverError> {
        let slot = idmap::slot(&self.data_dir, instance).map_err(fail)?;
        u32::try_from(idmap::host_base(slot)).map_err(fail)
    }

    /// 本次运行第一次接触一个容器时，删去上次运行留在里面的设备文件和 U 盘挂载：硬件已随
    /// 上次运行结束而断开，设备号以后可能分给宿主的其他设备。清理完之前不放入新的硬件
    /// （U 盘总是先放设备文件，再挂载）。
    async fn clear_leftovers(&self, instance: &str, runtime_id: &str) {
        let mut known = self.known.lock().await;
        if !known.insert(runtime_id.to_string()) {
            return;
        }
        let Ok(owner) = self.owner(instance) else {
            return;
        };
        let Some(pid) = self
            .state_json(runtime_id)
            .await
            .and_then(|v| v["pid"].as_u64())
        else {
            return;
        };
        // 设备节点都来自节点自己的 tmpfs，按它找挂载点，不信容器里的名字。
        let nodes = rustix::fs::stat(self.run_dir.join("dev"))
            .ok()
            .zip(std::fs::read_to_string(format!("/proc/{pid}/mountinfo")).ok())
            .map(|(st, info)| {
                let (major, minor) = (rustix::fs::major(st.st_dev), rustix::fs::minor(st.st_dev));
                mounts_from(&info, &format!("{major}:{minor}"))
            })
            .unwrap_or_default();
        let media = storage::mounted(runtime_id);
        let disks = media.clone();
        let _ = tokio::task::spawn_blocking(move || {
            idmap::in_mount_ns(pid as u32, owner, move || {
                for n in &disks {
                    let _ = idmap::in_parent(&Path::new("/media").join(n), |n| {
                        storage::unmount_all(n);
                        Ok(())
                    });
                }
                for n in &nodes {
                    drop_device(n);
                }
                sweep_links(Path::new("/dev/aos"));
                Ok(())
            })
        })
        .await;
        for n in &media {
            storage::unmount_all(&storage::host_dir(runtime_id, n));
        }
    }

    /// 按宿主上设备文件的设备号另建一个归实例 root 所有的节点，克隆成游离的挂载。不改宿主
    /// 上原来的文件：改了属主要在收回时还原，udev 也随时可能改回去。
    fn device_tree(
        &self,
        path: &Path,
        uid: Option<rustix::fs::Uid>,
        gid: Option<rustix::fs::Gid>,
    ) -> std::io::Result<(std::os::fd::OwnedFd, TempNode)> {
        use rustix::fs::{CWD, FileType, Mode, mknodat, stat};
        let st = stat(path)?;
        let ty = FileType::from_raw_mode(st.st_mode);
        if ty != FileType::CharacterDevice && ty != FileType::BlockDevice {
            return Err(std::io::Error::other("不是设备文件"));
        }
        // `/run` 带 nodev，另挂一个允许设备文件的 tmpfs，只有 root 能进。
        static DEVFS: Mutex<()> = Mutex::new(());
        let dir = self.run_dir.join("dev");
        {
            let _g = DEVFS.lock().unwrap_or_else(|e| e.into_inner());
            if !dir.join(".ready").exists() {
                mkdir_private(&dir)?;
                rustix::mount::mount(
                    "tmpfs",
                    &dir,
                    "tmpfs",
                    rustix::mount::MountFlags::NOSUID | rustix::mount::MountFlags::NOEXEC,
                    c"mode=0700,size=64k",
                )?;
                std::fs::write(dir.join(".ready"), "")?;
            }
        }
        let tmp = TempNode(dir.join(crate::util::random_token(12)));
        mknodat(CWD, &tmp.0, ty, Mode::from_raw_mode(0o600), st.st_rdev)?;
        rustix::fs::chown(&tmp.0, uid, gid)?;
        Ok((idmap::clone_tree(&tmp.0)?, tmp))
    }

    fn mount_dir(&self, runtime_id: &str) -> PathBuf {
        idmap::mount_dir(&self.run_dir, runtime_id)
    }

    fn base(&self) -> Command {
        let mut c = Command::new(&self.runc);
        c.arg("--root")
            .arg(self.data_dir.join("runc"))
            .stdin(Stdio::null())
            .kill_on_drop(true);
        c
    }

    async fn output(&self, args: &[&str]) -> std::io::Result<std::process::Output> {
        self.base()
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
    }

    async fn poweroff(&self, id: &str) -> Result<(), DriverError> {
        let mut cmd = self.base();
        cmd.args(["exec", id, "/usr/bin/systemctl", "--no-block", "poweroff"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status = tokio::time::timeout(Duration::from_secs(5), cmd.status())
            .await
            .map_err(|_| DriverError::Timeout)?
            .map_err(fail)?;
        if !status.success() && self.state(id).await == SandboxState::Running {
            return Err(fail(format!("实例内关机命令失败：{status}")));
        }
        Ok(())
    }

    async fn state_json(&self, runtime_id: &str) -> Option<Value> {
        let o = self.output(&["state", runtime_id]).await.ok()?;
        if !o.status.success() {
            return None;
        }
        serde_json::from_slice(&o.stdout).ok()
    }

    fn net_state_path(&self, instance: &str, runtime_id: &str) -> PathBuf {
        self.bundle_dir(instance, runtime_id).join("net.json")
    }

    /// 建立三处映射挂载：`rootfs`、`workspace`、`tools`。挂载点目录 `0711`，映射后的
    /// root 只能逐级进入，看不到其他实例的挂载点名字。
    fn mount_all(
        &self,
        runtime_id: &str,
        ns: BorrowedFd<'_>,
        system: &Path,
        workspace: &Path,
        tools: &Path,
    ) -> std::io::Result<PathBuf> {
        let dir = self.mount_dir(runtime_id);
        for d in [self.run_dir.clone(), self.run_dir.join("mnt"), dir.clone()] {
            std::fs::DirBuilder::new().recursive(true).create(&d)?;
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o711))?;
        }
        self.unmount_all(runtime_id);
        for (name, src, ro, nosuid) in [
            ("rootfs", system, false, false),
            ("workspace", workspace, false, true),
            ("tools", tools, true, true),
        ] {
            let dst = dir.join(name);
            std::fs::DirBuilder::new().recursive(true).create(&dst)?;
            idmap::bind(src, &dst, ns, ro, nosuid)?;
        }
        Ok(dir)
    }

    fn unmount_all(&self, runtime_id: &str) {
        let dir = self.mount_dir(runtime_id);
        for name in ["rootfs", "workspace", "tools"] {
            if let Err(e) = idmap::unmount(&dir.join(name)) {
                tracing::warn!(runtime_id, "卸载 {name} 失败：{e}");
            }
        }
    }

    /// 把容器的 cgroup 交给映射后的 root，systemd 才能建立自己的子 cgroup（25）。
    /// cgroup v2 交出目录和三个委托文件；混合模式另交出 `name=systemd` 层。
    fn delegate_cgroup(&self, runtime_id: &str, host_base: u64) -> std::io::Result<()> {
        let rel = Path::new("agent-os").join(runtime_id);
        let v2 = self.cgroup_root.join("cgroup.controllers").exists();
        let dirs: Vec<PathBuf> = if v2 {
            vec![self.cgroup_root.join(&rel)]
        } else {
            ["systemd", "unified"]
                .iter()
                .map(|h| self.cgroup_root.join(h).join(&rel))
                .filter(|p| p.is_dir())
                .collect()
        };
        if dirs.is_empty() {
            return Err(std::io::Error::other("找不到容器的 cgroup 目录"));
        }
        let id = Some(rustix::fs::Uid::from_raw(host_base as u32));
        let gid = Some(rustix::fs::Gid::from_raw(host_base as u32));
        for d in dirs {
            rustix::fs::chown(&d, id, gid)?;
            for f in [
                "cgroup.procs",
                "cgroup.subtree_control",
                "cgroup.threads",
                "tasks",
            ] {
                let p = d.join(f);
                if p.exists() {
                    rustix::fs::chown(&p, id, gid)?;
                }
            }
        }
        Ok(())
    }

    async fn run(&self, args: &[&std::ffi::OsStr], log: &Path) -> Result<(), DriverError> {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .map_err(fail)?;
        let start = f.metadata().map(|m| m.len()).unwrap_or(0);
        let status = self
            .base()
            .args(args)
            .stdout(f.try_clone().map_err(fail)?)
            .stderr(f)
            .status()
            .await
            .map_err(fail)?;
        if status.success() {
            return Ok(());
        }
        let text = log_since(log, start);
        let tail = String::from_utf8_lossy(&text);
        Err(fail(format!(
            "runc {} 失败：{}",
            args.first()
                .map(|a| a.to_string_lossy().to_string())
                .unwrap_or_default(),
            tail.lines()
                .rfind(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim()
        )))
    }

    async fn cleanup_failed(&self, runtime_id: &str, net: bool) {
        let _ = self.output(&["delete", "--force", runtime_id]).await;
        if net {
            self.network.teardown(runtime_id).await;
        }
        self.unmount_all(runtime_id);
    }
}

#[async_trait]
impl Launcher for RuncLauncher {
    fn name(&self) -> &'static str {
        "runc"
    }

    /// 有问题时每次重新检查：装上缺的程序后不用重启服务，与节点上报的可用方式一致。
    fn problem(&self) -> Option<String> {
        let mut p = self.problem.lock().unwrap();
        if p.is_some() {
            *p = self.check();
        }
        p.clone()
    }

    async fn launch(&self, req: &StartRequest) -> Result<Launched, DriverError> {
        if let Some(p) = inotify_problem(
            read_u64("/proc/sys/fs/inotify/max_user_instances"),
            read_u64("/proc/sys/fs/inotify/max_user_watches"),
        ) {
            return Err(fail(p));
        }
        let inst_dir = self.instance_dir(&req.instance);
        let system = inst_dir.join("system");
        let bundle = self.bundle_dir(&req.instance, &req.runtime_id);
        let logs = inst_dir.join("logs");
        for d in [&inst_dir, &logs, &bundle] {
            mkdir_private(d).map_err(fail)?;
        }
        let _ops = crate::backup::lock_instance(&inst_dir).map_err(|e| fail(format!("{e:#}")))?;
        if let Some(m) = rootfs::read_marker(&inst_dir)
            && m.epoch > req.epoch
        {
            return Err(DriverError::Failed(format!(
                "系统目录标识的代次 {} 高于本次目标代次 {}，现场不明，请确认后再启动或重建",
                m.epoch, req.epoch
            )));
        }
        if req.reset_system {
            // 从虚拟机改为容器时，旧的系统盘随重建删除（25）。
            let _ = std::fs::remove_dir_all(inst_dir.join("disk"));
        } else {
            rootfs::check_format(&inst_dir, false).map_err(|e| fail(format!("{e:#}")))?;
        }
        if req.reset_system || rootfs::missing(&system) {
            let (images, name, dir, sys, epoch) = (
                self.images_dir.clone(),
                req.runtime.base_system.clone(),
                inst_dir.clone(),
                system.clone(),
                req.epoch,
            );
            tokio::task::spawn_blocking(move || rootfs::prepare(&images, &name, &dir, &sys, epoch))
                .await
                .map_err(fail)?
                .map_err(|e| DriverError::Failed(format!("{e:#}")))?;
        }
        if !req.workspace.exists() {
            mkdir_private(&req.workspace).map_err(fail)?;
        }
        rootfs::check_dir(&system, "系统目录").map_err(|e| fail(format!("{e:#}")))?;
        rootfs::check_dir(&req.workspace, "工作区").map_err(|e| fail(format!("{e:#}")))?;
        rootfs::prepare_etc(&system).map_err(|e| fail(format!("{e:#}")))?;

        let slot = idmap::slot(&self.data_dir, &req.instance).map_err(fail)?;
        let host_base = idmap::host_base(slot);
        // 用户命名空间由节点建立，runc 按路径加入，`create` 完成前描述符要一直开着。
        let userns =
            idmap::userns(host_base).map_err(|e| fail(format!("无法建立用户命名空间：{e}")))?;
        let userns_path = PathBuf::from(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            userns.as_raw_fd()
        ));
        let net = match req.runtime.network {
            NetMode::Lan => Some(
                self.network
                    .setup(
                        &req.runtime_id,
                        req.address
                            .as_deref()
                            .ok_or_else(|| fail("联网实例没有固定地址".to_string()))?,
                        Some(userns.as_fd()),
                    )
                    .await
                    .map_err(|e| fail(format!("实例网络初始化失败：{e:#}")))?,
            ),
            NetMode::Offline => None,
        };
        let prepared = (|| -> Result<String, DriverError> {
            let pinned = self.tools.pin().map_err(|e| fail(format!("{e:#}")))?;
            let mnt = self
                .mount_all(
                    &req.runtime_id,
                    userns.as_fd(),
                    &system,
                    &req.workspace,
                    &pinned.dir,
                )
                .map_err(|e| fail(format!("无法建立映射挂载：{e}")))?;
            let cfg = oci::container(
                &OciParams {
                    instance: &req.instance,
                    epoch: req.epoch,
                    runtime_id: &req.runtime_id,
                    system: &mnt.join("rootfs"),
                    workspace: &mnt.join("workspace"),
                    tools_dir: &mnt.join("tools"),
                    cpu: req.runtime.cpu,
                    memory_mb: req.runtime.memory_mb,
                    pids: req.runtime.pids,
                    netns: net.as_ref().map(|n| n.netns.as_path()),
                },
                &userns_path,
                &pinned.dir,
            );
            std::fs::write(
                bundle.join("config.json"),
                serde_json::to_vec_pretty(&cfg).map_err(fail)?,
            )
            .map_err(fail)?;
            Ok(pinned.id.clone())
        })();
        let tools = match prepared {
            Ok(id) => id,
            Err(e) => {
                self.cleanup_failed(&req.runtime_id, net.is_some()).await;
                return Err(e);
            }
        };
        if let Some(n) = &net {
            let _ = std::fs::write(
                self.net_state_path(&req.instance, &req.runtime_id),
                serde_json::json!({"address": n.address}).to_string(),
            );
        }
        let log = logs.join("runc.log");
        let id = std::ffi::OsStr::new(&req.runtime_id);
        let steps = async {
            self.run(
                &[
                    "create".as_ref(),
                    "--bundle".as_ref(),
                    bundle.as_os_str(),
                    id,
                ],
                &log,
            )
            .await?;
            self.delegate_cgroup(&req.runtime_id, host_base)
                .map_err(|e| fail(format!("无法把 cgroup 交给容器：{e}")))?;
            self.run(&["start".as_ref(), id], &log).await
        };
        if let Err(e) = steps.await {
            self.cleanup_failed(&req.runtime_id, net.is_some()).await;
            return Err(e);
        }
        self.known.lock().await.insert(req.runtime_id.clone());
        Ok(Launched {
            lan_address: net.and_then(|n| n.address),
            tools: Some(tools),
        })
    }

    async fn bridge(&self, instance: &str, runtime_id: &str) -> Result<BridgeIo, DriverError> {
        self.clear_leftovers(instance, runtime_id).await;
        let mut c = self.base();
        c.arg("exec")
            .arg(runtime_id)
            .arg(format!("{TOOLS_MOUNT}/bin/agent"))
            .arg("bridge");
        BridgeIo::spawn(c)
    }

    async fn exec(
        &self,
        _instance: &str,
        runtime_id: &str,
        argv: &[String],
    ) -> Result<ExecIo, DriverError> {
        if argv.is_empty() {
            return Err(DriverError::Failed("命令为空".into()));
        }
        let mut c = self.base();
        c.arg("exec")
            .args(["--cwd", "/workspace"])
            .arg(runtime_id)
            .args(argv);
        ExecIo::spawn(c)
    }

    fn running(&self) -> Result<Vec<String>, DriverError> {
        oci::list_running(&self.runc, &self.data_dir.join("runc"))
            .map_err(|e| DriverError::Failed(e.to_string()))
    }

    async fn state(&self, runtime_id: &str) -> SandboxState {
        match self.state_json(runtime_id).await {
            None => SandboxState::Missing,
            Some(v) => match v["status"].as_str() {
                Some("running" | "created" | "paused") => SandboxState::Running,
                _ => SandboxState::Stopped,
            },
        }
    }

    async fn kill(&self, runtime_id: &str, force: bool) -> Result<(), DriverError> {
        if !force {
            return self.poweroff(runtime_id).await;
        }
        let o = self
            .output(&["kill", runtime_id, "KILL"])
            .await
            .map_err(fail)?;
        if !o.status.success() && self.state(runtime_id).await == SandboxState::Running {
            return Err(fail(format!(
                "停止容器失败：{}",
                String::from_utf8_lossy(&o.stderr).trim()
            )));
        }
        Ok(())
    }

    fn leftover(&self, instance: &str, runtime_id: &str) -> bool {
        self.bundle_dir(instance, runtime_id).exists()
    }

    /// bundle 目录最先建、最后删，还在就说明没有清理完，见 `leftover`。
    async fn destroy(&self, instance: &str, runtime_id: &str) {
        let _ = self.output(&["delete", "--force", runtime_id]).await;
        self.network.teardown(runtime_id).await;
        self.unmount_all(runtime_id);
        let _ = std::fs::remove_dir_all(self.mount_dir(runtime_id));
        // 停止实例时硬件还接着：程序退出前写的内容先落盘。盘慢时要等一会儿。
        let rid = runtime_id.to_string();
        let _ = tokio::task::spawn_blocking(move || {
            for n in storage::mounted(&rid) {
                let dir = storage::host_dir(&rid, &n);
                let _ = storage::flush(&dir);
                storage::unmount_all(&dir);
            }
            let _ = std::fs::remove_dir(storage::host_dir(&rid, ""));
        })
        .await;
        self.cpu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(runtime_id);
        self.known.lock().await.remove(runtime_id);
        let _ = std::fs::remove_dir_all(self.bundle_dir(instance, runtime_id));
        self.tools.gc();
    }

    async fn stats(&self, runtime_id: &str) -> Option<Stats> {
        let o = self.output(&["events", "--stats", runtime_id]).await.ok()?;
        if !o.status.success() {
            return None;
        }
        let v: Value = serde_json::from_slice(&o.stdout).ok()?;
        let d = &v["data"];
        let total = d["cpu"]["usage"]["total"].as_u64();
        let now = Instant::now();
        let cpu_percent = total.and_then(|t| {
            let mut g = self.cpu.lock().unwrap_or_else(|e| e.into_inner());
            let prev = g.insert(runtime_id.to_string(), (t, now));
            prev.map(|(pt, pi)| {
                let dt = now.duration_since(pi).as_nanos().max(1) as f64;
                (t.saturating_sub(pt) as f64 / dt * 100.0 * 10.0).round() / 10.0
            })
        });
        Some(Stats {
            cpu_percent,
            memory_bytes: d["memory"]["usage"]["usage"].as_u64(),
            pids: d["pids"]["current"].as_u64(),
            ..Default::default()
        })
    }

    async fn add_devices(
        &self,
        instance: &str,
        runtime_id: &str,
        devices: &[(String, PathBuf)],
    ) -> Result<(), DriverError> {
        self.clear_leftovers(instance, runtime_id).await;
        let v = self
            .state_json(runtime_id)
            .await
            .ok_or_else(|| fail("容器不在运行"))?;
        let pid = v["pid"]
            .as_u64()
            .ok_or_else(|| fail("读不到容器的进程号"))? as u32;
        let owner = self.owner(instance)?;
        let id = Some(rustix::fs::Uid::from_raw(owner));
        let gid = Some(rustix::fs::Gid::from_raw(owner));
        let mut trees = Vec::new();
        let mut nodes = Vec::new();
        for (name, path) in devices {
            if !link::valid_dev_path(name) || !link::valid_node(path) {
                return Err(fail(format!("设备文件名无效：{name}")));
            }
            let (tree, node) = self
                .device_tree(path, id, gid)
                .map_err(|e| fail(format!("无法准备设备文件 {}：{e}", path.display())))?;
            trees.push((name.clone(), tree, path.clone()));
            nodes.push(node);
        }
        tokio::task::spawn_blocking(move || {
            idmap::in_mount_ns(pid, owner, move || {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o755)
                    .create("/dev/aos")?;
                for (name, tree, path) in &trees {
                    // 与虚拟机相同：设备文件在内核给的路径上（/dev/ttyUSB0、/dev/snd/…），多数
                    // 程序按它找设备；/dev/aos 下是名字固定的链接。
                    let link = Path::new("/dev/aos").join(name);
                    for p in [path, &link] {
                        if let Some(parent) = p.parent() {
                            std::fs::DirBuilder::new()
                                .recursive(true)
                                .mode(0o755)
                                .create(parent)?;
                        }
                    }
                    idmap::in_parent(path, |n| {
                        let _ = idmap::unmount(n);
                        let _ = std::fs::remove_file(n);
                        std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(0o600)
                            .open(n)?;
                        idmap::move_tree(tree.as_fd(), n)
                    })?;
                    let _ = std::fs::remove_file(&link);
                    std::os::unix::fs::symlink(path, &link)?;
                }
                Ok(())
            })
        })
        .await
        .map_err(fail)?
        .map_err(|e| fail(format!("无法把设备文件放进容器：{e}")))?;
        drop(nodes);
        Ok(())
    }

    async fn add_nic(
        &self,
        _instance: &str,
        runtime_id: &str,
        nic: &str,
        hardware: &str,
    ) -> Result<String, DriverError> {
        let pid = self
            .state_json(runtime_id)
            .await
            .and_then(|v| v["pid"].as_u64())
            .ok_or_else(|| fail("容器不在运行"))? as u32;
        let (n, h) = (nic.to_string(), hardware.to_string());
        tokio::task::spawn_blocking(move || crate::hardware::nic::move_into(&n, &h, pid))
            .await
            .map_err(fail)?
            .map_err(fail)
    }

    async fn add_media(
        &self,
        instance: &str,
        runtime_id: &str,
        name: &str,
        host: &Path,
        idmap_on: bool,
    ) -> Result<(), DriverError> {
        if !super::super::hardware::link::valid_dev_name(name) {
            return Err(fail(format!("名称无效：{name}")));
        }
        let v = self
            .state_json(runtime_id)
            .await
            .ok_or_else(|| fail("容器不在运行"))?;
        let pid = v["pid"]
            .as_u64()
            .ok_or_else(|| fail("读不到容器的进程号"))? as u32;
        let owner = self.owner(instance)?;
        let tree = if idmap_on {
            let ns = idmap::userns(owner.into()).map_err(fail)?;
            idmap::idmapped_tree(host, ns.as_fd()).map_err(fail)?
        } else {
            idmap::clone_tree(host).map_err(fail)?
        };
        let name = name.to_string();
        tokio::task::spawn_blocking(move || {
            idmap::in_mount_ns(pid, owner, move || {
                let mut dir = std::fs::DirBuilder::new();
                dir.mode(0o755);
                if let Err(e) = dir.create("/media")
                    && e.kind() != std::io::ErrorKind::AlreadyExists
                {
                    return Err(e);
                }
                idmap::in_parent(&Path::new("/media").join(&name), |n| {
                    // 容器的 root 能改 `/media`：同名的链接或文件先删掉，只挂在真正的目录上。
                    if std::fs::symlink_metadata(n).is_ok_and(|m| !m.is_dir()) {
                        std::fs::remove_file(n)?;
                    }
                    if let Err(e) = dir.create(n)
                        && e.kind() != std::io::ErrorKind::AlreadyExists
                    {
                        return Err(e);
                    }
                    idmap::move_tree(tree.as_fd(), n)
                })
            })
        })
        .await
        .map_err(fail)?
        .map_err(|e| fail(format!("无法把 U 盘放进容器：{e}")))
    }

    async fn remove_media(
        &self,
        instance: &str,
        runtime_id: &str,
        name: &str,
        lazy: bool,
    ) -> Result<(), DriverError> {
        if !super::super::hardware::link::valid_dev_name(name) {
            return Err(fail(format!("名称无效：{name}")));
        }
        let Some(pid) = self
            .state_json(runtime_id)
            .await
            .and_then(|v| v["pid"].as_u64())
        else {
            return Ok(());
        };
        let owner = self.owner(instance)?;
        // 按文件系统的设备号找挂载点：容器的 root 能把 `/media` 改名，或者换成指向别处的链接。
        let info = |p: String| std::fs::read_to_string(p).unwrap_or_default();
        let host = storage::host_dir(runtime_id, name);
        let mut points = mount_dev(&info("/proc/self/mountinfo".into()), &host)
            .map(|dev| mounts_from(&info(format!("/proc/{pid}/mountinfo")), &dev))
            .unwrap_or_default();
        let own = Path::new("/media").join(name);
        if points.is_empty() {
            points.push(own.clone());
        }
        let r = tokio::task::spawn_blocking(move || {
            idmap::in_mount_ns(pid as u32, owner, move || {
                use rustix::io::Errno;
                use rustix::mount::{UnmountFlags, unmount};
                let mut flags = UnmountFlags::NOFOLLOW;
                if lazy {
                    flags |= UnmountFlags::DETACH;
                }
                for p in &points {
                    idmap::in_parent(p, |n| match unmount(n, flags) {
                        Ok(()) | Err(Errno::INVAL) | Err(Errno::NOENT) => Ok(()),
                        Err(e) => Err(std::io::Error::from(e)),
                    })
                    .or_else(|e| match e.raw_os_error() {
                        Some(libc::ENOENT | libc::ELOOP | libc::ENOTDIR) => Ok(()),
                        _ => Err(e),
                    })?;
                }
                let _ = idmap::in_parent(&own, |n| std::fs::remove_dir(n));
                Ok(())
            })
        })
        .await
        .map_err(fail)?;
        match r {
            Ok(()) => Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                Err(fail("hardware_busy：U 盘仍有程序在用"))
            }
            Err(e) => Err(fail(format!("无法卸载 U 盘：{e}"))),
        }
    }

    async fn remove_devices(
        &self,
        instance: &str,
        runtime_id: &str,
        devices: &[(String, PathBuf)],
    ) {
        let Ok(owner) = self.owner(instance) else {
            return;
        };
        let Some(pid) = self
            .state_json(runtime_id)
            .await
            .and_then(|v| v["pid"].as_u64())
        else {
            return;
        };
        let paths: Vec<PathBuf> = devices
            .iter()
            .map(|(_, p)| p.clone())
            .filter(|p| link::valid_node(p))
            .collect();
        let _ = tokio::task::spawn_blocking(move || {
            idmap::in_mount_ns(pid as u32, owner, move || {
                for p in &paths {
                    drop_device(p);
                }
                sweep_links(Path::new("/dev/aos"));
                Ok(())
            })
        })
        .await;
    }

    async fn adopt(&self, instance: &str, runtime_id: &str) -> Option<Launched> {
        let v = self.state_json(runtime_id).await?;
        if !matches!(v["status"].as_str(), Some("running")) || v["id"] != runtime_id {
            return None;
        }
        let bundle = self.bundle_dir(instance, runtime_id);
        if v["bundle"].as_str().map(Path::new) != Some(bundle.as_path()) {
            return None;
        }
        let address = std::fs::read_to_string(self.net_state_path(instance, runtime_id))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["address"].as_str().map(str::to_string));
        if address.is_some()
            && let Err(e) = self.network.resume().await
        {
            tracing::warn!("接回 {runtime_id} 时恢复网络失败：{e:#}");
        }
        let tools = super::tools::mounted_tools(&bundle.join("config.json"))
            .and_then(|d| self.tools.id_of(&d));
        Some(Launched {
            lan_address: address,
            tools,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_since_reads_only_this_run_and_caps_it() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("runc.log");
        std::fs::write(&p, b"old run\nnew run failed\n").unwrap();
        assert_eq!(log_since(&p, 8), b"new run failed\n");
        let big = vec![b'x'; 200 * 1024];
        std::fs::write(&p, [&big[..], b"\nlast line\n"].concat()).unwrap();
        let tail = log_since(&p, 0);
        assert_eq!(tail.len(), 64 * 1024);
        assert!(tail.ends_with(b"last line\n"));
        assert!(log_since(&d.path().join("missing"), 0).is_empty());
    }

    #[test]
    fn problem_clears_once_runc_is_installed() {
        let d = tempfile::tempdir().unwrap();
        let exe = |p: PathBuf| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink("/bin/true", &p).unwrap();
        };
        exe(d.path().join("tools/bin/agent"));
        exe(d.path().join("tools/bin/bash"));
        let cfg = RuntimeConfig {
            data_dir: d.path().join("data"),
            tools_dir: d.path().join("tools"),
            runc: d.path().join("runc"),
            ..Default::default()
        };
        let l = RuncLauncher::with_dirs(&cfg, d.path(), d.path());
        assert!(l.problem().unwrap().contains("无法执行 runc"));
        // 服务运行中装上：不用重启。
        std::os::unix::fs::symlink("/bin/true", &cfg.runc).unwrap();
        assert_eq!(l.problem(), None);
    }

    #[test]
    fn mountinfo_paths_and_devices() {
        let info = "\
36 35 98:0 / /srv/media rw,noatime shared:1 - ext4 /dev/sda1 rw
41 35 8:17 / /srv/media/my\\040disk rw,relatime - vfat /dev/sdb1 rw
42 41 0:52 / /srv/media/my\\040disk rw,relatime - tmpfs none rw
43 35 8:33 / /srv/media/a\\134b rw - exfat /dev/sdc1 rw
short line
";
        // 同一处挂了两层时取上面那层；带空格和反斜杠的卷标都能对上。
        let dev = |p: &str| mount_dev(info, Path::new(p));
        assert_eq!(dev("/srv/media/my disk").as_deref(), Some("0:52"));
        assert_eq!(dev("/srv/media/a\\b").as_deref(), Some("8:33"));
        assert_eq!(dev("/srv/media").as_deref(), Some("98:0"));
        assert_eq!(dev("/srv/other"), None);
        assert_eq!(mount_path("/x\\04"), Path::new("/x\\04"));
        assert_eq!(mount_path("/中文\\011"), Path::new("/中文\t"));
    }

    #[test]
    fn sweeps_dangling_links_and_empty_dirs() {
        use std::os::unix::fs::symlink;
        let t = tempfile::tempdir().unwrap();
        let aos = t.path();
        std::fs::create_dir(aos.join("mic")).unwrap();
        std::fs::write(aos.join("real"), "").unwrap();
        symlink("/none-such/pcmC1D0p", aos.join("mic/pcmC1D0p")).unwrap();
        symlink("/none-such/ttyUSB0", aos.join("meter")).unwrap();
        symlink("/dev/null", aos.join("alive")).unwrap();
        sweep_links(aos);
        let mut left: Vec<_> = std::fs::read_dir(aos)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["alive", "real"]);
        sweep_links(&aos.join("none"));
    }

    #[test]
    fn finds_mounts_of_the_device_tmpfs() {
        let info = "30 27 0:55 /abc /dev/ttyUSB0 rw,nosuid - tmpfs tmpfs rw\n\
                    31 27 0:55 /def /dev/snd/pcmC3D0p rw shared:9 - tmpfs tmpfs rw\n\
                    32 27 0:5 /null /dev/null rw - devtmpfs udev rw\n";
        assert_eq!(
            mounts_from(info, "0:55"),
            [Path::new("/dev/ttyUSB0"), Path::new("/dev/snd/pcmC3D0p")]
        );
        assert!(mounts_from(info, "0:9").is_empty());
    }

    /// 容器里的上级目录可能被换成符号链接。
    #[test]
    fn in_parent_does_not_follow_links() {
        let t = tempfile::tempdir().unwrap();
        let (t2, r) = (t.path().canonicalize().unwrap(), t.path().join("real/f"));
        std::fs::create_dir(t2.join("real")).unwrap();
        std::fs::write(&r, "").unwrap();
        std::os::unix::fs::symlink(t2.join("real"), t2.join("link")).unwrap();
        // 换当前目录只影响这个线程。
        std::thread::spawn(move || {
            idmap::unshare_fs().unwrap();
            let seen = |p: &str| idmap::in_parent(&t2.join(p), |n| Ok(n.exists()));
            assert!(seen("real/f").unwrap());
            assert!(seen("link/f").is_err());
        })
        .join()
        .unwrap();
    }

    #[test]
    fn inotify_limits_report_values_and_commands() {
        assert!(inotify_problem(Some(128), Some(8192)).is_none());
        assert!(inotify_problem(None, None).is_none());
        let p = inotify_problem(Some(64), Some(8192)).unwrap();
        assert!(p.contains("为 64") && p.contains("sysctl -w fs.inotify.max_user_instances=128"));
        let p = inotify_problem(Some(64), Some(100)).unwrap();
        assert!(p.contains("max_user_watches=8192"), "{p}");
    }
}

//! Cloud Hypervisor 虚拟机启动器（25，isolation.md 的“虚拟机”）。
//!
//! 每代一台虚拟机：系统盘是实例目录里的 `system.img`，工作区、工具目录和内核模块各由一个
//! `virtiofsd` 共享。Cloud Hypervisor 以实例编号段里最后一个编号运行，`virtiofsd` 在只
//! 含这段映射的用户命名空间里以 root 运行，两者都不带宿主上的能力。宿主经 Cloud
//! Hypervisor 的 vsock 套接字连实例：端口 1024 为 bridge，1025 为执行。
//!
//! 单元测试不需要 KVM。真实开机见 `tests/a121_vm.rs`。

use std::collections::HashMap;
use std::io::{self, Read as _};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rustix::thread::{self, Gid, LinkNameSpaceType, Uid};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::idmap;
use super::launcher::{BridgeIo, ExecIo, Launched, Launcher, Proc, SandboxState};
use super::network::{self, Network};
use super::rootfs;
use super::tools::{TOOLS_ANNOTATION, ToolStore};
use super::{DriverError, StartRequest, Stats};
use crate::config::{RuntimeConfig, VmConfig};
use crate::guest::vsock::{
    self, CLOSE_STDIN, EXIT, ExecRequest, PORT_BRIDGE, PORT_EXEC, STDERR, STDIN, STDOUT,
};
use crate::store::Network as NetMode;

/// 套接字、进程记录和映射挂载点的上级目录。
pub const RUN_DIR: &str = "/run/agent-os";
/// 虚拟机进程组额外的内存（自定）。
const VMM_OVERHEAD_MB: u64 = 256;
/// 虚拟机进程组的线程数上限：设备和 virtiofsd 的线程用这么多，每个虚拟处理器再加两个（自定）。
const VMM_PIDS: u64 = 64;
/// 实例里的 vsock CID。
const GUEST_CID: u32 = 3;
/// 三个 virtiofs 共享：标签、挂载点名、是否只读。
const SHARES: [(&str, bool); 3] = [("workspace", false), ("tools", true), ("modules", true)];

fn fail(e: impl std::fmt::Display) -> DriverError {
    DriverError::Failed(e.to_string())
}

/// Cloud Hypervisor 运行用的编号：实例编号段的最后一个。
pub fn vmm_uid(host_base: u64) -> u32 {
    (host_base + idmap::SIZE - 1) as u32
}

/// 内核命令行（isolation.md 的“内核命令行”）。联网实例另加 `ip=` 和名称服务器。`panic=1`
/// 让内核崩溃后重启，配合 `--guest-reset-action exit-vmm` 结束本代，不会原地空转。模块目录
/// 由初始内存盘挂载，不在这里。
pub fn cmdline(instance: &str, epoch: i64, ip: Option<&IpConf>) -> String {
    let mut s = format!(
        "console=hvc0 root=/dev/vda rw panic=1 net.ifnames=0 agent_os.instance={instance} agent_os.epoch={epoch} \
         systemd.mount-extra=workspace:/workspace:virtiofs \
         systemd.mount-extra=tools:/opt/agent-os:virtiofs:ro"
    );
    if let Some(ip) = ip {
        s.push_str(&format!(
            " ip={}::{}:{}::eth0:off",
            ip.address, ip.gateway, ip.netmask
        ));
        // 宿主不碰实例的系统盘，让实例的 systemd-tmpfiles 每次开机写一遍。
        if !ip.resolv.is_empty() {
            use base64::Engine as _;
            let rule = format!(
                "f+ /etc/resolv.conf 0644 root root - {}\n",
                ip.resolv.replace('\n', "\\n")
            );
            let b64 = base64::engine::general_purpose::STANDARD.encode(rule);
            s.push_str(&format!(
                " systemd.set_credential_binary=tmpfiles.extra:{b64}"
            ));
        }
    }
    s
}

#[derive(Debug, Clone, PartialEq)]
pub struct IpConf {
    pub address: String,
    pub gateway: String,
    pub netmask: String,
    pub mac: String,
    /// 实例的 `/etc/resolv.conf`，为空时不改实例里的。
    pub resolv: String,
}

/// 一次启动的参数，便于测试命令行。
pub struct VmArgs<'a> {
    pub vm: &'a VmConfig,
    pub sock_dir: &'a Path,
    pub disk: &'a Path,
    pub cmdline: &'a str,
    pub cpus: u32,
    pub memory_mb: u64,
    /// 联网实例：交给子进程的 tap 描述符编号和网卡地址。
    pub net: Option<(RawFd, &'a str)>,
}

/// Cloud Hypervisor 的参数（isolation.md 的“Cloud Hypervisor 参数”）。
pub fn ch_args(a: &VmArgs<'_>) -> Vec<String> {
    let s = |p: &Path| p.display().to_string();
    let mut v = vec![
        "--kernel".into(),
        s(&a.vm.kernel),
        "--initramfs".into(),
        s(&a.vm.initrd),
        "--cmdline".into(),
        a.cmdline.to_string(),
        "--disk".into(),
        // 格式必须写明：靠文件头识别时，实例可以把盘头改成带后端文件的 qcow2 去读宿主文件。
        format!("path={},image_type=raw", s(a.disk)),
    ];
    for (tag, _) in SHARES {
        v.push("--fs".into());
        v.push(format!(
            "tag={tag},socket={}",
            s(&a.sock_dir.join(format!("fs-{tag}.sock")))
        ));
    }
    v.extend([
        "--vsock".into(),
        format!(
            "cid={GUEST_CID},socket={}",
            s(&a.sock_dir.join("vsock.sock"))
        ),
    ]);
    if let Some((fd, mac)) = a.net {
        v.push("--net".into());
        v.push(format!("fd={fd},mac={mac}"));
    }
    v.extend([
        "--cpus".into(),
        format!("boot={}", a.cpus.max(1)),
        "--memory".into(),
        format!("size={}M,shared=on", a.memory_mb),
        "--balloon".into(),
        "size=0,free_page_reporting=on".into(),
        "--seccomp".into(),
        "true".into(),
        "--landlock".into(),
        "--api-socket".into(),
        format!("path={}", s(&a.sock_dir.join("api.sock"))),
        // 实例里重启时结束本代，由宿主换代。原地重启会连不上已经退出的 virtiofsd。
        "--guest-reset-action".into(),
        "exit-vmm".into(),
        "--serial".into(),
        "off".into(),
        "--console".into(),
        "off".into(),
    ]);
    v
}

/// `virtiofsd` 的参数。监听套接字由节点建立，以描述符 3 交给它。
pub fn virtiofsd_args(shared: &Path, readonly: bool) -> Vec<String> {
    let mut v = vec![
        "--fd=3".to_string(),
        format!("--shared-dir={}", shared.display()),
        "--sandbox=namespace".into(),
        "--cache=auto".into(),
    ];
    if readonly {
        v.push("--readonly".into());
    }
    v
}

// ---- 宿主侧的 vsock 连接 ----

/// 连到实例内的端口：写 `CONNECT <端口>\n`，读到 `OK ...\n` 后就是到该端口的字节流。
pub async fn vsock_connect(sock: &Path, port: u32) -> io::Result<UnixStream> {
    let mut s = UnixStream::connect(sock).await?;
    s.write_all(format!("CONNECT {port}\n").as_bytes()).await?;
    // 逐字节读握手行，不多读实例发来的数据。
    let mut line = Vec::new();
    loop {
        let mut b = [0u8; 1];
        if s.read(&mut b).await? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                format!("实例的 {port} 端口没有接受连接"),
            ));
        }
        if b[0] == b'\n' {
            break;
        }
        line.push(b[0]);
        if line.len() > 64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "握手行过长"));
        }
    }
    if !line.starts_with(b"OK ") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("握手失败：{}", String::from_utf8_lossy(&line)),
        ));
    }
    Ok(s)
}

/// 带重试的连接：daemon 刚启动时端口可能还没有监听。
async fn vsock_connect_retry(sock: &Path, port: u32, within: Duration) -> io::Result<UnixStream> {
    tokio::time::timeout(within, async {
        loop {
            match vsock_connect(sock, port).await {
                Ok(s) => return s,
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("连接实例端口 {port} 超时")))
}

/// 连接上的“进程”：结束即中止转发并关闭连接，等待即等转发结束。
struct ConnProc {
    tasks: Vec<JoinHandle<()>>,
    done: Option<oneshot::Receiver<Option<i32>>>,
    code: Option<Option<i32>>,
}

#[async_trait]
impl Proc for ConnProc {
    async fn kill(&mut self) -> io::Result<()> {
        self.start_kill()?;
        for t in self.tasks.drain(..) {
            let _ = t.await;
        }
        Ok(())
    }
    fn start_kill(&mut self) -> io::Result<()> {
        for t in &self.tasks {
            t.abort();
        }
        Ok(())
    }
    async fn wait(&mut self) -> io::Result<Option<i32>> {
        if let Some(c) = self.code {
            return Ok(c);
        }
        // 等待可能被 timeout 或 select! 取消，下一次仍要能读到退出码。
        let c = match self.done.as_mut() {
            Some(rx) => rx.await.unwrap_or(None),
            None => None,
        };
        self.done = None;
        self.code = Some(c);
        Ok(c)
    }
}

impl Drop for ConnProc {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// bridge：连接两端与调用方之间各一条管道。
pub fn bridge_io(stream: UnixStream) -> BridgeIo {
    let (mut srd, mut swr) = stream.into_split();
    let (host_in, mut pipe_in) = tokio::io::duplex(64 * 1024);
    let (mut pipe_out, host_out) = tokio::io::duplex(64 * 1024);
    let (tx, rx) = oneshot::channel();
    let down = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut srd, &mut pipe_out).await;
        let _ = tx.send(Some(0));
    });
    let up = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut pipe_in, &mut swr).await;
        let _ = swr.shutdown().await;
    });
    BridgeIo {
        child: Box::new(ConnProc {
            tasks: vec![down, up],
            done: Some(rx),
            code: None,
        }),
        stdin: Box::new(host_in),
        stdout: Box::new(host_out),
    }
}

/// 执行流：发请求行，之后按帧转发三条标准流，退出码由 `wait` 返回。
pub async fn exec_io(mut stream: UnixStream, argv: &[String]) -> io::Result<ExecIo> {
    let req = serde_json::to_string(&ExecRequest {
        argv: argv.to_vec(),
    })
    .map_err(io::Error::other)?;
    if req.len() >= vsock::MAX_REQUEST {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "执行请求过长"));
    }
    stream.write_all(format!("{req}\n").as_bytes()).await?;
    let (mut srd, mut swr) = stream.into_split();
    let (host_in, mut pipe_in) = tokio::io::duplex(64 * 1024);
    let (mut pipe_out, host_out) = tokio::io::duplex(64 * 1024);
    let (mut pipe_err, host_err) = tokio::io::duplex(64 * 1024);
    let (tx, rx) = oneshot::channel();
    let down = tokio::spawn(async move {
        let mut code = None;
        while let Ok(Some((k, d))) = vsock::read_frame(&mut srd).await {
            match k {
                STDOUT => {
                    if pipe_out.write_all(&d).await.is_err() {
                        break;
                    }
                }
                STDERR => {
                    let _ = pipe_err.write_all(&d).await;
                }
                EXIT if d.len() == 4 => {
                    code = Some(i32::from_be_bytes([d[0], d[1], d[2], d[3]]));
                    break;
                }
                _ => {}
            }
        }
        drop(pipe_out);
        drop(pipe_err);
        let _ = tx.send(code);
    });
    let up = tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match pipe_in.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if vsock::write_frame(&mut swr, STDIN, &buf[..n])
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
        let _ = vsock::write_frame(&mut swr, CLOSE_STDIN, &[]).await;
        // 写端保持打开：关闭会被实例当作连接中断。
        std::future::pending::<()>().await;
    });
    Ok(ExecIo {
        child: Box::new(ConnProc {
            tasks: vec![down, up],
            done: Some(rx),
            code: None,
        }),
        stdin: Box::new(host_in),
        stdout: Box::new(host_out),
        stderr: Box::new(host_err),
    })
}

/// 经 API 套接字发一个请求，返回状态码和正文。
pub async fn api(sock: &Path, method: &str, path: &str) -> io::Result<(u16, Vec<u8>)> {
    let mut s = UnixStream::connect(sock).await?;
    s.write_all(
        format!(
            "{method} /api/v1/{path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await?;
    // Cloud Hypervisor 不理会 `Connection: close`，应答后连接一直开着，按长度判断收完。
    let read = async {
        let mut buf = Vec::new();
        while !http_complete(&buf) {
            if s.read_buf(&mut buf).await? == 0 {
                break;
            }
        }
        Ok::<_, io::Error>(buf)
    };
    let buf = tokio::time::timeout(Duration::from_secs(5), read)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "API 无响应"))??;
    parse_http(&buf)
}

/// 响应是否已经收完：头部完整，正文达到 `Content-Length`；没有写长度时按没有正文处理。
fn http_complete(buf: &[u8]) -> bool {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let len = std::str::from_utf8(&buf[..end])
        .ok()
        .and_then(content_length)
        .unwrap_or(0);
    buf.len() - (end + 4) >= len
}

fn content_length(head: &str) -> Option<usize> {
    head.split("\r\n")
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse().ok())
}

/// 解析 HTTP/1.1 响应：状态码和 `Content-Length` 指定的正文。
pub fn parse_http(buf: &[u8]) -> io::Result<(u16, Vec<u8>)> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "API 响应无效");
    let end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(bad)?;
    let head = std::str::from_utf8(&buf[..end]).map_err(|_| bad())?;
    let code: u16 = head
        .split("\r\n")
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(bad)?;
    let body = &buf[end + 4..];
    let body = match content_length(head) {
        Some(n) => body.get(..n).ok_or_else(bad)?,
        None => body,
    };
    Ok((code, body.to_vec()))
}

// ---- 进程与系统调用 ----

/// `/proc/<pid>/stat` 的启动时间（第 22 项）。
fn start_time(pid: u32) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm 可能含空格，从最后一个 ')' 之后数。
    let rest = &s[s.rfind(')')? + 2..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// 把单个文件绑定挂到另一处（系统盘交给 Cloud Hypervisor 用）。
fn bind_file(src: &Path, dst: &Path) -> io::Result<()> {
    if !dst.exists() {
        std::fs::File::create(dst)?;
    }
    rustix::mount::mount_bind(src, dst)?;
    Ok(())
}

/// 在网络命名空间里打开 tap 设备（不持久，描述符关闭即删除）。
fn open_tap(netns: &Path, name: &str) -> io::Result<OwnedFd> {
    let netns = std::fs::File::open(netns)?;
    let name = name.to_string();
    std::thread::spawn(move || -> io::Result<OwnedFd> {
        thread::move_into_link_name_space(netns.as_fd(), Some(LinkNameSpaceType::Network))?;
        let tun = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/net/tun")?;
        let mut req =
            network::IfReq::new(&name, libc::IFF_TAP | libc::IFF_NO_PI | libc::IFF_VNET_HDR);
        // SAFETY: TUNSETIFF 读写 ifreq；名称以 NUL 结尾，剩余字段全部初始化。
        if unsafe { libc::ioctl(tun.as_raw_fd(), libc::TUNSETIFF as _, &mut req) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from(tun))
    })
    .join()
    .map_err(|_| io::Error::other("打开 tap 的线程异常结束"))?
}

async fn run_in_netns(netns: &Path, args: &[&str]) -> Result<String, DriverError> {
    let mut net = std::ffi::OsString::from("--net=");
    net.push(netns);
    let out = tokio::process::Command::new("nsenter")
        .arg(net)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| fail(format!("无法运行 nsenter：{e}")))?;
    if !out.status.success() {
        return Err(fail(format!(
            "{} 失败：{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// 从 `ip -o link show` 的输出取网卡地址。
pub fn parse_mac(ip_link: &str) -> Option<String> {
    let mut it = ip_link.split_whitespace();
    while let Some(w) = it.next() {
        if w == "link/ether" {
            return it.next().map(str::to_string);
        }
    }
    None
}

/// 前缀长度对应的 IPv4 掩码。
pub fn netmask(prefix: u8) -> String {
    let m: u32 = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix.min(32))
    };
    std::net::Ipv4Addr::from(m).to_string()
}

pub struct VmLauncher {
    vm: VmConfig,
    tools_dir: PathBuf,
    images_dir: PathBuf,
    data_dir: PathBuf,
    run_dir: PathBuf,
    cgroup_root: PathBuf,
    network: Network,
    tools: ToolStore,
    /// 启动时的检查结果，见 `problem`。
    problem: Mutex<Option<String>>,
    cpu: Mutex<HashMap<String, (u64, Instant)>>,
}

/// 读进程记录：`<Cloud Hypervisor 进程号> <启动时间> [virtiofsd 进程号…]`。
fn read_pids(file: &Path) -> Option<(u32, u64, Vec<u32>)> {
    let s = std::fs::read_to_string(file).ok()?;
    let mut it = s.split_whitespace();
    let pid = it.next()?.parse().ok()?;
    let st = it.next()?.parse().ok()?;
    Some((pid, st, it.filter_map(|p| p.parse().ok()).collect()))
}

/// 本机仍在运行的虚拟机。进程记录在共用的 `/run/agent-os` 里，只取实例目录在 `data_dir`
/// 下的。
pub fn running_vms(run_dir: &Path, data_dir: &Path) -> io::Result<Vec<String>> {
    let dir = match std::fs::read_dir(run_dir.join("vm")) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for e in dir {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(rid) = name.strip_suffix(".pid") else {
            continue;
        };
        let ours = super::nodes::instance_of(rid)
            .is_some_and(|i| data_dir.join("instances").join(i).is_dir());
        if ours && read_pids(&e.path()).is_some_and(|(p, st, _)| start_time(p) == Some(st)) {
            out.push(rid.to_string());
        }
    }
    out.sort();
    Ok(out)
}

fn mkdir_mode(p: &Path, mode: u32) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(p)?;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
}

/// 仅供 pre_exec，不能分配内存。
fn enter_cgroup(procs: &std::fs::File) -> io::Result<()> {
    rustix::process::setsid()?;
    if rustix::io::write(procs, b"0")? != 1 {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    Ok(())
}

fn drop_ids(uid: Uid, gid: Gid, groups: &[Gid]) -> io::Result<()> {
    thread::set_thread_groups(groups)?;
    thread::set_thread_res_gid(gid, gid, gid)?;
    thread::set_thread_res_uid(uid, uid, uid)?;
    Ok(())
}

/// 按本代 cgroup 清理，不依赖可能被重用的进程号。
fn kill_cgroup(dir: &Path) -> io::Result<()> {
    use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
    use std::io::Write;
    match std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join("cgroup.kill"))
    {
        Ok(mut f) => return f.write_all(b"1"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    // 较早的 cgroup v2 没有 cgroup.kill。取 pidfd 后再核对一次归属。
    let path = dir.join("cgroup.procs");
    let procs = match std::fs::read_to_string(&path) {
        Ok(procs) => procs,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for p in procs.lines() {
        let Some(pid) = p
            .parse::<i32>()
            .ok()
            .filter(|p| *p > 0)
            .and_then(Pid::from_raw)
        else {
            continue;
        };
        let fd = match pidfd_open(pid, PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::SRCH) => continue,
            Err(e) => return Err(e.into()),
        };
        if std::fs::read_to_string(&path)?
            .lines()
            .any(|current| current == p)
            && let Err(e) = pidfd_send_signal(fd, Signal::KILL)
            && e != rustix::io::Errno::SRCH
        {
            return Err(e.into());
        }
    }
    Ok(())
}

impl VmLauncher {
    pub fn new(cfg: &RuntimeConfig) -> Self {
        let me = Self {
            vm: cfg.vm.clone(),
            tools_dir: cfg.tools_dir.clone(),
            images_dir: cfg.images_dir.clone(),
            data_dir: cfg.data_dir.clone(),
            run_dir: PathBuf::from(RUN_DIR),
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            network: Network::new(&cfg.network, &cfg.data_dir),
            tools: ToolStore::new(&cfg.tools_dir, &cfg.data_dir),
            problem: Mutex::new(None),
            cpu: Mutex::new(HashMap::new()),
        };
        *me.problem.lock().unwrap() = me.check();
        me
    }

    fn check(&self) -> Option<String> {
        super::isolation::vm_files(&self.vm).err().or_else(|| {
            let bin = self.tools_dir.join("bin/agent");
            (!bin.exists()).then(|| format!("工具目录缺少 {}", bin.display()))
        })
    }

    fn inst_dir(&self, instance: &str) -> PathBuf {
        self.data_dir.join("instances").join(instance)
    }
    fn bundle_dir(&self, instance: &str, rid: &str) -> PathBuf {
        self.inst_dir(instance).join("bundles").join(rid)
    }
    /// 套接字目录：属于 Cloud Hypervisor 的编号，`0700`。
    fn sock_dir(&self, rid: &str) -> PathBuf {
        self.run_dir.join("vm").join(rid)
    }
    /// 进程记录：在 root 的目录里，虚拟机进程改不了。
    fn pid_file(&self, rid: &str) -> PathBuf {
        self.run_dir.join("vm").join(format!("{rid}.pid"))
    }
    fn mnt_dir(&self, rid: &str) -> PathBuf {
        idmap::mount_dir(&self.run_dir, rid)
    }
    fn cgroup(&self, rid: &str) -> PathBuf {
        self.cgroup_root.join("agent-os").join(rid)
    }

    fn pids(&self, rid: &str) -> Option<(u32, u64, Vec<u32>)> {
        read_pids(&self.pid_file(rid))
    }

    /// Cloud Hypervisor 进程是否仍是记录里的那一个。
    fn vmm_alive(&self, rid: &str) -> Option<u32> {
        let (pid, st, _) = self.pids(rid)?;
        (start_time(pid) == Some(st)).then_some(pid)
    }

    fn setup_cgroup(&self, rid: &str, cpu: f64, memory_mb: u64) -> io::Result<PathBuf> {
        if !self.cgroup_root.join("cgroup.controllers").exists() {
            return Err(io::Error::other("虚拟机需要 cgroup v2"));
        }
        let parent = self.cgroup_root.join("agent-os");
        std::fs::create_dir_all(&parent)?;
        let _ = std::fs::write(
            self.cgroup_root.join("cgroup.subtree_control"),
            "+cpu +memory +pids",
        );
        let _ = std::fs::write(parent.join("cgroup.subtree_control"), "+cpu +memory +pids");
        let dir = self.cgroup(rid);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("memory.max"),
            ((memory_mb + VMM_OVERHEAD_MB) * 1024 * 1024).to_string(),
        )?;
        std::fs::write(
            dir.join("pids.max"),
            (VMM_PIDS + 2 * cpu.ceil() as u64).to_string(),
        )?;
        std::fs::write(
            dir.join("cpu.max"),
            format!("{} 100000", (cpu * 100_000.0).round().max(1000.0) as u64),
        )?;
        Ok(dir)
    }

    /// 映射挂载三处共享目录，返回挂载点所在目录。
    fn mount_shares(
        &self,
        rid: &str,
        ns: std::os::fd::BorrowedFd<'_>,
        workspace: &Path,
        tools: &Path,
    ) -> io::Result<PathBuf> {
        let dir = self.mnt_dir(rid);
        for d in [self.run_dir.clone(), self.run_dir.join("mnt"), dir.clone()] {
            mkdir_mode(&d, 0o711)?;
        }
        for (tag, ro) in SHARES {
            let src = match tag {
                "workspace" => workspace,
                "tools" => tools,
                _ => self.vm.modules.as_path(),
            };
            let dst = dir.join(tag);
            std::fs::create_dir_all(&dst)?;
            idmap::bind(src, &dst, ns, ro, true)?;
        }
        Ok(dir)
    }

    fn unmount_all(&self, rid: &str) {
        let dir = self.mnt_dir(rid);
        for (tag, _) in SHARES {
            let _ = idmap::unmount(&dir.join(tag));
        }
        let _ = idmap::unmount(&self.sock_dir(rid).join("system.img"));
    }

    /// 建监听套接字，属于 Cloud Hypervisor 的编号，`0600`。
    fn fs_listener(&self, sock: &Path, uid: u32) -> io::Result<OwnedFd> {
        let _ = std::fs::remove_file(sock);
        let l = std::os::unix::net::UnixListener::bind(sock)?;
        std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600))?;
        rustix::fs::chown(
            sock,
            Some(rustix::fs::Uid::from_raw(uid)),
            Some(rustix::fs::Gid::from_raw(uid)),
        )?;
        Ok(OwnedFd::from(l))
    }

    /// 启动一个 `virtiofsd`：进入实例的用户命名空间当 root，监听描述符为 3。
    fn spawn_virtiofsd(
        &self,
        shared: &Path,
        readonly: bool,
        listen: OwnedFd,
        userns: std::os::fd::BorrowedFd<'_>,
        procs: &std::fs::File,
        log: &Path,
    ) -> io::Result<u32> {
        let ns = userns.try_clone_to_owned()?;
        let procs = procs.try_clone()?;
        let logf = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)?;
        let mut cmd = std::process::Command::new(&self.vm.virtiofsd);
        cmd.args(virtiofsd_args(shared, readonly))
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(logf);
        // SAFETY: pre_exec 只用系统调用，不分配内存。传入的描述符由闭包持有，
        // 3 在其他操作完成后才交给 virtiofsd，随后立即 exec 或退出。
        unsafe {
            cmd.pre_exec(move || {
                enter_cgroup(&procs)?;
                thread::move_into_link_name_space(ns.as_fd(), Some(LinkNameSpaceType::User))?;
                drop_ids(Uid::ROOT, Gid::ROOT, &[])?;
                crate::util::inherit_fd3(listen.as_raw_fd())
            });
        }
        Ok(reap(cmd.spawn()?))
    }

    /// 启动 Cloud Hypervisor：以实例编号段的最后一个编号运行，补充组为 `/dev/kvm` 的属组。
    fn spawn_vmm(
        &self,
        args: &[String],
        uid: u32,
        tap: Option<&OwnedFd>,
        procs: &std::fs::File,
        log: &Path,
    ) -> io::Result<u32> {
        let kvm_gid = Gid::from_raw(std::fs::metadata("/dev/kvm")?.gid());
        let (uid, gid) = (Uid::from_raw(uid), Gid::from_raw(uid));
        let tap = tap.map(OwnedFd::try_clone).transpose()?;
        let procs = procs.try_clone()?;
        let logf = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)?;
        let mut cmd = std::process::Command::new(&self.vm.cloud_hypervisor);
        cmd.args(args)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(logf.try_clone()?)
            .stderr(logf);
        // SAFETY: 只用异步信号安全的系统调用。tap 和 cgroup 文件由闭包持有，
        // 3 交给 Cloud Hypervisor 后立即 exec 或退出。
        unsafe {
            cmd.pre_exec(move || {
                enter_cgroup(&procs)?;
                drop_ids(uid, gid, &[kvm_gid])?;
                thread::set_no_new_privs(true)?;
                if let Some(fd) = &tap {
                    crate::util::inherit_fd3(fd.as_raw_fd())?;
                }
                Ok(())
            });
        }
        Ok(reap(cmd.spawn()?))
    }

    /// 联网实例：在本代命名空间里建 tap，与 CNI 的 eth0 互相转发，地址交给虚拟机。
    async fn setup_tap(&self, netns: &Path) -> Result<(OwnedFd, String), DriverError> {
        let link = run_in_netns(netns, &["ip", "-o", "link", "show", "eth0"]).await?;
        let mac = parse_mac(&link).ok_or_else(|| fail("读不到 eth0 的网卡地址"))?;
        let tap = open_tap(netns, "tap0").map_err(|e| fail(format!("无法建立 tap：{e}")))?;
        for a in [
            &["ip", "addr", "flush", "dev", "eth0"][..],
            &["ip", "link", "set", "tap0", "up"],
            &["tc", "qdisc", "add", "dev", "eth0", "ingress"],
            &["tc", "qdisc", "add", "dev", "tap0", "ingress"],
            &[
                "tc", "filter", "add", "dev", "eth0", "parent", "ffff:", "protocol", "all", "u32",
                "match", "u8", "0", "0", "action", "mirred", "egress", "redirect", "dev", "tap0",
            ],
            &[
                "tc", "filter", "add", "dev", "tap0", "parent", "ffff:", "protocol", "all", "u32",
                "match", "u8", "0", "0", "action", "mirred", "egress", "redirect", "dev", "eth0",
            ],
        ] {
            run_in_netns(netns, a).await?;
        }
        Ok((tap, mac))
    }

    async fn kill_all(&self, rid: &str) {
        // 启动中途失败时还没有进程记录，但已启动的 virtiofsd 都在本代 cgroup 里。
        if let Err(e) = kill_cgroup(&self.cgroup(rid)) {
            tracing::warn!(runtime_id = rid, error = %e, "无法结束虚拟机进程组");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    async fn cleanup(&self, rid: &str, net: bool) {
        self.kill_all(rid).await;
        if net {
            self.network.teardown(rid).await;
        }
        self.unmount_all(rid);
        let _ = std::fs::remove_dir_all(self.mnt_dir(rid));
        let _ = std::fs::remove_dir_all(self.sock_dir(rid));
        let _ = std::fs::remove_file(self.pid_file(rid));
        let _ = std::fs::remove_dir(self.cgroup(rid));
    }

    async fn poweroff(&self, rid: &str) -> Result<(), DriverError> {
        let sock = self.sock_dir(rid).join("vsock.sock");
        let argv: Vec<String> = ["/usr/bin/systemctl", "--no-block", "poweroff"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let via_vsock = async {
            let s = vsock_connect(&sock, PORT_EXEC).await?;
            let mut io = exec_io(s, &argv).await?;
            drop(io.stdin);
            io.child.wait().await
        };
        match tokio::time::timeout(Duration::from_secs(5), via_vsock).await {
            Ok(Ok(Some(0))) => Ok(()),
            _ => self.power_button(rid).await,
        }
    }

    async fn power_button(&self, rid: &str) -> Result<(), DriverError> {
        let (code, body) = api(
            &self.sock_dir(rid).join("api.sock"),
            "PUT",
            "vm.power-button",
        )
        .await
        .map_err(|e| fail(format!("无法发送关机按键：{e}")))?;
        if !(200..300).contains(&code) {
            return Err(fail(format!(
                "关机按键被拒绝：{code} {}",
                String::from_utf8_lossy(&body)
            )));
        }
        Ok(())
    }
}

/// 首次启动和重建时生成系统盘：解包到 `disk` 里的临时目录，`mkfs.ext4 -d` 生成稀疏镜像。
fn build_disk(
    images_dir: &Path,
    disk_gib: u64,
    req: &StartRequest,
    inst_dir: &Path,
    img: &Path,
) -> anyhow::Result<()> {
    use anyhow::Context;
    let tmp = img.with_file_name(".system");
    if std::fs::symlink_metadata(&tmp).is_ok() {
        crate::safefs::remove_tree(&tmp)?;
    }
    rootfs::prepare(
        images_dir,
        &req.runtime.base_system,
        inst_dir,
        &tmp,
        req.epoch,
    )?;
    // 没有 udev 时 networkd 一直等网卡初始化，没有 kmod 时加载不了硬件驱动，都不会报错。
    for f in ["usr/lib/systemd/systemd-udevd", "usr/bin/kmod"] {
        if !tmp.join(f).exists() {
            crate::safefs::remove_tree(&tmp)?;
            anyhow::bail!(
                "基础系统 {} 缺少 {f}，不能用于虚拟机，请用 scripts/build-rootfs.sh 重新生成",
                req.runtime.base_system
            );
        }
    }
    rootfs::prepare_etc(&tmp)?;
    for d in ["workspace", "opt/agent-os", "lib/modules"] {
        std::fs::create_dir_all(tmp.join(d))?;
    }
    // 联网实例的地址由 systemd-networkd 按内核命令行配置。
    let units = tmp.join("usr/lib/systemd/system");
    for (unit, target) in [
        ("systemd-networkd.service", "multi-user.target.wants"),
        ("systemd-network-generator.service", "sysinit.target.wants"),
    ] {
        if units.join(unit).exists() {
            let w = tmp.join("etc/systemd/system").join(target);
            std::fs::create_dir_all(&w)?;
            let _ = std::os::unix::fs::symlink(
                Path::new("/usr/lib/systemd/system").join(unit),
                w.join(unit),
            );
        }
    }
    let part = img.with_extension("img.tmp");
    let _ = std::fs::remove_file(&part);
    let out = std::process::Command::new("mkfs.ext4")
        .args(["-q", "-F", "-E", "root_owner=0:0", "-d"])
        .arg(&tmp)
        .arg(&part)
        .arg(format!("{}G", disk_gib))
        .output()
        .context("无法运行 mkfs.ext4")?;
    if !out.status.success() {
        anyhow::bail!(
            "生成系统盘失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&part, img)?;
    crate::safefs::remove_tree(&tmp)?;
    // 从容器改过来时，旧的系统目录随重建删除。
    let old = inst_dir.join("system");
    if std::fs::symlink_metadata(&old).is_ok() {
        crate::safefs::remove_tree(&old)?;
    }
    Ok(())
}

/// 子进程在后台线程里收尸，节点服务退出后由 init 接管。
fn reap(mut child: std::process::Child) -> u32 {
    let pid = child.id();
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    pid
}

#[async_trait]
impl Launcher for VmLauncher {
    fn name(&self) -> &'static str {
        "cloud-hypervisor"
    }

    /// 有问题时每次重新检查，装上缺的文件后不用重启服务。
    fn problem(&self) -> Option<String> {
        let mut p = self.problem.lock().unwrap();
        if p.is_some() {
            *p = self.check();
        }
        p.clone()
    }

    async fn launch(&self, req: &StartRequest) -> Result<Launched, DriverError> {
        // 选定虚拟机的实例启动前再检查一次，不改用容器（A119）。
        super::isolation::kvm_check(&self.vm).map_err(fail)?;
        let rid = req.runtime_id.as_str();
        let inst_dir = self.inst_dir(&req.instance);
        let bundle = self.bundle_dir(&req.instance, rid);
        let logs = inst_dir.join("logs");
        for d in [&inst_dir, &logs, &bundle] {
            mkdir_mode(d, 0o700).map_err(fail)?;
        }
        let _ops = crate::backup::lock_instance(&inst_dir).map_err(|e| fail(format!("{e:#}")))?;
        if let Some(m) = rootfs::read_marker(&inst_dir)
            && m.epoch > req.epoch
        {
            return Err(fail(format!(
                "系统目录标识的代次 {} 高于本次目标代次 {}，现场不明，请确认后再启动或重建",
                m.epoch, req.epoch
            )));
        }
        let disk_dir = inst_dir.join("disk");
        mkdir_mode(&disk_dir, 0o700).map_err(fail)?;
        let img = inst_dir.join(rootfs::DISK_IMAGE);
        if !req.reset_system {
            rootfs::check_format(&inst_dir, true).map_err(|e| fail(format!("{e:#}")))?;
        }
        if req.reset_system || !img.exists() {
            let (images, gib) = (self.images_dir.clone(), self.vm.disk_gib);
            let (req2, dir2, img2) = (req.clone(), inst_dir.clone(), img.clone());
            tokio::task::spawn_blocking(move || build_disk(&images, gib, &req2, &dir2, &img2))
                .await
                .map_err(fail)?
                .map_err(|e| fail(format!("{e:#}")))?;
        }
        if !req.workspace.exists() {
            mkdir_mode(&req.workspace, 0o700).map_err(fail)?;
        }
        rootfs::check_dir(&req.workspace, "工作区").map_err(|e| fail(format!("{e:#}")))?;

        let slot = idmap::slot(&self.data_dir, &req.instance).map_err(fail)?;
        let base = idmap::host_base(slot);
        let uid = vmm_uid(base);
        let net = match req.runtime.network {
            NetMode::Lan => Some(
                self.network
                    .setup(
                        rid,
                        req.address
                            .as_deref()
                            .ok_or_else(|| fail("联网实例没有固定地址"))?,
                        None,
                    )
                    .await
                    .map_err(|e| fail(format!("实例网络初始化失败：{e:#}")))?,
            ),
            NetMode::Offline => None,
        };
        let res = self
            .start(req, &bundle, &logs, &img, base, uid, net.as_ref())
            .await;
        match res {
            Ok(tools) => {
                if let Some(n) = &net {
                    let _ = std::fs::write(
                        bundle.join("net.json"),
                        json!({"address": n.address}).to_string(),
                    );
                }
                Ok(Launched {
                    lan_address: net.and_then(|n| n.address),
                    tools: Some(tools),
                })
            }
            Err(e) => {
                self.cleanup(rid, net.is_some()).await;
                Err(e)
            }
        }
    }

    async fn bridge(&self, _instance: &str, runtime_id: &str) -> Result<BridgeIo, DriverError> {
        let sock = self.sock_dir(runtime_id).join("vsock.sock");
        let connect = vsock_connect_retry(&sock, PORT_BRIDGE, Duration::from_secs(10));
        tokio::pin!(connect);
        // 重试是为了等实例里的服务起来；虚拟机进程已经退出时马上返回，好尽快恢复实例。
        loop {
            tokio::select! {
                r = &mut connect => {
                    return r
                        .map(bridge_io)
                        .map_err(|e| fail(format!("无法连接实例：{e}")));
                }
                _ = tokio::time::sleep(Duration::from_millis(500)) => {
                    if self.vmm_alive(runtime_id).is_none() {
                        return Err(fail("无法连接实例：虚拟机已退出"));
                    }
                }
            }
        }
    }

    async fn exec(
        &self,
        _instance: &str,
        runtime_id: &str,
        argv: &[String],
    ) -> Result<ExecIo, DriverError> {
        if argv.is_empty() {
            return Err(fail("命令为空"));
        }
        let s = vsock_connect(&self.sock_dir(runtime_id).join("vsock.sock"), PORT_EXEC)
            .await
            .map_err(|e| fail(format!("无法连接实例：{e}")))?;
        exec_io(s, argv).await.map_err(fail)
    }

    fn running(&self) -> Result<Vec<String>, DriverError> {
        running_vms(&self.run_dir, &self.data_dir).map_err(fail)
    }

    async fn state(&self, runtime_id: &str) -> SandboxState {
        if self.pids(runtime_id).is_none() {
            return SandboxState::Missing;
        }
        if self.vmm_alive(runtime_id).is_none() {
            return SandboxState::Stopped;
        }
        match api(
            &self.sock_dir(runtime_id).join("api.sock"),
            "GET",
            "vm.info",
        )
        .await
        {
            Ok((200, body)) => {
                let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                match v["state"].as_str() {
                    Some("Running" | "Paused" | "Created") => SandboxState::Running,
                    _ => SandboxState::Stopped,
                }
            }
            // 进程还在但 API 暂时不应答：按运行中算，交给停止流程处理。
            _ => SandboxState::Running,
        }
    }

    async fn kill(&self, runtime_id: &str, force: bool) -> Result<(), DriverError> {
        if !force {
            return self.poweroff(runtime_id).await;
        }
        let _ = self.power_button(runtime_id).await;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.vmm_alive(runtime_id).is_none() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        if self.vmm_alive(runtime_id).is_some() {
            kill_cgroup(&self.cgroup(runtime_id)).map_err(fail)?;
        }
        Ok(())
    }

    fn leftover(&self, instance: &str, runtime_id: &str) -> bool {
        self.bundle_dir(instance, runtime_id).exists()
    }

    /// bundle 目录最先建、最后删，还在就说明没有清理完，见 `leftover`。
    async fn destroy(&self, instance: &str, runtime_id: &str) {
        self.cleanup(runtime_id, true).await;
        self.cpu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(runtime_id);
        let _ = std::fs::remove_dir_all(self.bundle_dir(instance, runtime_id));
        self.tools.gc();
    }

    async fn stats(&self, runtime_id: &str) -> Option<Stats> {
        self.vmm_alive(runtime_id)?;
        let dir = self.cgroup(runtime_id);
        let memory = std::fs::read_to_string(dir.join("memory.current"))
            .ok()
            .and_then(|s| s.trim().parse().ok());
        let usage = std::fs::read_to_string(dir.join("cpu.stat"))
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("usage_usec "))
                    .and_then(|v| v.trim().parse::<u64>().ok())
            });
        let now = Instant::now();
        let cpu_percent = usage.and_then(|u| {
            let mut g = self.cpu.lock().unwrap_or_else(|e| e.into_inner());
            let prev = g.insert(runtime_id.to_string(), (u, now));
            prev.map(|(pu, pi)| {
                let dt = now.duration_since(pi).as_micros().max(1) as f64;
                (u.saturating_sub(pu) as f64 / dt * 100.0 * 10.0).round() / 10.0
            })
        });
        Some(Stats {
            cpu_percent,
            memory_bytes: memory,
            pids: None,
            ..Default::default()
        })
    }

    async fn hw_channel(
        &self,
        _instance: &str,
        runtime_id: &str,
    ) -> Result<UnixStream, DriverError> {
        vsock_connect(
            &self.sock_dir(runtime_id).join("vsock.sock"),
            vsock::PORT_HARDWARE,
        )
        .await
        .map_err(|e| fail(format!("无法连接实例的硬件通道：{e}")))
    }

    async fn adopt(&self, instance: &str, runtime_id: &str) -> Option<Launched> {
        if self.state(runtime_id).await != SandboxState::Running {
            return None;
        }
        let bundle = self.bundle_dir(instance, runtime_id);
        let address = std::fs::read_to_string(bundle.join("net.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["address"].as_str().map(str::to_string));
        if address.is_some()
            && let Err(e) = self.network.resume().await
        {
            tracing::warn!("接回 {runtime_id} 时恢复网络失败：{e:#}");
        }
        let tools =
            super::tools::mounted_tools(&bundle.join("vm.json")).and_then(|d| self.tools.id_of(&d));
        Some(Launched {
            lan_address: address,
            tools,
        })
    }
}

impl VmLauncher {
    #[allow(clippy::too_many_arguments)]
    async fn start(
        &self,
        req: &StartRequest,
        bundle: &Path,
        logs: &Path,
        img: &Path,
        base: u64,
        uid: u32,
        net: Option<&network::NetInfo>,
    ) -> Result<String, DriverError> {
        let rid = req.runtime_id.as_str();
        let id = |u: u32| {
            (
                Some(rustix::fs::Uid::from_raw(u)),
                Some(rustix::fs::Gid::from_raw(u)),
            )
        };
        // 系统盘属于 Cloud Hypervisor 的编号，绑定挂到它能进入的套接字目录里。
        let (u, g) = id(uid);
        rustix::fs::chown(img, u, g).map_err(fail)?;
        mkdir_mode(&self.run_dir.join("vm"), 0o711).map_err(fail)?;
        let sock_dir = self.sock_dir(rid);
        // 残留的挂载要在绑定系统盘之前卸载，否则会把刚绑定的系统盘一起卸掉。
        self.unmount_all(rid);
        let _ = std::fs::remove_dir_all(&sock_dir);
        mkdir_mode(&sock_dir, 0o700).map_err(fail)?;
        rustix::fs::chown(&sock_dir, u, g).map_err(fail)?;
        let disk = sock_dir.join("system.img");
        bind_file(img, &disk).map_err(|e| fail(format!("无法交出系统盘：{e}")))?;

        let cg = self
            .setup_cgroup(rid, req.runtime.cpu, req.runtime.memory_mb)
            .map_err(|e| fail(format!("无法建立 cgroup：{e}")))?;
        let procs = std::fs::OpenOptions::new()
            .write(true)
            .open(cg.join("cgroup.procs"))
            .map_err(fail)?;

        let record = |args: &Value, tools: &Path| {
            let v = json!({"args": args, "uid": uid, "annotations": {TOOLS_ANNOTATION: tools}});
            let text = serde_json::to_vec_pretty(&v).map_err(fail)?;
            std::fs::write(bundle.join("vm.json"), text).map_err(fail)
        };
        let ns = idmap::userns(base).map_err(fail)?;
        let (tools_id, tools_dir, mnt) = {
            let pinned = self.tools.pin().map_err(|e| fail(format!("{e:#}")))?;
            let mnt = self
                .mount_shares(rid, ns.as_fd(), &req.workspace, &pinned.dir)
                .map_err(|e| fail(format!("无法建立映射挂载：{e}")))?;
            // 放开 `pinned` 之前先记下用的是哪个版本，清理时才知道它在用。
            record(&json!([]), &pinned.dir)?;
            (pinned.id.clone(), pinned.dir.clone(), mnt)
        };

        let mut fs_pids = Vec::new();
        for (tag, ro) in SHARES {
            let l = self
                .fs_listener(&sock_dir.join(format!("fs-{tag}.sock")), uid)
                .map_err(fail)?;
            let pid = self
                .spawn_virtiofsd(
                    &mnt.join(tag),
                    ro,
                    l,
                    ns.as_fd(),
                    &procs,
                    &logs.join(format!("virtiofsd-{tag}.log")),
                )
                .map_err(|e| fail(format!("无法启动 virtiofsd：{e}")))?;
            fs_pids.push(pid);
        }
        drop(ns);

        let tap = match net {
            Some(n) => Some(self.setup_tap(&n.netns).await?),
            None => None,
        };
        let ip = match (net.and_then(|n| n.address.clone()), &tap) {
            (Some(address), Some((_, mac))) => {
                let subnet = self.network.subnet().map_err(|e| fail(format!("{e:#}")))?;
                Some(IpConf {
                    address,
                    gateway: network::gateway(&subnet)
                        .map(|g| g.to_string())
                        .unwrap_or_default(),
                    netmask: netmask(subnet.prefix_len()),
                    mac: mac.clone(),
                    resolv: rootfs::resolv_conf(),
                })
            }
            _ => None,
        };
        let line = cmdline(&req.instance, req.epoch, ip.as_ref());
        let args = ch_args(&VmArgs {
            vm: &self.vm,
            sock_dir: &sock_dir,
            disk: &disk,
            cmdline: &line,
            cpus: req.runtime.cpu.ceil() as u32,
            memory_mb: req.runtime.memory_mb,
            net: ip.as_ref().map(|i| (3, i.mac.as_str())),
        });
        record(&json!(args), &tools_dir)?;
        let pid = self
            .spawn_vmm(
                &args,
                uid,
                tap.as_ref().map(|(fd, _)| fd),
                &procs,
                &logs.join("cloud-hypervisor.log"),
            )
            .map_err(|e| fail(format!("无法启动 Cloud Hypervisor：{e}")))?;
        drop(tap);
        let st = start_time(pid).ok_or_else(|| fail("Cloud Hypervisor 启动后立即退出"))?;
        let mut rec = format!("{pid} {st}");
        for p in &fs_pids {
            rec.push_str(&format!(" {p}"));
        }
        std::fs::write(self.pid_file(rid), rec).map_err(fail)?;
        // 等 API 应答，确认虚拟机已经开始运行。
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if self.vmm_alive(rid).is_none() {
                let mut tail = String::new();
                if let Ok(mut f) = std::fs::File::open(logs.join("cloud-hypervisor.log")) {
                    let _ = f.read_to_string(&mut tail);
                }
                let last = tail.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("");
                return Err(fail(format!("Cloud Hypervisor 退出：{}", last.trim())));
            }
            if let Ok((200, _)) = api(&sock_dir.join("api.sock"), "GET", "vm.info").await {
                return Ok(tools_id);
            }
            if Instant::now() >= deadline {
                return Err(DriverError::Timeout);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_has_required_devices() {
        let vm = VmConfig::default();
        let mut ip = IpConf {
            address: "10.89.0.5".into(),
            gateway: "10.89.0.1".into(),
            netmask: "255.255.255.0".into(),
            mac: "aa:bb:cc:dd:ee:ff".into(),
            resolv: String::new(),
        };
        let line = cmdline("inst-a", 4, Some(&ip));
        assert!(line.contains("agent_os.instance=inst-a agent_os.epoch=4"));
        assert!(line.contains(" panic=1 "));
        assert!(line.contains("systemd.mount-extra=tools:/opt/agent-os:virtiofs:ro"));
        assert!(line.ends_with("ip=10.89.0.5::10.89.0.1:255.255.255.0::eth0:off"));
        ip.resolv = "nameserver 10.0.0.1\nnameserver 10.0.0.2\n".into();
        let with_dns = cmdline("inst-a", 4, Some(&ip));
        let (_, b64) = with_dns.rsplit_once(":").unwrap();
        use base64::Engine as _;
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap(),
            b"f+ /etc/resolv.conf 0644 root root - nameserver 10.0.0.1\\nnameserver 10.0.0.2\\n\n"
        );
        let args = ch_args(&VmArgs {
            vm: &vm,
            sock_dir: Path::new("/run/agent-os/vm/r"),
            disk: Path::new("/run/agent-os/vm/r/system.img"),
            cmdline: &line,
            cpus: 2,
            memory_mb: 1024,
            net: Some((3, "aa:bb:cc:dd:ee:ff")),
        });
        let joined = args.join(" ");
        for want in [
            "--disk path=/run/agent-os/vm/r/system.img,image_type=raw",
            "--fs tag=workspace,socket=/run/agent-os/vm/r/fs-workspace.sock",
            "--fs tag=modules,socket=/run/agent-os/vm/r/fs-modules.sock",
            "--vsock cid=3,socket=/run/agent-os/vm/r/vsock.sock",
            "--net fd=3,mac=aa:bb:cc:dd:ee:ff",
            "--cpus boot=2",
            "--memory size=1024M,shared=on",
            "--seccomp true",
            "--landlock",
            "--api-socket path=/run/agent-os/vm/r/api.sock",
            "--guest-reset-action exit-vmm",
            "--serial off --console off",
        ] {
            assert!(joined.contains(want), "缺少 {want}：{joined}");
        }
        // 命令行整体作为一个参数。
        let i = args.iter().position(|a| a == "--cmdline").unwrap();
        assert_eq!(args[i + 1], line);
        let off = ch_args(&VmArgs {
            net: None,
            ..VmArgs {
                vm: &vm,
                sock_dir: Path::new("/s"),
                disk: Path::new("/s/d"),
                cmdline: "x",
                cpus: 0,
                memory_mb: 512,
                net: None,
            }
        });
        assert!(!off.contains(&"--net".to_string()));
        assert!(off.join(" ").contains("--cpus boot=1"));
    }

    #[test]
    fn virtiofsd_readonly_flag() {
        let ro = virtiofsd_args(Path::new("/m/tools"), true);
        assert!(ro.contains(&"--readonly".to_string()) && ro.contains(&"--fd=3".to_string()));
        assert!(!virtiofsd_args(Path::new("/m/ws"), false).contains(&"--readonly".to_string()));
    }

    #[test]
    fn helpers() {
        assert_eq!(netmask(24), "255.255.255.0");
        assert_eq!(netmask(16), "255.255.0.0");
        assert_eq!(netmask(0), "0.0.0.0");
        assert_eq!(
            parse_mac("2: eth0@if7: <BROADCAST> mtu 1500 qdisc noqueue state UP\\    link/ether 6a:1f:00:aa:bb:cc brd ff:ff:ff:ff:ff:ff link-netnsid 0").as_deref(),
            Some("6a:1f:00:aa:bb:cc")
        );
        assert_eq!(vmm_uid(idmap::host_base(0)), 1_073_741_824 + 65_535);
        let (code, body) = parse_http(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 19\r\n\r\n{\"state\":\"Running\"}extra",
        )
        .unwrap();
        assert_eq!(code, 200);
        assert_eq!(body, b"{\"state\":\"Running\"}");
        assert_eq!(
            parse_http(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap().0,
            204
        );
        assert!(parse_http(b"garbage").is_err());
        assert!(parse_http(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort").is_err());
    }

    #[test]
    fn running_vms_checks_the_process_and_the_data_dir() {
        let d = tempfile::tempdir().unwrap();
        let (run, data) = (d.path().join("run"), d.path().join("data"));
        assert!(running_vms(&run, &data).unwrap().is_empty());
        std::fs::create_dir_all(run.join("vm")).unwrap();
        for i in ["inst-a", "inst-b"] {
            std::fs::create_dir_all(data.join("instances").join(i)).unwrap();
        }
        let me = std::process::id();
        let st = start_time(me).unwrap();
        let rec = |rid: &str, st: u64| {
            std::fs::write(
                run.join("vm").join(format!("{rid}.pid")),
                format!("{me} {st} 7"),
            )
            .unwrap()
        };
        rec("aos-inst-a-e3", st);
        rec("aos-inst-b-e1", st + 1); // 进程号被别的进程用了
        rec("aos-inst-c-e1", st); // 别的数据目录的实例
        assert_eq!(running_vms(&run, &data).unwrap(), ["aos-inst-a-e3"]);
    }

    /// 模拟 Cloud Hypervisor 的 vsock 套接字：处理 `CONNECT` 握手，再把连接交给实例端。
    async fn fake_hybrid_vsock(dir: &Path) -> PathBuf {
        let path = dir.join("vsock.sock");
        let l = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let mut line = Vec::new();
                    let mut b = [0u8; 1];
                    while s.read(&mut b).await.unwrap() == 1 && b[0] != b'\n' {
                        line.push(b[0]);
                    }
                    let port: u32 = String::from_utf8(line)
                        .unwrap()
                        .strip_prefix("CONNECT ")
                        .unwrap()
                        .parse()
                        .unwrap();
                    match port {
                        PORT_EXEC => {
                            s.write_all(b"OK 1073741824\n").await.unwrap();
                            let vars = vec![("PATH".to_string(), "/usr/bin:/bin".to_string())];
                            vsock::serve_exec(s, Path::new("/"), &vars).await.unwrap();
                        }
                        PORT_BRIDGE => {
                            s.write_all(b"OK 1073741825\n").await.unwrap();
                            // 回显，代替实例里的 bridge.sock。
                            let (mut r, mut w) = s.into_split();
                            let _ = tokio::io::copy(&mut r, &mut w).await;
                        }
                        _ => drop(s), // 端口没有监听：直接关闭。
                    }
                });
            }
        });
        path
    }

    /// Cloud Hypervisor 应答后不关闭连接，读到完整的响应就要返回。
    #[tokio::test]
    async fn api_returns_while_the_connection_stays_open() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("api.sock");
        let l = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            let mut open = Vec::new();
            for reply in [
                "HTTP/1.1 200 \r\nConnection: keep-alive\r\nContent-Length: 19\r\n\r\n{\"state\":\"Running\"}",
                "HTTP/1.1 204 \r\nConnection: keep-alive\r\n\r\n",
            ] {
                let (mut s, _) = l.accept().await.unwrap();
                let (head, tail) = reply.split_at(reply.len() / 2);
                s.write_all(head.as_bytes()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
                s.write_all(tail.as_bytes()).await.unwrap();
                open.push(s);
            }
            std::future::pending::<()>().await;
        });
        let within = Duration::from_secs(2);
        let (code, body) = tokio::time::timeout(within, api(&sock, "GET", "vm.info"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (code, body.as_slice()),
            (200, &b"{\"state\":\"Running\"}"[..])
        );
        let (code, _) = tokio::time::timeout(within, api(&sock, "PUT", "vm.power-button"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(code, 204);
    }

    #[tokio::test]
    async fn stalled_vsock_handshake_respects_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("vsock.sock");
        let _listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            vsock_connect_retry(&sock, PORT_BRIDGE, Duration::from_millis(50)),
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn cancelled_wait_keeps_the_exit_code_and_does_not_require_eof() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let mut io = exec_io(client, &["true".into()]).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), io.child.wait())
                .await
                .is_err()
        );
        vsock::write_frame(&mut server, EXIT, &42i32.to_be_bytes())
            .await
            .unwrap();
        let code = tokio::time::timeout(Duration::from_secs(2), io.child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(code, Some(42));
        assert_eq!(io.child.wait().await.unwrap(), code);
    }

    #[test]
    fn cleanup_does_not_require_a_complete_pid_record() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("cgroup.kill"), "").unwrap();
        kill_cgroup(d.path()).unwrap();
        assert_eq!(std::fs::read(d.path().join("cgroup.kill")).unwrap(), b"1");
    }

    #[tokio::test]
    async fn exec_and_bridge_over_hybrid_vsock() {
        let dir = tempfile::tempdir().unwrap();
        let sock = fake_hybrid_vsock(dir.path()).await;

        let s = vsock_connect(&sock, PORT_EXEC).await.unwrap();
        let mut io = exec_io(
            s,
            &[
                "/bin/sh".into(),
                "-c".into(),
                "cat; echo e >&2; exit 3".into(),
            ],
        )
        .await
        .unwrap();
        io.stdin.write_all(b"in").await.unwrap();
        drop(io.stdin);
        let mut out = Vec::new();
        io.stdout.read_to_end(&mut out).await.unwrap();
        let mut err = Vec::new();
        io.stderr.read_to_end(&mut err).await.unwrap();
        assert_eq!(out, b"in");
        assert_eq!(err, b"e\n");
        assert_eq!(io.child.wait().await.unwrap(), Some(3));

        let s = vsock_connect(&sock, PORT_BRIDGE).await.unwrap();
        let mut b = bridge_io(s);
        b.stdin.write_all(b"frame").await.unwrap();
        let mut got = [0u8; 5];
        b.stdout.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"frame");
        b.child.kill().await.unwrap();

        let e = vsock_connect(&sock, 4000).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused);
    }
}

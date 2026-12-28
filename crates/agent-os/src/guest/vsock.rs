//! 虚拟机里的命令通道（25，isolation.md 的“命令通道”）。daemon 在 `/dev/vsock` 存在时
//! 监听三个端口，只接受宿主（CID 2）的连接：
//!
//! - 1024：与 `bridge.sock` 完全相同的帧流，daemon 把连接接到自己的 `bridge.sock`。
//! - 1025：执行。第一行为 JSON `{"argv":[...]}`，之后双方按“类型 1 字节 + 长度 4 字节
//!   （大端）+ 内容”交换。
//! - 1026：USB/IP 硬件通道。
//!
//! 帧的读写和执行端在这里实现，宿主侧（`supervisor::vm`）用同一套函数。

use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::task::{Context, Poll, ready};

use serde::{Deserialize, Serialize};
use socket2::{Domain, SockAddr, Socket, Type};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

pub const PORT_BRIDGE: u32 = 1024;
pub const PORT_EXEC: u32 = 1025;
/// 硬件（24）：宿主送来的 USB/IP 设备。
pub const PORT_HARDWARE: u32 = 1026;
/// 宿主的 CID。
pub const HOST_CID: u32 = 2;

/// 执行流的帧类型。
pub const STDIN: u8 = 0;
pub const STDOUT: u8 = 1;
pub const STDERR: u8 = 2;
pub const EXIT: u8 = 3;
pub const CLOSE_STDIN: u8 = 4;

/// 单帧内容的上限。
pub const MAX_FRAME: usize = 1 << 20;
/// 执行请求首行的上限。
pub(crate) const MAX_REQUEST: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExecRequest {
    pub argv: Vec<String>,
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    kind: u8,
    data: &[u8],
) -> io::Result<()> {
    if data.len() > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "帧过长"));
    }
    let mut head = [0u8; 5];
    head[0] = kind;
    head[1..].copy_from_slice(&(data.len() as u32).to_be_bytes());
    w.write_all(&head).await?;
    w.write_all(data).await?;
    w.flush().await
}

/// 读一帧。对端正常关闭（帧边界上读到结尾）时返回空。
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0u8; 5];
    match r.read_exact(&mut head[..1]).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    r.read_exact(&mut head[1..]).await?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "帧过长"));
    }
    let mut data = vec![0u8; len];
    r.read_exact(&mut data).await?;
    Ok(Some((head[0], data)))
}

/// 退出码的编码：被信号结束时为 `128 + 信号`，与 shell 相同。
pub fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(-1)
}

/// 执行端：读请求行，在 `cwd` 启动程序，转发标准流，最后发退出码。连接中断时结束程序。
pub async fn serve_exec<S>(stream: S, cwd: &Path, vars: &[(String, String)]) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (rd, mut wr) = tokio::io::split(stream);
    let mut rd = tokio::io::BufReader::new(rd);
    let mut line = Vec::new();
    (&mut rd)
        .take(MAX_REQUEST as u64)
        .read_until(b'\n', &mut line)
        .await?;
    if !line.ends_with(b"\n") {
        write_frame(&mut wr, STDERR, "执行请求过长或不完整\n".as_bytes()).await?;
        return write_frame(&mut wr, EXIT, &127i32.to_be_bytes()).await;
    }
    let req: ExecRequest = match serde_json::from_slice(&line) {
        Ok(r) => r,
        Err(e) => {
            write_frame(&mut wr, STDERR, format!("执行请求无效：{e}\n").as_bytes()).await?;
            return write_frame(&mut wr, EXIT, &127i32.to_be_bytes()).await;
        }
    };
    let Some((prog, args)) = req.argv.split_first() else {
        write_frame(&mut wr, STDERR, "命令为空\n".as_bytes()).await?;
        return write_frame(&mut wr, EXIT, &127i32.to_be_bytes()).await;
    };
    let mut cmd = tokio::process::Command::new(prog);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(vars.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            write_frame(
                &mut wr,
                STDERR,
                format!("无法启动 {prog}：{e}\n").as_bytes(),
            )
            .await?;
            return write_frame(&mut wr, EXIT, &127i32.to_be_bytes()).await;
        }
    };
    let mut stdin = child.stdin.take();
    let out = child.stdout.take().expect("piped stdout");
    let err = child.stderr.take().expect("piped stderr");
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(u8, Vec<u8>)>(16);
    let pump = |kind: u8, tx: tokio::sync::mpsc::Sender<(u8, Vec<u8>)>| {
        move |mut r: Box<dyn AsyncRead + Unpin + Send>| async move {
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                match r.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send((kind, buf[..n].to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    };
    let t_out = tokio::spawn(pump(STDOUT, tx.clone())(Box::new(out)));
    let t_err = tokio::spawn(pump(STDERR, tx.clone())(Box::new(err)));
    drop(tx);
    let writer = tokio::spawn(async move {
        while let Some((k, d)) = rx.recv().await {
            write_frame(&mut wr, k, &d).await?;
        }
        Ok::<_, io::Error>(wr)
    });
    // 宿主发来的 stdin。连接中断（读到结尾或出错）就结束程序。
    let mut gone = false;
    let status = loop {
        tokio::select! {
            st = child.wait() => break st?,
            f = read_frame(&mut rd), if !gone => match f {
                Ok(Some((STDIN, d))) => {
                    if let Some(s) = stdin.as_mut()
                        && s.write_all(&d).await.is_err()
                    {
                        stdin = None;
                    }
                }
                Ok(Some((CLOSE_STDIN, _))) => stdin = None,
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    gone = true;
                    let _ = child.start_kill();
                }
            },
        }
    };
    let _ = t_out.await;
    let _ = t_err.await;
    let mut wr = writer.await.map_err(io::Error::other)??;
    if gone {
        return Ok(());
    }
    write_frame(&mut wr, EXIT, &exit_code(status).to_be_bytes()).await?;
    wr.shutdown().await
}

/// 把 vsock 连接接到本机的 `bridge.sock`，双向复制字节。
pub async fn serve_bridge<S>(stream: S, run_dir: PathBuf) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let local = tokio::net::UnixStream::connect(run_dir.join("bridge.sock")).await?;
    let (mut a_rd, mut a_wr) = tokio::io::split(stream);
    let (mut b_rd, mut b_wr) = local.into_split();
    tokio::select! {
        _ = tokio::io::copy(&mut a_rd, &mut b_wr) => {}
        _ = tokio::io::copy(&mut b_rd, &mut a_wr) => {}
    }
    Ok(())
}

/// 硬件通道（24）：宿主送来一台 USB/IP 设备。第一行为 JSON（名称和设备信息），之后
/// 是数据阶段的字节。
///
/// 连接整条交给虚拟机的内核（`vhci-hcd`），由它自己收发，本进程只负责接上、建 `/dev/aos/`
/// 下的符号链接和断开后清理。所以本进程卡住或先退出都不影响设备，关机时系统照常写完并卸载
/// U 盘。连接断开时内核拆掉设备。
pub async fn serve_hardware(mut stream: VsockStream) -> io::Result<()> {
    use crate::hardware::host::{SysHost, UsbHost};
    use crate::hardware::link::{GuestAttach, dev_names};
    let line = first_line(&mut stream).await?;
    let req: GuestAttach = serde_json::from_slice(&line)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    if !crate::manage::hardware::valid_name(&req.name) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "硬件名称无效"));
    }
    let conn = stream.into_socket();
    raise_buffer(&conn)?;
    // 都是阻塞操作，放在单独的线程里。
    let r = tokio::task::spawn_blocking(move || {
        let host = SysHost {
            cfg: Default::default(),
            restrict: false,
        };
        let r = host.hand_over(&req.device, conn.as_fd()).and_then(|port| {
            host.settle(&req.device, port, &|n| {
                crate::hardware::nic::rename(n, &req.name)
            })
        });
        match r {
            Ok(nodes) => Ok((conn, dev_names(&req.name, &nodes))),
            Err(e) => {
                // 内核也拿着这条连接，要明确关闭它才会拆掉设备。
                let _ = conn.shutdown(std::net::Shutdown::Both);
                Err(e)
            }
        }
    })
    .await
    .map_err(io::Error::other)?;
    let (conn, links) = r?;
    let _ = std::fs::create_dir_all("/dev/aos");
    for (n, target) in &links {
        let p = Path::new("/dev/aos").join(n);
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(&p);
        let _ = std::os::unix::fs::symlink(target, &p);
    }
    tokio::task::spawn_blocking(move || wait_closed(&conn))
        .await
        .map_err(io::Error::other)??;
    for (n, _) in &links {
        let p = Path::new("/dev/aos").join(n);
        let _ = std::fs::remove_file(&p);
        if n.contains('/')
            && let Some(parent) = p.parent()
        {
            let _ = std::fs::remove_dir(parent);
        }
    }
    Ok(())
}

/// 逐字节读到换行为止，不多读：后面的字节归内核。
async fn first_line<S: AsyncRead + Unpin>(s: &mut S) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    while line.len() < MAX_REQUEST {
        match s.read_u8().await {
            Ok(b'\n') => return Ok(line),
            Ok(b) => line.push(b),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "硬件请求过长或不完整",
    ))
}

/// 内核收一段数据时要求整段都放得进连接的缓冲区，放不下就报错断开。默认 256 KB，U 盘单次
/// 传输可到 1 MB，所以调大（自定）。
const HARDWARE_BUFFER: u64 = 4 << 20;

fn raise_buffer(s: &Socket) -> io::Result<()> {
    // 内核头文件 `linux/vm_sockets.h` 里的值，libc 没有给出。
    const SO_VM_SOCKETS_BUFFER_SIZE: libc::c_int = 0;
    const SO_VM_SOCKETS_BUFFER_MAX_SIZE: libc::c_int = 2;
    let size = HARDWARE_BUFFER;
    // 先改上限，再改大小。
    for opt in [SO_VM_SOCKETS_BUFFER_MAX_SIZE, SO_VM_SOCKETS_BUFFER_SIZE] {
        // SAFETY: 描述符有效，选项的值是一个 u64，长度与它一致。
        let r = unsafe {
            libc::setsockopt(
                s.as_raw_fd(),
                libc::AF_VSOCK,
                opt,
                (&raw const size).cast(),
                size_of::<u64>() as libc::socklen_t,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// 等连接断开，不读数据。会阻塞。
fn wait_closed(s: &Socket) -> io::Result<()> {
    use rustix::event::{PollFd, PollFlags, poll};
    loop {
        let mut p = [PollFd::new(s, PollFlags::RDHUP)];
        match poll(&mut p, None) {
            Ok(n) if n > 0 => return Ok(()),
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

// ---- AF_VSOCK 套接字 ----

/// 非阻塞的 vsock 流。
pub struct VsockStream {
    fd: AsyncFd<Socket>,
}

impl VsockStream {
    fn new(fd: Socket) -> io::Result<Self> {
        Ok(Self { fd: register(fd)? })
    }

    /// 取回套接字，不再由本进程的运行时收发。
    fn into_socket(self) -> Socket {
        self.fd.into_inner()
    }
}

impl AsyncRead for VsockStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let mut g = ready!(self.fd.poll_read_ready(cx))?;
            let un = buf.initialize_unfilled();
            match g.try_io(|fd| rustix::io::read(fd.get_ref(), un).map_err(Into::into)) {
                Ok(Ok(n)) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Ok(Err(e)) => return Poll::Ready(Err(e)),
                Err(_would_block) => continue,
            }
        }
    }
}

impl AsyncWrite for VsockStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            let mut g = ready!(self.fd.poll_write_ready(cx))?;
            match g.try_io(|fd| fd.get_ref().send_with_flags(data, libc::MSG_NOSIGNAL)) {
                Ok(r) => return Poll::Ready(r),
                Err(_would_block) => continue,
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.fd.get_ref().shutdown(std::net::Shutdown::Write))
    }
}

/// 在任意 CID 的指定端口监听。端口被占用时返回错误，daemon 据此退出。
pub struct VsockListener {
    fd: AsyncFd<Socket>,
}

fn register(fd: Socket) -> io::Result<AsyncFd<Socket>> {
    // SAFETY: Socket 独占有效的非阻塞描述符，注册期间既不替换也不关闭。
    unsafe { AsyncFd::register(fd) }.map_err(|e| e.into_parts().1)
}

impl VsockListener {
    pub fn bind(port: u32) -> io::Result<Self> {
        let fd = Socket::new(Domain::VSOCK, Type::STREAM.nonblocking(), None)?;
        fd.bind(&SockAddr::vsock(libc::VMADDR_CID_ANY, port))?;
        fd.listen(16)?;
        Ok(Self { fd: register(fd)? })
    }

    /// 接受一个连接，返回连接和对端 CID。
    pub async fn accept(&self) -> io::Result<(VsockStream, u32)> {
        let (fd, addr) = self
            .fd
            .async_io(tokio::io::Interest::READABLE, |fd| {
                fd.accept4(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC)
            })
            .await?;
        let (cid, _) = addr
            .as_vsock_address()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "对端地址不是 vsock"))?;
        Ok((VsockStream::new(fd)?, cid))
    }
}

/// 是否接受这个对端：只接受宿主。
pub fn peer_allowed(cid: u32) -> bool {
    cid == HOST_CID
}

/// 从内核命令行读实例 ID 和代次（`agent_os.instance=`、`agent_os.epoch=`）。
pub fn from_cmdline(cmdline: &str) -> (Option<String>, Option<i64>) {
    let mut inst = None;
    let mut epoch = None;
    for w in cmdline.split_whitespace() {
        if let Some(v) = w.strip_prefix("agent_os.instance=") {
            inst = Some(v.to_string());
        } else if let Some(v) = w.strip_prefix("agent_os.epoch=") {
            epoch = v.parse().ok();
        }
    }
    (inst, epoch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmdline_parsing() {
        let (i, e) = from_cmdline(
            "console=hvc0 root=/dev/vda rw agent_os.instance=inst-abc agent_os.epoch=7 quiet",
        );
        assert_eq!(i.as_deref(), Some("inst-abc"));
        assert_eq!(e, Some(7));
        assert_eq!(from_cmdline("root=/dev/vda"), (None, None));
    }

    #[test]
    fn only_host_cid_allowed() {
        assert!(peer_allowed(2));
        for cid in [0, 1, 3, 1000, u32::MAX] {
            assert!(!peer_allowed(cid));
        }
    }

    #[tokio::test]
    async fn frames_roundtrip_and_reject_oversize() {
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        write_frame(&mut a, STDOUT, b"hello").await.unwrap();
        write_frame(&mut a, EXIT, &3i32.to_be_bytes())
            .await
            .unwrap();
        drop(a);
        assert_eq!(
            read_frame(&mut b).await.unwrap(),
            Some((STDOUT, b"hello".to_vec()))
        );
        assert_eq!(
            read_frame(&mut b).await.unwrap(),
            Some((EXIT, 3i32.to_be_bytes().to_vec()))
        );
        assert_eq!(read_frame(&mut b).await.unwrap(), None);

        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[STDOUT, 0xff, 0xff, 0xff, 0xff])
            .await
            .unwrap();
        assert!(read_frame(&mut b).await.is_err());
        assert!(
            write_frame(&mut tokio::io::sink(), STDIN, &vec![0; MAX_FRAME + 1])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn hardware_request_leaves_the_rest_for_the_kernel() {
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        a.write_all(b"{\"name\":\"disk\"}\nUSBIP").await.unwrap();
        assert_eq!(first_line(&mut b).await.unwrap(), b"{\"name\":\"disk\"}");
        let mut rest = [0u8; 5];
        b.read_exact(&mut rest).await.unwrap();
        assert_eq!(&rest, b"USBIP");

        a.write_all(b"half").await.unwrap();
        drop(a);
        assert!(first_line(&mut b).await.is_err());
    }

    #[test]
    fn waits_for_close_without_reading() {
        let (a, b) = Socket::pair(Domain::UNIX, Type::STREAM, None).unwrap();
        a.send(b"data").unwrap();
        let t = std::thread::spawn(move || {
            wait_closed(&b).unwrap();
            let mut buf = [std::mem::MaybeUninit::uninit(); 8];
            b.recv(&mut buf).unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!t.is_finished());
        drop(a);
        assert_eq!(t.join().unwrap(), 4);
    }

    async fn run_exec(argv: &[&str], stdin: &[u8]) -> (Vec<u8>, Vec<u8>, Option<i32>) {
        let (host, guest) = tokio::io::duplex(1 << 16);
        let vars = vec![("PATH".to_string(), "/usr/bin:/bin".to_string())];
        let srv = tokio::spawn(async move { serve_exec(guest, Path::new("/"), &vars).await });
        let (mut rd, mut wr) = tokio::io::split(host);
        let req = serde_json::to_string(&ExecRequest {
            argv: argv.iter().map(|s| s.to_string()).collect(),
        })
        .unwrap();
        wr.write_all(format!("{req}\n").as_bytes()).await.unwrap();
        if !stdin.is_empty() {
            write_frame(&mut wr, STDIN, stdin).await.unwrap();
        }
        write_frame(&mut wr, CLOSE_STDIN, &[]).await.unwrap();
        let (mut out, mut err, mut code) = (Vec::new(), Vec::new(), None);
        while let Some((k, d)) = read_frame(&mut rd).await.unwrap() {
            match k {
                STDOUT => out.extend(d),
                STDERR => err.extend(d),
                EXIT => code = Some(i32::from_be_bytes(d.try_into().unwrap())),
                _ => {}
            }
        }
        srv.await.unwrap().unwrap();
        (out, err, code)
    }

    #[tokio::test]
    async fn exec_relays_streams_and_exit_code() {
        let (out, _, code) = run_exec(&["/bin/cat"], b"abc").await;
        assert_eq!(out, b"abc");
        assert_eq!(code, Some(0));
        let (out, err, code) =
            run_exec(&["/bin/sh", "-c", "echo o; echo e >&2; exit 5"], b"").await;
        assert_eq!(out, b"o\n");
        assert_eq!(err, b"e\n");
        assert_eq!(code, Some(5));
        let (_, err, code) = run_exec(&["/nonexistent/prog"], b"").await;
        assert_eq!(code, Some(127));
        assert!(String::from_utf8_lossy(&err).contains("无法启动"));
    }

    #[tokio::test]
    async fn exec_killed_when_host_disconnects() {
        let (host, guest) = tokio::io::duplex(1 << 16);
        let srv = tokio::spawn(async move { serve_exec(guest, Path::new("/"), &[]).await });
        let (_rd, mut wr) = tokio::io::split(host);
        wr.write_all(b"{\"argv\":[\"/bin/sleep\",\"30\"]}\n")
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(wr);
        drop(_rd);
        tokio::time::timeout(std::time::Duration::from_secs(5), srv)
            .await
            .expect("断开后结束")
            .unwrap()
            .unwrap();
    }
}

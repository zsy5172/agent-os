//! USB/IP 数据阶段的报文，以及容器一侧的搬运（24，hardware.md 的“键盘和鼠标”）。
//!
//! 来自内核 `vhci-hcd` 的是 `CMD_SUBMIT` / `CMD_UNLINK`，来自对端的是 `RET_SUBMIT` /
//! `RET_UNLINK`。报文头 48 字节，大端。对端送来的一切都按不可信输入检查长度。

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const CMD_SUBMIT: u32 = 1;
pub const CMD_UNLINK: u32 = 2;
pub const RET_SUBMIT: u32 = 3;
pub const RET_UNLINK: u32 = 4;
pub const HEADER: usize = 48;
/// 单个传输的上限（自定）。超过时关闭这条流。
pub const MAX_TRANSFER: usize = 16 << 20;
/// 单个传输的等时包数上限。
pub const MAX_ISO_PACKETS: usize = 1024;
const ISO_DESC: usize = 16;
/// `RET_UNLINK`：请求已取消，不再答复。
const ECONNRESET: i32 = -104;
fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.to_string())
}

/// 等时包数：非等时传输为 0 或 `0xffffffff`。
fn iso_packets(n: u32) -> io::Result<usize> {
    if n == 0 || n == u32::MAX {
        return Ok(0);
    }
    let n = n as usize;
    if n > MAX_ISO_PACKETS {
        return Err(bad("等时包过多"));
    }
    Ok(n)
}

/// 一个完整的报文：48 字节头和随后的数据。
#[derive(Debug, Clone, PartialEq)]
pub struct Pdu {
    pub head: [u8; HEADER],
    pub body: Vec<u8>,
}

impl Pdu {
    pub fn command(&self) -> u32 {
        be32(&self.head, 0)
    }
    pub fn seqnum(&self) -> u32 {
        be32(&self.head, 4)
    }
    pub fn direction_in(&self) -> bool {
        be32(&self.head, 12) == 1
    }
    pub fn ep(&self) -> u32 {
        be32(&self.head, 16)
    }
    pub fn setup(&self) -> [u8; 8] {
        let mut s = [0u8; 8];
        s.copy_from_slice(&self.head[40..48]);
        s
    }
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = self.head.to_vec();
        v.extend_from_slice(&self.body);
        v
    }
}

async fn read_head<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<[u8; HEADER]>> {
    let mut head = [0u8; HEADER];
    match r.read_exact(&mut head[..1]).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    r.read_exact(&mut head[1..]).await?;
    Ok(Some(head))
}

async fn read_body<R: AsyncRead + Unpin>(r: &mut R, n: usize) -> io::Result<Vec<u8>> {
    let mut b = vec![0u8; n];
    r.read_exact(&mut b).await?;
    Ok(b)
}

/// 读一个来自对端的命令报文。
pub async fn read_cmd<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<Pdu>> {
    let Some(head) = read_head(r).await? else {
        return Ok(None);
    };
    let len = match be32(&head, 0) {
        CMD_SUBMIT => {
            let tlen = be32(&head, 24) as i32;
            if tlen < 0 || tlen as usize > MAX_TRANSFER {
                return Err(bad("传输长度无效"));
            }
            let out = be32(&head, 12) == 0;
            let iso = iso_packets(be32(&head, 32))?;
            (if out { tlen as usize } else { 0 }) + iso * ISO_DESC
        }
        CMD_UNLINK => 0,
        _ => return Err(bad("对端发来的报文类型不对")),
    };
    Ok(Some(Pdu {
        head,
        body: read_body(r, len).await?,
    }))
}

/// 读一个来自内核的答复报文。`dir_in` 按序号给出对应命令的方向。
pub async fn read_ret<R: AsyncRead + Unpin>(
    r: &mut R,
    dir_in: impl Fn(u32) -> bool,
) -> io::Result<Option<Pdu>> {
    let Some(head) = read_head(r).await? else {
        return Ok(None);
    };
    let len = match be32(&head, 0) {
        RET_SUBMIT => {
            let alen = be32(&head, 24) as i32;
            if alen < 0 || alen as usize > MAX_TRANSFER {
                return Err(bad("应答长度无效"));
            }
            let iso = iso_packets(be32(&head, 32))?;
            (if dir_in(be32(&head, 4)) {
                alen as usize
            } else {
                0
            }) + iso * ISO_DESC
        }
        RET_UNLINK => 0,
        _ => return Err(bad("内核发来的报文类型不对")),
    };
    Ok(Some(Pdu {
        head,
        body: read_body(r, len).await?,
    }))
}

/// 已转发、还没有答复的请求。
#[derive(Default)]
struct Track(Mutex<Tracked>);

#[derive(Default)]
struct Tracked {
    pending: HashMap<u32, Request>,
    /// 取消请求的序号 → 被取消的请求。取消成功时后者不再有答复。
    unlinks: HashMap<u32, u32>,
}

#[derive(Clone, Copy)]
struct Request {
    dir_in: bool,
    /// 端点 0 以外的 IN 请求，等时传输除外：答复里可能有按键。
    data: bool,
}

impl Track {
    fn st(&self) -> std::sync::MutexGuard<'_, Tracked> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, seq: u32) -> Option<Request> {
        self.st().pending.get(&seq).copied()
    }

    fn command(&self, cmd: &Pdu) {
        let mut st = self.st();
        if cmd.command() != CMD_SUBMIT {
            st.unlinks.insert(cmd.seqnum(), be32(&cmd.head, 20));
            return;
        }
        let dir_in = cmd.direction_in();
        let iso = !matches!(iso_packets(be32(&cmd.head, 32)), Ok(0));
        let data = dir_in && cmd.ep() != 0 && !iso;
        st.pending.insert(cmd.seqnum(), Request { dir_in, data });
    }

    fn reply(&self, ret: &Pdu) {
        let mut st = self.st();
        if ret.command() == RET_SUBMIT {
            st.pending.remove(&ret.seqnum());
        } else if let Some(seq) = st.unlinks.remove(&ret.seqnum())
            && be32(&ret.head, 20) as i32 == ECONNRESET
        {
            st.pending.remove(&seq);
        }
    }
}

/// 把设备的数据交给本机内核之前要做的事，会阻塞。
pub type Before = Arc<dyn Fn() -> io::Result<()> + Send + Sync>;

fn cancelled(unlink: u32) -> Pdu {
    let mut head = [0u8; HEADER];
    put32(&mut head, 0, RET_UNLINK);
    put32(&mut head, 4, unlink);
    put32(&mut head, 20, ECONNRESET as u32);
    Pdu { head, body: vec![] }
}

/// [`guarded`] 扣着的数据和内核要取消的请求。
#[derive(Default)]
struct Held {
    /// 数据还没有交给内核的请求。
    data: HashSet<u32>,
    /// 已转发的取消：要取消的请求 → 取消请求的序号。
    unlinks: HashMap<u32, u32>,
    /// 已经替对端答复的取消，对端的答复不再转交。
    answered: HashSet<u32>,
}

/// 容器一侧（B）的搬运：`peer` 是对端的流，`kernel` 接到本机的 `vhci-hcd`。设备从端点送来的
/// 每条数据交给内核之前先执行 `before`，失败时关闭这条流。
///
/// 让输入失效时内核可能在等控制传输的答复，或者取消正在等数据的请求，所以 `before` 执行期间
/// 它们照常进行。被取消的请求如果数据已经送到，由这里丢掉数据并答复取消成功：对端的
/// `usbip-host` 对已完成的请求不会及时答复。等时传输（声音、图像）直接转交。
pub async fn guarded<S, K>(peer: S, kernel: K, before: Before) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    K: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    use tokio::sync::mpsc::unbounded_channel;
    let (mut prd, mut pwr) = tokio::io::split(peer);
    let (mut krd, mut kwr) = tokio::io::split(kernel);
    let track = Track::default();
    let held = Mutex::new(Held::default());
    let held = || held.lock().unwrap_or_else(|e| e.into_inner());
    // 两个队列的长度都不超过内核发出的请求数。
    let (tx, mut rx) = unbounded_channel::<Pdu>();
    let (data_tx, mut data_rx) = unbounded_channel::<Pdu>();
    let up = async {
        while let Some(cmd) = read_cmd(&mut krd).await? {
            if cmd.command() == CMD_UNLINK {
                let target = be32(&cmd.head, 20);
                let mut h = held();
                if h.data.remove(&target) {
                    let _ = tx.send(cancelled(cmd.seqnum()));
                    continue;
                }
                h.unlinks.insert(target, cmd.seqnum());
            }
            track.command(&cmd);
            pwr.write_all(&cmd.to_bytes()).await?;
        }
        Ok::<_, io::Error>(())
    };
    let down = async {
        while let Some(ret) = read_ret(&mut prd, |s| track.get(s).is_some_and(|r| r.dir_in)).await?
        {
            let seq = ret.seqnum();
            if ret.command() == RET_UNLINK {
                track.reply(&ret);
                let mut h = held();
                h.unlinks.retain(|_, u| *u != seq);
                if !h.answered.remove(&seq) {
                    let _ = tx.send(ret);
                }
                continue;
            }
            // 只看本机发出的请求，不信对端的说法；也不能答复没有发出的请求。
            let req = track
                .get(seq)
                .ok_or_else(|| bad("对端答复了不存在的请求"))?;
            track.reply(&ret);
            if !req.data {
                let _ = tx.send(ret);
                continue;
            }
            let mut h = held();
            if let Some(unlink) = h.unlinks.remove(&seq) {
                h.answered.insert(unlink);
                let _ = tx.send(cancelled(unlink));
            } else {
                h.data.insert(seq);
                let _ = data_tx.send(ret);
            }
        }
        Ok::<_, io::Error>(())
    };
    let check = async {
        while let Some(ret) = data_rx.recv().await {
            let f = before.clone();
            tokio::task::spawn_blocking(move || f())
                .await
                .map_err(io::Error::other)??;
            let mut h = held();
            if h.data.remove(&ret.seqnum()) {
                let _ = tx.send(ret);
            }
        }
        Ok::<_, io::Error>(())
    };
    let writer = async {
        while let Some(p) = rx.recv().await {
            kwr.write_all(&p.to_bytes()).await?;
        }
        Ok::<_, io::Error>(())
    };
    tokio::select! {
        r = up => r,
        r = down => r,
        r = check => r,
        r = writer => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(seq: u32, dir_in: bool, ep: u32, tlen: u32, setup: [u8; 8], body: &[u8]) -> Pdu {
        let mut head = [0u8; HEADER];
        put32(&mut head, 0, CMD_SUBMIT);
        put32(&mut head, 4, seq);
        put32(&mut head, 8, 0x0001_0002);
        put32(&mut head, 12, dir_in as u32);
        put32(&mut head, 16, ep);
        put32(&mut head, 24, tlen);
        head[40..48].copy_from_slice(&setup);
        Pdu {
            head,
            body: body.to_vec(),
        }
    }

    fn ret_submit(cmd: &Pdu, status: i32, data: &[u8]) -> Pdu {
        let mut head = [0u8; HEADER];
        put32(&mut head, 0, RET_SUBMIT);
        put32(&mut head, 4, cmd.seqnum());
        put32(&mut head, 20, status as u32);
        put32(&mut head, 24, data.len() as u32);
        put32(&mut head, 32, u32::MAX);
        Pdu {
            head,
            body: data.to_vec(),
        }
    }

    #[tokio::test]
    async fn framing_rejects_oversize_and_wrong_types() {
        let mut big = cmd(1, false, 1, (MAX_TRANSFER + 1) as u32, [0; 8], &[]).to_bytes();
        big.truncate(HEADER);
        assert!(read_cmd(&mut &big[..]).await.is_err());
        let mut ret = [0u8; HEADER];
        put32(&mut ret, 0, RET_SUBMIT);
        assert!(read_cmd(&mut &ret[..]).await.is_err(), "对端不能发答复");
        let ok = cmd(7, false, 1, 3, [0; 8], b"abc").to_bytes();
        let p = read_cmd(&mut &ok[..]).await.unwrap().unwrap();
        assert_eq!(p.body, b"abc");
        assert!(read_cmd(&mut &[][..]).await.unwrap().is_none());
    }

    /// 设备的数据到内核之前先处理；等时数据、OUT 的答复不处理；处理失败和伪造的答复关闭流。
    #[tokio::test]
    async fn guarded_runs_before_device_data_reaches_the_kernel() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let calls = Arc::new(AtomicU32::new(0));
        let ok = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let start = || {
            let (mut kernel, k) = tokio::io::duplex(1 << 16);
            let (mut device, d) = tokio::io::duplex(1 << 16);
            let (c, o) = (calls.clone(), ok.clone());
            let run = tokio::spawn(guarded(
                d,
                k,
                Arc::new(move || {
                    c.fetch_add(1, Ordering::SeqCst);
                    if o.load(Ordering::SeqCst) {
                        Ok(())
                    } else {
                        Err(io::Error::other("不行"))
                    }
                }),
            ));
            // 内核发出请求，设备一侧收到同样的请求。
            let ask = async move |c: Pdu| {
                kernel.write_all(&c.to_bytes()).await.unwrap();
                assert_eq!(read_cmd(&mut device).await.unwrap().unwrap(), c);
                (kernel, device)
            };
            (run, ask)
        };
        let mut iso = ret_submit(&cmd(3, true, 2, 4, [0; 8], &[]), 0, b"abcd");
        put32(&mut iso.head, 32, 1);
        iso.body.extend([0; ISO_DESC]);
        let mut iso_cmd = cmd(3, true, 2, 4, [0; 8], &[0; ISO_DESC]);
        put32(&mut iso_cmd.head, 32, 1);
        let out = cmd(2, false, 1, 2, [0; 8], b"hi");
        let mut out_ret = ret_submit(&out, 0, &[]);
        put32(&mut out_ret.head, 24, 2);
        let key = cmd(1, true, 1, 8, [0; 8], &[]);
        let key_ret = ret_submit(&key, 0, &[2, 0, 0, 0, 0, 0, 0, 0]);
        // 谎称是等时传输也要处理。
        let mut lie = key_ret.clone();
        put32(&mut lie.head, 32, 1);
        lie.body.extend([0; ISO_DESC]);
        for (c, r, n) in [
            (&key, &key_ret, 1),
            (&out, &out_ret, 1),
            (&iso_cmd, &iso, 1),
            (&key, &lie, 2),
        ] {
            let (_run, ask) = start();
            let (mut kernel, mut device) = ask(c.clone()).await;
            device.write_all(&r.to_bytes()).await.unwrap();
            let mut got = vec![0; r.to_bytes().len()];
            kernel.read_exact(&mut got).await.unwrap();
            assert_eq!(got, r.to_bytes());
            assert_eq!(calls.load(Ordering::SeqCst), n);
        }
        // 答复没有发出的请求。
        let (run, ask) = start();
        let (_kernel, mut device) = ask(key.clone()).await;
        let forged = ret_submit(&cmd(9, true, 1, 8, [0; 8], &[]), 0, &[]);
        device.write_all(&forged.to_bytes()).await.unwrap();
        assert!(run.await.unwrap().is_err());
        // 不能让输入失效时，数据不交给内核。
        ok.store(false, Ordering::SeqCst);
        let (run, ask) = start();
        let (mut kernel, mut device) = ask(key.clone()).await;
        device.write_all(&key_ret.to_bytes()).await.unwrap();
        assert!(run.await.unwrap().is_err());
        assert_eq!(kernel.read(&mut [0; 8]).await.unwrap(), 0);
    }

    async fn put(w: &mut (impl AsyncWrite + Unpin), p: &Pdu) {
        w.write_all(&p.to_bytes()).await.unwrap();
    }

    /// 处理还没有结束时，控制传输的答复先交给内核。内核取消请求时，不论数据是已经送到还是
    /// 还在路上，都丢掉数据并马上答复，不等对端。
    #[tokio::test]
    async fn guarded_answers_cancellations_while_busy() {
        let data = |seq| cmd(seq, true, 1, 1, [0; 8], &[]);
        let ctrl = cmd(5, true, 0, 2, [0x80, 0, 0, 0, 0, 0, 2, 0], &[]);
        let ctrl_ret = ret_submit(&ctrl, 0, &[0, 0]);
        let mut unlink = cmd(6, false, 0, 0, [0; 8], &[]);
        put32(&mut unlink.head, 0, CMD_UNLINK);
        put32(&mut unlink.head, 20, 2);
        for on_the_way in [false, true] {
            let (free, wait) = std::sync::mpsc::channel::<()>();
            let wait = Mutex::new(wait);
            let (mut kernel, k) = tokio::io::duplex(1 << 16);
            let (mut device, d) = tokio::io::duplex(1 << 16);
            let run = tokio::spawn(guarded(
                d,
                k,
                Arc::new(move || {
                    let _ = wait.lock().unwrap().recv();
                    Ok(())
                }),
            ));
            for c in [&data(1), &data(2), &ctrl] {
                put(&mut kernel, c).await;
                read_cmd(&mut device).await.unwrap().unwrap();
            }
            // 请求 1 的数据一直在处理，请求 2 被取消。
            put(&mut device, &ret_submit(&data(1), 0, b"a")).await;
            if on_the_way {
                put(&mut kernel, &unlink).await;
                let c = read_cmd(&mut device).await.unwrap().unwrap();
                assert_eq!(c, unlink);
            }
            put(&mut device, &ret_submit(&data(2), 0, b"b")).await;
            put(&mut device, &ctrl_ret).await;
            let mut got = Vec::new();
            while got.len() < 2 {
                got.push(read_ret(&mut kernel, |_| true).await.unwrap().unwrap());
                if got.len() == 1 && !on_the_way {
                    put(&mut kernel, &unlink).await;
                }
            }
            assert!(
                got.contains(&ctrl_ret) && got.contains(&cancelled(6)),
                "{got:?}"
            );
            // 对端迟来的答复不再转交；处理结束后只有请求 1 的数据交给内核。
            if on_the_way {
                let mut done = cancelled(6);
                put32(&mut done.head, 20, 0);
                put(&mut device, &done).await;
            }
            free.send(()).unwrap();
            let first = read_ret(&mut kernel, |_| true).await.unwrap().unwrap();
            assert_eq!((first.seqnum(), first.body), (1, b"a".to_vec()));
            drop(free);
            drop(device);
            assert!(run.await.unwrap().is_ok());
            assert_eq!(kernel.read(&mut [0; 8]).await.unwrap(), 0);
        }
    }
}

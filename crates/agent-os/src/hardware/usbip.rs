//! USB/IP 数据阶段的解析与网卡接口过滤（24，hardware.md 的“网卡接口的过滤”）。
//!
//! A 在导出的套接字（内核的 `usbip-host`）和硬件流之间运行 [`proxy`]：来自对端的是
//! `CMD_SUBMIT` / `CMD_UNLINK`，来自内核的是 `RET_SUBMIT` / `RET_UNLINK`。报文头 48 字节，
//! 大端。实例里的内核可以被 root 替换，所以对端送来的一切都按不可信输入检查长度。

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
const EPIPE: i32 = -32;
/// `RET_UNLINK`：请求已取消，不再答复。
const ECONNRESET: i32 = -104;
/// 改写配置描述符时向设备至少要这么长。
const CONFIG_FETCH: u16 = 4096;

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

/// 一个 `RET_SUBMIT`：状态和数据。
pub fn ret_submit(cmd: &Pdu, status: i32, data: &[u8]) -> Pdu {
    let mut head = [0u8; HEADER];
    put32(&mut head, 0, RET_SUBMIT);
    put32(&mut head, 4, cmd.seqnum());
    put32(&mut head, 8, be32(&cmd.head, 8));
    put32(&mut head, 20, status as u32);
    put32(&mut head, 24, data.len() as u32);
    put32(&mut head, 32, u32::MAX);
    Pdu {
        head,
        body: data.to_vec(),
    }
}

// ---- 配置描述符 ----

/// 网卡类接口和它们的数据接口、端点（hardware.md 的“网卡接口的过滤”）。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Blocked {
    pub interfaces: HashSet<u8>,
    /// 端点地址（含方向位）。
    pub endpoints: HashSet<u8>,
}

/// 遍历描述符：返回 (起点, 长度, 类型)。长度不合法时停止。
fn descriptors(d: &[u8]) -> Vec<(usize, usize, u8)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 <= d.len() {
        let len = d[i] as usize;
        if len < 2 || i + len > d.len() {
            break;
        }
        out.push((i, len, d[i + 1]));
        i += len;
    }
    out
}

/// 从完整的配置描述符算出要删去的接口和端点。`known` 是另外要删的接口：宿主上已经由驱动
/// 建了网卡、但类别是厂商自定义的（例如 RTL8153）。
pub fn blocked_of(config: &[u8], known: &[u8]) -> Blocked {
    let descs = descriptors(config);
    let mut b = Blocked::default();
    let mut unions: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut current: Option<u8> = None;
    for &(at, len, kind) in &descs {
        let d = &config[at..at + len];
        match kind {
            4 if len >= 9 => {
                current = Some(d[2]);
                let (class, sub, proto) = (
                    format!("{:02x}", d[5]),
                    format!("{:02x}", d[6]),
                    format!("{:02x}", d[7]),
                );
                if super::is_net_class(&class, &sub, &proto) || known.contains(&d[2]) {
                    b.interfaces.insert(d[2]);
                }
            }
            // CDC 联合功能描述符：控制接口和从属的数据接口。
            0x24 if len >= 5 && d[2] == 0x06 => {
                unions.push((d[3], d[4..].to_vec()));
            }
            _ => {}
        }
    }
    let _ = current;
    for (ctrl, subs) in unions {
        if b.interfaces.contains(&ctrl) {
            b.interfaces.extend(subs);
        }
    }
    let mut cur: Option<u8> = None;
    for &(at, len, kind) in &descs {
        let d = &config[at..at + len];
        match kind {
            4 if len >= 9 => cur = Some(d[2]),
            5 if len >= 7 && cur.is_some_and(|i| b.interfaces.contains(&i)) => {
                b.endpoints.insert(d[2]);
            }
            _ => {}
        }
    }
    b
}

/// 删去被挡的接口（及其后的类描述符和端点）和只覆盖它们的接口关联描述符，
/// 改写 `wTotalLength` 和 `bNumInterfaces`。
pub fn rewrite_config(config: &[u8], b: &Blocked) -> Vec<u8> {
    if config.len() < 9 || config[1] != 2 || b.interfaces.is_empty() {
        return config.to_vec();
    }
    let descs = descriptors(config);
    let mut out = config[..9].to_vec();
    let mut skipping = false;
    let mut kept = HashSet::new();
    for &(at, len, kind) in descs.iter().skip(1) {
        let d = &config[at..at + len];
        match kind {
            4 if len >= 9 => {
                skipping = b.interfaces.contains(&d[2]);
                if !skipping {
                    kept.insert(d[2]);
                }
            }
            // 接口关联：覆盖的接口全部被挡时删去，并结束上一个接口的跳过。
            0x0b if len >= 8 => {
                skipping = false;
                let (first, count) = (d[2], d[3]);
                if (first..first.saturating_add(count)).all(|i| b.interfaces.contains(&i)) {
                    continue;
                }
            }
            _ => {}
        }
        if !skipping {
            out.extend_from_slice(d);
        }
    }
    let total = out.len() as u16;
    out[2..4].copy_from_slice(&total.to_le_bytes());
    out[4] = kept.len() as u8;
    out
}

// ---- 过滤状态 ----

/// 一个已转发的命令，等内核答复时怎么处理。
#[derive(Debug, Clone, Copy)]
enum Waiting {
    Plain,
    /// 改写配置描述符，值为原请求的长度。
    Config(u16),
    /// 选定配置，值为配置号。
    Select(u8),
}

#[derive(Default)]
struct State {
    /// 序号 → (是否 IN, 怎么处理答复)。
    pending: HashMap<u32, (bool, Waiting)>,
    /// 取消请求的序号 → 被取消的请求。取消成功时后者不再有答复。
    unlinks: HashMap<u32, u32>,
    /// 配置号 → 这套配置里要挡的接口和端点。一台设备可以有几套配置，对端读过的才在这里。
    configs: HashMap<u8, Blocked>,
    /// 设备当前的配置。对端没有选过时为空，这时只放行端点 0。
    active: Option<u8>,
    /// 已转发、还没有答复的选定配置。答复之前这些配置的限制都生效。
    selecting: Vec<u8>,
}

impl State {
    /// 当前要挡的内容。还没有选定配置时为空。
    fn blocked(&self) -> Option<impl Iterator<Item = &Blocked>> {
        let mut ids = self.selecting.clone();
        ids.extend(self.active);
        (!ids.is_empty()).then(|| ids.into_iter().filter_map(|c| self.configs.get(&c)))
    }
    fn endpoint_blocked(&self, addr: u8) -> bool {
        self.blocked()
            .is_none_or(|mut b| b.any(|b| b.endpoints.contains(&addr)))
    }
    fn interface_blocked(&self, n: u8) -> bool {
        self.blocked()
            .is_none_or(|mut b| b.any(|b| b.interfaces.contains(&n)))
    }
}

/// 对端命令的处理结果。
#[derive(Debug, PartialEq)]
pub enum Verdict {
    Forward(Pdu),
    Reply(Pdu),
}

/// 网卡接口的过滤器。`allow_net` 为真时只记方向，不改写、不拒绝。
#[derive(Clone)]
pub struct Filter {
    allow_net: bool,
    /// 宿主上由驱动建了网卡的接口：配置号和接口号。
    known: Arc<(u8, Vec<u8>)>,
    state: Arc<Mutex<State>>,
}

impl Filter {
    pub fn new(allow_net: bool) -> Self {
        Self::with_known(allow_net, None)
    }

    pub fn with_known(allow_net: bool, known: Option<(u8, Vec<u8>)>) -> Self {
        Self {
            allow_net,
            known: Arc::new(known.unwrap_or_default()),
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn direction_in(&self, seq: u32) -> bool {
        self.st().pending.get(&seq).is_some_and(|p| p.0)
    }

    /// 处理对端的命令。对端的内核可以被替换，不能假定它按正常顺序枚举。
    pub fn command(&self, mut cmd: Pdu) -> Verdict {
        let mut st = self.st();
        if cmd.command() != CMD_SUBMIT {
            st.unlinks.insert(cmd.seqnum(), be32(&cmd.head, 20));
            return Verdict::Forward(cmd);
        }
        let dir_in = cmd.direction_in();
        let mut waiting = Waiting::Plain;
        if !self.allow_net {
            let refuse = |cmd: &Pdu| Verdict::Reply(ret_submit(cmd, EPIPE, &[]));
            let ep = cmd.ep() as u8;
            let s = cmd.setup();
            if ep != 0 {
                if st.endpoint_blocked(ep | if dir_in { 0x80 } else { 0 }) {
                    return refuse(&cmd);
                }
            } else {
                let index = s[4];
                match s[0] & 0x1f {
                    1 if st.interface_blocked(index) => return refuse(&cmd),
                    2 if index & 0x0f != 0 && st.endpoint_blocked(index) => return refuse(&cmd),
                    _ => {}
                }
                if s[0] == 0x80 && s[1] == 6 && s[3] == 2 {
                    // GET_DESCRIPTOR(CONFIGURATION)：向设备要完整的描述符，应答时改写。
                    let want = u16::from_le_bytes([s[6], s[7]]);
                    let fetch = want.max(CONFIG_FETCH);
                    cmd.head[46..48].copy_from_slice(&fetch.to_le_bytes());
                    put32(&mut cmd.head, 24, fetch as u32);
                    waiting = Waiting::Config(want);
                } else if s[0] == 0 && s[1] == 9 {
                    // SET_CONFIGURATION：只能选读过描述符的配置，否则不知道要挡什么。
                    let value = s[2];
                    if value != 0 && !st.configs.contains_key(&value) {
                        return refuse(&cmd);
                    }
                    st.selecting.push(value);
                    waiting = Waiting::Select(value);
                }
            }
        }
        st.pending.insert(cmd.seqnum(), (dir_in, waiting));
        Verdict::Forward(cmd)
    }

    /// 处理内核的答复：配置描述符按挡住的接口改写，再截到原请求的长度。
    pub fn reply(&self, mut ret: Pdu) -> Pdu {
        let mut st = self.st();
        let status = be32(&ret.head, 20) as i32;
        if ret.command() != RET_SUBMIT {
            if let Some(seq) = st.unlinks.remove(&ret.seqnum())
                && status == ECONNRESET
            {
                st.pending.remove(&seq);
            }
            return ret;
        }
        let Some((_, waiting)) = st.pending.remove(&ret.seqnum()) else {
            return ret;
        };
        match waiting {
            Waiting::Config(want) if status == 0 && ret.body.len() >= 9 => {
                let value = ret.body[5];
                let known: &[u8] = if self.known.0 == value {
                    &self.known.1
                } else {
                    &[]
                };
                let blocked = blocked_of(&ret.body, known);
                let mut out = rewrite_config(&ret.body, &blocked);
                st.configs.insert(value, blocked);
                out.truncate(want as usize);
                put32(&mut ret.head, 24, out.len() as u32);
                ret.body = out;
            }
            Waiting::Select(value) => {
                if let Some(i) = st.selecting.iter().position(|v| *v == value) {
                    st.selecting.remove(i);
                }
                if status == 0 {
                    st.active = (value != 0).then_some(value);
                }
            }
            _ => {}
        }
        ret
    }
}

/// A 的过滤代理：在内核的套接字和对端的流之间搬运报文，直到任一端关闭。
pub async fn proxy<K, S>(kernel: K, peer: S, filter: Filter) -> io::Result<()>
where
    K: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut krd, mut kwr) = tokio::io::split(kernel);
    let (mut prd, mut pwr) = tokio::io::split(peer);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Pdu>(32);
    let f = filter.clone();
    let tx2 = tx.clone();
    let up = async move {
        while let Some(cmd) = read_cmd(&mut prd).await? {
            match f.command(cmd) {
                Verdict::Forward(p) => kwr.write_all(&p.to_bytes()).await?,
                Verdict::Reply(p) => {
                    if tx2.send(p).await.is_err() {
                        break;
                    }
                }
            }
        }
        Ok::<_, io::Error>(())
    };
    let f = filter.clone();
    let down = async move {
        while let Some(ret) = read_ret(&mut krd, |s| f.direction_in(s)).await? {
            if tx.send(f.reply(ret)).await.is_err() {
                break;
            }
        }
        Ok::<_, io::Error>(())
    };
    let writer = async move {
        while let Some(p) = rx.recv().await {
            pwr.write_all(&p.to_bytes()).await?;
        }
        Ok::<_, io::Error>(())
    };
    tokio::select! {
        r = up => r,
        r = down => r,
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

    /// 一个复合设备：接口 0 为 ACM 串口（控制 + 数据接口 1），接口 2 为 ECM 网卡（数据接口 3），
    /// 网卡前有接口关联描述符。
    fn composite() -> Vec<u8> {
        let mut d = vec![9, 2, 0, 0, 4, 1, 0, 0x80, 50];
        // ACM 控制接口 0 + 联合描述符（0 → 1）+ 端点 0x81
        d.extend([9, 4, 0, 0, 1, 0x02, 0x02, 0x01, 0]);
        d.extend([5, 0x24, 0x06, 0, 1]);
        d.extend([7, 5, 0x81, 3, 16, 0, 10]);
        // ACM 数据接口 1：端点 0x82、0x02
        d.extend([9, 4, 1, 0, 2, 0x0a, 0, 0, 0]);
        d.extend([7, 5, 0x82, 2, 64, 0, 0]);
        d.extend([7, 5, 0x02, 2, 64, 0, 0]);
        // 接口关联：接口 2–3
        d.extend([8, 0x0b, 2, 2, 0x02, 0x06, 0, 0]);
        // ECM 控制接口 2 + 联合描述符（2 → 3）+ 端点 0x83
        d.extend([9, 4, 2, 0, 1, 0x02, 0x06, 0x00, 0]);
        d.extend([5, 0x24, 0x06, 2, 3]);
        d.extend([7, 5, 0x83, 3, 16, 0, 10]);
        // ECM 数据接口 3：两个备用设置，端点 0x84、0x04
        d.extend([9, 4, 3, 0, 0, 0x0a, 0, 0, 0]);
        d.extend([9, 4, 3, 1, 2, 0x0a, 0, 0, 0]);
        d.extend([7, 5, 0x84, 2, 64, 0, 0]);
        d.extend([7, 5, 0x04, 2, 64, 0, 0]);
        let total = d.len() as u16;
        d[2..4].copy_from_slice(&total.to_le_bytes());
        d
    }

    #[test]
    fn blocks_net_interfaces_and_their_data_interfaces() {
        let c = composite();
        let b = blocked_of(&c, &[]);
        assert_eq!(b.interfaces, HashSet::from([2, 3]));
        assert_eq!(b.endpoints, HashSet::from([0x83, 0x84, 0x04]));
        let r = rewrite_config(&c, &b);
        assert_eq!(r[4], 2, "剩两个接口");
        assert_eq!(u16::from_le_bytes([r[2], r[3]]) as usize, r.len());
        let after = blocked_of(&r, &[]);
        assert!(after.interfaces.is_empty(), "改写后不再有网卡接口");
        assert!(
            !descriptors(&r).iter().any(|&(_, _, k)| k == 0x0b),
            "接口关联删去"
        );
        assert_eq!(
            descriptors(&r).iter().filter(|&&(_, _, k)| k == 5).count(),
            3
        );
    }

    #[test]
    fn filter_rewrites_config_and_rejects_blocked_requests() {
        let f = Filter::new(false);
        // 主机先要 9 字节的配置描述符：改为要完整的，应答截回 9 字节。
        let get = cmd(1, true, 0, 9, [0x80, 6, 0, 2, 0, 0, 9, 0], &[]);
        let Verdict::Forward(p) = f.command(get) else {
            panic!()
        };
        assert_eq!(be32(&p.head, 24), CONFIG_FETCH as u32);
        assert_eq!(&p.head[46..48], &CONFIG_FETCH.to_le_bytes());
        let full = composite();
        let mut ret = ret_submit(&p, 0, &full);
        ret.head[8..12].copy_from_slice(&p.head[8..12]);
        let out = f.reply(ret);
        assert_eq!(out.body.len(), 9);
        assert_eq!(out.body[4], 2);
        assert_eq!(be32(&out.head, 24), 9);
        // 选定配置之前只放行端点 0。
        let early = cmd(20, true, 2, 64, [0; 8], &[]);
        assert!(matches!(f.command(early), Verdict::Reply(_)));
        select(&f, 21, 1);
        // 发往网卡端点和接口的请求由过滤器答复 -EPIPE。
        let bulk = cmd(2, true, 4, 64, [0; 8], &[]);
        let Verdict::Reply(r) = f.command(bulk) else {
            panic!()
        };
        assert_eq!(be32(&r.head, 20) as i32, EPIPE);
        assert_eq!(r.seqnum(), 2);
        let set_alt = cmd(3, false, 0, 0, [0x01, 11, 1, 0, 3, 0, 0, 0], &[]);
        assert!(matches!(f.command(set_alt), Verdict::Reply(_)));
        // 串口的端点照常转发。
        let serial = cmd(4, true, 2, 64, [0; 8], &[]);
        assert!(matches!(f.command(serial), Verdict::Forward(_)));
        assert!(f.direction_in(4));
        // 允许网卡时不改写、不拒绝。
        let open = Filter::new(true);
        assert!(matches!(
            open.command(cmd(5, true, 4, 64, [0; 8], &[])),
            Verdict::Forward(_)
        ));
    }

    /// 读一套配置的描述符，返回改写后的内容。
    fn fetch(f: &Filter, seq: u32, index: u8, full: &[u8]) -> Vec<u8> {
        let get = cmd(seq, true, 0, 4096, [0x80, 6, index, 2, 0, 0, 0, 16], &[]);
        let Verdict::Forward(p) = f.command(get) else {
            panic!()
        };
        f.reply(ret_submit(&p, 0, full)).body
    }

    /// 选定配置并收到成功的答复。
    fn select(f: &Filter, seq: u32, value: u8) {
        let set = cmd(seq, false, 0, 0, [0, 9, value, 0, 0, 0, 0, 0], &[]);
        let Verdict::Forward(p) = f.command(set) else {
            panic!("配置 {value} 被拒")
        };
        f.reply(ret_submit(&p, 0, &[]));
    }

    /// 只有一个厂商类接口、一对批量端点的配置。
    fn vendor(value: u8) -> Vec<u8> {
        let mut d = vec![9, 2, 0, 0, 1, value, 0, 0x80, 50];
        d.extend([9, 4, 0, 0, 2, 0xff, 0xff, 0, 0]);
        d.extend([7, 5, 0x81, 2, 64, 0, 0]);
        d.extend([7, 5, 0x02, 2, 64, 0, 0]);
        let total = d.len() as u16;
        d[2..4].copy_from_slice(&total.to_le_bytes());
        d
    }

    /// 两套配置的网卡：每套各算各的，换读取的顺序绕不过去。
    #[test]
    fn filter_tracks_each_configuration() {
        let mut ecm = composite();
        ecm[5] = 2;
        let f = Filter::new(false);
        let refused = |c: Pdu| matches!(f.command(c), Verdict::Reply(_));
        // 没有读过描述符的配置不能选。
        assert!(refused(cmd(1, false, 0, 0, [0, 9, 2, 0, 0, 0, 0, 0], &[])));
        fetch(&f, 2, 1, &ecm);
        assert_eq!(fetch(&f, 3, 0, &vendor(1)), vendor(1));
        // 后读的配置没有网卡，选了带网卡的那套仍然要挡。
        select(&f, 4, 2);
        assert!(refused(cmd(5, true, 4, 64, [0; 8], &[])));
        assert!(!refused(cmd(6, true, 2, 64, [0; 8], &[])));
        // 换配置的请求还没有答复时，新旧两套都要挡。
        select(&f, 7, 1);
        assert!(!refused(cmd(8, true, 1, 64, [0; 8], &[])));
        assert!(!refused(cmd(9, false, 0, 0, [0, 9, 2, 0, 0, 0, 0, 0], &[])));
        assert!(refused(cmd(10, true, 4, 64, [0; 8], &[])));
    }

    /// 类别是厂商自定义、宿主上由驱动建了网卡的接口也要挡，只对那一套配置。
    #[test]
    fn filter_blocks_interfaces_known_to_be_nics() {
        let f = Filter::with_known(false, Some((1, vec![0])));
        let out = fetch(&f, 1, 0, &vendor(1));
        assert_eq!((out.len(), out[4]), (9, 0), "接口已删去");
        select(&f, 2, 1);
        let bulk = cmd(3, true, 1, 64, [0; 8], &[]);
        assert!(matches!(f.command(bulk), Verdict::Reply(_)));
        let other = Filter::with_known(false, Some((2, vec![0])));
        assert_eq!(fetch(&other, 1, 0, &vendor(1)), vendor(1));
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

    #[tokio::test]
    async fn proxy_forwards_and_answers() {
        let (k_ours, mut k_kernel) = tokio::io::duplex(1 << 16);
        let (p_ours, mut p_peer) = tokio::io::duplex(1 << 16);
        let f = Filter::new(false);
        fetch(&f, 1, 0, &vendor(1));
        select(&f, 2, 1);
        let task = tokio::spawn(proxy(k_ours, p_ours, f));
        // 对端发一个普通 OUT 传输，内核收到原样的报文。
        let out = cmd(10, false, 2, 3, [0; 8], b"xyz");
        p_peer.write_all(&out.to_bytes()).await.unwrap();
        let got = read_cmd(&mut k_kernel).await.unwrap().unwrap();
        assert_eq!(got, out);
        // 内核答复，对端收到。
        let r = ret_submit(&out, 0, &[]);
        k_kernel.write_all(&r.to_bytes()).await.unwrap();
        let back = read_ret(&mut p_peer, |_| false).await.unwrap().unwrap();
        assert_eq!(back.seqnum(), 10);
        // 对端发送格式不对的报文时代理结束。
        p_peer.write_all(&[0u8; HEADER]).await.unwrap();
        assert!(task.await.unwrap().is_err());
    }
}

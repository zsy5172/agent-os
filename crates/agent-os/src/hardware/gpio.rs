//! GPIO 字符设备的 v2 接口（24 第 3 批，hardware.md 的“GPIO：CP2112”）和 A 一侧占着的引脚。
//!
//! 引脚在节点程序本次运行期间一直占着，断开后按宽限时间置为安全值；每个引脚在内存中
//! 保留最近 1000 条写操作。

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

const MAX_NAME: usize = 32;
const LINES_MAX: usize = 64;
const ATTRS_MAX: usize = 10;

pub const FLAG_USED: u64 = 1 << 0;
pub const FLAG_ACTIVE_LOW: u64 = 1 << 1;
pub const FLAG_INPUT: u64 = 1 << 2;
pub const FLAG_OUTPUT: u64 = 1 << 3;
pub const FLAG_EDGE_RISING: u64 = 1 << 4;
pub const FLAG_EDGE_FALLING: u64 = 1 << 5;
pub const FLAG_BIAS_PULL_UP: u64 = 1 << 8;
pub const FLAG_BIAS_PULL_DOWN: u64 = 1 << 9;
pub const FLAG_BIAS_DISABLED: u64 = 1 << 10;
const ATTR_OUTPUT_VALUES: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Attr {
    id: u32,
    padding: u32,
    value: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ConfigAttr {
    attr: Attr,
    mask: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LineConfig {
    flags: u64,
    num_attrs: u32,
    padding: [u32; 5],
    attrs: [ConfigAttr; ATTRS_MAX],
}

#[repr(C)]
struct LineRequest {
    offsets: [u32; LINES_MAX],
    consumer: [u8; MAX_NAME],
    config: LineConfig,
    num_lines: u32,
    event_buffer_size: u32,
    padding: [u32; 5],
    fd: i32,
}

#[repr(C)]
struct ChipInfo {
    name: [u8; MAX_NAME],
    label: [u8; MAX_NAME],
    lines: u32,
}

#[repr(C)]
#[derive(Default)]
struct LineInfo {
    name: [u8; MAX_NAME],
    consumer: [u8; MAX_NAME],
    offset: u32,
    num_attrs: u32,
    flags: u64,
    attrs: [Attr; ATTRS_MAX],
    padding: [u32; 4],
}

#[repr(C)]
struct LineValues {
    bits: u64,
    mask: u64,
}

#[repr(C)]
struct LineEvent {
    timestamp_ns: u64,
    id: u32,
    offset: u32,
    seqno: u32,
    line_seqno: u32,
    padding: [u32; 6],
}

const fn iowr(nr: u64, size: usize) -> u64 {
    (3 << 30) | ((size as u64) << 16) | (0xB4 << 8) | nr
}

const GET_LINEINFO: u64 = iowr(0x05, size_of::<LineInfo>());
const GET_LINE: u64 = iowr(0x07, size_of::<LineRequest>());
const GET_VALUES: u64 = iowr(0x0E, size_of::<LineValues>());
const SET_VALUES: u64 = iowr(0x0F, size_of::<LineValues>());

const GET_CHIPINFO: u64 = (2 << 30) | ((size_of::<ChipInfo>() as u64) << 16) | (0xB4 << 8) | 1;

const _: () = assert!(size_of::<ChipInfo>() == 68);
const _: () = assert!(size_of::<LineRequest>() == 592);
const _: () = assert!(size_of::<LineInfo>() == 256);

enum Request<'a> {
    ChipInfo(&'a mut ChipInfo),
    LineInfo(&'a mut LineInfo),
    Line(&'a mut LineRequest),
    Get(&'a mut LineValues),
    Set(&'a mut LineValues),
}

fn ioctl(fd: &impl AsRawFd, req: Request<'_>) -> io::Result<()> {
    let fd = fd.as_raw_fd();
    // SAFETY: 每个请求号与对应的 repr(C) 整数结构绑定，调用期间有独占的可写引用。
    let r = unsafe {
        match req {
            Request::ChipInfo(info) => libc::ioctl(fd, GET_CHIPINFO as _, info),
            Request::LineInfo(info) => libc::ioctl(fd, GET_LINEINFO as _, info),
            Request::Line(line) => libc::ioctl(fd, GET_LINE as _, line),
            Request::Get(values) => libc::ioctl(fd, GET_VALUES as _, values),
            Request::Set(values) => libc::ioctl(fd, SET_VALUES as _, values),
        }
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn open_chip(chip: &str) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(chip)
}

/// 控制器的名称和引脚数。
pub fn chip_info(chip: &str) -> io::Result<(String, u32)> {
    let f = open_chip(chip)?;
    let mut info = ChipInfo {
        name: [0; MAX_NAME],
        label: [0; MAX_NAME],
        lines: 0,
    };
    ioctl(&f, Request::ChipInfo(&mut info))?;
    let text = |b: &[u8]| {
        String::from_utf8_lossy(b.split(|c| *c == 0).next().unwrap_or_default())
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
    };
    let label = text(&info.label);
    let label = if label.is_empty() {
        text(&info.name)
    } else {
        label
    };
    Ok((label, info.lines))
}

/// 引脚是否被内核或其他程序占用（`USED`）。
pub fn line_used(chip: &str, line: u32) -> io::Result<bool> {
    let f = open_chip(chip)?;
    let mut info = LineInfo {
        offset: line,
        ..LineInfo::default()
    };
    ioctl(&f, Request::LineInfo(&mut info))?;
    Ok(info.flags & FLAG_USED != 0)
}

/// 启用参数（hardware.md 的“添加 GPIO 引脚和 I²C 地址”）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Params {
    pub direction: Direction,
    #[serde(default)]
    pub active_low: bool,
    #[serde(default)]
    pub bias: Bias,
    #[serde(default)]
    pub safe: u8,
    #[serde(default = "default_grace")]
    pub grace_secs: u64,
}

fn default_grace() -> u64 {
    10
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    In,
    Out,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Bias {
    #[default]
    AsIs,
    PullUp,
    PullDown,
    Disabled,
}

impl Params {
    fn flags(&self) -> u64 {
        let mut f = match self.direction {
            Direction::In => FLAG_INPUT | FLAG_EDGE_RISING | FLAG_EDGE_FALLING,
            Direction::Out => FLAG_OUTPUT,
        };
        if self.active_low {
            f |= FLAG_ACTIVE_LOW;
        }
        f |= match self.bias {
            Bias::AsIs => 0,
            Bias::PullUp => FLAG_BIAS_PULL_UP,
            Bias::PullDown => FLAG_BIAS_PULL_DOWN,
            Bias::Disabled => FLAG_BIAS_DISABLED,
        };
        f
    }
}

/// 一条边沿事件：电平变成了 `value`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edge {
    pub value: u8,
}

/// 真实引脚或测试用的模拟引脚。
pub trait Line: Send + Sync {
    fn get(&self) -> io::Result<u8>;
    fn set(&self, v: u8) -> io::Result<()>;
    /// 等下一条边沿，最多 `wait`；超时返回 `None`。
    fn next_edge(&self, wait: Duration) -> io::Result<Option<Edge>>;
}

/// 用 v2 接口申请的真实引脚。
pub struct SysLine {
    fd: OwnedFd,
}

impl SysLine {
    pub fn request(chip: &str, line: u32, p: &Params) -> io::Result<Self> {
        let f = open_chip(chip)?;
        let mut req = LineRequest {
            offsets: [0; LINES_MAX],
            consumer: [0; MAX_NAME],
            config: LineConfig {
                flags: p.flags(),
                ..LineConfig::default()
            },
            num_lines: 1,
            event_buffer_size: 0,
            padding: [0; 5],
            fd: 0,
        };
        req.offsets[0] = line;
        let consumer = b"agent-os";
        req.consumer[..consumer.len()].copy_from_slice(consumer);
        if p.direction == Direction::Out {
            req.config.num_attrs = 1;
            req.config.attrs[0] = ConfigAttr {
                attr: Attr {
                    id: ATTR_OUTPUT_VALUES,
                    padding: 0,
                    value: u64::from(p.safe & 1),
                },
                mask: 1,
            };
        }
        ioctl(&f, Request::Line(&mut req))?;
        if req.fd < 0 {
            return Err(io::Error::other("内核没有给出引脚的文件描述符"));
        }
        // SAFETY: GET_LINE 成功返回的非负描述符是新申请的引脚，所有权只转移一次。
        let fd = unsafe { OwnedFd::from_raw_fd(req.fd) };
        Ok(Self { fd })
    }
}

impl Line for SysLine {
    fn get(&self) -> io::Result<u8> {
        let mut v = LineValues { bits: 0, mask: 1 };
        ioctl(&self.fd, Request::Get(&mut v))?;
        Ok((v.bits & 1) as u8)
    }

    fn set(&self, val: u8) -> io::Result<()> {
        let mut v = LineValues {
            bits: u64::from(val & 1),
            mask: 1,
        };
        ioctl(&self.fd, Request::Set(&mut v))
    }

    fn next_edge(&self, wait: Duration) -> io::Result<Option<Edge>> {
        if !super::wait_readable(&self.fd, wait)? {
            return Ok(None);
        }
        let mut buf = [0u8; size_of::<LineEvent>()];
        let mut f = File::from(self.fd.try_clone()?);
        f.read_exact(&mut buf)?;
        let id = u32::from_ne_bytes([buf[8], buf[9], buf[10], buf[11]]);
        Ok(Some(Edge {
            value: u8::from(id == 1),
        }))
    }
}

/// 最近操作的一条记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Op {
    /// 毫秒时间戳。
    pub at: i64,
    /// `set`、`direction`、`safe`。
    pub op: String,
    pub value: u8,
}

pub const ACTIVITY: usize = 1000;

/// A 占着的一个引脚。
pub struct Hold {
    pub params: Params,
    pub line: Arc<dyn Line>,
    connection: Mutex<Connection>,
    ops: Mutex<VecDeque<Op>>,
}

#[derive(Default)]
struct Connection {
    /// 接通、收回和超时动作都在这把锁内核对代次并操作引脚。
    generation: u64,
    connected: bool,
    subscriber: Option<EdgeSink>,
}

/// 边沿的接收者。
pub type EdgeSink = Arc<dyn Fn(Edge) + Send + Sync>;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl Hold {
    pub fn new(params: Params, line: Arc<dyn Line>) -> Self {
        Self {
            params,
            line,
            connection: Mutex::default(),
            ops: Mutex::new(VecDeque::new()),
        }
    }

    /// 输入引脚的边沿线程：持有弱引用，引脚放掉后自行退出。
    fn watch(self: &Arc<Self>) {
        if self.params.direction != Direction::In {
            return;
        }
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            loop {
                let Some(h) = weak.upgrade() else {
                    return;
                };
                let line = h.line.clone();
                drop(h);
                match line.next_edge(Duration::from_millis(500)) {
                    Ok(Some(e)) => {
                        let Some(h) = weak.upgrade() else {
                            return;
                        };
                        if let Some(f) = h.sink() {
                            f(e);
                        }
                    }
                    Ok(None) => {}
                    Err(_) => std::thread::sleep(Duration::from_millis(500)),
                }
            }
        });
    }

    fn connection(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.connection.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn sink(&self) -> Option<EdgeSink> {
        self.connection().subscriber.clone()
    }

    pub fn connected(&self) -> bool {
        self.connection().connected
    }

    pub(super) fn while_connected<T>(&self, generation: u64, f: impl FnOnce() -> T) -> Option<T> {
        let c = self.connection();
        (c.connected && c.generation == generation).then(f)
    }

    pub fn record(&self, op: &str, value: u8) {
        let mut g = self.ops.lock().unwrap_or_else(|e| e.into_inner());
        if g.len() >= ACTIVITY {
            g.pop_front();
        }
        g.push_back(Op {
            at: now_ms(),
            op: op.into(),
            value,
        });
    }

    pub fn ops(&self) -> Vec<Op> {
        self.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// 写输出值并记下。
    pub fn set(&self, v: u8) -> io::Result<()> {
        self.line.set(v & 1)?;
        self.record("set", v & 1);
        Ok(())
    }

    /// 输出置为安全值（输入引脚什么也不做）。
    pub fn make_safe(&self) {
        if self.params.direction != Direction::Out {
            return;
        }
        let s = self.params.safe & 1;
        if self.line.set(s).is_ok() {
            self.record("safe", s);
        }
    }

    /// 接通：替换旧连接并取消其尚未到期的宽限计时。
    pub fn connect(&self, subscriber: Option<EdgeSink>) -> u64 {
        let mut c = self.connection();
        c.generation += 1;
        c.connected = true;
        c.subscriber = subscriber;
        c.generation
    }

    /// 旧流可能在新流接通后才退出，只允许它断开自己的连接。
    pub fn disconnect(self: &Arc<Self>, generation: u64) {
        let mut c = self.connection();
        if c.generation != generation || !c.connected {
            return;
        }
        c.connected = false;
        c.subscriber = None;
        if self.params.direction == Direction::In {
            return;
        }
        if self.params.grace_secs == 0 {
            self.make_safe();
            return;
        }
        let me = Arc::downgrade(self);
        let wait = Duration::from_secs(self.params.grace_secs);
        std::thread::spawn(move || {
            std::thread::sleep(wait);
            if let Some(me) = me.upgrade() {
                let c = me.connection();
                if c.generation == generation && !c.connected {
                    me.make_safe();
                }
            }
        });
    }

    /// 收回或关闭节点：立即置安全值，让尚未结束的流和宽限计时同时失效。
    pub fn revoke(&self) {
        let mut c = self.connection();
        c.generation += 1;
        c.connected = false;
        c.subscriber = None;
        self.make_safe();
    }
}

/// 节点程序里占着的引脚，按硬件 ID 记。
fn holds() -> &'static Mutex<HashMap<String, Arc<Hold>>> {
    static H: OnceLock<Mutex<HashMap<String, Arc<Hold>>>> = OnceLock::new();
    H.get_or_init(Default::default)
}

/// 取得引脚：已占着且参数相同时沿用（保持输出），否则重新申请。
pub fn hold(
    key: &str,
    params: &Params,
    open: impl Fn() -> io::Result<Arc<dyn Line>>,
) -> io::Result<Arc<Hold>> {
    let mut g = holds().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = g.get(key)
        && h.params == *params
    {
        return Ok(h.clone());
    }
    // 参数变了：先放掉旧的申请再重新申请（旧的边沿线程最多 0.5 秒后放开引脚）。
    g.remove(key);
    drop(g);
    let mut tries = 0;
    let line = loop {
        match open() {
            Ok(l) => break l,
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) && tries < 4 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(300));
            }
            Err(e) => return Err(e),
        }
    };
    let h = Arc::new(Hold::new(params.clone(), line));
    h.watch();
    holds()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.to_string(), h.clone());
    Ok(h)
}

/// 节点服务正常退出：全部输出置为安全值。
pub fn make_all_safe() {
    let all: Vec<Arc<Hold>> = holds()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .cloned()
        .collect();
    for h in all {
        h.revoke();
    }
}

/// 启用前看引脚是否被内核或别的程序占着。停用后本程序仍占着引脚（保持安全值），这不算占用：
/// 重新接通时按新参数再申请。
pub fn taken(key: &str, used: impl FnOnce() -> io::Result<bool>) -> bool {
    find(key).is_none() && used().unwrap_or(false)
}

pub fn find(key: &str) -> Option<Arc<Hold>> {
    holds()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
        .cloned()
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// 测试用的引脚：记下写入，边沿由测试送入。
    #[derive(Default)]
    pub struct FakeLine {
        pub value: Mutex<u8>,
        pub writes: Mutex<Vec<u8>>,
        edges: Mutex<VecDeque<Edge>>,
        cv: std::sync::Condvar,
        pub closed: AtomicBool,
    }

    impl FakeLine {
        pub fn push_edge(&self, value: u8) {
            *self.value.lock().unwrap() = value;
            self.edges.lock().unwrap().push_back(Edge { value });
            self.cv.notify_all();
        }
        pub fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
            self.cv.notify_all();
        }
    }

    impl Line for FakeLine {
        fn get(&self) -> io::Result<u8> {
            Ok(*self.value.lock().unwrap())
        }
        fn set(&self, v: u8) -> io::Result<()> {
            *self.value.lock().unwrap() = v;
            self.writes.lock().unwrap().push(v);
            Ok(())
        }
        fn next_edge(&self, wait: Duration) -> io::Result<Option<Edge>> {
            let g = self.edges.lock().unwrap();
            let (mut g, _) = self
                .cv
                .wait_timeout_while(g, wait, |q| {
                    q.is_empty() && !self.closed.load(Ordering::SeqCst)
                })
                .unwrap();
            if self.closed.load(Ordering::SeqCst) {
                return Err(io::Error::other("closed"));
            }
            Ok(g.pop_front())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeLine;
    use super::*;

    fn out_params(grace: u64) -> Params {
        Params {
            direction: Direction::Out,
            active_low: false,
            bias: Bias::AsIs,
            safe: 0,
            grace_secs: grace,
        }
    }

    #[test]
    fn layout_and_flags() {
        assert_eq!(GET_LINE, 0xC250_B407);
        assert_eq!(GET_LINEINFO, 0xC100_B405);
        let p = Params {
            direction: Direction::In,
            active_low: true,
            bias: Bias::PullUp,
            safe: 0,
            grace_secs: 10,
        };
        assert_eq!(
            p.flags(),
            FLAG_INPUT | FLAG_EDGE_RISING | FLAG_EDGE_FALLING | FLAG_ACTIVE_LOW | FLAG_BIAS_PULL_UP
        );
        let v: Params = serde_json::from_value(serde_json::json!({"direction": "out"})).unwrap();
        assert_eq!(v, out_params(10));
    }

    #[test]
    fn safe_value_now_and_after_grace() {
        let line = Arc::new(FakeLine::default());
        let h = Arc::new(Hold::new(out_params(0), line.clone()));
        let g = h.connect(None);
        h.set(1).unwrap();
        h.disconnect(g);
        assert_eq!(*line.value.lock().unwrap(), 0);
        let ops = h.ops();
        assert_eq!(ops.last().unwrap().op, "safe");

        // 宽限时间内重新接通则保持原值。
        let line = Arc::new(FakeLine::default());
        let h = Arc::new(Hold::new(out_params(1), line.clone()));
        let g = h.connect(None);
        h.set(1).unwrap();
        h.disconnect(g);
        h.connect(None);
        std::thread::sleep(Duration::from_millis(1300));
        assert_eq!(*line.value.lock().unwrap(), 1);
        // 收回时立即置安全值。
        h.revoke();
        assert_eq!(*line.value.lock().unwrap(), 0);
    }

    #[test]
    fn make_all_safe_covers_held_lines() {
        let line = Arc::new(FakeLine::default());
        let l2 = line.clone();
        let mut p = out_params(10);
        p.safe = 1;
        let h = hold("gpio-test-all-safe", &p, move || {
            Ok(l2.clone() as Arc<dyn Line>)
        })
        .unwrap();
        h.set(0).unwrap();
        make_all_safe();
        assert_eq!(*line.value.lock().unwrap(), 1);
        assert_eq!(h.ops().last().unwrap().op, "safe");
    }

    #[test]
    fn a_line_held_by_this_program_can_be_enabled_again() {
        assert!(taken("gpio-test-taken", || Ok(true)));
        assert!(!taken("gpio-test-taken", || Ok(false)));
        let open = || Ok(Arc::new(FakeLine::default()) as Arc<dyn Line>);
        let h = hold("gpio-test-taken", &out_params(10), open).unwrap();
        h.revoke();
        // 停用后内核仍报告占用，但占着它的是本程序。
        assert!(!taken("gpio-test-taken", || Ok(true)));
        let mut p = out_params(10);
        p.direction = Direction::In;
        let h2 = hold("gpio-test-taken", &p, open).unwrap();
        assert!(!Arc::ptr_eq(&h, &h2));
        assert_eq!(h2.params.direction, Direction::In);
    }

    #[test]
    fn activity_keeps_last_thousand() {
        let h = Hold::new(out_params(10), Arc::new(FakeLine::default()));
        for i in 0..1005u32 {
            h.set((i % 2) as u8).unwrap();
        }
        assert_eq!(h.ops().len(), ACTIVITY);
    }
}

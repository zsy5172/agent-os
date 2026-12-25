//! 节点模拟的 USB 设备（24 第 3 批，hardware.md 的“节点模拟的串口、I²C 和 GPIO”）。
//!
//! A 在导出的那一端代替 `usbip-host` 应答 USB/IP 的数据阶段：串口模拟 CDC ACM，I²C 模拟
//! i2c-tiny-usb，GPIO 模拟 DLN-2。实例里的内核可以被替换，所以收到的一切都按不可信输入
//! 检查。框架在一个线程里读命令，型号的后台线程有数据时调用 [`Wake`] 完成排队的 IN 请求。

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use super::gpio;
use super::host::DeviceInfo;
use super::usbip::{CMD_SUBMIT, CMD_UNLINK, HEADER, Pdu, RET_SUBMIT, RET_UNLINK};

const EPIPE: i32 = -32;
const ECONNRESET: i32 = -104;
/// 单次数据的上限。
pub const MAX_DATA: usize = 4096;

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.to_string())
}

/// 读一个命令报文（阻塞）。对端关闭时返回 `None`。
pub fn read_cmd(r: &mut impl Read) -> io::Result<Option<Pdu>> {
    let mut head = [0u8; HEADER];
    match r.read_exact(&mut head[..1]) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    r.read_exact(&mut head[1..])?;
    let len = match be32(&head, 0) {
        CMD_SUBMIT => {
            let tlen = be32(&head, 24) as usize;
            if tlen > MAX_DATA {
                return Err(bad("传输太长"));
            }
            let iso = be32(&head, 32);
            if iso != 0 && iso != u32::MAX {
                return Err(bad("模拟的设备没有等时端点"));
            }
            if be32(&head, 12) == 0 { tlen } else { 0 }
        }
        CMD_UNLINK => 0,
        _ => return Err(bad("报文类型不对")),
    };
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(Some(Pdu { head, body }))
}

/// `RET_SUBMIT`。IN 带数据；OUT 只报实际长度。
fn ret_submit(cmd: &Pdu, status: i32, actual: usize, data: &[u8]) -> Pdu {
    let mut head = [0u8; HEADER];
    put32(&mut head, 0, RET_SUBMIT);
    put32(&mut head, 4, cmd.seqnum());
    put32(&mut head, 20, status as u32);
    put32(&mut head, 24, actual as u32);
    put32(&mut head, 32, u32::MAX);
    Pdu {
        head,
        body: data.to_vec(),
    }
}

fn ret_unlink(cmd: &Pdu, status: i32) -> Pdu {
    let mut head = [0u8; HEADER];
    put32(&mut head, 0, RET_UNLINK);
    put32(&mut head, 4, cmd.seqnum());
    put32(&mut head, 20, status as u32);
    Pdu { head, body: vec![] }
}

/// 控制传输的建立包。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Setup {
    pub fn parse(s: [u8; 8]) -> Self {
        Self {
            request_type: s[0],
            request: s[1],
            value: le16(&s, 2),
            index: le16(&s, 4),
            length: le16(&s, 6),
        }
    }
    pub fn to_bytes(self) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[0] = self.request_type;
        b[1] = self.request;
        b[2..4].copy_from_slice(&self.value.to_le_bytes());
        b[4..6].copy_from_slice(&self.index.to_le_bytes());
        b[6..8].copy_from_slice(&self.length.to_le_bytes());
        b
    }
    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }
    /// 0 标准、1 类、2 厂商。
    pub fn kind(&self) -> u8 {
        (self.request_type >> 5) & 3
    }
}

/// 型号的标识。
#[derive(Debug, Clone)]
pub struct Ident {
    pub vendor: u16,
    pub product: u16,
    pub bcd_device: u16,
    /// 设备类、子类、协议。
    pub class: (u8, u8, u8),
    pub product_name: String,
    pub serial: String,
}

/// 请求失败：答复 `-EPIPE`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stall;

/// 有 IN 数据时通知框架。参数是端点地址（含方向位）。
pub type Wake = Arc<dyn Fn(u8) + Send + Sync>;

/// 一种模拟的 USB 设备。
pub trait Model: Send {
    fn ident(&self) -> Ident;
    /// 完整的配置描述符。
    fn config(&self) -> Vec<u8>;
    /// 类请求和厂商请求。`Err` 回 `-EPIPE`。
    fn control(&mut self, setup: &Setup, data: &[u8]) -> Result<Vec<u8>, Stall>;
    /// 批量或中断 OUT。
    fn out(&mut self, ep: u8, data: &[u8]) -> Result<(), Stall>;
    /// 取出一个 IN 请求的数据（端点地址含方向位）。没有数据时返回 `None`，请求继续排队。
    fn take_in(&mut self, ep: u8, max: usize) -> Option<Vec<u8>>;
    /// 连接开始：启动后台线程。
    fn start(&mut self, _wake: Wake) {}
    /// 连接结束。
    fn stop(&mut self) {}
}

/// 设备描述符。
fn device_descriptor(id: &Ident) -> Vec<u8> {
    let mut d = vec![18, 1, 0x00, 0x02, id.class.0, id.class.1, id.class.2, 64];
    d.extend_from_slice(&id.vendor.to_le_bytes());
    d.extend_from_slice(&id.product.to_le_bytes());
    d.extend_from_slice(&id.bcd_device.to_le_bytes());
    d.extend_from_slice(&[1, 2, 3, 1]);
    d
}

fn string_descriptor(s: &str) -> Vec<u8> {
    let units: Vec<u16> = s.encode_utf16().take(126).collect();
    let mut d = vec![(2 + units.len() * 2) as u8, 3];
    for u in units {
        d.extend_from_slice(&u.to_le_bytes());
    }
    d
}

/// 配置描述符的头（9 字节），总长度和接口数由内容算出。
pub fn config_with(interfaces: u8, body: &[u8]) -> Vec<u8> {
    let total = (9 + body.len()) as u16;
    let mut d = vec![9, 2];
    d.extend_from_slice(&total.to_le_bytes());
    d.extend_from_slice(&[interfaces, 1, 0, 0x80, 50]);
    d.extend_from_slice(body);
    d
}

struct State {
    model: Box<dyn Model>,
    ident: Ident,
    pending: HashMap<u8, VecDeque<Pdu>>,
    configuration: u8,
}

/// 一条模拟设备的连接。
pub struct Emu {
    state: Mutex<State>,
    out: Mutex<UnixStream>,
    closed: AtomicBool,
}

impl Emu {
    fn send(&self, p: &Pdu) -> io::Result<()> {
        let mut w = self.out.lock().unwrap_or_else(|e| e.into_inner());
        w.write_all(&p.to_bytes())
    }

    /// 完成端点上排队的 IN 请求，直到型号没有数据。
    fn complete(&self, ep: u8) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let Some(cmd) = st.pending.get(&ep).and_then(|q| q.front()).cloned() else {
                return;
            };
            let max = be32(&cmd.head, 24) as usize;
            let Some(data) = st.model.take_in(ep, max) else {
                return;
            };
            if let Some(q) = st.pending.get_mut(&ep) {
                q.pop_front();
            }
            let data = &data[..data.len().min(max)];
            if self.send(&ret_submit(&cmd, 0, data.len(), data)).is_err() {
                return;
            }
        }
    }

    fn standard(st: &mut State, s: &Setup) -> Result<Vec<u8>, Stall> {
        match s.request {
            0 => Ok(vec![0, 0]),
            1 | 3 | 5 => Ok(vec![]),
            6 => {
                let (kind, index) = ((s.value >> 8) as u8, (s.value & 0xff) as u8);
                match (kind, index) {
                    (1, _) => Ok(device_descriptor(&st.ident)),
                    (2, 0) => Ok(st.model.config()),
                    (3, 0) => Ok(vec![4, 3, 0x09, 0x04]),
                    (3, 1) => Ok(string_descriptor("agent-os")),
                    (3, 2) => Ok(string_descriptor(&st.ident.product_name)),
                    (3, 3) => Ok(string_descriptor(&st.ident.serial)),
                    _ => Err(Stall),
                }
            }
            8 => Ok(vec![st.configuration]),
            9 => {
                st.configuration = (s.value & 0xff) as u8;
                Ok(vec![])
            }
            10 => Ok(vec![0]),
            11 if s.value == 0 => Ok(vec![]),
            _ => Err(Stall),
        }
    }

    fn handle(&self, cmd: Pdu) -> io::Result<()> {
        match cmd.command() {
            CMD_UNLINK => {
                let target = be32(&cmd.head, 20);
                let mut found = false;
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    for q in st.pending.values_mut() {
                        if let Some(i) = q.iter().position(|p| p.seqnum() == target) {
                            q.remove(i);
                            found = true;
                            break;
                        }
                    }
                }
                self.send(&ret_unlink(&cmd, if found { ECONNRESET } else { 0 }))
            }
            _ => {
                let ep = (cmd.ep() & 0x0f) as u8;
                let len = be32(&cmd.head, 24) as usize;
                if ep == 0 {
                    let s = Setup::parse(cmd.setup());
                    let r = {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if s.kind() == 0 {
                            Self::standard(&mut st, &s)
                        } else {
                            st.model.control(&s, &cmd.body)
                        }
                    };
                    let reply = match r {
                        Err(Stall) => ret_submit(&cmd, EPIPE, 0, &[]),
                        Ok(data) if s.is_in() => {
                            let n = data.len().min(len).min(s.length as usize);
                            ret_submit(&cmd, 0, n, &data[..n])
                        }
                        Ok(_) => ret_submit(&cmd, 0, cmd.body.len(), &[]),
                    };
                    return self.send(&reply);
                }
                if cmd.direction_in() {
                    let addr = 0x80 | ep;
                    self.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pending
                        .entry(addr)
                        .or_default()
                        .push_back(cmd);
                    self.complete(addr);
                    return Ok(());
                }
                let r = self
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .model
                    .out(ep, &cmd.body);
                let sent = match r {
                    Ok(()) => self.send(&ret_submit(&cmd, 0, cmd.body.len(), &[])),
                    Err(Stall) => self.send(&ret_submit(&cmd, EPIPE, 0, &[])),
                };
                // OUT 可能产生答复（DLN-2）：试着完成排队的 IN 请求。
                let eps: Vec<u8> = self
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pending
                    .iter()
                    .filter(|(_, q)| !q.is_empty())
                    .map(|(e, _)| *e)
                    .collect();
                for e in eps {
                    self.complete(e);
                }
                sent
            }
        }
    }
}

/// 启动一个模拟的设备：返回交给 B 的设备信息和接到“内核”一端的套接字。
pub fn spawn(model: Box<dyn Model>) -> io::Result<(DeviceInfo, UnixStream)> {
    let (dev, ours) = UnixStream::pair()?;
    let ident = model.ident();
    let info = DeviceInfo {
        busnum: 0,
        devnum: 1,
        speed: 2,
        vendor: format!("{:04x}", ident.vendor),
        product: format!("{:04x}", ident.product),
    };
    let emu = Arc::new(Emu {
        state: Mutex::new(State {
            model,
            ident,
            pending: HashMap::new(),
            configuration: 0,
        }),
        out: Mutex::new(dev.try_clone()?),
        closed: AtomicBool::new(false),
    });
    let weak: Weak<Emu> = Arc::downgrade(&emu);
    let wake: Wake = Arc::new(move |ep| {
        if let Some(e) = weak.upgrade()
            && !e.closed.load(Ordering::SeqCst)
        {
            e.complete(ep);
        }
    });
    emu.state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .model
        .start(wake);
    std::thread::spawn(move || {
        let mut r = dev;
        while let Ok(Some(cmd)) = read_cmd(&mut r) {
            if emu.handle(cmd).is_err() {
                break;
            }
        }
        emu.closed.store(true, Ordering::SeqCst);
        emu.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .model
            .stop();
        let _ = r.shutdown(std::net::Shutdown::Both);
    });
    Ok((info, ours))
}

// ---- 串口：CDC ACM ----

/// 线路设置（`SET_LINE_CODING` 的 7 字节）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineCoding {
    pub rate: u32,
    /// 0 一位、1 一位半、2 两位。
    pub stop: u8,
    /// 0 无、1 奇、2 偶、3 标记、4 空格。
    pub parity: u8,
    pub data_bits: u8,
}

impl LineCoding {
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < 7 {
            return None;
        }
        let c = Self {
            rate: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            stop: b[4],
            parity: b[5],
            data_bits: b[6],
        };
        (c.rate > 0 && c.stop <= 2 && c.parity <= 4 && matches!(c.data_bits, 5..=8)).then_some(c)
    }
    pub fn to_bytes(self) -> Vec<u8> {
        let mut v = self.rate.to_le_bytes().to_vec();
        v.extend_from_slice(&[self.stop, self.parity, self.data_bits]);
        v
    }
}

/// 真实端口或测试用的模拟端口。
pub trait SerialPort: Send + Sync {
    fn set_coding(&self, c: &LineCoding) -> io::Result<()>;
    fn set_lines(&self, dtr: bool, rts: bool) -> io::Result<()>;
    fn send_break(&self, ms: u16) -> io::Result<()>;
    fn write(&self, data: &[u8]) -> io::Result<()>;
    /// 最多等 `wait`；超时返回空。
    fn read(&self, wait: Duration) -> io::Result<Vec<u8>>;
}

/// 读缓冲的上限：满了以后暂停读端口。
const SERIAL_BUFFER: usize = 64 * 1024;

pub struct Acm {
    pub name: String,
    pub serial: String,
    port: Arc<dyn SerialPort>,
    coding: LineCoding,
    rx: Arc<Mutex<VecDeque<u8>>>,
    running: Arc<AtomicBool>,
}

impl Acm {
    pub fn new(name: &str, serial: &str, port: Arc<dyn SerialPort>) -> Self {
        Self {
            name: name.into(),
            serial: serial.into(),
            port,
            coding: LineCoding {
                rate: 9600,
                stop: 0,
                parity: 0,
                data_bits: 8,
            },
            rx: Arc::default(),
            running: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Model for Acm {
    fn ident(&self) -> Ident {
        Ident {
            vendor: 0x0525,
            product: 0xa4a7,
            bcd_device: 0x0100,
            class: (0xef, 0x02, 0x01),
            product_name: self.name.clone(),
            serial: self.serial.clone(),
        }
    }

    fn config(&self) -> Vec<u8> {
        config_with(
            2,
            &[
                8, 0x0b, 0, 2, 0x02, 0x02, 0x01, 0, // IAD
                9, 4, 0, 0, 1, 0x02, 0x02, 0x01, 0, // 通信接口
                5, 0x24, 0x00, 0x10, 0x01, // 头
                5, 0x24, 0x01, 0x00, 0x01, // 呼叫管理
                4, 0x24, 0x02, 0x02, // ACM
                5, 0x24, 0x06, 0x00, 0x01, // 联合
                7, 5, 0x82, 0x03, 16, 0, 32, // 中断 IN
                9, 4, 1, 0, 2, 0x0a, 0x00, 0x00, 0, // 数据接口
                7, 5, 0x81, 0x02, 64, 0, 0, // 批量 IN
                7, 5, 0x01, 0x02, 64, 0, 0, // 批量 OUT
            ],
        )
    }

    fn control(&mut self, s: &Setup, data: &[u8]) -> Result<Vec<u8>, Stall> {
        if s.kind() != 1 {
            return Err(Stall);
        }
        match s.request {
            0x20 => {
                let c = LineCoding::parse(data).ok_or(Stall)?;
                self.port.set_coding(&c).map_err(|_| Stall)?;
                self.coding = c;
                Ok(vec![])
            }
            0x21 => Ok(self.coding.to_bytes()),
            0x22 => {
                self.port
                    .set_lines(s.value & 1 != 0, s.value & 2 != 0)
                    .map_err(|_| Stall)?;
                Ok(vec![])
            }
            0x23 => {
                self.port
                    .send_break(s.value.min(10_000))
                    .map_err(|_| Stall)?;
                Ok(vec![])
            }
            _ => Err(Stall),
        }
    }

    fn out(&mut self, ep: u8, data: &[u8]) -> Result<(), Stall> {
        if ep != 1 {
            return Err(Stall);
        }
        self.port.write(data).map_err(|_| Stall)
    }

    fn take_in(&mut self, ep: u8, max: usize) -> Option<Vec<u8>> {
        if ep != 0x81 {
            return None;
        }
        let mut rx = self.rx.lock().unwrap_or_else(|e| e.into_inner());
        if rx.is_empty() {
            return None;
        }
        let n = rx.len().min(max);
        Some(rx.drain(..n).collect())
    }

    fn start(&mut self, wake: Wake) {
        self.running.store(true, Ordering::SeqCst);
        let (port, rx, running) = (self.port.clone(), self.rx.clone(), self.running.clone());
        std::thread::spawn(move || {
            while running.load(Ordering::SeqCst) {
                if rx.lock().unwrap_or_else(|e| e.into_inner()).len() >= SERIAL_BUFFER {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                match port.read(Duration::from_millis(200)) {
                    Ok(d) if d.is_empty() => {}
                    Ok(d) => {
                        rx.lock().unwrap_or_else(|e| e.into_inner()).extend(d);
                        wake(0x81);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(200)),
                }
            }
        });
    }

    fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

/// 真实的串口。
pub struct SysSerial {
    fd: std::os::fd::OwnedFd,
}

impl SysSerial {
    pub fn open(path: &str) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(path)?;
        let s = Self { fd: f.into() };
        s.set_coding(&LineCoding {
            rate: 9600,
            stop: 0,
            parity: 0,
            data_bits: 8,
        })?;
        Ok(s)
    }

    fn ioctl<T>(&self, req: libc::Ioctl, arg: *mut T) -> io::Result<()> {
        // SAFETY: 请求号与参数类型对应。
        if unsafe { libc::ioctl(self.fd.as_raw_fd(), req, arg) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl SerialPort for SysSerial {
    fn set_coding(&self, c: &LineCoding) -> io::Result<()> {
        // SAFETY: 全零是 termios2 的合法值。
        let mut t: libc::termios2 = unsafe { std::mem::zeroed() };
        self.ioctl(libc::TCGETS2, &mut t)?;
        // 原始模式。
        t.c_iflag &= !(libc::IGNBRK
            | libc::BRKINT
            | libc::PARMRK
            | libc::ISTRIP
            | libc::INLCR
            | libc::IGNCR
            | libc::ICRNL
            | libc::IXON
            | libc::IXOFF
            | libc::INPCK);
        t.c_oflag &= !libc::OPOST;
        t.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
        t.c_cflag &= !(libc::CSIZE | libc::PARENB | libc::PARODD | libc::CSTOPB | libc::CBAUD);
        t.c_cflag |= libc::CLOCAL | libc::CREAD | libc::BOTHER;
        t.c_cflag |= match c.data_bits {
            5 => libc::CS5,
            6 => libc::CS6,
            7 => libc::CS7,
            _ => libc::CS8,
        };
        match c.parity {
            1 => t.c_cflag |= libc::PARENB | libc::PARODD,
            2 => t.c_cflag |= libc::PARENB,
            3 => t.c_cflag |= libc::PARENB | libc::PARODD | libc::CMSPAR,
            4 => t.c_cflag |= libc::PARENB | libc::CMSPAR,
            _ => {}
        }
        if c.stop >= 1 {
            t.c_cflag |= libc::CSTOPB;
        }
        t.c_ispeed = c.rate;
        t.c_ospeed = c.rate;
        t.c_cc[libc::VMIN] = 0;
        t.c_cc[libc::VTIME] = 0;
        self.ioctl(libc::TCSETS2, &mut t)
    }

    fn set_lines(&self, dtr: bool, rts: bool) -> io::Result<()> {
        let mut set: libc::c_int = 0;
        let mut clear: libc::c_int = 0;
        for (on, bit) in [(dtr, libc::TIOCM_DTR), (rts, libc::TIOCM_RTS)] {
            if on {
                set |= bit;
            } else {
                clear |= bit;
            }
        }
        if set != 0 {
            self.ioctl(libc::TIOCMBIS, &mut set)?;
        }
        if clear != 0 {
            self.ioctl(libc::TIOCMBIC, &mut clear)?;
        }
        Ok(())
    }

    fn send_break(&self, ms: u16) -> io::Result<()> {
        self.ioctl(libc::TIOCSBRK, std::ptr::null_mut::<u8>())?;
        std::thread::sleep(Duration::from_millis(u64::from(ms)));
        self.ioctl(libc::TIOCCBRK, std::ptr::null_mut::<u8>())
    }

    fn write(&self, mut data: &[u8]) -> io::Result<()> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !data.is_empty() {
            // SAFETY: data 是有效的缓冲。
            let n = unsafe { libc::write(self.fd.as_raw_fd(), data.as_ptr().cast(), data.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                return Err(e);
            }
            data = &data[n as usize..];
        }
        Ok(())
    }

    fn read(&self, wait: Duration) -> io::Result<Vec<u8>> {
        let mut pfd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: 一个有效的 pollfd。
        let r = unsafe { libc::poll(&mut pfd, 1, wait.as_millis() as i32) };
        if r <= 0 {
            return if r < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(vec![])
            };
        }
        let mut buf = vec![0u8; 4096];
        // SAFETY: buf 是有效的缓冲。
        let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::WouldBlock {
                Ok(vec![])
            } else {
                Err(e)
            };
        }
        buf.truncate(n as usize);
        Ok(buf)
    }
}

// ---- I²C：i2c-tiny-usb ----

/// 一条 I²C 消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct I2cMsg {
    pub read: bool,
    pub buf: Vec<u8>,
}

/// 真实总线或测试用的模拟总线。失败时，“没有这个设备”用 `ENXIO`。
pub trait I2cBus: Send {
    fn transfer(&mut self, addr: u16, msgs: &mut [I2cMsg]) -> io::Result<()>;
}

const STATUS_ACK: u8 = 1;
const STATUS_NAK: u8 = 2;
const I2C_M_RD: u16 = 0x0001;
/// 单条消息的上限。
pub const I2C_MAX_MSG: usize = 512;
/// `I2C_FUNC_I2C | I2C_FUNC_SMBUS_EMUL`。
pub const I2C_FUNC: u32 = 0x0eff_0009;

pub struct TinyI2c {
    pub name: String,
    pub serial: String,
    addr: u16,
    bus: Box<dyn I2cBus>,
    pending: Vec<I2cMsg>,
    status: u8,
}

impl TinyI2c {
    pub fn new(name: &str, serial: &str, addr: u16, bus: Box<dyn I2cBus>) -> Self {
        Self {
            name: name.into(),
            serial: serial.into(),
            addr,
            bus,
            pending: vec![],
            status: 0,
        }
    }

    /// 执行存下的消息。成功时返回最后一条读消息的数据。
    fn run(&mut self) -> Result<Vec<u8>, Stall> {
        let mut msgs = std::mem::take(&mut self.pending);
        match self.bus.transfer(self.addr, &mut msgs) {
            Ok(()) => {
                self.status = STATUS_ACK;
                Ok(msgs
                    .last()
                    .filter(|m| m.read)
                    .map(|m| m.buf.clone())
                    .unwrap_or_default())
            }
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                self.status = STATUS_NAK;
                Ok(msgs
                    .last()
                    .filter(|m| m.read)
                    .map(|m| vec![0; m.buf.len()])
                    .unwrap_or_default())
            }
            Err(_) => Err(Stall),
        }
    }
}

impl Model for TinyI2c {
    fn ident(&self) -> Ident {
        Ident {
            vendor: 0x0403,
            product: 0xc631,
            bcd_device: 0x0104,
            class: (0, 0, 0),
            product_name: self.name.clone(),
            serial: self.serial.clone(),
        }
    }

    fn config(&self) -> Vec<u8> {
        config_with(1, &[9, 4, 0, 0, 0, 0xff, 0, 0, 0])
    }

    fn control(&mut self, s: &Setup, data: &[u8]) -> Result<Vec<u8>, Stall> {
        if s.kind() != 2 {
            return Err(Stall);
        }
        let cmd = s.request & !3;
        let flags = s.request & 3;
        match (cmd, s.request) {
            (_, 0) => Ok(s.value.to_le_bytes().to_vec()),
            (_, 1) => Ok(I2C_FUNC.to_le_bytes().to_vec()),
            (_, 2) => Ok(vec![]),
            (_, 3) => Ok(vec![self.status]),
            (4, _) => {
                if flags & 1 != 0 {
                    self.pending.clear();
                }
                let len = if s.is_in() {
                    s.length as usize
                } else {
                    data.len()
                };
                let read = s.value & I2C_M_RD != 0;
                if s.index != self.addr
                    || s.value & !I2C_M_RD != 0
                    || len > I2C_MAX_MSG
                    || read != s.is_in()
                {
                    // 不是启用的地址：数据阶段照常完成，状态为没有应答。
                    self.pending.clear();
                    self.status = STATUS_NAK;
                    return Ok(vec![0; if s.is_in() { len } else { 0 }]);
                }
                self.pending.push(I2cMsg {
                    read,
                    buf: if read { vec![0; len] } else { data.to_vec() },
                });
                if read || flags & 2 != 0 {
                    self.run()
                } else {
                    self.status = STATUS_ACK;
                    Ok(vec![])
                }
            }
            _ => Err(Stall),
        }
    }

    fn out(&mut self, _ep: u8, _data: &[u8]) -> Result<(), Stall> {
        Err(Stall)
    }

    fn take_in(&mut self, _ep: u8, _max: usize) -> Option<Vec<u8>> {
        None
    }
}

/// 真实的 I²C 总线（`I2C_RDWR`）。
pub struct SysI2c {
    f: std::fs::File,
}

impl SysI2c {
    pub fn open(path: &str) -> io::Result<Self> {
        Ok(Self {
            f: std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)?,
        })
    }
}

#[repr(C)]
struct RawMsg {
    addr: u16,
    flags: u16,
    len: u16,
    buf: *mut u8,
}

#[repr(C)]
struct RdwrData {
    msgs: *mut RawMsg,
    nmsgs: u32,
}

const I2C_RDWR: libc::Ioctl = 0x0707;

impl I2cBus for SysI2c {
    fn transfer(&mut self, addr: u16, msgs: &mut [I2cMsg]) -> io::Result<()> {
        if msgs.is_empty() {
            return Ok(());
        }
        let mut raw: Vec<RawMsg> = msgs
            .iter_mut()
            .map(|m| RawMsg {
                addr,
                flags: if m.read { I2C_M_RD } else { 0 },
                len: m.buf.len() as u16,
                buf: m.buf.as_mut_ptr(),
            })
            .collect();
        let mut data = RdwrData {
            msgs: raw.as_mut_ptr(),
            nmsgs: raw.len() as u32,
        };
        // SAFETY: 每条消息的缓冲在调用期间有效，长度与 len 一致。
        if unsafe { libc::ioctl(self.f.as_raw_fd(), I2C_RDWR, &mut data) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

// ---- GPIO：DLN-2 ----

const DLN2_HANDLE_EVENT: u16 = 0;
const DLN2_HANDLE_CTRL: u16 = 1;
const DLN2_HANDLE_GPIO: u16 = 2;
const CMD_GET_DEVICE_VER: u16 = 0x30;
const CMD_GET_DEVICE_SN: u16 = 0x31;
const GPIO_GET_PIN_COUNT: u16 = 0x0101;
const GPIO_SET_DEBOUNCE: u16 = 0x0104;
const GPIO_PIN_GET_VAL: u16 = 0x010B;
const GPIO_PIN_SET_OUT_VAL: u16 = 0x010C;
const GPIO_PIN_GET_OUT_VAL: u16 = 0x010D;
pub const GPIO_CONDITION_MET_EV: u16 = 0x010F;
const GPIO_PIN_ENABLE: u16 = 0x0110;
const GPIO_PIN_DISABLE: u16 = 0x0111;
const GPIO_PIN_SET_DIRECTION: u16 = 0x0113;
const GPIO_PIN_GET_DIRECTION: u16 = 0x0114;
const GPIO_PIN_SET_EVENT_CFG: u16 = 0x011E;
const DLN2_ERROR: u16 = 0x81;
const DLN2_HW_ID: u32 = 0x200;

/// DLN-2 报文：`size`、`id`、`echo`、`handle`。
fn dln2_msg(id: u16, echo: u16, handle: u16, payload: &[u8]) -> Vec<u8> {
    let size = (8 + payload.len()) as u16;
    let mut v = Vec::with_capacity(size as usize);
    for x in [size, id, echo, handle] {
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.extend_from_slice(payload);
    v
}

fn dln2_response(id: u16, echo: u16, handle: u16, result: u16, payload: &[u8]) -> Vec<u8> {
    let mut p = result.to_le_bytes().to_vec();
    p.extend_from_slice(payload);
    dln2_msg(id, echo, handle, &p)
}

pub struct Dln2 {
    pub name: String,
    pub serial: String,
    serial_no: u32,
    hold: Arc<gpio::Hold>,
    /// 事件类型（0 表示不送出）。
    event: Arc<Mutex<u8>>,
    queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
    count: Arc<Mutex<u16>>,
}

impl Dln2 {
    pub fn new(name: &str, serial: &str, serial_no: u32, hold: Arc<gpio::Hold>) -> Self {
        Self {
            name: name.into(),
            serial: serial.into(),
            serial_no,
            hold,
            event: Arc::default(),
            queue: Arc::default(),
            count: Arc::default(),
        }
    }

    fn respond(&self, cmd: u16, echo: u16, handle: u16, payload: &[u8]) -> Vec<u8> {
        let result = |ok: bool| if ok { 0 } else { DLN2_ERROR };
        let pin_ok = payload.len() >= 2 && le16(payload, 0) == 0;
        let dir_out = self.hold.params.direction == gpio::Direction::Out;
        let pin_val = |v: u8| vec![0, 0, v];
        let r = |res: u16, p: &[u8]| dln2_response(cmd, echo, handle, res, p);
        match handle {
            DLN2_HANDLE_CTRL => match cmd {
                CMD_GET_DEVICE_VER => r(0, &DLN2_HW_ID.to_le_bytes()),
                CMD_GET_DEVICE_SN => r(0, &self.serial_no.to_le_bytes()),
                _ => r(DLN2_ERROR, &[]),
            },
            DLN2_HANDLE_GPIO => match cmd {
                GPIO_GET_PIN_COUNT => r(0, &1u16.to_le_bytes()),
                GPIO_SET_DEBOUNCE => r(0, &[]),
                GPIO_PIN_ENABLE | GPIO_PIN_DISABLE => r(result(pin_ok), &[]),
                GPIO_PIN_GET_DIRECTION if pin_ok => r(0, &pin_val(u8::from(dir_out))),
                GPIO_PIN_SET_DIRECTION if pin_ok && payload.len() >= 3 => {
                    let ok = (payload[2] == 1) == dir_out;
                    if ok {
                        self.hold.record("direction", payload[2]);
                    }
                    r(result(ok), &[])
                }
                GPIO_PIN_GET_VAL if pin_ok => match self.hold.line.get() {
                    Ok(v) => r(0, &pin_val(v)),
                    Err(_) => r(DLN2_ERROR, &[]),
                },
                GPIO_PIN_GET_OUT_VAL if pin_ok => {
                    r(0, &pin_val(self.hold.out.load(Ordering::SeqCst)))
                }
                GPIO_PIN_SET_OUT_VAL if pin_ok && payload.len() >= 3 && dir_out => {
                    r(result(self.hold.set(payload[2]).is_ok()), &[])
                }
                GPIO_PIN_SET_EVENT_CFG if pin_ok && payload.len() >= 3 => {
                    *self.event.lock().unwrap_or_else(|e| e.into_inner()) = payload[2] & 0x0f;
                    r(0, &[])
                }
                _ => r(DLN2_ERROR, &[]),
            },
            _ => r(DLN2_ERROR, &[]),
        }
    }
}

impl Model for Dln2 {
    fn ident(&self) -> Ident {
        Ident {
            vendor: 0xa257,
            product: 0x2013,
            bcd_device: 0x0100,
            class: (0, 0, 0),
            product_name: self.name.clone(),
            serial: self.serial.clone(),
        }
    }

    fn config(&self) -> Vec<u8> {
        config_with(
            1,
            &[
                9, 4, 0, 0, 2, 0xff, 0, 0, 0, //
                7, 5, 0x81, 0x02, 64, 0, 0, //
                7, 5, 0x01, 0x02, 64, 0, 0,
            ],
        )
    }

    fn control(&mut self, _s: &Setup, _data: &[u8]) -> Result<Vec<u8>, Stall> {
        Err(Stall)
    }

    fn out(&mut self, ep: u8, data: &[u8]) -> Result<(), Stall> {
        if ep != 1 || data.len() < 8 || le16(data, 0) as usize != data.len() {
            return Err(Stall);
        }
        let (id, echo, handle) = (le16(data, 2), le16(data, 4), le16(data, 6));
        let rsp = self.respond(id, echo, handle, &data[8..]);
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(rsp);
        Ok(())
    }

    fn take_in(&mut self, ep: u8, max: usize) -> Option<Vec<u8>> {
        if ep != 0x81 {
            return None;
        }
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        // 一个 IN 请求只放一条报文：内核按一条报文核对长度。
        if q.front().is_some_and(|m| m.len() > max) {
            q.pop_front();
            return None;
        }
        q.pop_front()
    }

    fn start(&mut self, wake: Wake) {
        self.hold.connect();
        let (event, queue, count) = (self.event.clone(), self.queue.clone(), self.count.clone());
        self.hold.subscribe(Some(Arc::new(move |e: gpio::Edge| {
            let kind = *event.lock().unwrap_or_else(|x| x.into_inner());
            let send = match kind {
                1 => true,
                2 => e.value == 1,
                3 => e.value == 0,
                _ => false,
            };
            if !send {
                return;
            }
            let n = {
                let mut c = count.lock().unwrap_or_else(|x| x.into_inner());
                *c = c.wrapping_add(1);
                *c
            };
            let mut p = n.to_le_bytes().to_vec();
            p.push(kind);
            p.extend_from_slice(&0u16.to_le_bytes());
            p.push(e.value);
            queue
                .lock()
                .unwrap_or_else(|x| x.into_inner())
                .push_back(dln2_msg(GPIO_CONDITION_MET_EV, 0, DLN2_HANDLE_EVENT, &p));
            wake(0x81);
        })));
    }

    fn stop(&mut self) {
        self.hold.subscribe(None);
        // `hw_stop` 已经置了安全值时不再计时。
        if self.hold.connected.load(Ordering::SeqCst) {
            self.hold.disconnect(false);
        }
    }
}

// ---- A 一侧的入口 ----

/// 硬件 ID 末 8 位作字符串描述符的序列号。
fn serial_of(key: &str) -> String {
    key.chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

/// A：导出一个模拟的设备（板载串口、I²C 地址、GPIO 引脚）。
pub fn open(
    cfg: &super::HardwareConfig,
    key: &str,
    name: &str,
    params: &serde_json::Value,
) -> io::Result<(DeviceInfo, UnixStream)> {
    use super::Emulated;
    let src = super::resolve(cfg, false, key).map_err(io::Error::other)?;
    let serial = serial_of(key);
    let model: Box<dyn Model> = match src {
        Emulated::Serial { dev } => {
            Box::new(Acm::new(name, &serial, Arc::new(SysSerial::open(&dev)?)))
        }
        Emulated::I2c { dev, addr } => Box::new(TinyI2c::new(
            name,
            &serial,
            addr,
            Box::new(SysI2c::open(&dev)?),
        )),
        Emulated::Gpio { dev, line } => {
            let p: gpio::Params = serde_json::from_value(params.clone())
                .map_err(|e| io::Error::other(format!("GPIO 参数无效：{e}")))?;
            let hold = gpio::hold(key, &p, || {
                Ok(Arc::new(gpio::SysLine::request(&dev, line, &p)?) as Arc<dyn gpio::Line>)
            })?;
            let no = u32::from_str_radix(&serial, 16).unwrap_or(0);
            Box::new(Dln2::new(name, &serial, no, hold))
        }
    };
    spawn(model)
}

/// `hw_stop`：收回或实例停止，GPIO 输出立即置为安全值。
pub fn stop(key: &str) {
    if let Some(h) = gpio::find(key) {
        h.subscribe(None);
        h.disconnect(true);
    }
}

/// `hw_activity`：是否接通和 GPIO 最近的写操作。
pub fn activity(key: &str) -> serde_json::Value {
    match gpio::find(key) {
        Some(h) => serde_json::json!({
            "connected": h.connected.load(Ordering::SeqCst),
            "ops": h.ops(),
        }),
        None => serde_json::json!({"connected": false, "ops": []}),
    }
}

#[cfg(test)]
mod tests;

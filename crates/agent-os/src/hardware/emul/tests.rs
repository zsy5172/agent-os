//! 按内核驱动的请求顺序写成的 USB/IP 报文，驱动三种模拟型号（24 第 3 批）。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;
use crate::hardware::gpio::fake::FakeLine;
use crate::hardware::gpio::{Bias, Direction, Hold, Params};

/// 扮演 vhci 一侧的内核。
struct Host {
    s: UnixStream,
    seq: u32,
    dir_in: HashMap<u32, bool>,
}

struct Ret {
    command: u32,
    seq: u32,
    status: i32,
    actual: u32,
    data: Vec<u8>,
}

impl Host {
    fn new(s: UnixStream) -> Self {
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        Self {
            s,
            seq: 0,
            dir_in: HashMap::new(),
        }
    }

    fn submit(&mut self, ep: u32, dir_in: bool, len: u32, setup: [u8; 8], data: &[u8]) -> u32 {
        self.seq += 1;
        let mut h = [0u8; HEADER];
        put32(&mut h, 0, CMD_SUBMIT);
        put32(&mut h, 4, self.seq);
        put32(&mut h, 8, 1);
        put32(&mut h, 12, u32::from(dir_in));
        put32(&mut h, 16, ep);
        put32(&mut h, 24, len);
        put32(&mut h, 32, u32::MAX);
        h[40..48].copy_from_slice(&setup);
        self.s.write_all(&h).unwrap();
        if !dir_in {
            self.s.write_all(data).unwrap();
        }
        self.dir_in.insert(self.seq, dir_in);
        self.seq
    }

    fn unlink(&mut self, target: u32) -> u32 {
        self.seq += 1;
        let mut h = [0u8; HEADER];
        put32(&mut h, 0, CMD_UNLINK);
        put32(&mut h, 4, self.seq);
        put32(&mut h, 20, target);
        self.s.write_all(&h).unwrap();
        self.seq
    }

    fn read(&mut self) -> Ret {
        let mut h = [0u8; HEADER];
        self.s.read_exact(&mut h).unwrap();
        let command = be32(&h, 0);
        let seq = be32(&h, 4);
        let status = be32(&h, 20) as i32;
        let actual = be32(&h, 24);
        let mut data = vec![];
        if command == RET_SUBMIT && self.dir_in.get(&seq) == Some(&true) {
            data = vec![0u8; actual as usize];
            self.s.read_exact(&mut data).unwrap();
        }
        Ret {
            command,
            seq,
            status,
            actual: if command == RET_SUBMIT { actual } else { 0 },
            data,
        }
    }

    fn ctrl(&mut self, s: Setup, data: &[u8]) -> Ret {
        let len = if s.is_in() {
            u32::from(s.length)
        } else {
            data.len() as u32
        };
        self.submit(0, s.is_in(), len, s.to_bytes(), data);
        self.read()
    }

    fn get_descriptor(&mut self, kind: u8, index: u8, len: u16) -> Vec<u8> {
        let r = self.ctrl(
            Setup {
                request_type: 0x80,
                request: 6,
                value: (u16::from(kind) << 8) | u16::from(index),
                index: 0,
                length: len,
            },
            &[],
        );
        assert_eq!(r.status, 0);
        r.data
    }

    /// 内核枚举：设备描述符、配置描述符、字符串、选配置。
    fn enumerate(&mut self) -> (Vec<u8>, Vec<u8>) {
        let dev = self.get_descriptor(1, 0, 18);
        assert_eq!(dev.len(), 18);
        let head = self.get_descriptor(2, 0, 9);
        let total = u16::from_le_bytes([head[2], head[3]]);
        let cfg = self.get_descriptor(2, 0, total);
        assert_eq!(cfg.len(), total as usize);
        let product = self.get_descriptor(3, 2, 255);
        assert_eq!(product[1], 3);
        let r = self.ctrl(
            Setup {
                request_type: 0,
                request: 9,
                value: 1,
                index: 0,
                length: 0,
            },
            &[],
        );
        assert_eq!(r.status, 0);
        (dev, cfg)
    }
}

fn vendor_in(request: u8, value: u16, index: u16, length: u16) -> Setup {
    Setup {
        request_type: 0xc1,
        request,
        value,
        index,
        length,
    }
}

fn vendor_out(request: u8, value: u16, index: u16, length: u16) -> Setup {
    Setup {
        request_type: 0x41,
        request,
        value,
        index,
        length,
    }
}

// ---- 串口 ----

#[derive(Default)]
struct FakePort {
    coding: Mutex<Option<LineCoding>>,
    lines: Mutex<(bool, bool)>,
    written: Mutex<Vec<u8>>,
    incoming: Mutex<Vec<u8>>,
}

impl SerialPort for FakePort {
    fn set_coding(&self, c: &LineCoding) -> io::Result<()> {
        *self.coding.lock().unwrap() = Some(*c);
        Ok(())
    }
    fn set_lines(&self, dtr: bool, rts: bool) -> io::Result<()> {
        *self.lines.lock().unwrap() = (dtr, rts);
        Ok(())
    }
    fn send_break(&self, _ms: u16) -> io::Result<()> {
        Ok(())
    }
    fn write(&self, data: &[u8]) -> io::Result<()> {
        self.written.lock().unwrap().extend_from_slice(data);
        Ok(())
    }
    fn read(&self, wait: Duration) -> io::Result<Vec<u8>> {
        let d = std::mem::take(&mut *self.incoming.lock().unwrap());
        if d.is_empty() {
            std::thread::sleep(wait.min(Duration::from_millis(20)));
        }
        Ok(d)
    }
}

#[test]
fn acm_line_settings_and_data() {
    let port = Arc::new(FakePort::default());
    let (info, s) = spawn(Box::new(Acm::new("meter", "abcd1234", port.clone()))).unwrap();
    assert_eq!(
        (info.vendor.as_str(), info.product.as_str()),
        ("0525", "a4a7")
    );
    let mut h = Host::new(s);
    let (dev, cfg) = h.enumerate();
    assert_eq!(&dev[4..7], &[0xef, 0x02, 0x01]);
    // 两个接口：通信接口（02/02/01）和数据接口（0a）。
    assert_eq!(cfg[4], 2);
    assert!(cfg.windows(4).any(|w| w == [9, 4, 0, 0]));

    // cdc_acm 打开端口：设 115200 8N1，拉高 DTR 和 RTS。
    let coding = LineCoding {
        rate: 115_200,
        stop: 0,
        parity: 0,
        data_bits: 8,
    };
    let set = Setup {
        request_type: 0x21,
        request: 0x20,
        value: 0,
        index: 0,
        length: 7,
    };
    assert_eq!(h.ctrl(set, &coding.to_bytes()).status, 0);
    assert_eq!(*port.coding.lock().unwrap(), Some(coding));
    let get = Setup {
        request_type: 0xa1,
        request: 0x21,
        value: 0,
        index: 0,
        length: 7,
    };
    assert_eq!(h.ctrl(get, &[]).data, coding.to_bytes());
    let lines = Setup {
        request_type: 0x21,
        request: 0x22,
        value: 3,
        index: 0,
        length: 0,
    };
    assert_eq!(h.ctrl(lines, &[]).status, 0);
    assert_eq!(*port.lines.lock().unwrap(), (true, true));
    // 无效的线路设置被拒。
    let r = h.ctrl(set, &[0, 0, 0, 0, 9, 9, 9]);
    assert_eq!(r.status, EPIPE);

    // 建立包与传输头不符，或目标端点不存在，不能作用到真实串口或一直排队。
    h.submit(0, false, 0, get.to_bytes(), &[]);
    assert_eq!(h.read().status, EPIPE);
    h.submit(0, true, 7, set.to_bytes(), &[]);
    assert_eq!(h.read().status, EPIPE);
    h.submit(3, true, 64, [0; 8], &[]);
    assert_eq!(h.read().status, EPIPE);
    h.submit(17, false, 1, [0; 8], b"x");
    assert_eq!(h.read().status, EPIPE);

    // 写出去。
    h.submit(1, false, 5, [0; 8], b"hello");
    let r = h.read();
    assert_eq!((r.status, r.actual), (0, 5));
    assert_eq!(&*port.written.lock().unwrap(), b"hello");

    // 读进来：IN 请求先排队，端口有数据时完成。
    let seq = h.submit(1, true, 64, [0; 8], &[]);
    port.incoming.lock().unwrap().extend_from_slice(b"21.5V");
    let r = h.read();
    assert_eq!((r.seq, r.status), (seq, 0));
    assert_eq!(r.data, b"21.5V");

    // 中断端点不发通知，取消时答复 ECONNRESET。
    let irq = h.submit(2, true, 16, [0; 8], &[]);
    h.unlink(irq);
    let r = h.read();
    assert_eq!((r.command, r.status), (RET_UNLINK, ECONNRESET));
    // 已经完成的请求再取消答复 0。
    h.unlink(seq);
    assert_eq!(h.read().status, 0);
}

// ---- I²C ----

#[derive(Clone, Default)]
struct FakeBus {
    log: Arc<Mutex<Vec<Vec<I2cMsg>>>>,
    fail: Arc<Mutex<Option<i32>>>,
}

impl I2cBus for FakeBus {
    fn transfer(&mut self, addr: u16, msgs: &mut [I2cMsg]) -> io::Result<()> {
        assert_eq!(addr, 0x44);
        if let Some(e) = *self.fail.lock().unwrap() {
            return Err(io::Error::from_raw_os_error(e));
        }
        for m in msgs.iter_mut().filter(|m| m.read) {
            for (i, b) in m.buf.iter_mut().enumerate() {
                *b = 0xa0 + i as u8;
            }
        }
        self.log.lock().unwrap().push(msgs.to_vec());
        Ok(())
    }
}

#[test]
fn tiny_i2c_restricts_address_and_combines_write_read() {
    let bus = FakeBus::default();
    let (info, s) = spawn(Box::new(TinyI2c::new(
        "thermo",
        "t1",
        0x44,
        Box::new(bus.clone()),
    )))
    .unwrap();
    assert_eq!(
        (info.vendor.as_str(), info.product.as_str()),
        ("0403", "c631")
    );
    let mut h = Host::new(s);
    let (dev, _) = h.enumerate();
    assert_eq!(u16::from_le_bytes([dev[12], dev[13]]), 0x0104);

    // 驱动探测：设延时，读功能。
    assert_eq!(h.ctrl(vendor_out(2, 10, 0, 0), &[]).status, 0);
    let f = h.ctrl(vendor_in(1, 0, 0, 4), &[]).data;
    assert_eq!(u32::from_le_bytes([f[0], f[1], f[2], f[3]]), I2C_FUNC);
    assert_eq!(
        h.ctrl(vendor_in(0, 0x1234, 0, 2), &[]).data,
        vec![0x34, 0x12]
    );

    // 其他地址：数据阶段完成，状态为没有应答，总线不动。
    let r = h.ctrl(vendor_out(4 | 1 | 2, 0, 0x50, 1), &[0x00]);
    assert_eq!(r.status, 0);
    assert_eq!(h.ctrl(vendor_in(3, 0, 0, 1), &[]).data, vec![STATUS_NAK]);
    assert!(bus.log.lock().unwrap().is_empty());

    // 写寄存器号、重复起始、读两个字节：合成一次传输。
    let r = h.ctrl(vendor_out(4 | 1, 0, 0x44, 1), &[0xfd]);
    assert_eq!(r.status, 0);
    assert_eq!(h.ctrl(vendor_in(3, 0, 0, 1), &[]).data, vec![STATUS_ACK]);
    assert!(bus.log.lock().unwrap().is_empty());
    let r = h.ctrl(vendor_in(4 | 2, 1, 0x44, 2), &[]);
    assert_eq!(r.data, vec![0xa0, 0xa1]);
    assert_eq!(h.ctrl(vendor_in(3, 0, 0, 1), &[]).data, vec![STATUS_ACK]);
    let log = bus.log.lock().unwrap().clone();
    assert_eq!(log.len(), 1);
    assert_eq!(
        log[0],
        vec![
            I2cMsg {
                read: false,
                buf: vec![0xfd]
            },
            I2cMsg {
                read: true,
                buf: vec![0xa0, 0xa1]
            }
        ]
    );

    // 十位地址等其他标志被拒；超长消息被拒。
    h.ctrl(vendor_out(4 | 1 | 2, 0x10, 0x44, 1), &[0]);
    assert_eq!(h.ctrl(vendor_in(3, 0, 0, 1), &[]).data, vec![STATUS_NAK]);
    h.ctrl(vendor_in(4 | 1 | 2, 1, 0x44, 600), &[]);
    assert_eq!(h.ctrl(vendor_in(3, 0, 0, 1), &[]).data, vec![STATUS_NAK]);

    // 写消息过多时丢弃这一批，并且可以重新开始。
    for i in 0..I2C_MAX_MSGS {
        assert_eq!(h.ctrl(vendor_out(4, 0, 0x44, 1), &[i as u8]).status, 0);
    }
    assert_eq!(h.ctrl(vendor_in(6, 1, 0x44, 1), &[]).status, EPIPE);
    assert_eq!(bus.log.lock().unwrap().len(), 1);
    assert_eq!(h.ctrl(vendor_in(7, 1, 0x44, 1), &[]).status, 0);
    assert_eq!(bus.log.lock().unwrap()[1].len(), 1);

    // 真实设备没有应答：没有这个设备；总线出错：控制传输失败（实例收到 EIO）。
    *bus.fail.lock().unwrap() = Some(libc::ENXIO);
    h.ctrl(vendor_out(4 | 1 | 2, 0, 0x44, 1), &[1]);
    assert_eq!(h.ctrl(vendor_in(3, 0, 0, 1), &[]).data, vec![STATUS_NAK]);
    *bus.fail.lock().unwrap() = Some(libc::EIO);
    assert_eq!(
        h.ctrl(vendor_out(4 | 1 | 2, 0, 0x44, 1), &[1]).status,
        EPIPE
    );
}

// ---- GPIO ----

fn get_report(h: &mut Host, id: u8, len: u16) -> Ret {
    h.ctrl(
        Setup {
            request_type: 0xa1,
            request: 1,
            value: 0x0300 | u16::from(id),
            index: 0,
            length: len,
        },
        &[],
    )
}

fn set_report(h: &mut Host, data: &[u8]) -> i32 {
    let s = Setup {
        request_type: 0x21,
        request: 9,
        value: 0x0300 | u16::from(data[0]),
        index: 0,
        length: data.len() as u16,
    };
    h.ctrl(s, data).status
}

/// 报文描述符里的（编号，长度，是否特性报文）。
fn reports(d: &[u8]) -> Vec<(u8, u8, bool)> {
    let (mut at, mut id, mut count, mut out) = (0, 0, 0, vec![]);
    while at < d.len() {
        let n = [0, 1, 2, 4][(d[at] & 3) as usize];
        match d[at] & 0xfc {
            0x84 => id = d[at + 1],
            0x94 => count = d[at + 1],
            t @ (0x80 | 0x90 | 0xb0) => out.push((id, count, t == 0xb0)),
            _ => {}
        }
        at += 1 + n;
    }
    assert_eq!(at, d.len());
    out
}

fn out_params() -> Params {
    Params {
        direction: Direction::Out,
        active_low: false,
        bias: Bias::AsIs,
        safe: 0,
        grace_secs: 0,
    }
}

#[test]
fn cp2112_probe_and_output_pin() {
    let line = Arc::new(FakeLine::default());
    let hold = Arc::new(Hold::new(out_params(), line.clone()));
    let (info, s) = spawn(Box::new(Cp2112::new("pump", "p1", hold.clone()))).unwrap();
    assert_eq!(
        (info.vendor.as_str(), info.product.as_str()),
        ("10c4", "ea90")
    );
    let mut h = Host::new(s);
    let (_, cfg) = h.enumerate();
    // usbhid 要求有中断 IN 端点；HID 描述符给出报文描述符的长度。
    assert!(cfg.windows(4).any(|w| w == [7, 5, 0x81, 3]));
    let at = cfg.windows(2).position(|w| w == [9, 0x21]).unwrap();
    let len = le16(&cfg, at + 7);
    let r = h.ctrl(
        Setup {
            request_type: 0x81,
            request: 6,
            value: 0x2200,
            index: 0,
            length: len,
        },
        &[],
    );
    assert_eq!((r.status, r.data.len()), (0, len as usize));
    let declared = reports(&r.data);

    // hid-cp2112 的探测：版本、SMBus 设置读出后写回、锁定字节。长度与报文描述符一致。
    for (id, len) in [(5u8, 3u16), (6, 14), (0x20, 2), (2, 5), (3, 2)] {
        let r = get_report(&mut h, id, 64);
        assert_eq!((r.status, r.data.len()), (0, len as usize), "报文 {id}");
        assert_eq!(r.data[0], id);
        assert!(declared.contains(&(id, len as u8 - 1, true)), "报文 {id}");
    }
    let mut smbus = get_report(&mut h, 6, 14).data;
    smbus[13] = 1;
    assert_eq!(set_report(&mut h, &smbus), 0);
    // 没有 I²C 总线，其他报文也拒绝。
    let seq = h.submit(1, false, 4, [0; 8], &[0x10, 0x90, 0, 1]);
    let r = h.read();
    assert_eq!((r.seq, r.status), (seq, EPIPE));
    assert_eq!(get_report(&mut h, 0x21, 10).status, EPIPE);

    // 设为输出，再写电平。
    assert_eq!(get_report(&mut h, 2, 5).data[1], 1);
    assert_eq!(set_report(&mut h, &[2, 1, 0xff, 0, 0]), 0);
    assert_eq!(set_report(&mut h, &[4, 0xff, 1]), 0);
    assert_eq!(*line.value.lock().unwrap(), 1);
    assert_eq!(get_report(&mut h, 3, 2).data, vec![3, 1]);
    // 改成输入、用其他引脚、长度不对都被拒。
    assert_eq!(set_report(&mut h, &[2, 0, 0xff, 0, 0]), EPIPE);
    assert_eq!(set_report(&mut h, &[2, 3, 0xff, 0, 0]), EPIPE);
    assert_eq!(set_report(&mut h, &[4, 0xff, 2]), EPIPE);
    assert_eq!(set_report(&mut h, &[4, 0xff]), EPIPE);
    let ops: Vec<String> = hold.ops().into_iter().map(|o| o.op).collect();
    assert_eq!(ops, vec!["direction", "set"]);

    // 连接断开：宽限时间为 0，立即置安全值。
    drop(h);
    let t = std::time::Instant::now();
    // 先改电平，后写操作记录。
    while hold.ops().last().unwrap().op != "safe" && t.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(hold.ops().last().unwrap().op, "safe");
    assert_eq!(*line.value.lock().unwrap(), 0);
}

#[test]
fn cp2112_late_disconnect_and_writes_do_not_affect_a_new_connection() {
    let line = Arc::new(FakeLine::default());
    let h = Arc::new(Hold::new(out_params(), line.clone()));
    let mut old = Cp2112::new("pump", "p1", h.clone());
    let mut new = Cp2112::new("pump", "p1", h.clone());
    let set = Setup {
        request_type: 0x21,
        request: 9,
        value: 0x0304,
        index: 0,
        length: 3,
    };
    old.start(Arc::new(|_| {}));
    new.start(Arc::new(|_| {}));
    new.control(&set, &[4, 1, 1]).unwrap();
    assert_eq!(old.control(&set, &[4, 0, 1]), Err(Stall));
    old.stop();
    assert!(h.connected());
    assert_eq!(*line.value.lock().unwrap(), 1);
    h.revoke();
    assert_eq!(new.control(&set, &[4, 1, 1]), Err(Stall));
    assert_eq!(*line.value.lock().unwrap(), 0);
}

#[test]
fn cp2112_input_reports_short_pulses() {
    let line = Arc::new(FakeLine::default());
    let mut p = out_params();
    p.direction = Direction::In;
    let hold = Arc::new(Hold::new(p, line.clone()));
    // 边沿线程只为占着的引脚启动；这里直接订阅。
    let (_, s) = spawn(Box::new(Cp2112::new("button", "b1", hold.clone()))).unwrap();
    let mut h = Host::new(s);
    h.enumerate();
    // 输入引脚不能改成输出，也不能写。
    assert_eq!(set_report(&mut h, &[2, 1, 0xff, 0, 0]), EPIPE);
    assert_eq!(set_report(&mut h, &[4, 0xff, 1]), EPIPE);
    assert_eq!(set_report(&mut h, &[2, 0, 0xff, 0, 0]), 0);
    let mut poll = || get_report(&mut h, 3, 2).data[1];
    assert_eq!(poll(), 0);
    let sink = hold_sink(&hold);
    // 两次读取之间按下又松开：补报高电平，内核再读一次时还是高电平。
    sink(gpio::Edge { value: 1 });
    sink(gpio::Edge { value: 0 });
    assert_eq!([poll(), poll(), poll(), poll()], [1, 1, 0, 0]);
    // 读取抢在边沿事件之前：不重复报。
    *line.value.lock().unwrap() = 1;
    assert_eq!(poll(), 1);
    sink(gpio::Edge { value: 1 });
    assert_eq!([poll(), poll()], [1, 1]);
    // 刚读到变化就变回去：内核再读一次时仍是变化后的电平，之后才是新电平。
    *line.value.lock().unwrap() = 0;
    assert_eq!(poll(), 0);
    *line.value.lock().unwrap() = 1;
    assert_eq!([poll(), poll()], [0, 1]);
    std::thread::sleep(REREAD);
    // 很久没有读取时不补报，直接给当前电平。
    sink(gpio::Edge { value: 0 });
    sink(gpio::Edge { value: 1 });
    std::thread::sleep(POLL_GAP + Duration::from_millis(50));
    assert_eq!(poll(), 1);
}

/// 取出当前的边沿接收者（测试里代替边沿线程）。
fn hold_sink(h: &Arc<Hold>) -> gpio::EdgeSink {
    let t = std::time::Instant::now();
    loop {
        if let Some(s) = h.sink() {
            return s;
        }
        assert!(t.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(10));
    }
}

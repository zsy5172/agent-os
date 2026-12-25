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

fn dln2_cmd(id: u16, echo: u16, handle: u16, payload: &[u8]) -> Vec<u8> {
    dln2_msg(id, echo, handle, payload)
}

struct Dln2Host {
    h: Host,
}

impl Dln2Host {
    /// 像 dln2 驱动一样：先排好 IN 请求，再发命令，等对应 echo 的答复。
    fn call(&mut self, id: u16, echo: u16, handle: u16, payload: &[u8]) -> (u16, Vec<u8>) {
        let seq = self.h.submit(1, true, 512, [0; 8], &[]);
        let m = dln2_cmd(id, echo, handle, payload);
        self.h.submit(1, false, m.len() as u32, [0; 8], &m);
        let mut rsp = None;
        for _ in 0..2 {
            let r = self.h.read();
            if r.seq == seq {
                rsp = Some(r.data);
            } else {
                assert_eq!(r.status, 0);
            }
        }
        let d = rsp.expect("没有答复");
        assert_eq!(le16(&d, 0) as usize, d.len());
        assert_eq!((le16(&d, 2), le16(&d, 4), le16(&d, 6)), (id, echo, handle));
        (le16(&d, 8), d[10..].to_vec())
    }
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
fn dln2_probe_and_output_pin() {
    let line = Arc::new(FakeLine::default());
    let hold = Arc::new(Hold::new(out_params(), line.clone()));
    let (info, s) = spawn(Box::new(Dln2::new("pump", "p1", 77, hold.clone()))).unwrap();
    assert_eq!(
        (info.vendor.as_str(), info.product.as_str()),
        ("a257", "2013")
    );
    let mut d = Dln2Host { h: Host::new(s) };
    let (_, cfg) = d.h.enumerate();
    assert!(cfg.windows(3).any(|w| w == [7, 5, 0x81]));

    // dln2_hw_init：型号和序列号。
    let (res, p) = d.call(CMD_GET_DEVICE_VER, 0, DLN2_HANDLE_CTRL, &[]);
    assert_eq!(
        (res, u32::from_le_bytes([p[0], p[1], p[2], p[3]])),
        (0, 0x200)
    );
    let (_, p) = d.call(CMD_GET_DEVICE_SN, 1, DLN2_HANDLE_CTRL, &[]);
    assert_eq!(u32::from_le_bytes([p[0], p[1], p[2], p[3]]), 77);
    // 其他子驱动（I²C）探测失败。
    let (res, _) = d.call(0x0201, 0, 3, &[0]);
    assert!(res > 0x80);

    // gpio-dln2：引脚数、申请、方向。
    let (_, p) = d.call(GPIO_GET_PIN_COUNT, 2, DLN2_HANDLE_GPIO, &[]);
    assert_eq!(le16(&p, 0), 1);
    assert_eq!(d.call(GPIO_PIN_ENABLE, 3, DLN2_HANDLE_GPIO, &[0, 0]).0, 0);
    let (_, p) = d.call(GPIO_PIN_GET_DIRECTION, 4, DLN2_HANDLE_GPIO, &[0, 0]);
    assert_eq!(p, vec![0, 0, 1]);
    // 引脚 1 不存在。
    assert!(d.call(GPIO_PIN_ENABLE, 5, DLN2_HANDLE_GPIO, &[1, 0]).0 > 0x80);
    // 改成输入被拒，设输出接受。
    assert!(
        d.call(GPIO_PIN_SET_DIRECTION, 6, DLN2_HANDLE_GPIO, &[0, 0, 0])
            .0
            > 0x80
    );
    assert_eq!(
        d.call(GPIO_PIN_SET_OUT_VAL, 7, DLN2_HANDLE_GPIO, &[0, 0, 1])
            .0,
        0
    );
    assert_eq!(
        d.call(GPIO_PIN_SET_DIRECTION, 8, DLN2_HANDLE_GPIO, &[0, 0, 1])
            .0,
        0
    );
    assert_eq!(*line.value.lock().unwrap(), 1);
    let (_, p) = d.call(GPIO_PIN_GET_OUT_VAL, 9, DLN2_HANDLE_GPIO, &[0, 0]);
    assert_eq!(p, vec![0, 0, 1]);
    let ops: Vec<String> = hold.ops().into_iter().map(|o| o.op).collect();
    assert_eq!(ops, vec!["set", "direction"]);

    // 连接断开：宽限时间为 0，立即置安全值。
    drop(d);
    let t = std::time::Instant::now();
    while *line.value.lock().unwrap() != 0 && t.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(*line.value.lock().unwrap(), 0);
    assert_eq!(hold.ops().last().unwrap().op, "safe");
}

#[test]
fn dln2_input_edges_become_events() {
    let line = Arc::new(FakeLine::default());
    let mut p = out_params();
    p.direction = Direction::In;
    let hold = Arc::new(Hold::new(p, line.clone()));
    // 边沿线程只为占着的引脚启动；这里直接订阅。
    let (_, s) = spawn(Box::new(Dln2::new("button", "b1", 1, hold.clone()))).unwrap();
    let mut d = Dln2Host { h: Host::new(s) };
    d.h.enumerate();
    // 输入引脚不能写。
    assert!(
        d.call(GPIO_PIN_SET_OUT_VAL, 1, DLN2_HANDLE_GPIO, &[0, 0, 1])
            .0
            > 0x80
    );
    *line.value.lock().unwrap() = 1;
    let (_, v) = d.call(GPIO_PIN_GET_VAL, 2, DLN2_HANDLE_GPIO, &[0, 0]);
    assert_eq!(v, vec![0, 0, 1]);
    // 打开双边沿事件，送出一次下降沿。
    assert_eq!(
        d.call(
            GPIO_PIN_SET_EVENT_CFG,
            3,
            DLN2_HANDLE_GPIO,
            &[0, 0, 1, 0, 0]
        )
        .0,
        0
    );
    let seq = d.h.submit(1, true, 512, [0; 8], &[]);
    // 模拟边沿线程送来的边沿。
    let sink = hold_sink(&hold);
    sink(gpio::Edge { value: 0 });
    let r = d.h.read();
    assert_eq!(r.seq, seq);
    let m = r.data;
    assert_eq!(
        (le16(&m, 0) as usize, le16(&m, 2), le16(&m, 6)),
        (m.len(), GPIO_CONDITION_MET_EV, DLN2_HANDLE_EVENT)
    );
    // 计数、类型、引脚、电平。
    assert_eq!(&m[8..], &[1, 0, 1, 0, 0, 0]);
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

//! USB/IP 来源（24 第 5 批，hardware.md 的“USB/IP 来源”）：节点代替来源充当 A，自己完成
//! 导入阶段（`OP_REQ_DEVLIST`、`OP_REQ_IMPORT`），之后只转发数据阶段。报文为大端。

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::host::DeviceInfo;

const VERSION: u16 = 0x0111;
const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REP_DEVLIST: u16 = 0x0005;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;
/// 一台设备的信息：路径 256、总线号 32、其余 24 字节。
const DEVICE: usize = 256 + 32 + 24;
/// 设备列表最多读这么多台（自定）。
const MAX_DEVICES: u32 = 256;
const TIMEOUT: Duration = Duration::from_secs(5);

/// 管理员登记的来源。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub host: String,
    pub port: u16,
    pub busid: String,
}

impl Source {
    /// 硬件 ID。
    pub fn key(&self) -> String {
        super::hw_id(
            "usb",
            &format!("usbip:{}:{}:{}", self.host, self.port, self.busid),
        )
    }

    /// 地址只能是主机名或 IP，总线号形如 `1-1.2`。
    pub fn valid(&self) -> bool {
        valid_address(&self.host, self.port) && valid_busid(&self.busid)
    }
}

pub(crate) fn valid_address(host: &str, port: u16) -> bool {
    port != 0
        && !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
}

fn valid_busid(busid: &str) -> bool {
    !busid.is_empty()
        && busid.len() < 32
        && busid
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'.'))
}

fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let addr = (host, port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::other("地址解析不到"))?;
    let s = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    s.set_read_timeout(Some(TIMEOUT))?;
    s.set_write_timeout(Some(TIMEOUT))?;
    s.set_nodelay(true)?;
    Ok(s)
}

/// 已登记的来源：导出时连同登记时的厂商号和产品号一起交给节点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registered {
    #[serde(flatten)]
    pub source: Source,
    pub vendor: String,
    pub product: String,
}

/// 来源上一台设备的摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    pub busid: String,
    pub vendor: String,
    pub product: String,
    pub speed: u32,
    /// 各接口的类、子类、协议（两位十六进制）。
    pub interfaces: Vec<(String, String, String)>,
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn op_header(code: u16) -> Vec<u8> {
    let mut v = VERSION.to_be_bytes().to_vec();
    v.extend_from_slice(&code.to_be_bytes());
    v.extend_from_slice(&0u32.to_be_bytes());
    v
}

fn read_reply_header(r: &mut impl Read, code: u16) -> io::Result<()> {
    let mut h = [0u8; 8];
    r.read_exact(&mut h)?;
    if be16(&h, 2) != code {
        return Err(io::Error::other("来源的答复类型不对"));
    }
    if be32(&h, 4) != 0 {
        return Err(io::Error::other(format!(
            "来源拒绝了请求（状态 {}）",
            be32(&h, 4)
        )));
    }
    Ok(())
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).to_string()
}

/// 设备信息的 312 字节：总线号字符串、总线号、设备号、速度、厂商号、产品号……
fn parse_device(d: &[u8]) -> (String, u32, u32, u32, String, String, u8) {
    (
        cstr(&d[256..288]),
        be32(d, 288),
        be32(d, 292),
        be32(d, 296),
        format!("{:04x}", be16(d, 300)),
        format!("{:04x}", be16(d, 302)),
        d[311],
    )
}

/// 列出来源上的设备。
pub fn devlist(rw: &mut (impl Read + Write)) -> io::Result<Vec<Remote>> {
    rw.write_all(&op_header(OP_REQ_DEVLIST))?;
    read_reply_header(rw, OP_REP_DEVLIST)?;
    let mut n = [0u8; 4];
    rw.read_exact(&mut n)?;
    let n = u32::from_be_bytes(n);
    if n > MAX_DEVICES {
        return Err(io::Error::other("来源列出的设备太多"));
    }
    let mut out = Vec::new();
    for _ in 0..n {
        let mut d = [0u8; DEVICE];
        rw.read_exact(&mut d)?;
        let (busid, _, _, speed, vendor, product, nif) = parse_device(&d);
        let mut interfaces = Vec::new();
        for _ in 0..nif {
            let mut i = [0u8; 4];
            rw.read_exact(&mut i)?;
            interfaces.push((
                format!("{:02x}", i[0]),
                format!("{:02x}", i[1]),
                format!("{:02x}", i[2]),
            ));
        }
        out.push(Remote {
            busid,
            vendor,
            product,
            speed,
            interfaces,
        });
    }
    Ok(out)
}

/// 导入一台设备：答复设备信息，之后连接上是数据阶段。
pub fn import(rw: &mut (impl Read + Write), busid: &str) -> io::Result<DeviceInfo> {
    let mut req = op_header(OP_REQ_IMPORT);
    let mut b = [0u8; 32];
    b[..busid.len().min(31)].copy_from_slice(&busid.as_bytes()[..busid.len().min(31)]);
    req.extend_from_slice(&b);
    rw.write_all(&req)?;
    read_reply_header(rw, OP_REP_IMPORT)?;
    let mut d = [0u8; DEVICE];
    rw.read_exact(&mut d)?;
    let (got, busnum, devnum, speed, vendor, product, _) = parse_device(&d);
    if got != busid {
        return Err(io::Error::other("来源导入的不是这个总线号"));
    }
    Ok(DeviceInfo {
        busnum,
        devnum,
        speed,
        vendor,
        product,
    })
}

/// 供管理员选择的条目。节点只向 Main 返回登记所需的字段。
#[derive(Serialize, Deserialize)]
pub(crate) struct ListedDevice {
    busid: String,
    vendor: u16,
    product: u16,
}

pub(crate) fn list(host: &str, port: u16) -> io::Result<Vec<ListedDevice>> {
    devlist(&mut connect(host, port)?)?
        .into_iter()
        .filter(|d| valid_busid(&d.busid))
        .map(|d| {
            Ok(ListedDevice {
                busid: d.busid,
                vendor: u16::from_str_radix(&d.vendor, 16).map_err(io::Error::other)?,
                product: u16::from_str_radix(&d.product, 16).map_err(io::Error::other)?,
            })
        })
        .collect()
}

/// 探测：连上来源，在设备列表里找这个总线号。
pub fn probe(src: &Source) -> io::Result<Remote> {
    let mut s = connect(&src.host, src.port)?;
    devlist(&mut s)?
        .into_iter()
        .find(|d| d.busid == src.busid)
        .ok_or_else(|| io::Error::other(format!("来源上没有总线号 {}", src.busid)))
}

/// 导出：导入后把 TCP 连接接到一对 Unix 套接字的一端，返回另一端。厂商号和产品号须与
/// 登记时一致。
pub fn export(src: &Source, vendor: &str, product: &str) -> io::Result<(DeviceInfo, UnixStream)> {
    let mut tcp = connect(&src.host, src.port)?;
    let info = import(&mut tcp, &src.busid)?;
    if info.vendor != vendor || info.product != product {
        return Err(io::Error::other("来源上的设备与登记时不同"));
    }
    tcp.set_read_timeout(None)?;
    tcp.set_write_timeout(None)?;
    let (ours, theirs) = UnixStream::pair()?;
    let (mut t1, mut t2) = (tcp.try_clone()?, tcp);
    let (mut u1, mut u2) = (theirs.try_clone()?, theirs);
    std::thread::spawn(move || {
        let _ = io::copy(&mut t1, &mut u1);
        let _ = u1.shutdown(std::net::Shutdown::Both);
    });
    std::thread::spawn(move || {
        let _ = io::copy(&mut u2, &mut t2);
        let _ = t2.shutdown(std::net::Shutdown::Both);
    });
    Ok((info, ours))
}

/// 测试用：在本机端口上扮演一个 `usbipd`，有一台设备。导入后回显数据阶段的字节。
pub fn fake_server(
    busid: &str,
    vendor: u16,
    product: u16,
) -> io::Result<(u16, std::thread::JoinHandle<()>)> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = l.local_addr()?.port();
    let busid = busid.to_string();
    let h = std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { return };
            let busid = busid.clone();
            std::thread::spawn(move || {
                let mut h = [0u8; 8];
                if s.read_exact(&mut h).is_err() {
                    return;
                }
                let mut dev = [0u8; DEVICE];
                dev[256..256 + busid.len()].copy_from_slice(busid.as_bytes());
                dev[288..292].copy_from_slice(&3u32.to_be_bytes());
                dev[292..296].copy_from_slice(&4u32.to_be_bytes());
                dev[296..300].copy_from_slice(&2u32.to_be_bytes());
                dev[300..302].copy_from_slice(&vendor.to_be_bytes());
                dev[302..304].copy_from_slice(&product.to_be_bytes());
                dev[311] = 1;
                match be16(&h, 2) {
                    OP_REQ_DEVLIST => {
                        let mut r = VERSION.to_be_bytes().to_vec();
                        r.extend_from_slice(&OP_REP_DEVLIST.to_be_bytes());
                        r.extend_from_slice(&0u32.to_be_bytes());
                        r.extend_from_slice(&1u32.to_be_bytes());
                        r.extend_from_slice(&dev);
                        r.extend_from_slice(&[0xff, 0, 0, 0]);
                        let _ = s.write_all(&r);
                    }
                    OP_REQ_IMPORT => {
                        let mut b = [0u8; 32];
                        if s.read_exact(&mut b).is_err() {
                            return;
                        }
                        let ok = cstr(&b) == busid;
                        let mut r = VERSION.to_be_bytes().to_vec();
                        r.extend_from_slice(&OP_REP_IMPORT.to_be_bytes());
                        r.extend_from_slice(&u32::from(!ok).to_be_bytes());
                        if ok {
                            r.extend_from_slice(&dev);
                        }
                        if s.write_all(&r).is_err() || !ok {
                            return;
                        }
                        let _ = s.write_all(b"usbip-source-device");
                        let mut buf = [0u8; 4096];
                        while let Ok(n) = s.read(&mut buf) {
                            if n == 0 || s.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            });
        }
    });
    Ok((port, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_and_import_against_fake_server() {
        let (port, _h) = fake_server("1-1.2", 0x0403, 0x6001).unwrap();
        let src = Source {
            host: "127.0.0.1".into(),
            port,
            busid: "1-1.2".into(),
        };
        assert!(src.valid());
        let d = probe(&src).unwrap();
        assert_eq!(
            (d.vendor.as_str(), d.product.as_str(), d.speed),
            ("0403", "6001", 2)
        );
        assert_eq!(d.interfaces, vec![("ff".into(), "00".into(), "00".into())]);
        let (info, mut s) = export(&src, "0403", "6001").unwrap();
        assert_eq!((info.busnum, info.devnum), (3, 4));
        let mut buf = [0u8; 19];
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"usbip-source-device");
        s.write_all(b"ping").unwrap();
        let mut p = [0u8; 4];
        s.read_exact(&mut p).unwrap();
        assert_eq!(&p, b"ping");

        // 总线号不对、设备不同。
        let bad = Source {
            busid: "2-1".into(),
            ..src.clone()
        };
        assert!(probe(&bad).is_err());
        assert!(export(&bad, "0403", "6001").is_err());
        assert!(export(&src, "0403", "6015").is_err());
        assert!(
            !Source {
                host: "a b".into(),
                ..src.clone()
            }
            .valid()
        );
        assert!(
            !Source {
                busid: "1-1;x".into(),
                ..src
            }
            .valid()
        );
    }
}

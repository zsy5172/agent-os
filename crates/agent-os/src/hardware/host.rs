//! 两端节点对本机内核的操作（24，hardware.md 的“两端的内核接口”）：A 用 `usbip-host`
//! 导出，B 用 `vhci-hcd` 挂入。模拟驱动用 [`FakeHost`]，供测试记录调用和搬运字节。

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::usbip::Before;

/// A 交给 B 的设备信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub busnum: u32,
    pub devnum: u32,
    /// USB/IP 的速度编号：1 低速、2 全速、3 高速、5 超速、6 超速+。
    pub speed: u32,
    pub vendor: String,
    pub product: String,
}

impl DeviceInfo {
    pub fn devid(&self) -> u32 {
        (self.busnum << 16) | (self.devnum & 0xffff)
    }
}

fn is_cp2112(info: &DeviceInfo) -> bool {
    info.vendor == "10c4" && info.product == "ea90"
}

/// 速度文字（sysfs 的 Mbps）对应的 USB/IP 编号。
pub fn speed_code(mbps: &str) -> u32 {
    match mbps {
        "1.5" => 1,
        "12" => 2,
        "480" => 3,
        "5000" => 5,
        "10000" | "20000" => 6,
        _ => 2,
    }
}

/// B 一侧允许授权的接口：不放行网卡类接口和无线控制器类。HID 放行，但要先能让它在宿主上
/// 不作为键盘、鼠标使用，见 [`quiet_inputs`]。
pub fn interface_allowed(class: &str, subclass: &str, protocol: &str) -> bool {
    class != "e0" && !super::is_net_class(class, subclass, protocol)
}

pub trait UsbHost: Send + Sync {
    /// A：导出硬件，返回设备信息和接到内核的套接字。
    fn export(&self, key: &str) -> io::Result<(DeviceInfo, UnixStream)>;
    /// A：宿主上由驱动建了网卡的接口：当前的配置号和接口号。导出之前调用。
    fn net_interfaces(&self, key: &str) -> Option<(u8, Vec<u8>)> {
        let _ = key;
        None
    }
    /// A：收回导出，原驱动接回。
    fn release(&self, key: &str);
    /// B：把设备交给内核的一个空闲端口，返回端口和接到内核的套接字。不等设备出现：设备要
    /// 靠这条套接字上的数据才能完成枚举，调用方要立即开始搬运，同时调用 [`UsbHost::settle`]。
    fn attach(&self, info: &DeviceInfo) -> io::Result<(u32, UnixStream)>;
    /// B：等端口上的设备枚举完，核对厂商号和产品号，授权允许的接口，等设备文件出现，返回
    /// 设备文件名。会阻塞，设备断开时返回错误。
    fn settle(&self, info: &DeviceInfo, port: u32) -> io::Result<Vec<String>>;
    /// B：让端口上设备的键盘、鼠标输入在宿主上失效的操作，把设备的数据交给内核之前执行。
    fn quiet(&self, port: u32) -> Before {
        let _ = port;
        Arc::new(|| Ok(()))
    }
    /// B：断开挂入的设备。
    fn detach(&self, port: u32);
    /// 同一节点：不经过 USB/IP，直接给出硬件的设备文件名。它的键盘、鼠标输入在宿主上失效，
    /// 直到 [`UsbHost::release`]。
    fn local_nodes(&self, key: &str) -> io::Result<Vec<String>>;
}

fn write_sys(p: &Path, v: &str) -> io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(p)
        .and_then(|mut f| f.write_all(v.as_bytes()))
        .map_err(|e| io::Error::new(e.kind(), format!("写 {} 失败：{e}", p.display())))
}

fn read_sys(p: &Path) -> Option<String> {
    let mut s = String::new();
    std::fs::File::open(p).ok()?.read_to_string(&mut s).ok()?;
    Some(s.trim().to_string())
}

fn modprobe(m: &str) -> io::Result<()> {
    let st = std::process::Command::new("modprobe")
        .arg(m)
        .stdin(std::process::Stdio::null())
        .status()?;
    if !st.success() {
        return Err(io::Error::other(format!("无法加载内核模块 {m}")));
    }
    Ok(())
}

// ---- 输入设备 ----
//
// 容器和宿主共用内核：HID 接口一旦有驱动，按键会进宿主的控制台，电源键、Ctrl+Alt+Del 会
// 关掉宿主。内核的 `inhibited`（5.11 起）让输入设备不再送出事件，`/dev/hidraw*` 不受影响。

fn kernel_at_least(release: &str, want: (u32, u32)) -> bool {
    let mut n = release
        .split(|c: char| !c.is_ascii_digit())
        .map(|x| x.parse().unwrap_or(0));
    (n.next().unwrap_or(0), n.next().unwrap_or(0)) >= want
}

/// 让挂入的一台设备（其他节点传来、供容器使用）的输入在宿主上全部失效。
///
/// 除了刚挂入时，USB 复位、换驱动、无线接收器新配对都会再建输入设备，所以每次把设备的
/// 数据交给内核之前都要调用（[`UsbHost::quiet`]）。`seen` 是这台设备已经看过的，平时只列
/// 一次目录；`busid` 给出设备在本机的总线号，只在出现新的输入设备时用。
fn quiet_inputs(
    class: &Path,
    seen: &Mutex<BTreeSet<String>>,
    busid: impl Fn() -> io::Result<Option<String>>,
) -> io::Result<()> {
    let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    let mut now = BTreeSet::new();
    let entries = match std::fs::read_dir(class) {
        Ok(v) => v,
        // 输入子系统还没有加载。
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("input") {
            continue;
        }
        if !seen.contains(&name)
            && let Ok(p) = std::fs::canonicalize(e.path())
            && super::is_attached(&p)
        {
            let Some(id) = busid()? else {
                continue;
            };
            if p.components().any(|c| c.as_os_str() == id.as_str()) {
                // 内核先建目录的链接，后建开关，这时还没有事件。下次再看。
                if !p.join("inhibited").exists() {
                    continue;
                }
                set_inhibited(&p, true)?;
            }
        }
        now.insert(name);
    }
    *seen = now;
    Ok(())
}

/// 内核没有这个开关，或设备刚好消失时不算错。
fn set_inhibited(input: &Path, on: bool) -> io::Result<()> {
    let f = input.join("inhibited");
    let v = if on { "1" } else { "0" };
    match read_sys(&f) {
        Some(x) if x != v => match write_sys(&f, v) {
            Err(e) if f.exists() => Err(e),
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

/// 设备下面的输入设备目录（`inputN`）。不跟随符号链接。
fn inputs(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    if depth > 8 {
        return;
    }
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let p = e.path();
        if e.file_name().to_string_lossy().starts_with("input") && p.join("inhibited").exists() {
            out.push(p);
        } else {
            inputs(&p, depth + 1, out);
        }
    }
}

/// 让本机的一台设备的输入在宿主上失效或恢复。
fn inhibit(dev: &Path, on: bool) -> io::Result<()> {
    let mut found = Vec::new();
    inputs(dev, 0, &mut found);
    found.iter().try_for_each(|p| set_inhibited(p, on))
}

/// 真实内核。
pub struct SysHost {
    pub cfg: super::HardwareConfig,
    /// 宿主上挂入时只授权允许的接口（容器）；虚拟机里的 daemon 授权全部接口。
    pub restrict: bool,
}

/// 挂入后等设备枚举完、等设备文件出现，各自最多等这么久（自定）。跨 WiFi 时枚举要一两秒。
const SETTLE: Duration = Duration::from_secs(10);
/// 设备文件的数量在这段时间里不变，才算全部出现（自定）。
const STABLE: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(100);
const USB: &str = "/sys/bus/usb";
const VHCI: &str = "/sys/devices/platform/vhci_hcd.0";

impl SysHost {
    fn device(&self, key: &str) -> io::Result<super::Device> {
        super::catalog(&self.cfg, false)
            .devices
            .into_iter()
            .find(|d| d.id == key)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "硬件已不在"))
    }

    /// vhci 的根集线器（`usbN`）。
    fn vhci_roots() -> Vec<PathBuf> {
        let base = Path::new("/sys/devices/platform");
        std::fs::read_dir(base)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("vhci_hcd"))
            .flat_map(|e| {
                std::fs::read_dir(e.path())
                    .into_iter()
                    .flatten()
                    .filter_map(|x| x.ok())
                    .filter(|x| x.file_name().to_string_lossy().starts_with("usb"))
                    .map(|x| x.path())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// 空闲端口：高速及以下用 `hs`，超速用 `ss`。
    fn free_port(speed: u32) -> io::Result<u32> {
        let want = if speed >= 5 { "ss" } else { "hs" };
        Self::vhci_status()?
            .iter()
            .find_map(|t| parse_free_port(t, want))
            .ok_or_else(|| io::Error::other("虚拟 USB 控制器没有空闲端口"))
    }

    /// 各控制器的 `status` 文件。
    fn vhci_status() -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        for e in std::fs::read_dir("/sys/devices/platform")?.flatten() {
            if !e.file_name().to_string_lossy().starts_with("vhci_hcd") {
                continue;
            }
            for f in std::fs::read_dir(e.path())?.flatten() {
                if f.file_name().to_string_lossy().starts_with("status") {
                    out.push(read_sys(&f.path()).unwrap_or_default());
                }
            }
        }
        Ok(out)
    }

    /// 端口上的设备目录。还没有枚举完时为空，端口已经空闲（设备断开）时报错。
    fn port_device(port: u32) -> io::Result<Option<PathBuf>> {
        for t in Self::vhci_status()? {
            match parse_port(&t, port) {
                Some(PortState::Free) => return Err(io::Error::other("设备在挂入途中断开")),
                Some(PortState::Used(busid)) => {
                    let p = Path::new(USB).join("devices").join(busid);
                    return Ok(p.join("idProduct").exists().then_some(p));
                }
                Some(PortState::Pending) => return Ok(None),
                None => {}
            }
        }
        Ok(None)
    }
}

/// vhci 一个端口的状态。
#[derive(Debug, PartialEq)]
pub enum PortState {
    Free,
    /// 已接上，内核还没有给设备分配地址。
    Pending,
    /// 设备在本机的总线号，例如 `7-1`。
    Used(String),
}

/// 从 vhci 的 `status` 找某个端口的状态。
pub fn parse_port(status: &str, port: u32) -> Option<PortState> {
    status.lines().skip(1).find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() < 3 || f[1].parse() != Ok(port) {
            return None;
        }
        Some(match f[2] {
            "004" => PortState::Free,
            "006" => match f.get(6) {
                Some(b) if *b != "0-0" => PortState::Used(b.to_string()),
                _ => PortState::Pending,
            },
            _ => PortState::Pending,
        })
    })
}

/// 从 vhci 的 `status` 找空闲端口（状态 004）。
pub fn parse_free_port(status: &str, hub: &str) -> Option<u32> {
    status.lines().skip(1).find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        (f.len() >= 3 && f[0] == hub && f[2] == "004")
            .then(|| f[1].parse().ok())
            .flatten()
    })
}

impl UsbHost for SysHost {
    fn net_interfaces(&self, key: &str) -> Option<(u8, Vec<u8>)> {
        let d = self.device(key).ok()?;
        let dev = Path::new(USB).join("devices").join(d.busid.as_ref()?);
        let config = read_sys(&dev.join("bConfigurationValue"))?.parse().ok()?;
        let nets: Vec<u8> = d
            .interfaces
            .iter()
            .filter(|i| i.net)
            .map(|i| i.number)
            .collect();
        (!nets.is_empty()).then_some((config, nets))
    }

    fn export(&self, key: &str) -> io::Result<(DeviceInfo, UnixStream)> {
        let d = self.device(key)?;
        let busid = d
            .busid
            .clone()
            .ok_or_else(|| io::Error::other("硬件不是 USB 设备"))?;
        let nodes: Vec<String> = d.interfaces.iter().flat_map(|i| i.nodes.clone()).collect();
        if let Some(p) = super::opened_by(Path::new("/"), &nodes) {
            return Err(io::Error::other(format!("已被 {p} 打开")));
        }
        modprobe("usbip-host")?;
        let dev = Path::new(USB).join("devices").join(&busid);
        if dev.join("driver").exists() {
            write_sys(&dev.join("driver/unbind"), &busid)?;
        }
        let drv = Path::new(USB).join("drivers/usbip-host");
        write_sys(&drv.join("match_busid"), &format!("add {busid}"))?;
        write_sys(&drv.join("bind"), &busid)?;
        let info = DeviceInfo {
            busnum: read_sys(&dev.join("busnum"))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            devnum: read_sys(&dev.join("devnum"))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            speed: speed_code(&read_sys(&dev.join("speed")).unwrap_or_default()),
            vendor: d.vendor.clone().unwrap_or_default(),
            product: d.product.clone().unwrap_or_default(),
        };
        let (kernel, ours) = UnixStream::pair()?;
        write_sys(&dev.join("usbip_sockfd"), &kernel.as_raw_fd().to_string())?;
        drop(kernel);
        Ok((info, ours))
    }

    fn release(&self, key: &str) {
        let Ok(d) = self.device(key) else {
            return;
        };
        let Some(busid) = d.busid else {
            return;
        };
        let dev = Path::new(USB).join("devices").join(&busid);
        let drv = Path::new(USB).join("drivers/usbip-host");
        let _ = write_sys(&dev.join("usbip_sockfd"), "-1");
        let _ = write_sys(&drv.join("unbind"), &busid);
        let _ = write_sys(&drv.join("match_busid"), &format!("del {busid}"));
        let _ = write_sys(&Path::new(USB).join("drivers_probe"), &busid);
        // 同一节点的容器用过：键盘、鼠标在宿主上恢复。
        let _ = inhibit(&dev, false);
    }

    fn attach(&self, info: &DeviceInfo) -> io::Result<(u32, UnixStream)> {
        modprobe("vhci-hcd")?;
        // 模拟的 I²C 适配器：实例要用 /dev/i2c-*（24 第 3 批）。
        if info.vendor == "0403" && info.product == "c631" {
            let _ = modprobe("i2c-dev");
        }
        // CP2112：节点模拟的 GPIO 用这个型号。先加载驱动，免得通用 HID 驱动先接上再换。
        if is_cp2112(info) {
            let _ = modprobe("hid-cp2112");
            let _ = modprobe("i2c-dev");
        }
        // 设备先不授权，核对过厂商号和产品号再放行。虚拟机授权全部接口，由内核自行加载驱动。
        let interfaces = if self.restrict { "0" } else { "1" };
        for root in Self::vhci_roots() {
            let _ = write_sys(&root.join("authorized_default"), "0");
            let _ = write_sys(&root.join("interface_authorized_default"), interfaces);
        }
        // 找空闲端口和占用它之间不能插进另一次挂入。
        static PORTS: Mutex<()> = Mutex::new(());
        let _g = PORTS.lock().unwrap_or_else(|e| e.into_inner());
        let port = Self::free_port(info.speed)?;
        let (kernel, ours) = UnixStream::pair()?;
        write_sys(
            &Path::new(VHCI).join("attach"),
            &format!(
                "{port} {} {} {}",
                kernel.as_raw_fd(),
                info.devid(),
                info.speed
            ),
        )?;
        Ok((port, ours))
    }

    fn settle(&self, info: &DeviceInfo, port: u32) -> io::Result<Vec<String>> {
        // 等新设备出现，核对厂商号和产品号。
        let deadline = Instant::now() + SETTLE;
        let dev = loop {
            if let Some(p) = Self::port_device(port)? {
                break p;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other("挂入后没有出现设备"));
            }
            std::thread::sleep(POLL);
        };
        let vid = read_sys(&dev.join("idVendor")).unwrap_or_default();
        let pid = read_sys(&dev.join("idProduct")).unwrap_or_default();
        if vid != info.vendor || pid != info.product {
            return Err(io::Error::other(format!(
                "对端送来的设备 {vid}:{pid} 与启用时的 {}:{} 不符",
                info.vendor, info.product
            )));
        }
        let release = read_sys(Path::new("/proc/sys/kernel/osrelease")).unwrap_or_default();
        let hid = !self.restrict || kernel_at_least(&release, (5, 11));
        if !hid {
            tracing::warn!(
                "内核 {release} 早于 5.11，不能让键盘、鼠标在宿主上失效，不放行 HID 接口"
            );
        }
        write_sys(&dev.join("authorized"), "1")?;
        let name = dev
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut allowed = Vec::new();
        for e in std::fs::read_dir(&dev)?.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if !n.starts_with(&format!("{name}:")) {
                continue;
            }
            let ip = e.path();
            let c = read_sys(&ip.join("bInterfaceClass")).unwrap_or_default();
            let s = read_sys(&ip.join("bInterfaceSubClass")).unwrap_or_default();
            let p = read_sys(&ip.join("bInterfaceProtocol")).unwrap_or_default();
            if !self.restrict || (interface_allowed(&c, &s, &p) && (hid || c != "03")) {
                write_sys(&ip.join("authorized"), "1")?;
                allowed.push(ip);
            }
        }
        // 授权接口后内核不会自己匹配驱动。先全部授权再逐个匹配：声卡、ACM 串口的驱动从
        // 控制接口开始，会一并占用后面的接口。
        allowed.sort();
        for ip in &allowed {
            if let Some(n) = ip.file_name().filter(|_| !ip.join("driver").exists()) {
                let _ = write_sys(&Path::new(USB).join("drivers_probe"), &n.to_string_lossy());
            }
        }
        // 等允许的接口下出现设备文件。有多个时会先后出现，数量稳定后才算完。
        let quiet = self.quiet(port);
        let deadline = Instant::now() + SETTLE;
        let mut last = (Vec::new(), Instant::now());
        // CP2112 的 GPIO 控制器出现得比 hidraw 晚。
        let gpio = is_cp2112(info);
        let emulated = read_sys(&dev.join("manufacturer")).as_deref() == Some(super::emul::MAKER);
        loop {
            Self::port_device(port)?;
            quiet()?;
            let mut found = Vec::new();
            for ip in &allowed {
                super::find_nodes(ip, 0, &mut found);
            }
            let has_gpio = found.iter().any(|(s, _)| s == "gpio");
            let nodes: Vec<String> = found
                .into_iter()
                // 节点模拟的 GPIO：只用 GPIO 控制器，不用附带的 I²C 总线和 hidraw。
                .filter(|(s, _)| s != "net" && (s == "gpio" || !(gpio && emulated)))
                .map(|(_, n)| n)
                .collect();
            if nodes != last.0 {
                last = (nodes, Instant::now());
            }
            let ready = !last.0.is_empty() && (has_gpio || !gpio);
            if ready && last.1.elapsed() >= STABLE {
                return Ok(last.0);
            }
            if Instant::now() >= deadline {
                if gpio && emulated {
                    return Err(io::Error::other("内核没有 hid-cp2112 驱动，不能使用 GPIO"));
                }
                return Ok(last.0);
            }
            std::thread::sleep(POLL);
        }
    }

    fn quiet(&self, port: u32) -> Before {
        if !self.restrict {
            return Arc::new(|| Ok(()));
        }
        let seen = Mutex::new(BTreeSet::new());
        Arc::new(move || {
            quiet_inputs(Path::new("/sys/class/input"), &seen, || {
                let dev = SysHost::port_device(port)?;
                Ok(dev.and_then(|d| Some(d.file_name()?.to_string_lossy().to_string())))
            })
        })
    }

    fn detach(&self, port: u32) {
        let _ = write_sys(&Path::new(VHCI).join("detach"), &port.to_string());
    }

    fn local_nodes(&self, key: &str) -> io::Result<Vec<String>> {
        let d = self.device(key)?;
        if let Some(b) = &d.busid {
            inhibit(&Path::new(USB).join("devices").join(b), true)?;
        }
        Ok(d.interfaces
            .iter()
            .filter(|i| interface_allowed(&i.class, &i.subclass, &i.protocol))
            .flat_map(|i| i.nodes.clone())
            .collect())
    }
}

/// 模拟的内核：导出时写一段问候并回显，挂入时记下收到的字节。
#[derive(Default)]
pub struct FakeHost {
    pub events: Mutex<Vec<String>>,
}

/// 模拟导出的设备一侧发出的第一段字节。
pub const FAKE_GREETING: &[u8] = b"fake-usbip-device";

impl FakeHost {
    fn log(&self, e: String) {
        self.events
            .lock()
            .unwrap_or_else(|x| x.into_inner())
            .push(e);
    }
    pub fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(|x| x.into_inner())
            .clone()
    }
}

/// 模拟目录里的设备：厂商号、产品号和设备文件。不在目录里的用 FTDI 串口。
fn sim_device(key: &str) -> (String, String, Vec<String>) {
    super::simulated()
        .0
        .into_iter()
        .find(|d| d.id == key)
        .map(|d| {
            (
                d.vendor.unwrap_or_else(|| "0403".into()),
                d.product.unwrap_or_else(|| "6001".into()),
                d.interfaces.into_iter().flat_map(|i| i.nodes).collect(),
            )
        })
        .unwrap_or_else(|| ("0403".into(), "6001".into(), vec!["ttyUSB0".into()]))
}

impl UsbHost for FakeHost {
    fn export(&self, key: &str) -> io::Result<(DeviceInfo, UnixStream)> {
        let (dev, ours) = UnixStream::pair()?;
        self.log(format!("export {key}"));
        std::thread::spawn(move || {
            let mut dev = dev;
            let _ = dev.write_all(FAKE_GREETING);
            let mut buf = [0u8; 4096];
            while let Ok(n) = dev.read(&mut buf) {
                if n == 0 || dev.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        });
        let (vendor, product, _) = sim_device(key);
        Ok((
            DeviceInfo {
                busnum: 1,
                devnum: 2,
                speed: 2,
                vendor,
                product,
            },
            ours,
        ))
    }

    fn release(&self, key: &str) {
        self.log(format!("release {key}"));
    }

    fn attach(&self, info: &DeviceInfo) -> io::Result<(u32, UnixStream)> {
        let (kernel, ours) = UnixStream::pair()?;
        self.log(format!("attach {}:{}", info.vendor, info.product));
        let me: &'static FakeHost = fake();
        std::thread::spawn(move || {
            let mut k = kernel;
            let mut buf = [0u8; 4096];
            while let Ok(n) = k.read(&mut buf) {
                if n == 0 {
                    break;
                }
                me.log(format!("bytes {}", String::from_utf8_lossy(&buf[..n])));
            }
        });
        Ok((0, ours))
    }

    fn settle(&self, info: &DeviceInfo, _port: u32) -> io::Result<Vec<String>> {
        // 模拟的 U 盘出现块设备。
        Ok(if info.product == "5583" {
            vec!["sda".into()]
        } else {
            vec!["ttyUSB0".into()]
        })
    }

    fn detach(&self, port: u32) {
        self.log(format!("detach {port}"));
    }

    fn local_nodes(&self, key: &str) -> io::Result<Vec<String>> {
        self.log(format!("local {key}"));
        Ok(sim_device(key).2)
    }
}

/// 进程内唯一的模拟内核（模拟驱动的 Main 和测试里的节点共用，事件按硬件 ID 区分）。
pub fn fake() -> &'static FakeHost {
    static F: std::sync::OnceLock<FakeHost> = std::sync::OnceLock::new();
    F.get_or_init(FakeHost::default)
}

/// 指向进程内模拟内核的句柄。
pub struct Shared;

impl UsbHost for Shared {
    fn export(&self, key: &str) -> io::Result<(DeviceInfo, UnixStream)> {
        fake().export(key)
    }
    fn release(&self, key: &str) {
        fake().release(key)
    }
    fn attach(&self, info: &DeviceInfo) -> io::Result<(u32, UnixStream)> {
        fake().attach(info)
    }
    fn settle(&self, info: &DeviceInfo, port: u32) -> io::Result<Vec<String>> {
        fake().settle(info, port)
    }
    fn detach(&self, port: u32) {
        fake().detach(port)
    }
    fn local_nodes(&self, key: &str) -> io::Result<Vec<String>> {
        fake().local_nodes(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vhci_status_and_rules() {
        let st = "hub port sta spd dev      sockfd local_busid\n\
                  hs  0000 006 002 00010002 000005 1-1\n\
                  hs  0001 004 000 00000000 000000 0-0\n\
                  ss  0008 004 000 00000000 000000 0-0\n";
        assert_eq!(parse_free_port(st, "hs"), Some(1));
        assert_eq!(parse_free_port(st, "ss"), Some(8));
        assert_eq!(parse_free_port("hub port sta\n", "hs"), None);
        assert_eq!(parse_port(st, 0), Some(PortState::Used("1-1".into())));
        assert_eq!(parse_port(st, 1), Some(PortState::Free));
        assert_eq!(parse_port(st, 9), None);
        let st = "hub port sta spd dev      sockfd local_busid\n\
                  hs  0002 005 000 00000000 000000 0-0\n";
        assert_eq!(parse_port(st, 2), Some(PortState::Pending));
        assert_eq!(speed_code("480"), 3);
        assert_eq!(speed_code("5000"), 5);
        let d = DeviceInfo {
            busnum: 3,
            devnum: 7,
            speed: 3,
            vendor: String::new(),
            product: String::new(),
        };
        assert_eq!(d.devid(), 0x0003_0007);
        assert!(interface_allowed("ff", "00", "00"));
        assert!(interface_allowed("02", "02", "01"), "ACM 串口放行");
        assert!(interface_allowed("03", "01", "01"), "HID 放行");
        assert!(!interface_allowed("02", "06", "00"), "ECM 网卡不放行");
        assert!(!interface_allowed("e0", "01", "01"), "无线控制器不放行");
        assert!(kernel_at_least("5.11.0-rc1", (5, 11)));
        assert!(kernel_at_least("6.1.31-sun50iw9", (5, 11)));
        assert!(!kernel_at_least("5.10.160", (5, 11)));
        assert!(!kernel_at_least("", (5, 11)));
    }

    #[test]
    fn inhibits_every_input_below_the_device() {
        let t = tempfile::tempdir().unwrap();
        let hid = t.path().join("7-1:1.0/0003:1D6B:0104.0002");
        let mut files = Vec::new();
        // 普通键盘，以及无线接收器下面后来配对的键盘。
        for d in ["input/input7", "0003:046D:4004.0003/input/input8"] {
            let d = hid.join(d);
            std::fs::create_dir_all(d.join("event3")).unwrap();
            std::fs::write(d.join("inhibited"), "0\n").unwrap();
            files.push(d.join("inhibited"));
        }
        std::fs::create_dir_all(hid.join("hidraw/hidraw1")).unwrap();
        inhibit(t.path(), true).unwrap();
        for f in &files {
            assert_eq!(std::fs::read_to_string(f).unwrap().trim_end(), "1");
        }
        inhibit(t.path(), false).unwrap();
        assert!(files.iter().all(|f| read_sys(f).as_deref() == Some("0")));
    }

    /// 只管挂在虚拟控制器上的设备，本机自己的键盘不动；后来出现的也要处理。
    #[test]
    fn quiets_attached_inputs_as_they_appear() {
        let t = tempfile::tempdir().unwrap();
        let class = t.path().join("class/input");
        std::fs::create_dir_all(&class).unwrap();
        let add = |n: &str, at: &str| {
            let d = t.path().join("devices").join(at).join("input").join(n);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("inhibited"), "0\n").unwrap();
            std::os::unix::fs::symlink(&d, class.join(n)).unwrap();
            move || read_sys(&d.join("inhibited")).unwrap()
        };
        let own = add("input1", "pci0000:00/usb1/1-1");
        let first = add("input7", "platform/vhci_hcd.0/usb7/7-1/7-1:1.0");
        let other = add("input8", "platform/vhci_hcd.0/usb7/7-10/7-10:1.0");
        let seen = Mutex::default();
        let quiet = || quiet_inputs(&class, &seen, || Ok(Some("7-1".to_string())));
        quiet().unwrap();
        assert_eq!([own(), first(), other()], ["0", "1", "0"]);
        // 后来出现的（编号可以更小），开关比目录晚出现。
        let at = "platform/vhci_hcd.0/usb7/7-1/7-1:1.0/0003:046D:4004.0003";
        let dir = t.path().join("devices").join(at).join("input/input5");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&dir, class.join("input5")).unwrap();
        quiet().unwrap();
        std::fs::remove_file(class.join("input5")).unwrap();
        let later = add("input5", at);
        quiet().unwrap();
        assert_eq!([own(), later()], ["0", "1"]);
        // 还不知道总线号时不算看过，下次再看。
        let seen = Mutex::default();
        quiet_inputs(&class, &seen, || Ok(None)).unwrap();
        assert!(!seen.lock().unwrap().contains("input7"));
        assert!(seen.lock().unwrap().contains("input1"));
        assert!(quiet_inputs(&t.path().join("none"), &seen, || Ok(None)).is_ok());
    }
}

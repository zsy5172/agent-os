//! 硬件识别与启用前的检查（24，docs/implementation/hardware.md 的“识别”）。
//!
//! 节点只读 sysfs 和 `/proc`，不打开设备（GPIO 控制器除外，只问名称和引脚数），不探测
//! I²C 地址。识别结果随会话的 `report`
//! 上报，本机节点由 Main 直接调用。所有路径都相对一个根目录，测试用临时目录模拟。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub mod emul;
pub mod gpio;
pub mod host;
pub mod link;
pub mod nic;
pub mod source;
pub mod storage;
pub mod usbip;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Usb,
    Serial,
    I2c,
    Gpio,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Usb, Kind::Serial, Kind::I2c, Kind::Gpio];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Usb => "usb",
            Kind::Serial => "serial",
            Kind::I2c => "i2c",
            Kind::Gpio => "gpio",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// 本版本能启用的种类（第 3 批起全部）。
    pub fn supported(self) -> bool {
        true
    }

    /// 硬件 ID 的前缀对应的种类（`usb-…`、`serial-…`、`i2c-…`、`gpio-…`）。
    pub fn of_key(key: &str) -> Option<Self> {
        let (p, _) = key.split_once('-')?;
        Self::parse(p)
    }
}

/// `[hardware]`（24）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HardwareConfig {
    /// 不写时开放全部种类，空数组表示全部不开放。
    #[serde(default)]
    pub allow: Option<Vec<Kind>>,
    #[serde(default = "yes")]
    pub allow_remote: bool,
    #[serde(default = "yes")]
    pub allow_usbip: bool,
}

fn yes() -> bool {
    true
}

impl Default for HardwareConfig {
    fn default() -> Self {
        Self {
            allow: None,
            allow_remote: true,
            allow_usbip: true,
        }
    }
}

impl HardwareConfig {
    pub fn allows(&self, k: Kind) -> bool {
        self.allow.as_ref().is_none_or(|a| a.contains(&k))
    }
    pub fn allowed(&self) -> Vec<Kind> {
        Kind::ALL.into_iter().filter(|k| self.allows(*k)).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Interface {
    pub number: u8,
    pub class: String,
    pub subclass: String,
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    /// 接口下的设备文件（`/dev/` 下的路径）和网卡名，例如 `ttyUSB0`、`sda`、`snd/pcmC1D0p`。
    pub nodes: Vec<String>,
    pub net: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub kind: Kind,
    pub label: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial_tail: Option<String>,
    #[serde(default)]
    pub by_port: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
    /// USB 设备当前的插口位置（`1-1.2`），导出时使用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busid: Option<String>,
    #[serde(default)]
    pub interfaces: Vec<Interface>,
    /// `free` 或 `host`（宿主在用）。
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 序列号重复时：按序列号算出的那个 ID（原来可能按它启用过）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
}

impl Device {
    /// 宿主上的全部设备文件，含 USB 设备本身的原始文件。
    pub fn nodes(&self) -> Vec<String> {
        let raw = self
            .busid
            .as_ref()
            .and_then(|b| devname(&Path::new("/sys/bus/usb/devices").join(b)));
        let ifaces = self.interfaces.iter().flat_map(|i| i.nodes.clone());
        ifaces.chain(raw).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Controller {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u32>,
    /// I²C 总线上内核已登记的地址。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub registered: Vec<u8>,
    /// sysfs 中的位置（算引脚和地址的 ID 用），不上报。
    #[serde(skip)]
    pub path: String,
    /// 设备文件名（`gpiochip0`、`i2c-2`），不上报。
    #[serde(skip)]
    pub dev: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Catalog {
    pub allow: Vec<Kind>,
    pub allow_remote: bool,
    pub allow_usbip: bool,
    pub devices: Vec<Device>,
    pub gpio: Vec<Controller>,
    pub i2c: Vec<Controller>,
}

impl Catalog {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// 不透明的硬件 ID：种类加依据的 SHA-256 前 16 个十六进制字符。
pub fn hw_id(kind: &str, basis: &str) -> String {
    let h = Sha256::digest(basis.as_bytes());
    format!("{kind}-{}", &hex::encode(h)[..16])
}

/// 识别本机硬件。`sim` 为真时返回固定的模拟目录（模拟驱动和测试用）。
pub fn catalog(cfg: &HardwareConfig, sim: bool) -> Catalog {
    let (devices, gpio, i2c) = if sim {
        simulated()
    } else {
        discover(Path::new("/"))
    };
    filter(cfg, devices, gpio, i2c)
}

fn filter(
    cfg: &HardwareConfig,
    devices: Vec<Device>,
    gpio: Vec<Controller>,
    i2c: Vec<Controller>,
) -> Catalog {
    Catalog {
        allow: cfg.allowed(),
        allow_remote: cfg.allow_remote,
        allow_usbip: cfg.allow_usbip,
        devices: devices.into_iter().filter(|d| cfg.allows(d.kind)).collect(),
        gpio: if cfg.allows(Kind::Gpio) { gpio } else { vec![] },
        i2c: if cfg.allows(Kind::I2c) { i2c } else { vec![] },
    }
}

// ---- sysfs ----

fn read(p: &Path) -> Option<String> {
    let s = std::fs::read_to_string(p).ok()?;
    let s: String = s
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    (!s.is_empty()).then_some(s)
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|it| {
            it.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// 内核为设备建的设备文件，`/dev/` 下的路径（`ttyUSB0`、`snd/pcmC1D0p`、`bus/usb/001/005`）。
pub(crate) fn devname(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("uevent"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("DEVNAME="))
        .map(str::to_string)
}

/// 接口下的全部设备文件：（子系统，`/dev/` 下的路径）。不看设备是什么类型，只有几个例外：
/// 网卡没有设备文件，记网卡名；输入设备在宿主上失效，不给出；U 盘只要整盘，分区和绕过文件
/// 系统的 SCSI 接口不要。不跟随符号链接。
pub(crate) fn find_nodes(dir: &Path, depth: u32, out: &mut Vec<(String, String)>) {
    if depth > 8 {
        return;
    }
    for name in names(dir) {
        let p = dir.join(&name);
        if !std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let sub = std::fs::read_link(p.join("subsystem"))
            .ok()
            .and_then(|l| l.file_name()?.to_str().map(str::to_string))
            .unwrap_or_default();
        match sub.as_str() {
            "input" | "scsi_generic" | "bsg" => continue,
            "net" => {
                out.push((sub, name));
                continue;
            }
            _ => {}
        }
        if let Some(dev) = devname(&p) {
            let whole = sub == "block";
            out.push((sub, dev));
            if whole {
                continue;
            }
        }
        find_nodes(&p, depth + 1, out);
    }
}

fn speed_name(mbps: Option<String>) -> Option<String> {
    Some(
        match mbps?.as_str() {
            "1.5" => "low",
            "12" => "full",
            "480" => "high",
            "5000" => "super",
            "10000" | "20000" => "super_plus",
            _ => return None,
        }
        .to_string(),
    )
}

/// 网卡类接口：CDC 的 ECM（6）、EEM（0x0c）、NCM（0x0d）、MBIM（0x0e），无线控制器类的
/// RNDIS（e0/01/03），以及宿主为它建了网卡的接口。
pub fn is_net_class(class: &str, subclass: &str, protocol: &str) -> bool {
    (class == "02" && matches!(subclass, "06" | "0c" | "0d" | "0e"))
        || (class == "e0" && subclass == "01" && protocol == "03")
        || (class == "ef" && subclass == "04" && protocol == "01")
}

fn label_for(ifaces: &[Interface], product: Option<&str>) -> String {
    let has = |c: &str| ifaces.iter().any(|i| i.class == c);
    let nodes = |p: &str| {
        ifaces
            .iter()
            .any(|i| i.nodes.iter().any(|n| n.starts_with(p)))
    };
    if nodes("tty") {
        "USB 串口".into()
    } else if has("0e") || nodes("video") {
        "USB 摄像头".into()
    } else if has("08") {
        "USB 存储".into()
    } else if has("01") {
        "USB 声卡".into()
    } else if ifaces.iter().any(|i| i.net) {
        "USB 网卡".into()
    } else if has("03") {
        "USB HID".into()
    } else {
        product.map_or("USB 设备".into(), |p| format!("USB · {p}"))
    }
}

struct HostState {
    default_route: Vec<String>,
    mounted: Vec<String>,
    swaps: Vec<String>,
    console: Vec<String>,
}

fn host_state(root: &Path) -> HostState {
    let route = std::fs::read_to_string(root.join("proc/net/route")).unwrap_or_default();
    let mut default_route: Vec<String> = route
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() > 2 && f[1] == "00000000").then(|| f[0].to_string())
        })
        .collect();
    let r6 = std::fs::read_to_string(root.join("proc/net/ipv6_route")).unwrap_or_default();
    for l in r6.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() >= 10 && f[0] == "00000000000000000000000000000000" && f[1] == "00" {
            default_route.push(f[9].to_string());
        }
    }
    let mi = std::fs::read_to_string(root.join("proc/self/mountinfo")).unwrap_or_default();
    let mounted = mi
        .lines()
        .filter_map(|l| l.split_whitespace().nth(2).map(str::to_string))
        .collect();
    let sw = std::fs::read_to_string(root.join("proc/swaps")).unwrap_or_default();
    let swaps = sw
        .lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next())
        .filter_map(|p| p.rsplit('/').next().map(str::to_string))
        .collect();
    let console = read(&root.join("sys/class/tty/console/active"))
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default();
    HostState {
        default_route,
        mounted,
        swaps,
        console,
    }
}

/// 块设备及其分区的主次设备号和名称。
fn block_parts(root: &Path, name: &str) -> Vec<(String, String)> {
    let base = root.join("sys/class/block").join(name);
    let mut out = Vec::new();
    if let Some(d) = read(&base.join("dev")) {
        out.push((name.to_string(), d));
    }
    for n in names(&base) {
        if n.starts_with(name)
            && let Some(d) = read(&base.join(&n).join("dev"))
        {
            out.push((n, d));
        }
    }
    out
}

fn host_reason(
    root: &Path,
    host: &HostState,
    ifaces: &[Interface],
    all: &[(String, String)],
) -> Option<String> {
    for (sub, n) in all {
        match sub.as_str() {
            "net" if host.default_route.contains(n) => return Some("承载宿主的默认路由".into()),
            "block" => {
                for (part, dev) in block_parts(root, n) {
                    if host.mounted.contains(&dev) {
                        return Some("已挂载".into());
                    }
                    if host.swaps.contains(&part) {
                        return Some("用作交换分区".into());
                    }
                }
            }
            "tty" if host.console.contains(n) => return Some("系统控制台".into()),
            _ => {}
        }
    }
    let _ = ifaces;
    None
}

/// 其他节点传来、挂在本机供容器使用的设备，不是本机的硬件。
fn attached(p: &Path) -> bool {
    std::fs::canonicalize(p).is_ok_and(|p| is_attached(&p))
}

/// 设备在 `/sys/devices` 里的路径经过虚拟控制器。
fn is_attached(p: &Path) -> bool {
    p.to_string_lossy().contains("/vhci_hcd.")
}

/// 识别 sysfs 里的硬件。
pub fn discover(root: &Path) -> (Vec<Device>, Vec<Controller>, Vec<Controller>) {
    let host = host_state(root);
    let usb_dir = root.join("sys/bus/usb/devices");
    struct Raw {
        busid: String,
        vendor: String,
        product: String,
        serial: Option<String>,
        name: Option<String>,
        manufacturer: Option<String>,
        speed: Option<String>,
        ifaces: Vec<Interface>,
        all: Vec<(String, String)>,
    }
    let mut raws = Vec::new();
    for busid in names(&usb_dir) {
        if busid.starts_with("usb") || busid.contains(':') {
            continue;
        }
        let d = usb_dir.join(&busid);
        if read(&d.join("bDeviceClass")).as_deref() == Some("09") || attached(&d) {
            continue;
        }
        let (Some(vendor), Some(product)) = (read(&d.join("idVendor")), read(&d.join("idProduct")))
        else {
            continue;
        };
        let mut ifaces = Vec::new();
        let mut all = Vec::new();
        for n in names(&d) {
            if !n.starts_with(&format!("{busid}:")) {
                continue;
            }
            let ip = d.join(&n);
            let class = read(&ip.join("bInterfaceClass")).unwrap_or_default();
            let subclass = read(&ip.join("bInterfaceSubClass")).unwrap_or_default();
            let protocol = read(&ip.join("bInterfaceProtocol")).unwrap_or_default();
            let number = read(&ip.join("bInterfaceNumber"))
                .and_then(|s| u8::from_str_radix(&s, 16).ok())
                .unwrap_or(0);
            let driver = std::fs::read_link(ip.join("driver"))
                .ok()
                .and_then(|p| p.file_name()?.to_str().map(str::to_string));
            let mut found = Vec::new();
            find_nodes(&ip, 0, &mut found);
            let net =
                is_net_class(&class, &subclass, &protocol) || found.iter().any(|(s, _)| s == "net");
            ifaces.push(Interface {
                number,
                class,
                subclass,
                protocol,
                driver,
                nodes: found.iter().map(|(_, n)| n.clone()).collect(),
                net,
            });
            all.extend(found);
        }
        raws.push(Raw {
            serial: read(&d.join("serial")),
            name: read(&d.join("product")),
            manufacturer: read(&d.join("manufacturer")),
            speed: speed_name(read(&d.join("speed"))),
            busid,
            vendor,
            product,
            ifaces,
            all,
        });
    }
    let mut serial_count: HashMap<String, usize> = HashMap::new();
    for r in &raws {
        if let Some(s) = &r.serial {
            *serial_count.entry(s.clone()).or_default() += 1;
        }
    }
    let mut devices = Vec::new();
    for r in raws {
        let unique = r
            .serial
            .as_ref()
            .is_some_and(|s| serial_count.get(s) == Some(&1));
        let basis = if unique {
            format!(
                "usb:{}:{}:serial:{}",
                r.vendor,
                r.product,
                r.serial.as_deref().unwrap_or("")
            )
        } else {
            format!("usb:{}:{}:port:{}", r.vendor, r.product, r.busid)
        };
        let reason = host_reason(root, &host, &r.ifaces, &r.all);
        // 序列号重复：记下按序列号的 ID，原来按它启用的行显示为已停用。
        let replaces = r
            .serial
            .as_ref()
            .filter(|_| !unique)
            .map(|s| hw_id("usb", &format!("usb:{}:{}:serial:{s}", r.vendor, r.product)));
        let what = [r.manufacturer.as_deref(), r.name.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        devices.push(Device {
            id: hw_id("usb", &basis),
            kind: Kind::Usb,
            label: label_for(&r.ifaces, r.name.as_deref()),
            detail: if what.is_empty() {
                format!("插口 {}", r.busid)
            } else {
                format!("插口 {} · {what}", r.busid)
            },
            vendor: Some(r.vendor),
            product: Some(r.product),
            serial_tail: r.serial.as_ref().map(|s| {
                let c: Vec<char> = s.chars().collect();
                c[c.len().saturating_sub(4)..].iter().collect()
            }),
            by_port: !unique,
            speed: r.speed,
            busid: Some(r.busid.clone()),
            replaces,
            interfaces: r.ifaces,
            state: if reason.is_some() { "host" } else { "free" }.into(),
            reason,
        });
    }

    // 板载串口：有 device 链接、不在 USB 下、type 不为 0。
    let tty_dir = root.join("sys/class/tty");
    for name in names(&tty_dir) {
        let t = tty_dir.join(&name);
        let Ok(dev) = std::fs::canonicalize(t.join("device")) else {
            continue;
        };
        let rel = dev
            .strip_prefix(root.join("sys"))
            .map(Path::to_path_buf)
            .unwrap_or(dev.clone());
        let rel = rel.display().to_string();
        if rel.contains("/usb") || read(&t.join("type")).is_none_or(|v| v == "0") {
            continue;
        }
        let reason = host
            .console
            .contains(&name)
            .then(|| "系统控制台".to_string());
        devices.push(Device {
            id: hw_id("serial", &format!("serial:{rel}:{name}")),
            kind: Kind::Serial,
            label: "板载串口".into(),
            detail: name.clone(),
            vendor: None,
            product: None,
            serial_tail: None,
            by_port: false,
            speed: None,
            busid: None,
            replaces: None,
            interfaces: vec![],
            state: if reason.is_some() { "host" } else { "free" }.into(),
            reason,
        });
    }

    let gpio_dir = root.join("sys/bus/gpio/devices");
    let gpio = names(&gpio_dir)
        .into_iter()
        .filter(|n| n.starts_with("gpiochip") && !attached(&gpio_dir.join(n)))
        .map(|n| {
            let d = gpio_dir.join(&n);
            let rel = std::fs::canonicalize(&d)
                .ok()
                .and_then(|p| p.strip_prefix(root.join("sys")).ok().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from(&n));
            // 较新的内核不在 sysfs 里给出名称和引脚数，要问设备文件。
            let info = (root == Path::new("/"))
                .then(|| gpio::chip_info(&format!("/dev/{n}")).ok())
                .flatten();
            let (label, lines) = info.map_or((None, None), |(l, n)| (Some(l), Some(n)));
            Controller {
                id: hw_id("gpiochip", &format!("gpiochip:{}", rel.display())),
                label: label
                    .or_else(|| read(&d.join("label")))
                    .unwrap_or(n.clone()),
                lines: lines.or_else(|| read(&d.join("ngpio")).and_then(|s| s.parse().ok())),
                registered: vec![],
                path: rel.display().to_string(),
                dev: n.clone(),
            }
        })
        .collect();

    let i2c_dir = root.join("sys/bus/i2c/devices");
    let all_i2c = names(&i2c_dir);
    let i2c = all_i2c
        .iter()
        .filter_map(|n| n.strip_prefix("i2c-").map(|b| (n, b)))
        .filter(|(n, b)| b.chars().all(|c| c.is_ascii_digit()) && !attached(&i2c_dir.join(n)))
        .map(|(n, bus)| {
            let d = i2c_dir.join(n);
            let rel = std::fs::canonicalize(&d)
                .ok()
                .and_then(|p| p.strip_prefix(root.join("sys")).ok().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from(n));
            let prefix = format!("{bus}-00");
            Controller {
                id: hw_id("i2cbus", &format!("i2c:{}", rel.display())),
                label: read(&d.join("name")).unwrap_or(n.clone()),
                lines: None,
                registered: all_i2c
                    .iter()
                    .filter_map(|x| x.strip_prefix(&prefix))
                    .filter_map(|a| u8::from_str_radix(a, 16).ok())
                    .collect(),
                path: rel.display().to_string(),
                dev: n.clone(),
            }
        })
        .collect();
    (devices, gpio, i2c)
}

/// 设备文件是否被宿主上的进程打开，返回进程名。只在启用和接通时调用。
pub fn opened_by(root: &Path, nodes: &[String]) -> Option<String> {
    if nodes.is_empty() {
        return None;
    }
    let targets: Vec<PathBuf> = nodes.iter().map(|n| Path::new("/dev").join(n)).collect();
    for pid in names(&root.join("proc")) {
        if !pid.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let fd = root.join("proc").join(&pid).join("fd");
        for f in names(&fd) {
            if let Ok(t) = std::fs::read_link(fd.join(&f))
                && targets.contains(&t)
            {
                return Some(
                    read(&root.join("proc").join(&pid).join("comm")).unwrap_or(pid.clone()),
                );
            }
        }
    }
    None
}

/// 启用前在硬件所在节点上的检查结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Checked {
    /// 添加 GPIO 引脚和 I²C 地址时由节点算出的硬件 ID。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub kind: Kind,
    pub label: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// 启用前的检查：重新识别，不依赖上次上报（24）。
pub fn check(cfg: &HardwareConfig, sim: bool, key: &str, kind: Kind) -> Result<Checked, String> {
    if !cfg.allows(kind) {
        return Err("节点未开放".into());
    }
    if !kind.supported() {
        return Err("本版本尚未支持".into());
    }
    let cat = catalog(cfg, sim);
    let d = cat
        .devices
        .iter()
        .find(|d| d.id == key && d.kind == kind)
        .ok_or_else(|| "硬件已不在".to_string())?;
    if let Some(r) = &d.reason {
        return Err(r.clone());
    }
    if !sim && let Some(p) = opened_by(Path::new("/"), &d.nodes()) {
        return Err(format!("已被 {p} 打开"));
    }
    Ok(Checked {
        key: None,
        kind,
        label: d.label.clone(),
        detail: d.detail.clone(),
        warning: d.by_port.then(|| {
            "这台设备没有序列号，授权跟着插口走，同型号的设备互换插口时分辨不出".to_string()
        }),
    })
}

/// GPIO 引脚的硬件 ID。
pub fn pin_key(ctrl: &Controller, line: u32) -> String {
    hw_id("gpio", &format!("gpio:{}:{line}", ctrl.path))
}

/// I²C 地址的硬件 ID。
pub fn addr_key(bus: &Controller, addr: u16) -> String {
    hw_id("i2c", &format!("i2c:{}:0x{addr:02x}", bus.path))
}

/// 添加 GPIO 引脚或 I²C 地址前的检查（24 第 3 批）：算出硬件 ID，核对引脚号、地址和
/// 内核的占用。
pub fn check_added(
    cfg: &HardwareConfig,
    sim: bool,
    kind: Kind,
    controller: &str,
    number: u32,
) -> Result<Checked, String> {
    if !cfg.allows(kind) {
        return Err("节点未开放".into());
    }
    let cat = catalog(cfg, sim);
    match kind {
        Kind::Gpio => {
            let c = cat
                .gpio
                .iter()
                .find(|c| c.id == controller)
                .ok_or_else(|| "控制器已不在".to_string())?;
            if c.lines.is_some_and(|n| number >= n) {
                return Err(format!("引脚号超出范围（共 {} 个）", c.lines.unwrap_or(0)));
            }
            if !sim && gpio::line_used(&format!("/dev/{}", c.dev), number).unwrap_or(false) {
                return Err("内核在用".into());
            }
            Ok(Checked {
                key: Some(pin_key(c, number)),
                kind,
                label: "GPIO".into(),
                detail: format!("{} 第 {number} 脚", c.label),
                warning: None,
            })
        }
        Kind::I2c => {
            let b = cat
                .i2c
                .iter()
                .find(|c| c.id == controller)
                .ok_or_else(|| "总线已不在".to_string())?;
            if !(0x08..=0x77).contains(&number) {
                return Err("地址须在 0x08–0x77".into());
            }
            if b.registered.contains(&(number as u8)) {
                return Err("内核已登记，可能是电源管理芯片".into());
            }
            Ok(Checked {
                key: Some(addr_key(b, number as u16)),
                kind,
                label: "I²C".into(),
                detail: format!("{} 地址 0x{number:02x}", b.label),
                warning: None,
            })
        }
        _ => Err("只能这样添加 GPIO 引脚和 I²C 地址".into()),
    }
}

/// 由硬件 ID 找回的模拟设备的来源（A 导出时用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Emulated {
    /// 板载串口的设备文件。
    Serial {
        dev: String,
    },
    I2c {
        dev: String,
        addr: u16,
    },
    Gpio {
        dev: String,
        line: u32,
    },
}

/// 重新识别，按 ID 规则找回板载串口、I²C 地址或 GPIO 引脚。
pub fn resolve(cfg: &HardwareConfig, sim: bool, key: &str) -> Result<Emulated, String> {
    let kind = Kind::of_key(key).ok_or_else(|| "硬件 ID 无效".to_string())?;
    if !cfg.allows(kind) {
        return Err("节点未开放".into());
    }
    let cat = catalog(cfg, sim);
    let gone = || "硬件已不在".to_string();
    match kind {
        Kind::Serial => {
            let d = cat
                .devices
                .iter()
                .find(|d| d.id == key && d.kind == Kind::Serial)
                .ok_or_else(gone)?;
            if let Some(r) = &d.reason {
                return Err(r.clone());
            }
            if !sim && let Some(p) = opened_by(Path::new("/"), std::slice::from_ref(&d.detail)) {
                return Err(format!("已被 {p} 打开"));
            }
            Ok(Emulated::Serial {
                dev: format!("/dev/{}", d.detail),
            })
        }
        Kind::Gpio => cat
            .gpio
            .iter()
            .find_map(|c| {
                (0..c.lines.unwrap_or(0))
                    .find(|l| pin_key(c, *l) == key)
                    .map(|line| Emulated::Gpio {
                        dev: format!("/dev/{}", c.dev),
                        line,
                    })
            })
            .ok_or_else(gone),
        Kind::I2c => cat
            .i2c
            .iter()
            .find_map(|b| {
                (0x08u16..=0x77)
                    .find(|a| addr_key(b, *a) == key)
                    .map(|addr| Emulated::I2c {
                        dev: format!("/dev/{}", b.dev),
                        addr,
                    })
            })
            .ok_or_else(gone),
        Kind::Usb => Err("USB 设备整台传递".into()),
    }
}

/// 模拟目录：模拟驱动和测试用，内容固定。
pub fn simulated() -> (Vec<Device>, Vec<Controller>, Vec<Controller>) {
    let serial_iface = |n: &str| Interface {
        number: 0,
        class: "ff".into(),
        subclass: "00".into(),
        protocol: "00".into(),
        driver: Some("ftdi_sio".into()),
        nodes: vec![n.into()],
        net: false,
    };
    let usb = |basis: &str,
               label: &str,
               detail: &str,
               serial: Option<&str>,
               by_port: bool,
               ifaces: Vec<Interface>,
               reason: Option<&str>| Device {
        id: hw_id("usb", basis),
        kind: Kind::Usb,
        label: label.into(),
        detail: detail.into(),
        vendor: Some("0403".into()),
        product: Some("6001".into()),
        serial_tail: serial.map(str::to_string),
        by_port,
        speed: Some("full".into()),
        busid: None,
        replaces: None,
        interfaces: ifaces,
        state: if reason.is_some() { "host" } else { "free" }.into(),
        reason: reason.map(str::to_string),
    };
    let devices = vec![
        usb(
            "usb:0403:6001:serial:SIM04F2A",
            "USB 串口",
            "插口 1-1 · FTDI FT232R",
            Some("4F2A"),
            false,
            vec![serial_iface("ttyUSB0")],
            None,
        ),
        usb(
            "usb:0403:6001:port:1-2",
            "USB 串口",
            "插口 1-2 · FTDI FT232R",
            None,
            true,
            vec![serial_iface("ttyUSB1")],
            None,
        ),
        usb(
            "usb:0403:6001:port:1-3",
            "USB 串口",
            "插口 1-3 · FTDI FT232R",
            None,
            true,
            vec![serial_iface("ttyUSB2")],
            None,
        ),
        Device {
            vendor: Some("0bda".into()),
            product: Some("8153".into()),
            ..usb(
                "usb:0bda:8153:serial:SIMNET01",
                "USB 网卡",
                "插口 1-4 · Realtek USB 10/100/1000 LAN",
                Some("ET01"),
                false,
                vec![Interface {
                    number: 0,
                    class: "02".into(),
                    subclass: "06".into(),
                    protocol: "00".into(),
                    driver: Some("cdc_ether".into()),
                    nodes: vec!["eth1".into()],
                    net: true,
                }],
                Some("承载宿主的默认路由"),
            )
        },
        Device {
            vendor: Some("0781".into()),
            product: Some("5583".into()),
            speed: Some("high".into()),
            ..usb(
                "usb:0781:5583:serial:SIMDISK01",
                "USB 存储",
                "插口 1-5 · SanDisk Ultra Fit",
                Some("SK01"),
                false,
                vec![Interface {
                    number: 0,
                    class: "08".into(),
                    subclass: "06".into(),
                    protocol: "50".into(),
                    driver: Some("usb-storage".into()),
                    nodes: vec!["sda".into()],
                    net: false,
                }],
                None,
            )
        },
        Device {
            id: hw_id(
                "serial",
                "serial:devices/platform/serial8250/tty/ttyS0:ttyS0",
            ),
            kind: Kind::Serial,
            label: "板载串口".into(),
            detail: "ttyS0".into(),
            vendor: None,
            product: None,
            serial_tail: None,
            by_port: false,
            speed: None,
            busid: None,
            replaces: None,
            interfaces: vec![],
            state: "host".into(),
            reason: Some("系统控制台".into()),
        },
        Device {
            id: hw_id(
                "serial",
                "serial:devices/platform/serial8250/tty/ttyS1:ttyS1",
            ),
            kind: Kind::Serial,
            label: "板载串口".into(),
            detail: "ttyS1".into(),
            vendor: None,
            product: None,
            serial_tail: None,
            by_port: false,
            speed: None,
            busid: None,
            replaces: None,
            interfaces: vec![],
            state: "free".into(),
            reason: None,
        },
    ];
    let gpio = vec![Controller {
        id: hw_id(
            "gpiochip",
            "gpiochip:devices/platform/soc/300b000.pinctrl/gpiochip0",
        ),
        label: "300b000.pinctrl".into(),
        lines: Some(288),
        registered: vec![],
        path: "devices/platform/soc/300b000.pinctrl/gpiochip0".into(),
        dev: "gpiochip0".into(),
    }];
    let i2c = vec![Controller {
        id: hw_id("i2cbus", "i2c:devices/platform/soc/5002400.i2c/i2c-2"),
        label: "mv64xxx_i2c adapter".into(),
        lines: None,
        registered: vec![0x34],
        path: "devices/platform/soc/5002400.i2c/i2c-2".into(),
        dev: "i2c-2".into(),
    }];
    (devices, gpio, i2c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn w(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    /// sysfs 里的一个设备：子系统和设备文件。
    fn sys_dev(dir: &Path, subsystem: &str, devname: &str) {
        std::fs::create_dir_all(dir).unwrap();
        symlink(format!("/sys/class/{subsystem}"), dir.join("subsystem")).unwrap();
        let v = if devname.is_empty() || subsystem == "net" {
            "INTERFACE=x\n".to_string()
        } else {
            format!("MAJOR=1\nMINOR=2\nDEVNAME={devname}\n")
        };
        std::fs::write(dir.join("uevent"), v).unwrap();
    }

    fn usb_dev(
        root: &Path,
        busid: &str,
        vid: &str,
        pid: &str,
        serial: Option<&str>,
        ifaces: &[(&str, &str, &str, &str, &str)],
    ) {
        let d = root.join("sys/bus/usb/devices").join(busid);
        w(&d.join("idVendor"), vid);
        w(&d.join("idProduct"), pid);
        w(&d.join("bDeviceClass"), "00");
        w(&d.join("speed"), "12");
        w(&d.join("product"), "Test\u{7}Dev\n");
        if let Some(s) = serial {
            w(&d.join("serial"), s);
        }
        for (i, (class, sub, proto, kind, node)) in ifaces.iter().enumerate() {
            let ip = d.join(format!("{busid}:1.{i}"));
            w(&ip.join("bInterfaceNumber"), &format!("{i:02x}"));
            w(&ip.join("bInterfaceClass"), class);
            w(&ip.join("bInterfaceSubClass"), sub);
            w(&ip.join("bInterfaceProtocol"), proto);
            if !kind.is_empty() {
                sys_dev(&ip.join("x").join(kind).join(node), kind, node);
            }
        }
    }

    #[test]
    fn duplicate_serials_fall_back_to_port_and_name_the_old_id() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        for bus in ["1-1", "1-2"] {
            usb_dev(
                r,
                bus,
                "0403",
                "6001",
                Some("DUP1"),
                &[("ff", "00", "00", "tty", &format!("tty{bus}"))],
            );
        }
        let (devs, _, _) = discover(r);
        let old = hw_id("usb", "usb:0403:6001:serial:DUP1");
        assert_eq!(devs.len(), 2);
        for d in &devs {
            assert!(d.by_port);
            assert_ne!(d.id, old);
            assert_eq!(d.replaces.as_deref(), Some(old.as_str()));
        }
    }

    #[test]
    fn discovers_usb_with_ids_states_and_labels() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        usb_dev(
            r,
            "1-1",
            "0403",
            "6001",
            Some("A1B2C3D4"),
            &[("ff", "00", "00", "tty", "ttyUSB0")],
        );
        // 两台同型号、没有序列号。
        usb_dev(
            r,
            "1-2",
            "1a86",
            "7523",
            None,
            &[("ff", "01", "02", "tty", "ttyUSB1")],
        );
        usb_dev(
            r,
            "1-3",
            "1a86",
            "7523",
            None,
            &[("ff", "01", "02", "tty", "ttyUSB2")],
        );
        // 网卡承载默认路由。
        usb_dev(
            r,
            "2-1",
            "0bda",
            "8153",
            Some("NET1"),
            &[("02", "06", "00", "net", "eth1")],
        );
        // 已挂载的 U 盘。
        usb_dev(
            r,
            "2-2",
            "0781",
            "5583",
            Some("DISK"),
            &[("08", "06", "50", "block", "sda")],
        );
        w(&r.join("sys/class/block/sda/dev"), "8:0");
        w(&r.join("sys/class/block/sda/sda1/dev"), "8:1");
        w(
            &r.join("proc/self/mountinfo"),
            "36 25 8:1 / /mnt rw - vfat /dev/sda1 rw\n",
        );
        w(
            &r.join("proc/net/route"),
            "Iface\tDestination\tGateway\neth1\t00000000\t0101A8C0\n",
        );
        // 集线器和根集线器不列出。
        w(&r.join("sys/bus/usb/devices/1-4/bDeviceClass"), "09");
        w(&r.join("sys/bus/usb/devices/1-4/idVendor"), "05e3");
        w(&r.join("sys/bus/usb/devices/1-4/idProduct"), "0608");
        w(&r.join("sys/bus/usb/devices/usb1/idVendor"), "1d6b");

        let (devs, _, _) = discover(r);
        assert_eq!(devs.len(), 5, "{devs:#?}");
        let by = |p: &str| devs.iter().find(|d| d.detail.contains(p)).unwrap();
        let a = by("1-1");
        assert_eq!(a.label, "USB 串口");
        assert_eq!(a.id, hw_id("usb", "usb:0403:6001:serial:A1B2C3D4"));
        assert_eq!(a.serial_tail.as_deref(), Some("C3D4"));
        assert!(!a.by_port);
        assert_eq!(a.speed.as_deref(), Some("full"));
        assert_eq!(a.state, "free");
        assert!(a.detail.contains("TestDev"), "控制字符去掉：{}", a.detail);
        let b = by("1-2");
        assert!(b.by_port);
        assert_ne!(b.id, by("1-3").id);
        let net = by("2-1");
        assert_eq!(net.label, "USB 网卡");
        assert_eq!(net.reason.as_deref(), Some("承载宿主的默认路由"));
        assert!(net.interfaces[0].net);
        assert_eq!(by("2-2").reason.as_deref(), Some("已挂载"));
    }

    /// FT232R：串口之外还有一个 GPIO 控制器，旧接口的编号不是设备文件。挂在虚拟控制器上的
    /// 设备不算本机的硬件。
    #[test]
    fn finds_device_files_and_skips_attached_devices() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        usb_dev(
            r,
            "1-1",
            "0403",
            "6001",
            Some("A1"),
            &[("ff", "ff", "ff", "tty", "ttyUSB0")],
        );
        let ip = r.join("sys/bus/usb/devices/1-1/1-1:1.0");
        sys_dev(&ip.join("gpio/gpiochip508"), "gpio", "");
        sys_dev(&ip.join("gpiochip2"), "gpio", "gpiochip2");
        let real = r.join("sys/devices/platform/vhci_hcd.0/usb7/7-1");
        w(&real.join("idVendor"), "0403");
        w(&real.join("idProduct"), "6001");
        std::fs::create_dir_all(real.join("gpiochip3")).unwrap();
        symlink(&real, r.join("sys/bus/usb/devices/7-1")).unwrap();
        std::fs::create_dir_all(r.join("sys/bus/gpio/devices")).unwrap();
        symlink(
            real.join("gpiochip3"),
            r.join("sys/bus/gpio/devices/gpiochip3"),
        )
        .unwrap();
        let (devs, gpio, _) = discover(r);
        assert_eq!(devs.len(), 1, "{devs:#?}");
        assert!(gpio.is_empty(), "{gpio:?}");
        assert_eq!(devs[0].interfaces[0].nodes, ["gpiochip2", "ttyUSB0"]);
    }

    /// 不认类型：没见过的设备也给出，例外的几种不给出。
    #[test]
    fn device_files_of_any_kind() {
        let t = tempfile::tempdir().unwrap();
        let ip = t.path();
        let hid = ip.join("0003:1A2B:0001.0001");
        sys_dev(&hid.join("hidraw/hidraw3"), "hidraw", "hidraw3");
        sys_dev(&hid.join("input/input5"), "input", "");
        sys_dev(&hid.join("input/input5/event4"), "input", "input/event4");
        sys_dev(&ip.join("sound/card1"), "sound", "");
        sys_dev(&ip.join("sound/card1/pcmC1D0p"), "sound", "snd/pcmC1D0p");
        sys_dev(&ip.join("usbmisc/lp0"), "usbmisc", "usb/lp0");
        sys_dev(&ip.join("net/eth3"), "net", "");
        let disk = ip.join("host6/target6:0:0/6:0:0:0");
        sys_dev(&disk.join("block/sdb"), "block", "sdb");
        sys_dev(&disk.join("block/sdb/sdb1"), "block", "sdb1");
        sys_dev(&disk.join("scsi_generic/sg1"), "scsi_generic", "sg1");
        let mut out = vec![];
        find_nodes(ip, 0, &mut out);
        let mut names: Vec<_> = out.iter().map(|(s, n)| (s.as_str(), n.as_str())).collect();
        names.sort();
        assert_eq!(
            names,
            [
                ("block", "sdb"),
                ("hidraw", "hidraw3"),
                ("net", "eth3"),
                ("sound", "snd/pcmC1D0p"),
                ("usbmisc", "usb/lp0"),
            ]
        );
    }

    #[test]
    fn duplicate_serials_fall_back_to_port() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        usb_dev(r, "1-1", "0403", "6001", Some("SAME"), &[]);
        usb_dev(r, "1-2", "0403", "6001", Some("SAME"), &[]);
        let (devs, _, _) = discover(r);
        assert!(devs.iter().all(|d| d.by_port), "{devs:#?}");
    }

    #[test]
    fn onboard_serial_gpio_and_i2c() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        let plat = r.join("sys/devices/platform/serial8250");
        std::fs::create_dir_all(&plat).unwrap();
        for (n, ty) in [("ttyS0", "4"), ("ttyS1", "0")] {
            let tdir = r.join("sys/class/tty").join(n);
            w(&tdir.join("type"), ty);
            symlink(&plat, tdir.join("device")).unwrap();
        }
        w(&r.join("sys/class/tty/console/active"), "tty0 ttyS0");
        w(&r.join("sys/bus/gpio/devices/gpiochip0/ngpio"), "288");
        w(&r.join("sys/bus/gpio/devices/gpiochip0/label"), "pinctrl");
        w(&r.join("sys/bus/i2c/devices/i2c-2/name"), "bus two");
        std::fs::create_dir_all(r.join("sys/bus/i2c/devices/2-0034")).unwrap();
        let (devs, gpio, i2c) = discover(r);
        assert_eq!(devs.len(), 1, "unknown 类型不列出：{devs:#?}");
        assert_eq!(devs[0].reason.as_deref(), Some("系统控制台"));
        assert_eq!(gpio[0].lines, Some(288));
        assert_eq!(gpio[0].label, "pinctrl");
        assert_eq!(i2c[0].registered, vec![0x34]);
    }

    #[test]
    fn owner_limits_and_checks() {
        let cfg = HardwareConfig {
            allow: Some(vec![Kind::Gpio]),
            ..Default::default()
        };
        let c = catalog(&cfg, true);
        assert_eq!(c.allow, vec![Kind::Gpio]);
        assert!(c.devices.is_empty() && c.i2c.is_empty() && !c.gpio.is_empty());
        let all = HardwareConfig::default();
        let c = catalog(&all, true);
        assert_eq!(c.allow.len(), 4);
        let serial = &c.devices[0];
        assert!(check(&all, true, &serial.id, Kind::Usb).is_ok());
        assert_eq!(
            check(&cfg, true, &serial.id, Kind::Usb).unwrap_err(),
            "节点未开放"
        );
        assert_eq!(
            check(&all, true, "usb-0000", Kind::Usb).unwrap_err(),
            "硬件已不在"
        );
        let port = c.devices.iter().find(|d| d.by_port).unwrap();
        assert!(
            check(&all, true, &port.id, Kind::Usb)
                .unwrap()
                .warning
                .is_some()
        );
        let net = c.devices.iter().find(|d| d.label == "USB 网卡").unwrap();
        assert_eq!(
            check(&all, true, &net.id, Kind::Usb).unwrap_err(),
            "承载宿主的默认路由"
        );
        let tty = c
            .devices
            .iter()
            .find(|d| d.kind == Kind::Serial && d.reason.is_some())
            .unwrap();
        assert_eq!(
            check(&all, true, &tty.id, Kind::Serial).unwrap_err(),
            "系统控制台"
        );
        let none = HardwareConfig {
            allow: Some(vec![]),
            ..Default::default()
        };
        assert!(catalog(&none, true).devices.is_empty());
    }

    #[test]
    fn net_classes() {
        assert!(is_net_class("02", "06", "00"));
        assert!(is_net_class("02", "0d", "00"));
        assert!(is_net_class("e0", "01", "03"));
        assert!(!is_net_class("02", "02", "01"), "ACM 串口不算");
        assert!(!is_net_class("ff", "00", "00"));
    }

    #[test]
    fn opened_by_scans_proc() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        std::fs::create_dir_all(r.join("proc/42/fd")).unwrap();
        w(&r.join("proc/42/comm"), "minicom");
        symlink("/dev/ttyUSB0", r.join("proc/42/fd/3")).unwrap();
        assert_eq!(
            opened_by(r, &["ttyUSB0".into()]).as_deref(),
            Some("minicom")
        );
        assert_eq!(opened_by(r, &["ttyUSB1".into()]), None);
        std::fs::create_dir_all(r.join("proc/43/fd")).unwrap();
        w(&r.join("proc/43/comm"), "pulseaudio");
        symlink("/dev/snd/controlC1", r.join("proc/43/fd/9")).unwrap();
        assert_eq!(
            opened_by(r, &["snd/controlC1".into(), "snd/pcmC1D0p".into()]).as_deref(),
            Some("pulseaudio")
        );
    }
}

/// 内核的插拔通知（`NETLINK_KOBJECT_UEVENT`），只关心 `usb`、`tty`、`gpio`、`i2c`。
pub mod monitor {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use tokio::io::unix::AsyncFd;

    pub struct Monitor {
        fd: AsyncFd<OwnedFd>,
    }

    const SUBSYSTEMS: [&str; 4] = ["usb", "tty", "gpio", "i2c"];

    /// 通知里是否有关心的子系统。
    pub fn relevant(msg: &[u8]) -> bool {
        msg.split(|b| *b == 0).any(|f| {
            f.strip_prefix(b"SUBSYSTEM=")
                .is_some_and(|s| SUBSYSTEMS.iter().any(|x| x.as_bytes() == s))
        })
    }

    impl Monitor {
        pub fn open() -> io::Result<Self> {
            let raw = unsafe {
                libc::socket(
                    libc::AF_NETLINK,
                    libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                    libc::NETLINK_KOBJECT_UEVENT,
                )
            };
            if raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
            addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
            addr.nl_groups = 1;
            let r = unsafe {
                libc::bind(
                    fd.as_raw_fd(),
                    (&addr as *const libc::sockaddr_nl).cast(),
                    std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
                )
            };
            if r < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY：`OwnedFd` 在 `AsyncFd` 存续期间不会被关闭或替换。
            let fd = unsafe { AsyncFd::register(fd) }.map_err(|e| e.into_parts().1)?;
            Ok(Self { fd })
        }

        fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
            let n = unsafe {
                libc::recv(
                    self.fd.get_ref().as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    0,
                )
            };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }

        /// 等到一条关心的通知。套接字出错时返回假，调用方不再监听。
        pub async fn next_change(&mut self) -> bool {
            let mut buf = vec![0u8; 8192];
            loop {
                let Ok(mut g) = self.fd.readable().await else {
                    return false;
                };
                match g.try_io(|_| self.recv(&mut buf)) {
                    Ok(Ok(n)) if relevant(&buf[..n]) => return true,
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) if e.raw_os_error() == Some(libc::ENOBUFS) => return true,
                    Ok(Err(_)) => return false,
                    Err(_would_block) => {}
                }
            }
        }

        /// 丢掉已排队的通知。
        pub fn drain(&mut self) {
            let mut buf = vec![0u8; 8192];
            while self.recv(&mut buf).is_ok() {}
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn filters_subsystems() {
            assert!(super::relevant(
                b"add@/devices/x\0ACTION=add\0SUBSYSTEM=usb\0"
            ));
            assert!(super::relevant(b"remove@/x\0SUBSYSTEM=tty\0"));
            assert!(!super::relevant(b"add@/x\0SUBSYSTEM=block\0"));
            assert!(!super::relevant(b"add@/x\0SUBSYSTEM=usbmisc\0"));
        }
    }
}

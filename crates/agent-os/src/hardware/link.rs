//! 节点一侧的硬件流（24，hardware.md 的“硬件流”）：A 导出、B 挂入、同一节点直连。
//! 远端节点由 `node::serve` 调用，本机节点由 Main 的接通器调用。每一步先准备（失败时
//! 答复错误），再 `run` 到流关闭；准备好的资源由守卫在结束或中途放弃时清理。

use std::os::unix::net::UnixStream as StdStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

use super::host::{DeviceInfo, UsbHost};
use super::{HardwareConfig, Kind, usbip};
use crate::store::Isolation;
use crate::supervisor::launcher::Launcher;

/// `/dev/aos/` 下的文件名：字母、数字、连字符、下划线和点，不含路径。
pub fn valid_dev_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n != "."
        && n != ".."
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// `/dev/aos/` 下的相对路径：一个文件名，或声卡的“目录/文件名”（第 4 批）。
pub fn valid_dev_path(p: &str) -> bool {
    let parts: Vec<&str> = p.split('/').collect();
    parts.len() <= 2 && parts.iter().all(|s| valid_dev_name(s))
}

/// 设备文件的路径在 `/dev/` 下，各级都是普通的名字。
pub fn valid_node(p: &Path) -> bool {
    p.strip_prefix("/dev")
        .ok()
        .and_then(|p| p.to_str())
        .is_some_and(|p| p.split('/').all(valid_dev_name))
}

/// 几个设备文件里哪个最能代表这台设备：原始 USB 文件最低，其次是附带的（串口芯片自带的 GPIO
/// 控制器、声卡按键的 `hidraw` 等）。
fn rank(node: &str) -> u8 {
    let any = |p: &[&str]| p.iter().any(|p| node.starts_with(p));
    if any(&["bus/usb/", "usb/hiddev"]) {
        0
    } else if any(&["gpiochip", "hidraw", "i2c-"]) {
        1
    } else {
        2
    }
}

/// 设备文件（`/dev/` 下的路径）在 `/dev/aos/` 下的名字：最能代表设备的只有一个时，它就用硬件
/// 名称，其他的加后缀。声卡的放在以硬件名称命名的目录里（第 4 批）。
pub fn dev_names(name: &str, nodes: &[String]) -> Vec<(String, PathBuf)> {
    let top = nodes.iter().map(|n| rank(n)).max();
    let best: Vec<&String> = nodes.iter().filter(|n| Some(rank(n)) == top).collect();
    let main = match best[..] {
        [n] if !n.starts_with("snd/") => Some(n),
        _ => None,
    };
    nodes
        .iter()
        .map(|n| {
            let short = if main == Some(n) {
                name.to_string()
            } else if let Some(s) = n.strip_prefix("snd/") {
                format!("{name}/{s}")
            } else if n.starts_with("bus/usb/") {
                format!("{name}-usb")
            } else {
                format!("{name}-{}", n.replace('/', "-"))
            };
            (short, Path::new("/dev").join(n))
        })
        .filter(|(n, p)| valid_dev_path(n) && valid_node(p))
        .collect()
}

fn tokio_stream(s: StdStream) -> std::io::Result<UnixStream> {
    s.set_nonblocking(true)?;
    UnixStream::from_std(s)
}

/// 按配置建立本机的一端：模拟驱动用模拟的内核。
pub fn endpoint(
    rt: &crate::config::RuntimeConfig,
    launcher: Option<Arc<dyn Launcher>>,
) -> Endpoint {
    let sim = rt.driver == crate::config::Driver::Sim;
    let host: Arc<dyn UsbHost> = if sim {
        Arc::new(super::host::Shared)
    } else {
        Arc::new(super::host::SysHost {
            cfg: rt.hardware.clone(),
            restrict: true,
        })
    };
    Endpoint {
        data_dir: rt.data_dir.clone(),
        host,
        launcher,
        cfg: rt.hardware.clone(),
        sim,
    }
}

#[derive(Clone)]
pub struct Endpoint {
    pub data_dir: PathBuf,
    pub host: Arc<dyn UsbHost>,
    pub launcher: Option<Arc<dyn Launcher>>,
    pub cfg: HardwareConfig,
    /// 模拟驱动：不核对运行方式，也不真的放入设备文件，只记下事件。
    pub sim: bool,
}

/// 导出的一端。结束时收回导出。
pub struct Exported {
    pub info: DeviceInfo,
    kernel: Option<UnixStream>,
    /// 整台传递时收回导出；模拟的设备没有要收回的。
    guard: Option<ReleaseGuard>,
}

struct ReleaseGuard {
    host: Arc<dyn UsbHost>,
    key: String,
    turn: u64,
}

/// 每个硬件最近一次导出的序号。同一硬件断开后马上重新导出时，旧流可能后结束，它只能收回
/// 自己那一次。导出和收回都在锁内进行。
static EXPORTS: std::sync::Mutex<std::collections::BTreeMap<String, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

impl ReleaseGuard {
    /// 导出并登记。会阻塞。
    fn export(
        host: Arc<dyn UsbHost>,
        key: String,
    ) -> std::io::Result<(DeviceInfo, StdStream, ReleaseGuard)> {
        let mut turns = EXPORTS.lock().unwrap_or_else(|e| e.into_inner());
        let turn = turns.get(&key).copied().unwrap_or(0) + 1;
        turns.insert(key.clone(), turn);
        // 导出中途失败也要收回，让原驱动接回。
        let guard = ReleaseGuard { host, key, turn };
        match guard.host.export(&guard.key) {
            Ok((info, kernel)) => Ok((info, kernel, guard)),
            Err(e) => {
                drop(turns);
                Err(e)
            }
        }
    }
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        let turns = EXPORTS.lock().unwrap_or_else(|e| e.into_inner());
        if turns.get(&self.key) == Some(&self.turn) {
            self.host.release(&self.key);
        }
    }
}

/// 挂入的一端。结束时断开并删去设备文件。
pub struct Attachment {
    stream: Option<UnixStream>,
    guard: AttachGuard,
    /// 容器：设备已交给内核，枚举和放入设备文件要在搬运数据的同时进行。
    pending: Option<Box<Pending>>,
}

struct Pending {
    ep: Endpoint,
    name: String,
    info: DeviceInfo,
    port: u32,
}

impl Pending {
    /// 等设备枚举完，把设备文件放进容器。
    async fn finish(self, guard: &mut AttachGuard) -> Result<(), String> {
        let Pending {
            ep,
            name,
            info,
            port,
        } = self;
        let host = ep.host.clone();
        let (instance, runtime_id) = (guard.instance.clone(), guard.runtime_id.clone());
        let nic = {
            let (l, i, r, n) = (
                ep.launcher.clone(),
                instance.clone(),
                runtime_id.clone(),
                name.clone(),
            );
            let rt = tokio::runtime::Handle::current();
            move |nic: &str| {
                let l = l
                    .as_ref()
                    .ok_or_else(|| std::io::Error::other("本机没有启动器"))?;
                rt.block_on(l.add_nic(&i, &r, nic, &n))
                    .map_err(std::io::Error::other)
            }
        };
        let nodes = tokio::task::spawn_blocking(move || host.settle(&info, port, &nic))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        ep.inject(&instance, &runtime_id, &dev_names(&name, &nodes), guard)
            .await?;
        if let Some(disk) = super::storage::disks(&nodes).first() {
            ep.attach_media(&instance, &runtime_id, &name, disk, guard)
                .await?;
        }
        Ok(())
    }
}

pub struct AttachGuard {
    host: Arc<dyn UsbHost>,
    port: Option<u32>,
    launcher: Option<Arc<dyn Launcher>>,
    instance: String,
    runtime_id: String,
    /// 放进容器的：（`/dev/aos/` 下的名字，设备文件）。
    devs: Vec<(String, PathBuf)>,
    /// 模拟驱动：拆除时只记下事件。
    sim: bool,
    /// 挂进容器的 U 盘：名称和宿主上的目录（模拟驱动为空目录）（第 4 批）。
    media: Option<(String, Option<PathBuf>)>,
}

impl Drop for AttachGuard {
    fn drop(&mut self) {
        // U 盘：先卸载（弹出过的已不在表里），再断开设备。
        let media = self.media.take().and_then(|(name, host)| {
            super::storage::forget(&self.runtime_id, &name).map(|_| (name, host))
        });
        if let Some((name, host)) = media {
            if self.sim {
                super::host::fake()
                    .events
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(format!("umount {} {name}", self.runtime_id));
            } else if let Ok(h) = tokio::runtime::Handle::try_current() {
                let (l, i, r) = (
                    self.launcher.clone(),
                    self.instance.clone(),
                    self.runtime_id.clone(),
                );
                let (host_ref, port) = (self.host.clone(), self.port.take());
                h.spawn(async move {
                    if let Some(l) = l {
                        let _ = l.remove_media(&i, &r, &name, true).await;
                    }
                    if let Some(dir) = host {
                        let _ = super::storage::unmount(&dir, true);
                    }
                    if let Some(p) = port {
                        let _ = tokio::task::spawn_blocking(move || host_ref.detach(p)).await;
                    }
                });
            }
        }
        if self.sim && !self.devs.is_empty() {
            super::host::fake()
                .events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!(
                    "remove {} {}",
                    self.runtime_id,
                    self.devs
                        .iter()
                        .map(|(n, _)| n.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                ));
        }
        if let (Some(l), false) = (self.launcher.clone(), self.devs.is_empty()) {
            let (i, r, n) = (
                self.instance.clone(),
                self.runtime_id.clone(),
                std::mem::take(&mut self.devs),
            );
            if let Ok(h) = tokio::runtime::Handle::try_current() {
                h.spawn(async move { l.remove_devices(&i, &r, &n).await });
            }
        }
        if let Some(p) = self.port {
            self.host.detach(p);
        }
    }
}

/// 虚拟机的硬件通道上第一行的内容。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GuestAttach {
    pub name: String,
    #[serde(flatten)]
    pub device: DeviceInfo,
}

impl Endpoint {
    /// 实例这一代的运行方式（启动时写在 bundle 里）。
    pub fn isolation_of(&self, instance: &str, runtime_id: &str) -> Isolation {
        std::fs::read_to_string(
            self.data_dir
                .join("instances")
                .join(instance)
                .join("bundles")
                .join(runtime_id)
                .join("isolation"),
        )
        .ok()
        .and_then(|s| Isolation::parse(s.trim()))
        .unwrap_or_default()
    }

    fn launcher(&self) -> Result<Arc<dyn Launcher>, String> {
        self.launcher
            .clone()
            .ok_or_else(|| "本机没有启动器".to_string())
    }

    /// A：从 USB/IP 来源导入（第 5 批）。
    pub async fn export_source(
        &self,
        src: &super::source::Registered,
        remote: bool,
    ) -> Result<Exported, String> {
        if !self.cfg.allows(Kind::Usb) || !self.cfg.allow_usbip {
            return Err("节点未开放 USB/IP 来源".into());
        }
        if remote && !self.cfg.allow_remote {
            return Err("节点不允许其他节点上的实例使用本机硬件".into());
        }
        let s = src.clone();
        let (info, kernel) = tokio::task::spawn_blocking(move || {
            super::source::export(&s.source, &s.vendor, &s.product)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        Ok(Exported {
            info,
            kernel: Some(tokio_stream(kernel).map_err(|e| e.to_string())?),
            guard: None,
        })
    }

    /// A：导出。`remote` 为真时要求节点允许其他节点上的实例使用。USB 设备整台交出，
    /// 板载串口、I²C 地址和 GPIO 引脚由节点模拟（第 3 批）。
    pub async fn export(
        &self,
        key: &str,
        remote: bool,
        name: &str,
        params: &serde_json::Value,
    ) -> Result<Exported, String> {
        let kind = Kind::of_key(key).ok_or_else(|| "硬件 ID 无效".to_string())?;
        if !self.cfg.allows(kind) {
            return Err("节点未开放".into());
        }
        if remote && !self.cfg.allow_remote {
            return Err("节点不允许其他节点上的实例使用本机硬件".into());
        }
        let emulated = kind != Kind::Usb;
        let (host, k) = (self.host.clone(), key.to_string());
        let (cfg, sim, n, p) = (self.cfg.clone(), self.sim, name.to_string(), params.clone());
        let (info, kernel, guard) = tokio::task::spawn_blocking(move || {
            if emulated && !sim {
                super::emul::open(&cfg, &k, &n, &p).map(|(i, s)| (i, s, None))
            } else {
                ReleaseGuard::export(host, k).map(|(i, s, g)| (i, s, Some(g)))
            }
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        Ok(Exported {
            info,
            kernel: Some(tokio_stream(kernel).map_err(|e| e.to_string())?),
            guard,
        })
    }

    /// B：挂入。容器交给宿主的内核，虚拟机交给实例内的 daemon。返回时设备还没有出现，
    /// 要靠 [`Attachment::run`] 搬运数据才能枚举。
    pub async fn attach(
        &self,
        instance: &str,
        runtime_id: &str,
        name: &str,
        info: &DeviceInfo,
    ) -> Result<Attachment, String> {
        let iso = if self.sim {
            Isolation::Container
        } else {
            self.isolation_of(instance, runtime_id)
        };
        match iso {
            Isolation::Kvm => {
                let mut ch = self
                    .launcher()?
                    .hw_channel(instance, runtime_id)
                    .await
                    .map_err(|e| e.to_string())?;
                let line = serde_json::to_string(&GuestAttach {
                    name: name.to_string(),
                    device: info.clone(),
                })
                .map_err(|e| e.to_string())?;
                ch.write_all(format!("{line}\n").as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(Attachment {
                    stream: Some(ch),
                    pending: None,
                    guard: AttachGuard {
                        host: self.host.clone(),
                        port: None,
                        launcher: None,
                        instance: instance.into(),
                        runtime_id: runtime_id.into(),
                        devs: vec![],
                        sim: false,
                        media: None,
                    },
                })
            }
            Isolation::Container => {
                let (host, i) = (self.host.clone(), info.clone());
                let (port, kernel) = tokio::task::spawn_blocking(move || host.attach(&i))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
                let guard = AttachGuard {
                    host: self.host.clone(),
                    port: Some(port),
                    launcher: None,
                    instance: instance.into(),
                    runtime_id: runtime_id.into(),
                    devs: vec![],
                    sim: false,
                    media: None,
                };
                Ok(Attachment {
                    stream: Some(tokio_stream(kernel).map_err(|e| e.to_string())?),
                    guard,
                    pending: Some(Box::new(Pending {
                        ep: self.clone(),
                        name: name.to_string(),
                        info: info.clone(),
                        port,
                    })),
                })
            }
        }
    }

    async fn inject(
        &self,
        instance: &str,
        runtime_id: &str,
        devs: &[(String, PathBuf)],
        guard: &mut AttachGuard,
    ) -> Result<(), String> {
        if self.sim {
            super::host::fake()
                .events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!(
                    "inject {runtime_id} {}",
                    devs.iter()
                        .map(|(n, _)| n.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                ));
            guard.devs = devs.to_vec();
            guard.sim = true;
            return Ok(());
        }
        let l = self.launcher()?;
        // 先记下再放：中途失败时已放进去的也要拆除。
        guard.launcher = Some(l.clone());
        guard.devs = devs.to_vec();
        l.add_devices(instance, runtime_id, devs)
            .await
            .map_err(|e| e.to_string())
    }

    /// U 盘进容器：提高单次传输，挂到宿主，再放进 `/media/<名称>`（第 4 批）。
    async fn attach_media(
        &self,
        instance: &str,
        runtime_id: &str,
        name: &str,
        disk: &str,
        guard: &mut AttachGuard,
    ) -> Result<(), String> {
        let m = super::storage::Media {
            instance: instance.to_string(),
            host: None,
        };
        if self.sim {
            super::host::fake()
                .events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!("mount {runtime_id} {name}"));
            super::storage::remember(runtime_id, name, m);
            guard.media = Some((name.to_string(), None));
            return Ok(());
        }
        let d = disk.to_string();
        let vol = tokio::task::spawn_blocking(move || {
            let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
            if super::storage::can_raise(&release) {
                super::storage::raise_max_sectors(
                    Path::new("/sys"),
                    &d,
                    std::time::Duration::from_secs(2),
                );
            }
            // 分区可能比整盘晚出现。
            let t = std::time::Instant::now();
            loop {
                if let Some(v) = super::storage::volume(&d) {
                    return Some(v);
                }
                if t.elapsed() > std::time::Duration::from_secs(5) {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        })
        .await
        .map_err(|e| e.to_string())?;
        let Some((dev, fs)) = vol else {
            tracing::warn!(hardware = name, "U 盘上没有能识别的文件系统，不挂载");
            return Ok(());
        };
        let l = self.launcher()?;
        let slot =
            crate::supervisor::idmap::slot(&self.data_dir, instance).map_err(|e| e.to_string())?;
        let base = crate::supervisor::idmap::host_base(slot);
        let dir = super::storage::host_dir(runtime_id, name);
        let (dv, fsc, dirc) = (dev.clone(), fs.clone(), dir.clone());
        tokio::task::spawn_blocking(move || super::storage::mount(&dv, &fsc, &dirc, base))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        if let Err(e) = l
            .add_media(
                instance,
                runtime_id,
                name,
                &dir,
                !super::storage::owner_by_option(&fs),
            )
            .await
        {
            let _ = super::storage::unmount(&dir, true);
            return Err(e.to_string());
        }
        super::storage::remember(
            runtime_id,
            name,
            super::storage::Media {
                host: Some(dir.clone()),
                ..m
            },
        );
        guard.launcher = Some(l);
        guard.media = Some((name.to_string(), Some(dir)));
        Ok(())
    }

    /// 弹出 U 盘：先在容器里卸载（仍被占用时失败），再卸载宿主上的挂载（第 4 批）。
    /// 失败的原因以 `hardware_busy` 或 `hardware_not_storage` 开头。
    pub async fn eject(&self, instance: &str, runtime_id: &str, name: &str) -> Result<(), String> {
        let m = super::storage::find(runtime_id, name)
            .filter(|m| m.instance == instance)
            .ok_or_else(|| "hardware_not_storage：不是挂进容器的 U 盘".to_string())?;
        if self.sim {
            super::host::fake()
                .events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!("eject {runtime_id} {name}"));
            super::storage::forget(runtime_id, name);
            return Ok(());
        }
        self.launcher()?
            .remove_media(instance, runtime_id, name, false)
            .await
            .map_err(|e| e.to_string())?;
        if let Some(dir) = &m.host
            && super::storage::unmount(dir, false).is_err()
        {
            let _ = super::storage::unmount(dir, true);
        }
        super::storage::forget(runtime_id, name);
        Ok(())
    }

    /// 断开之前收尾：写完没落盘的内容，再卸载 U 盘。数据要经过硬件流，断开以后再卸载，
    /// 最近的写入就丢了。仍在用盘的程序不拦着，它们之后的读写会失败。不是 U 盘时什么也不做。
    pub async fn release(
        &self,
        instance: &str,
        runtime_id: &str,
        name: &str,
    ) -> Result<(), String> {
        let Some(m) = super::storage::find(runtime_id, name).filter(|m| m.instance == instance)
        else {
            if !self.sim && self.isolation_of(instance, runtime_id) == Isolation::Kvm {
                return self.sync_guest(instance, runtime_id).await;
            }
            return Ok(());
        };
        if self.sim {
            super::host::fake()
                .events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!("umount {runtime_id} {name}"));
            super::storage::forget(runtime_id, name);
            return Ok(());
        }
        let flush = |dir: PathBuf| async move {
            tokio::task::spawn_blocking(move || super::storage::flush(&dir))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
        };
        // 容器已经清理过时目录不在了，那时已经写完。
        let dir = m.host.filter(|d| d.exists());
        let mut r = Ok(());
        if let Some(d) = &dir {
            r = flush(d.clone()).await;
        }
        let _ = self
            .launcher()?
            .remove_media(instance, runtime_id, name, true)
            .await;
        if let Some(d) = dir {
            // 第一遍期间又写入的。
            r = r.and(flush(d.clone()).await);
            let _ = tokio::task::spawn_blocking(move || super::storage::unmount(&d, true)).await;
        }
        super::storage::forget(runtime_id, name);
        r
    }

    /// 虚拟机里的 U 盘由实例自己挂载，断开前请它把没落盘的内容写完。系统盘是 `vd*`，
    /// 有 `sd*` 才有 U 盘。
    async fn sync_guest(&self, instance: &str, runtime_id: &str) -> Result<(), String> {
        let argv = [
            "/bin/sh",
            "-c",
            "for d in /sys/block/sd*; do [ -e \"$d\" ] && exec sync; done; exit 0",
        ]
        .map(String::from);
        let mut io = self
            .launcher()?
            .exec(instance, runtime_id, &argv)
            .await
            .map_err(|e| e.to_string())?;
        drop(io.stdin);
        match io.child.wait().await.map_err(|e| e.to_string())? {
            Some(0) => Ok(()),
            c => Err(format!("sync 退出码 {c:?}")),
        }
    }

    /// 同一节点：在本机导出再挂入，不经过 Main。
    pub async fn local(
        &self,
        instance: &str,
        runtime_id: &str,
        name: &str,
        key: &str,
        params: &serde_json::Value,
        source: Option<&super::source::Registered>,
    ) -> Result<LocalLink, String> {
        let ex = match source {
            // USB/IP 来源：在本机导入（第 5 批）。
            Some(src) => self.export_source(src, false).await?,
            None => self.export(key, false, name, params).await?,
        };
        let att = self.attach(instance, runtime_id, name, &ex.info).await?;
        Ok(LocalLink { ex, att })
    }
}

/// 硬件流没有半关闭语义。任一方向读到 EOF 就归还硬件，不等另一个方向也结束。
pub(crate) async fn relay<A, B>(a: A, b: B) -> std::io::Result<()>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (mut ar, mut aw) = tokio::io::split(a);
    let (mut br, mut bw) = tokio::io::split(b);
    tokio::select! {
        r = tokio::io::copy(&mut ar, &mut bw) => r.map(|_| ()),
        r = tokio::io::copy(&mut br, &mut aw) => r.map(|_| ()),
    }
}

impl Exported {
    /// 把导出接到对端，直到任一端关闭。
    pub async fn run<S>(mut self, peer: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let Some(kernel) = self.kernel.take() else {
            return;
        };
        let _ = relay(kernel, peer).await;
        drop(self.guard);
    }
}

impl Attachment {
    /// 搬运数据直到任一端关闭。容器同时完成挂入，失败时关闭这条流，由接通器稍后重试。
    pub async fn run<S>(mut self, peer: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let Some(s) = self.stream.take() else {
            return;
        };
        let Some(pending) = self.pending.take() else {
            let _ = relay(s, peer).await;
            return;
        };
        let name = pending.name.clone();
        let sim = pending.ep.sim;
        let quiet = pending.ep.host.quiet(pending.port);
        let copy = async move {
            // 模拟驱动的数据不是 USB/IP 报文。
            if sim {
                let _ = relay(s, peer).await;
            } else if let Err(e) = usbip::guarded(peer, s, quiet).await {
                tracing::debug!("硬件流结束：{e}");
            }
        };
        tokio::pin!(copy);
        let done = tokio::select! {
            _ = &mut copy => return,
            r = pending.finish(&mut self.guard) => r,
        };
        match done {
            Ok(()) => {
                copy.await;
            }
            Err(e) => tracing::warn!(hardware = %name, "硬件挂入失败：{e}"),
        }
    }
}

pub struct LocalLink {
    ex: Exported,
    att: Attachment,
}

impl LocalLink {
    /// 保持接通，直到控制流关闭（读到结尾或出错）。
    pub async fn run<S>(self, mut ctl: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (a, b) = tokio::io::duplex(256 * 1024);
        let exp = self.ex.run(a);
        let att = self.att.run(b);
        let mut buf = [0u8; 64];
        let watch = async {
            while let Ok(n) = ctl.read(&mut buf).await {
                if n == 0 {
                    break;
                }
            }
        };
        tokio::select! {
            _ = exp => {}
            _ = att => {}
            _ = watch => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_eof_stops_both_directions() {
        let (mut a, a1) = tokio::io::duplex(8);
        let (mut b, b1) = tokio::io::duplex(8);
        let task = tokio::spawn(relay(a1, b1));
        a.write_all(b"abc").await.unwrap();
        let mut buf = [0; 3];
        b.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"abc");
        b.shutdown().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(a.read(&mut buf).await.unwrap(), 0);
    }

    /// 重新导出之后，旧的一次结束时不收回新的。
    #[test]
    fn a_late_release_does_not_undo_a_newer_export() {
        let host = Arc::new(super::super::host::FakeHost::default());
        let key = "usb-late-release-test".to_string();
        let (_, _, old) = ReleaseGuard::export(host.clone(), key.clone()).unwrap();
        let (_, _, new) = ReleaseGuard::export(host.clone(), key.clone()).unwrap();
        drop(old);
        assert_eq!(host.events().len(), 2, "{:?}", host.events());
        drop(new);
        assert_eq!(host.events()[2], format!("release {key}"));
    }

    #[test]
    fn names_and_paths() {
        let names = |name: &str, nodes: &[&str]| -> Vec<String> {
            let nodes: Vec<String> = nodes.iter().map(|n| n.to_string()).collect();
            dev_names(name, &nodes)
                .into_iter()
                .map(|(n, _)| n)
                .collect()
        };
        let raw = "bus/usb/007/003";
        // 最能代表设备的只有一个：用硬件名称，其他的加后缀。
        assert_eq!(names("sdr", &[raw]), ["sdr"]);
        assert_eq!(
            names("scanner", &["hidraw1", raw]),
            ["scanner", "scanner-usb"]
        );
        assert_eq!(
            names("meter", &["gpiochip2", "ttyUSB0", raw]),
            ["meter-gpiochip2", "meter", "meter-usb"]
        );
        assert_eq!(names("printer", &["usb/lp0", raw])[0], "printer");
        assert_eq!(
            names("ups", &["hidraw0", "usb/hiddev0"]),
            ["ups", "ups-usb-hiddev0"]
        );
        // 有几个时都加后缀。
        assert_eq!(
            names("modem", &["ttyUSB1", "ttyUSB2"]),
            ["modem-ttyUSB1", "modem-ttyUSB2"]
        );
        assert_eq!(names("kbd", &["hidraw1", "hidraw2"])[0], "kbd-hidraw1");
        // 声卡放在目录里，单个设备文件也一样。
        assert_eq!(
            names("mic", &["snd/controlC1", "snd/pcmC1D0c", "hidraw0"]),
            ["mic/controlC1", "mic/pcmC1D0c", "mic-hidraw0"]
        );
        assert_eq!(names("mic", &["snd/controlC1"]), ["mic/controlC1"]);
        assert_eq!(
            dev_names("mic", &["snd/pcmC1D0c".into()])[0].1,
            PathBuf::from("/dev/snd/pcmC1D0c")
        );
        assert!(names("x", &["a/../../b c"]).is_empty());
        assert!(valid_node(Path::new("/dev/bus/usb/001/002")));
        for bad in ["/dev", "/dev/../etc/x", "/proc/x", "ttyUSB0"] {
            assert!(!valid_node(Path::new(bad)), "{bad}");
        }
        assert!(valid_dev_name("modem-ttyUSB1"));
        assert!(valid_dev_path("mic/pcmC1D0c"));
        assert!(!valid_dev_path("a/b/c") && !valid_dev_path("../x") && !valid_dev_path("a//b"));
        for bad in ["", ".", "..", "a/b", "x y", &"a".repeat(65)] {
            assert!(!valid_dev_name(bad), "{bad}");
        }
    }
}

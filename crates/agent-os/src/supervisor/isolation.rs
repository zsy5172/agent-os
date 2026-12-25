//! 运行方式的本机检查与可用方式（25，isolation.md 的“节点检查与上报”）。
//!
//! 节点把三项检查放进现有的上报，名称为 `isolation:kvm`、`isolation:container`、
//! `isolation:gvisor`。本机节点由 Main 用同一函数检查。

use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::config::RuntimeConfig;
use crate::node::wire::Check;
use crate::store::Isolation;

/// 本版本已实现启动器的方式。尚未实现的方式检查结果记为不通过。
pub const IMPLEMENTED: &[Isolation] = &[Isolation::Kvm, Isolation::Container, Isolation::Gvisor];

/// 节点所有者没有开放时的原因。
pub const NOT_ALLOWED: &str = "节点所有者没有开放";

fn check(i: Isolation, res: Result<String, String>) -> Check {
    match res {
        Ok(detail) => Check {
            name: i.check_name(),
            ok: true,
            detail,
        },
        Err(detail) => Check {
            name: i.check_name(),
            ok: false,
            detail,
        },
    }
}

fn version(bin: &Path) -> Result<String, String> {
    let mut child = std::process::Command::new(bin)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("{}：{e}", bin.display()))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = String::new();
                if let Some(mut o) = child.stdout.take() {
                    use std::io::Read;
                    let _ = o.read_to_string(&mut out);
                }
                if !status.success() {
                    return Err(format!("{} --version 以 {status} 结束", bin.display()));
                }
                return Ok(out.lines().next().unwrap_or("").to_string());
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} --version 超时", bin.display()));
            }
            Err(e) => return Err(format!("{}：{e}", bin.display())),
        }
    }
}

/// ARM64 上 Cloud Hypervisor 只支持 GICv3（25）。
fn gic_v3() -> Result<(), String> {
    if std::env::consts::ARCH != "aarch64" {
        return Ok(());
    }
    let irq = std::fs::read_to_string("/proc/interrupts").unwrap_or_default();
    if irq.contains("GICv3") || irq.contains("GICv4") {
        return Ok(());
    }
    Err("中断控制器不是 GICv3，Cloud Hypervisor 需要 GICv3".into())
}

/// 路径的每一级上级目录里，第一个其他用户进不去的。
fn closed_parent(p: &Path) -> Option<&Path> {
    use std::os::unix::fs::PermissionsExt;
    p.ancestors()
        .skip(1)
        .filter(|a| !a.as_os_str().is_empty())
        .find(|a| std::fs::metadata(a).is_ok_and(|m| m.permissions().mode() & 0o001 == 0))
}

/// `[runtime.vm]` 的程序、内核和模块目录都在，低权限的编号能进入它们所在的目录（25）。
pub fn vm_files(vm: &crate::config::VmConfig) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    for (p, exe) in [
        (&vm.cloud_hypervisor, true),
        (&vm.virtiofsd, true),
        (&vm.kernel, false),
        (&vm.initrd, false),
        (&vm.modules, false),
    ] {
        match std::fs::metadata(p) {
            Ok(m) if !exe || m.permissions().mode() & 0o111 != 0 => {}
            _ => return Err(format!("找不到 {}", p.display())),
        }
        if let Some(d) = closed_parent(p) {
            return Err(format!(
                "其他用户进不了 {}，虚拟机程序以低权限运行，用不了 {}",
                d.display(),
                p.display()
            ));
        }
    }
    if !["/usr/sbin/mkfs.ext4", "/sbin/mkfs.ext4"]
        .iter()
        .any(|p| Path::new(p).exists())
    {
        return Err("找不到 mkfs.ext4（e2fsprogs）".into());
    }
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        return Err("没有 cgroup v2".into());
    }
    Ok(())
}

/// 启动选定虚拟机的实例前再检查一次（A119）。
pub fn kvm_check(vm: &crate::config::VmConfig) -> Result<String, String> {
    kvm_probe(vm)
}

fn kvm_probe(vm: &crate::config::VmConfig) -> Result<String, String> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "没有 /dev/kvm".to_string(),
            _ => format!("无法打开 /dev/kvm：{e}"),
        })?;
    gic_v3()?;
    vm_files(vm)?;
    version(&vm.cloud_hypervisor)
}

fn container_probe(rt: &RuntimeConfig) -> Result<String, String> {
    let v = version(&rt.runc)?;
    let max = std::fs::read_to_string("/proc/sys/user/max_user_namespaces")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if max == 0 {
        return Err("内核没有开放用户命名空间".into());
    }
    // cgroup v2；混合挂载时要有 v2 层和 name=systemd 层，容器的 systemd 才能拿到委托。
    let v2 = Path::new("/sys/fs/cgroup/cgroup.controllers").exists();
    let hybrid = Path::new("/sys/fs/cgroup/unified/cgroup.controllers").exists()
        && Path::new("/sys/fs/cgroup/systemd").is_dir();
    if !v2 && !hybrid {
        return Err("没有 cgroup v2".into());
    }
    super::idmap::probe(&rt.data_dir)?;
    Ok(v)
}

fn gate(i: Isolation, res: Result<String, String>) -> Result<String, String> {
    res.and_then(|d| {
        if IMPLEMENTED.contains(&i) {
            Ok(d)
        } else {
            Err(format!("本版本尚未实现{}", super::multi::label(i)))
        }
    })
}

fn allowed(
    rt: &RuntimeConfig,
    i: Isolation,
    res: Result<String, String>,
) -> Result<String, String> {
    match &rt.isolation {
        Some(list) if !list.contains(&i) => Err(NOT_ALLOWED.into()),
        _ => res,
    }
}

/// 本机的三项检查。
/// 会运行 `runc --version` 和 `runsc --version`，在阻塞线程里调用。
pub fn checks(rt: &RuntimeConfig) -> Vec<Check> {
    let kvm = gate(Isolation::Kvm, kvm_probe(&rt.vm));
    let container = gate(Isolation::Container, container_probe(rt));
    let gvisor = version(&rt.runsc);
    [
        (Isolation::Kvm, kvm),
        (Isolation::Container, container),
        (Isolation::Gvisor, gvisor),
    ]
    .into_iter()
    .map(|(i, r)| check(i, allowed(rt, i, r)))
    .collect()
}

/// 模拟驱动：三种方式都算支持，仍按所有者限制。
pub fn simulated(rt: &RuntimeConfig) -> Vec<Check> {
    Isolation::ALL
        .into_iter()
        .map(|i| check(i, allowed(rt, i, Ok("模拟驱动".into()))))
        .collect()
}

/// 一个节点的运行方式：新建实例可选的方式（第一项为默认值）和不可用的原因。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Choices {
    pub available: Vec<Isolation>,
    pub unavailable: Vec<Unavailable>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Unavailable {
    pub isolation: Isolation,
    pub reason: String,
}

impl Choices {
    pub fn default_isolation(&self) -> Isolation {
        self.available.first().copied().unwrap_or_default()
    }

    pub fn reason(&self, i: Isolation) -> String {
        self.unavailable
            .iter()
            .find(|u| u.isolation == i)
            .map(|u| u.reason.clone())
            .unwrap_or_else(|| "这个节点不支持".into())
    }
}

/// 由检查结果得出可用方式。上报里没有 `isolation:*` 的旧版本节点只支持 `gvisor`。
/// `kvm` 或 `container` 可用时不再允许新建 `gvisor` 实例（25 的迁移）。
pub fn choices(checks: &[Value]) -> Choices {
    let find = |i: Isolation| {
        checks
            .iter()
            .find(|c| c["name"].as_str() == Some(i.check_name().as_str()))
    };
    if Isolation::ALL.into_iter().all(|i| find(i).is_none()) {
        return Choices {
            available: vec![Isolation::Gvisor],
            unavailable: vec![
                Unavailable {
                    isolation: Isolation::Kvm,
                    reason: "节点版本较旧".into(),
                },
                Unavailable {
                    isolation: Isolation::Container,
                    reason: "节点版本较旧".into(),
                },
            ],
        };
    }
    let mut available = Vec::new();
    let mut unavailable = Vec::new();
    for i in [Isolation::Kvm, Isolation::Container] {
        match find(i) {
            Some(c) if c["ok"].as_bool() == Some(true) => available.push(i),
            Some(c) => unavailable.push(Unavailable {
                isolation: i,
                reason: c["detail"].as_str().unwrap_or("").to_string(),
            }),
            None => unavailable.push(Unavailable {
                isolation: i,
                reason: "节点没有上报".into(),
            }),
        }
    }
    if available.is_empty() {
        match find(Isolation::Gvisor) {
            Some(c) if c["ok"].as_bool() == Some(false) => {
                let reason = c["detail"].as_str().unwrap_or("").to_string();
                if reason == NOT_ALLOWED {
                    unavailable.push(Unavailable {
                        isolation: Isolation::Gvisor,
                        reason,
                    });
                } else {
                    // runsc 本身的问题由节点可用性报告，这里仍列为唯一的方式。
                    available.push(Isolation::Gvisor);
                }
            }
            _ => available.push(Isolation::Gvisor),
        }
    } else {
        unavailable.push(Unavailable {
            isolation: Isolation::Gvisor,
            reason: "已有虚拟机或容器可用，新实例不再使用 gVisor".into(),
        });
    }
    Choices {
        available,
        unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn c(name: &str, ok: bool, detail: &str) -> Value {
        json!({"name": name, "ok": ok, "detail": detail})
    }

    #[test]
    fn vm_files_must_be_reachable_by_other_users() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let sub = d.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        let mode =
            |p: &Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        for p in [d.path(), &d.path().join("a"), &sub] {
            mode(p, 0o755);
        }
        let f = sub.join("vmlinux");
        // 临时目录自己的上级不在测试控制之内，只看这几级。
        let closed = |f: &Path| {
            closed_parent(f)
                .filter(|p| p.starts_with(d.path()))
                .is_some()
        };
        assert!(!closed(&f));
        mode(&d.path().join("a"), 0o750);
        assert_eq!(closed_parent(&f), Some(d.path().join("a").as_path()));
    }

    #[test]
    fn old_nodes_only_offer_gvisor() {
        let ch = choices(&[c("runsc", true, "")]);
        assert_eq!(ch.available, [Isolation::Gvisor]);
        assert_eq!(ch.reason(Isolation::Kvm), "节点版本较旧");
    }

    #[test]
    fn prefers_kvm_then_container_and_retires_gvisor() {
        let ch = choices(&[
            c("isolation:kvm", true, ""),
            c("isolation:container", true, ""),
            c("isolation:gvisor", true, ""),
        ]);
        assert_eq!(ch.available, [Isolation::Kvm, Isolation::Container]);
        assert_eq!(ch.default_isolation(), Isolation::Kvm);
        assert!(ch.reason(Isolation::Gvisor).contains("不再使用"));

        let ch = choices(&[
            c("isolation:kvm", false, "没有 /dev/kvm"),
            c("isolation:container", true, ""),
            c("isolation:gvisor", true, ""),
        ]);
        assert_eq!(ch.available, [Isolation::Container]);
        assert_eq!(ch.reason(Isolation::Kvm), "没有 /dev/kvm");
    }

    #[test]
    fn falls_back_to_gvisor_unless_the_owner_closed_it() {
        let ch = choices(&[
            c("isolation:kvm", false, "没有 /dev/kvm"),
            c("isolation:container", false, NOT_ALLOWED),
            c("isolation:gvisor", false, "runsc 缺失"),
        ]);
        assert_eq!(ch.available, [Isolation::Gvisor]);
        let ch = choices(&[
            c("isolation:kvm", false, "没有 /dev/kvm"),
            c("isolation:container", false, NOT_ALLOWED),
            c("isolation:gvisor", false, NOT_ALLOWED),
        ]);
        assert!(ch.available.is_empty());
    }

    #[test]
    fn owner_limit_and_simulated_checks() {
        let rt = RuntimeConfig {
            isolation: Some(vec![Isolation::Container]),
            ..Default::default()
        };
        let cs: Vec<Value> = simulated(&rt)
            .into_iter()
            .map(|c| serde_json::to_value(c).unwrap())
            .collect();
        let ch = choices(&cs);
        assert_eq!(ch.available, [Isolation::Container]);
        assert_eq!(ch.reason(Isolation::Kvm), NOT_ALLOWED);
    }
}

#[cfg(test)]
mod settings_tests {
    use crate::store::{Isolation, RuntimeSettings};

    #[test]
    fn old_records_read_as_gvisor_and_gvisor_is_not_written() {
        let old = r#"{"base_system":"debian-13","cpu":1.0,"memory_mb":512,"pids":256,"network":"offline"}"#;
        let r: RuntimeSettings = serde_json::from_str(old).unwrap();
        assert_eq!(r.isolation, Isolation::Gvisor);
        assert!(!serde_json::to_string(&r).unwrap().contains("isolation"));
        let mut r = r;
        r.isolation = Isolation::Kvm;
        assert!(
            serde_json::to_string(&r)
                .unwrap()
                .contains(r#""isolation":"kvm""#)
        );
    }
}

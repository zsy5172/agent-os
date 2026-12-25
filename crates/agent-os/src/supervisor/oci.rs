//! OCI 模板（06）。宿主按固定模板生成 `config.json`，管理页的任何输入都不能
//! 直接进入其中：只有实例 ID、代次、资源数值和宿主自己的路径。

use std::path::Path;

use serde_json::{Value, json};

/// Docker 默认能力去掉 `CAP_NET_RAW` 后的 13 项（05：默认关闭原始套接字）。runsc 另以
/// `--net-raw=false --allow-packet-socket-write=false` 关闭，两层都关。
pub const CAPABILITIES: &[&str] = &[
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_FSETID",
    "CAP_FOWNER",
    "CAP_MKNOD",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETFCAP",
    "CAP_SETPCAP",
    "CAP_NET_BIND_SERVICE",
    "CAP_SYS_CHROOT",
    "CAP_KILL",
    "CAP_AUDIT_WRITE",
];

pub const TOOLS_MOUNT: &str = "/opt/agent-os";

/// 用 `runsc list` 或 `runc list` 列出没有停止的沙箱，两者的参数和输出格式相同。状态目录
/// 里没有本项目的沙箱时不要求程序存在，节点可以只装其中一种。
pub fn list_running(bin: &Path, root: &Path) -> std::io::Result<Vec<String>> {
    #[derive(serde::Deserialize)]
    struct Container {
        id: String,
        status: String,
    }
    let recorded = match std::fs::read_dir(root) {
        Ok(d) => d
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("aos-")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    if !recorded {
        return Ok(Vec::new());
    }
    let fail = |e: String| {
        std::io::Error::other(format!(
            "{} 里有沙箱记录，但无法用 {} 核对：{e}",
            root.display(),
            bin.display()
        ))
    };
    let out = std::process::Command::new(bin)
        .arg("--root")
        .arg(root)
        .args(["list", "--format=json"])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| fail(e.to_string()))?;
    if !out.status.success() {
        return Err(fail(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    // 空列表可能编码为 null。
    let list: Option<Vec<Container>> =
        serde_json::from_slice(&out.stdout).map_err(|e| fail(e.to_string()))?;
    Ok(list
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.status != "stopped")
        .map(|c| c.id)
        .collect())
}

pub struct OciParams<'a> {
    pub instance: &'a str,
    pub epoch: i64,
    pub runtime_id: &'a str,
    pub system: &'a Path,
    pub workspace: &'a Path,
    pub tools_dir: &'a Path,
    pub cpu: f64,
    pub memory_mb: u64,
    pub pids: u64,
    /// 联网实例本代的网络命名空间文件。
    pub netns: Option<&'a Path>,
}

fn bind(dest: &str, src: &Path, ro: bool) -> Value {
    json!({
        "destination": dest,
        "type": "bind",
        "source": src,
        "options": ["rbind", if ro { "ro" } else { "rw" }, "nosuid", "nodev"],
    })
}

pub fn config(p: &OciParams<'_>) -> Value {
    let caps: Vec<&str> = CAPABILITIES.to_vec();
    let mut network = json!({"type": "network"});
    if let Some(ns) = p.netns {
        network["path"] = json!(ns);
    }
    let period: u64 = 100_000;
    let quota = (p.cpu * period as f64).round().max(1000.0) as i64;
    json!({
        "ociVersion": "1.0.2",
        "process": {
            "terminal": false,
            "user": {"uid": 0, "gid": 0},
            "args": ["/sbin/init"],
            "env": [
                "container=agent-os",
                format!("AGENT_OS_INSTANCE={}", p.instance),
                format!("AGENT_OS_EPOCH={}", p.epoch),
                "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                "HOME=/root",
                "LANG=C.UTF-8",
            ],
            "cwd": "/",
            "capabilities": {
                "bounding": caps,
                "effective": caps,
                "permitted": caps,
                "inheritable": [],
            },
            "rlimits": [{"type": "RLIMIT_NOFILE", "hard": 65536, "soft": 65536}],
            "noNewPrivileges": false,
        },
        "root": {"path": p.system, "readonly": false},
        "hostname": "device",
        "mounts": [
            {"destination": "/proc", "type": "proc", "source": "proc"},
            {"destination": "/dev", "type": "tmpfs", "source": "tmpfs",
             "options": ["nosuid", "strictatime", "mode=755", "size=65536k"]},
            {"destination": "/dev/pts", "type": "devpts", "source": "devpts",
             "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620"]},
            {"destination": "/dev/shm", "type": "tmpfs", "source": "shm",
             "options": ["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"]},
            {"destination": "/sys", "type": "sysfs", "source": "sysfs",
             "options": ["nosuid", "noexec", "nodev", "ro"]},
            // runsc 提供的实例内 cgroup v2，绝不绑定宿主 cgroup 树。
            {"destination": "/sys/fs/cgroup", "type": "cgroup", "source": "cgroup",
             "options": ["nosuid", "noexec", "nodev", "rw"]},
            // /run 与 /run/lock 设大小上限：写满它们会占用实例内存直到整个实例被
            // OOM，包括 systemd 和 daemon（自定）。/tmp 是工作用的临时空间，只受实例
            // 内存上限约束。
            {"destination": "/run", "type": "tmpfs", "source": "tmpfs",
             "options": ["nosuid", "nodev", "mode=755", "size=65536k"]},
            {"destination": "/run/lock", "type": "tmpfs", "source": "tmpfs",
             "options": ["nosuid", "nodev", "noexec", "mode=1777", "size=8192k"]},
            {"destination": "/tmp", "type": "tmpfs", "source": "tmpfs",
             "options": ["nosuid", "nodev", "mode=1777"]},
            bind("/workspace", p.workspace, false),
            bind(TOOLS_MOUNT, p.tools_dir, true),
        ],
        "linux": {
            "namespaces": [
                {"type": "pid"},
                {"type": "cgroup"},
                {"type": "ipc"},
                {"type": "uts"},
                {"type": "mount"},
                network,
            ],
            "cgroupsPath": format!("/agent-os/{}", p.runtime_id),
            "resources": {
                "cpu": {"quota": quota, "period": period},
                "memory": {"limit": (p.memory_mb as i64) * 1024 * 1024},
                "pids": {"limit": p.pids as i64},
            },
        },
    })
}

/// Docker 的默认 seccomp 规则，取自 moby/profiles 提交 8c7b0d2 的 `seccomp/default.json`
/// （Apache-2.0）。启动时按本实例的能力集和架构换成 OCI 格式（25）。
const SECCOMP_DEFAULT: &str = include_str!("seccomp-default.json");

fn docker_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// 按能力集和架构筛选 Docker 默认规则，得到 OCI 的 `linux.seccomp`。
pub fn seccomp(caps: &[&str]) -> Value {
    let d: Value = serde_json::from_str(SECCOMP_DEFAULT).expect("内置 seccomp 规则");
    let arch = docker_arch();
    let scmp = match arch {
        "amd64" => "SCMP_ARCH_X86_64",
        "arm64" => "SCMP_ARCH_AARCH64",
        _ => "",
    };
    let has = |list: &Value, x: &str| list.as_array().is_some_and(|a| a.iter().any(|v| v == x));
    let all_caps = |list: &Value| {
        list.as_array().is_some_and(|a| {
            a.iter()
                .all(|c| c.as_str().is_some_and(|c| caps.contains(&c)))
        })
    };
    let keep = |s: &Value| {
        let (inc, exc) = (&s["includes"], &s["excludes"]);
        if !inc["caps"].is_null() && !all_caps(&inc["caps"]) {
            return false;
        }
        if !inc["arches"].is_null() && !has(&inc["arches"], arch) {
            return false;
        }
        if !exc["caps"].is_null() && all_caps(&exc["caps"]) {
            return false;
        }
        if !exc["arches"].is_null() && has(&exc["arches"], arch) {
            return false;
        }
        true
    };
    let architectures: Vec<Value> = d["archMap"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["architecture"] == scmp)
        .flat_map(|m| {
            std::iter::once(m["architecture"].clone()).chain(
                m["subArchitectures"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            )
        })
        .collect();
    let syscalls: Vec<Value> = d["syscalls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| keep(s))
        .map(|s| {
            let mut o = serde_json::Map::new();
            for k in ["names", "action", "args", "errnoRet"] {
                if !s[k].is_null() {
                    o.insert(k.into(), s[k].clone());
                }
            }
            Value::Object(o)
        })
        .collect();
    json!({
        "defaultAction": d["defaultAction"],
        "defaultErrnoRet": d["defaultErrnoRet"],
        "architectures": architectures,
        "syscalls": syscalls,
    })
}

/// 授权硬件可能用到的字符设备主设备号：USB 串口、ACM、video4linux、声卡、USB 原始设备、
/// USB 杂项（24）。
pub const USB_MAJORS: [u32; 6] = [188, 166, 81, 116, 189, 180];

/// `/dev/i2c-*` 的主设备号（24 第 3 批）。
pub const I2C_MAJOR: u32 = 89;

/// `/proc/devices` 里字符设备的主设备号（`gpiochip`、`hidraw` 是动态分配的）。
pub fn char_major(name: &str) -> Option<u32> {
    let s = std::fs::read_to_string("/proc/devices").ok()?;
    s.lines()
        .skip_while(|l| !l.starts_with("Character devices"))
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .find_map(|l| {
            let mut it = l.split_whitespace();
            let major = it.next()?.parse().ok()?;
            (it.next()? == name).then_some(major)
        })
}

/// runc 容器的模板（25）：在 runsc 模板上加用户命名空间、seccomp、设备规则，以及与 runc
/// 默认相同的遮蔽和只读路径。`userns` 是节点建好的用户命名空间，编号映射已经写好，runc
/// 不接受同时再给映射。`p` 里的系统目录、工作区和工具目录是已经建好的映射挂载点。
pub fn container(p: &OciParams<'_>, userns: &Path, tools_version_dir: &Path) -> Value {
    let mut v = config(p);
    let l = &mut v["linux"];
    if let Some(ns) = l["namespaces"].as_array_mut() {
        ns.push(json!({"type": "user", "path": userns}));
    }
    l["seccomp"] = seccomp(CAPABILITIES);
    let mut devices = vec![json!({"allow": false, "access": "rwm"})];
    // 授权的 USB 设备由节点挂进 /dev/aos（24）：放行这几类字符设备的主设备号。
    for major in USB_MAJORS
        .into_iter()
        .chain([I2C_MAJOR])
        .chain(char_major("gpiochip"))
        .chain(char_major("hidraw"))
    {
        devices.push(json!({"allow": true, "type": "c", "major": major, "access": "rwm"}));
    }
    l["resources"]["devices"] = Value::Array(devices);
    l["maskedPaths"] = json!([
        "/proc/acpi",
        "/proc/asound",
        "/proc/kcore",
        "/proc/keys",
        "/proc/latency_stats",
        "/proc/timer_list",
        "/proc/timer_stats",
        "/proc/sched_debug",
        "/proc/scsi",
        "/sys/firmware",
        "/sys/devices/virtual/powercap"
    ]);
    l["readonlyPaths"] = json!([
        "/proc/bus",
        "/proc/fs",
        "/proc/irq",
        "/proc/sys",
        "/proc/sysrq-trigger"
    ]);
    // 联网实例加入宿主建立的网络命名空间，它不属于实例的用户命名空间，内核不许在里面
    // 新挂 sysfs；改为递归只读绑定宿主的 /sys（与 runc 无特权模式相同）。
    if p.netns.is_some()
        && let Some(m) = v["mounts"]
            .as_array_mut()
            .and_then(|ms| ms.iter_mut().find(|m| m["destination"] == "/sys"))
    {
        *m = json!({"destination": "/sys", "type": "bind", "source": "/sys",
                    "options": ["rbind", "nosuid", "noexec", "nodev", "rro"]});
    }
    v["annotations"] = json!({ super::tools::TOOLS_ANNOTATION: tools_version_dir });
    // 用户命名空间里不能把文件数上限提到节点服务自身的硬上限以上。
    let hard = rustix::process::getrlimit(rustix::process::Resource::Nofile)
        .maximum
        .unwrap_or(65536)
        .min(65536);
    v["process"]["rlimits"] = json!([{"type": "RLIMIT_NOFILE", "hard": hard, "soft": hard}]);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_has_fixed_shape() {
        let v = config(&OciParams {
            instance: "i1",
            epoch: 3,
            runtime_id: "aos-i1-e3",
            system: Path::new("/d/instances/i1/system"),
            workspace: Path::new("/d/workspaces/w"),
            tools_dir: Path::new("/opt/agent-os"),
            cpu: 1.5,
            memory_mb: 512,
            pids: 256,
            netns: None,
        });
        assert_eq!(v["process"]["args"], json!(["/sbin/init"]));
        let env = v["process"]["env"].as_array().unwrap();
        for expected in [
            "container=agent-os",
            "AGENT_OS_INSTANCE=i1",
            "AGENT_OS_EPOCH=3",
        ] {
            assert!(env.contains(&json!(expected)));
        }
        assert!(
            v["mounts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["destination"] == "/sys/fs/cgroup" && m["type"] == "cgroup")
        );
        assert_eq!(v["linux"]["resources"]["cpu"]["quota"], 150_000);
        assert_eq!(
            v["linux"]["resources"]["memory"]["limit"],
            512 * 1024 * 1024
        );
        assert_eq!(
            v["process"]["capabilities"]["bounding"]
                .as_array()
                .unwrap()
                .len(),
            13
        );
        assert!(
            !v["process"]["capabilities"]["bounding"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c == "CAP_NET_RAW")
        );
        let run = v["mounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["destination"] == "/run")
            .unwrap();
        assert!(
            run["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o == "size=65536k")
        );
        assert_eq!(v["hostname"], "device");
    }

    #[test]
    fn running_list_needs_the_program_only_when_there_are_records() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("runc");
        let missing = d.path().join("no-such-runc");
        assert!(list_running(&missing, &root).unwrap().is_empty());
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("null-netns"), "").unwrap();
        assert!(list_running(&missing, &root).unwrap().is_empty());

        std::fs::create_dir(root.join("aos-inst-a-e2")).unwrap();
        let e = list_running(&missing, &root).unwrap_err().to_string();
        assert!(e.contains("无法用") && e.contains("no-such-runc"), "{e}");

        let bin = d.path().join("runc-stub");
        std::fs::write(
            &bin,
            "#!/bin/sh\necho '[{\"id\":\"aos-inst-a-e2\",\"status\":\"running\"},{\"id\":\"aos-inst-b-e1\",\"status\":\"stopped\"}]'\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(list_running(&bin, &root).unwrap(), ["aos-inst-a-e2"]);
    }

    #[test]
    fn container_adds_userns_seccomp_and_devices() {
        let v = container(
            &OciParams {
                instance: "i1",
                epoch: 1,
                runtime_id: "aos-i1-e1",
                system: Path::new("/run/agent-os/mnt/aos-i1-e1/rootfs"),
                workspace: Path::new("/run/agent-os/mnt/aos-i1-e1/workspace"),
                tools_dir: Path::new("/run/agent-os/mnt/aos-i1-e1/tools"),
                cpu: 1.0,
                memory_mb: 512,
                pids: 256,
                netns: None,
            },
            Path::new("/proc/100/fd/9"),
            Path::new("/opt/tools/versions/abc"),
        );
        let l = &v["linux"];
        assert!(
            l["namespaces"]
                .as_array()
                .unwrap()
                .contains(&json!({"type": "user", "path": "/proc/100/fd/9"}))
        );
        assert!(l["uidMappings"].is_null() && l["gidMappings"].is_null());
        assert_eq!(
            l["resources"]["devices"][0],
            json!({"allow": false, "access": "rwm"})
        );
        assert_eq!(
            l["resources"]["devices"][1],
            json!({"allow": true, "type": "c", "major": 188, "access": "rwm"})
        );
        let n = l["resources"]["devices"].as_array().unwrap().len();
        let dynamic = ["gpiochip", "hidraw"]
            .iter()
            .filter(|n| char_major(n).is_some())
            .count();
        assert_eq!(n, 8 + dynamic);
        assert!(
            l["resources"]["devices"]
                .as_array()
                .unwrap()
                .contains(&json!({"allow": true, "type": "c", "major": 89, "access": "rwm"}))
        );
        assert!(
            l["maskedPaths"]
                .as_array()
                .unwrap()
                .contains(&json!("/proc/kcore"))
        );
        assert_eq!(l["seccomp"]["defaultAction"], "SCMP_ACT_ERRNO");
        assert_eq!(
            v["annotations"]["io.agent-os.tools"],
            "/opt/tools/versions/abc"
        );
        assert_eq!(v["process"]["rlimits"][0]["type"], "RLIMIT_NOFILE");
    }

    #[test]
    fn seccomp_follows_capabilities() {
        let names = |v: &Value| -> Vec<String> {
            v["syscalls"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|r| r["names"].as_array().unwrap().clone())
                .map(|n| n.as_str().unwrap().to_string())
                .collect()
        };
        let base = names(&seccomp(&[]));
        assert!(base.contains(&"read".to_string()));
        assert!(
            !base.contains(&"mount".to_string()),
            "没有 CAP_SYS_ADMIN 不放行 mount"
        );
        assert!(!base.contains(&"init_module".to_string()));
        let admin = names(&seccomp(&["CAP_SYS_ADMIN"]));
        assert!(admin.contains(&"mount".to_string()));
        let ours = seccomp(CAPABILITIES);
        assert!(!names(&ours).contains(&"init_module".to_string()));
        assert!(!ours["architectures"].as_array().unwrap().is_empty());
    }
}

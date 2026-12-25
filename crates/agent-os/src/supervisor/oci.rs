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
}

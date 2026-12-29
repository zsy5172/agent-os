//! A121：Cloud Hypervisor 虚拟机驱动的真实测试。需要 root、可读写的 `/dev/kvm`、cgroup v2
//! 和准备好的目录，默认跳过：
//!
//! ```sh
//! scripts/build-tools.sh "$DIR/tools"
//! scripts/build-rootfs.sh debian-13 "$DIR/images"
//! scripts/build-vm.sh "$DIR/vm"
//! AGENT_OS_TEST_VM="$DIR" cargo test --test a121_vm
//! ```
//!
//! `AGENT_OS_TEST_VM_FILES` 指定虚拟机文件的目录（默认 `$DIR/vm`），其他用户要能进入。设置
//! `AGENT_OS_TEST_VM_CNI`（CNI 插件目录）时第二个实例联网，检查固定地址和 tap 转发。
//! 模型是本机回环地址上的假服务，只用合成数据。

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_os::supervisor::vm;
use common::fake::fake_model;
use common::*;
use reqwest::StatusCode;
use serde_json::json;
use tokio::io::AsyncReadExt;

struct Env {
    dir: PathBuf,
    vm: PathBuf,
    cni: Option<String>,
}

fn env() -> Option<Env> {
    let dir = PathBuf::from(std::env::var_os("AGENT_OS_TEST_VM")?);
    Some(Env {
        vm: std::env::var_os("AGENT_OS_TEST_VM_FILES").map_or_else(|| dir.join("vm"), Into::into),
        dir,
        cni: std::env::var("AGENT_OS_TEST_VM_CNI").ok(),
    })
}

async fn harness(e: &Env, model: &str) -> Harness {
    let key = e.dir.join("model-key");
    std::fs::write(&key, "synthetic-test-key\n").unwrap();
    let f = |n: &str| e.vm.join(n).display().to_string();
    Harness::with(Opts {
        driver: "real",
        sim_echo: false,
        base_systems: r#"["debian-13"]"#,
        runtime_extra: format!(
            "tools_dir = \"{}\"\nimages_dir = \"{}\"\n\
             \n[runtime.vm]\ncloud_hypervisor = \"{}\"\nvirtiofsd = \"{}\"\nkernel = \"{}\"\n\
             initrd = \"{}\"\nmodules = \"{}\"\n{}",
            e.dir.join("tools").display(),
            e.dir.join("images").display(),
            f("cloud-hypervisor"),
            f("virtiofsd"),
            f(if cfg!(target_arch = "aarch64") {
                "Image"
            } else {
                "vmlinux"
            }),
            f("initrd.img"),
            f("modules"),
            e.cni.as_ref().map_or(String::new(), |d| format!(
                "\n[runtime.network]\nbridge = \"aostest3\"\nsubnet = \"10.95.0.0/24\"\ncni_bin_dir = \"{d}\"\n"
            )),
        ),
        extra: format!(
            "[[model_connections]]\nname = \"fake\"\nmodels = [\"fake-model\"]\nkind = \"openai\"\n\
             base_url = \"{model}\"\napi_key_file = \"{}\"\n",
            key.display()
        ),
        ..Default::default()
    })
    .await
}

fn read(ws: &Path, name: &str) -> String {
    std::fs::read_to_string(ws.join(name))
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn sock_dir(id: &str, epoch: i64) -> PathBuf {
    PathBuf::from(format!("/run/agent-os/vm/aos-{id}-e{epoch}"))
}

/// 经执行端口在虚拟机里运行一段 Bash，返回退出码和标准输出。
async fn exec(id: &str, epoch: i64, script: &str) -> (Option<i32>, String) {
    let s = vm::vsock_connect(&sock_dir(id, epoch).join("vsock.sock"), 1025)
        .await
        .unwrap();
    let argv = ["/bin/bash", "-c", script].map(String::from);
    let mut io = vm::exec_io(s, &argv).await.unwrap();
    drop(io.stdin);
    let mut out = String::new();
    io.stdout.read_to_string(&mut out).await.unwrap();
    (io.child.wait().await.unwrap(), out)
}

/// 命令行里带这个 `runtime_id` 的进程：程序名、宿主上的编号、生效能力、no_new_privs。
fn processes(rid: &str) -> Vec<(String, u64, String, String)> {
    let mut v = Vec::new();
    for p in std::fs::read_dir("/proc").unwrap().flatten() {
        let cmd = std::fs::read(p.path().join("cmdline")).unwrap_or_default();
        let cmd = String::from_utf8_lossy(&cmd);
        let name = cmd.split('\0').next().unwrap_or("").to_string();
        if !cmd.contains(rid)
            || !(name.ends_with("cloud-hypervisor") || name.ends_with("virtiofsd"))
        {
            continue;
        }
        let st = std::fs::read_to_string(p.path().join("status")).unwrap_or_default();
        let field = |k: &str| {
            st.lines()
                .find_map(|l| l.strip_prefix(k))
                .and_then(|l| l.split_whitespace().next())
                .unwrap_or("")
                .to_string()
        };
        v.push((
            name.rsplit('/').next().unwrap().to_string(),
            field("Uid:").parse().unwrap_or(0),
            field("CapEff:"),
            field("NoNewPrivs:"),
        ));
    }
    v
}

const PROBE: &str = r#"
cat /proc/1/comm > /workspace/pid1
systemctl is-active agent > /workspace/agent-state
systemctl --failed --no-legend > /workspace/failed
uname -r > /workspace/kernel
modprobe vhci-hcd && echo yes > /workspace/module || echo no > /workspace/module
touch /opt/agent-os/x 2>/dev/null && echo yes > /workspace/tools-rw || echo no > /workspace/tools-rw
touch /workspace/made-inside
"#;

/// 实例里的 root 连自己的执行端口：能连上也必须立即被关闭，不执行命令。
const SELF_CONNECT: &str = r#"
modprobe vsock_loopback
python3 - <<'P'
import socket
for cid in (1, 3):
    s = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
    s.settimeout(5)
    try:
        s.connect((cid, 1025))
        s.sendall(b'{"argv":["/bin/touch","/workspace/pwned"]}\n')
        print(cid, len(s.recv(64)))
    except OSError:
        print(cid, 0)
P
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a121_vm_boot_privileges_and_lifecycle() {
    let Some(e) = env() else {
        eprintln!("跳过：未设置 AGENT_OS_TEST_VM");
        return;
    };
    let (fake, base) = fake_model().await;
    *fake.before.lock().unwrap() = PROBE.into();
    let h = harness(&e, &base).await;
    let c = h.admin().await;
    let node = c.get("/api/nodes/local").await.body;
    assert_eq!(node["isolation"]["available"][0], "kvm", "{node}");

    let mut ids = Vec::new();
    for name in ["甲", "乙"] {
        let lan = name == "乙" && e.cni.is_some();
        let v = c
            .create(
                name,
                json!({"start": true, "model_connection": "fake", "model": "fake-model",
                       "runtime": {"isolation": "kvm",
                                   "network": if lan { "lan" } else { "offline" },
                                   "memory_mb": 512}}),
            )
            .await;
        let done = c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
        assert_eq!(done["phase"], "succeeded", "{done}");
        ids.push(v["id"].as_str().unwrap().to_string());
    }
    for id in &ids {
        let r = c
            .post(
                &format!("/api/instances/{id}/messages"),
                json!({"client_msg_id": "c-1", "body": "示例"}),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let ws = h.workspace(id);
        eventually_for(Duration::from_secs(60), || async {
            ws.join("made-inside").exists()
        })
        .await;
        assert_eq!(read(&ws, "pid1"), "systemd");
        assert_eq!(read(&ws, "agent-state"), "active");
        assert_eq!(read(&ws, "failed"), "", "没有失败的服务");
        assert_eq!(read(&ws, "module"), "yes", "能加载内核模块");
        assert_eq!(read(&ws, "tools-rw"), "no", "工具目录只读");
        assert!(!read(&ws, "kernel").is_empty());
        // 映射挂载：实例里 root 写的文件在宿主上仍属于 root。
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::metadata(ws.join("made-inside")).unwrap().uid(), 0);

        // 宿主上都是实例编号段里的低权限编号，Cloud Hypervisor 不带能力。
        let ps = processes(&format!("aos-{id}-e1"));
        assert!(ps.iter().all(|p| p.1 >= 1_073_741_824), "{ps:?}");
        assert!(
            ps.iter().filter(|p| p.0 == "virtiofsd").count() >= 3,
            "{ps:?}"
        );
        let ch: Vec<_> = ps.iter().filter(|p| p.0 == "cloud-hypervisor").collect();
        assert_eq!(ch.len(), 1, "{ps:?}");
        assert_eq!(ch[0].2.trim_start_matches('0'), "", "{ps:?}");
        assert_eq!(ch[0].3, "1", "{ps:?}");

        let (code, out) = exec(id, 1, SELF_CONNECT).await;
        assert_eq!((code, out.as_str()), (Some(0), "1 0\n3 0\n"));
        assert!(!ws.join("pwned").exists());
    }
    if e.cni.is_some() {
        let inst = c.get(&format!("/api/instances/{}", ids[1])).await.body;
        let addr = inst["last_boot"]["boot"]["lan_address"].as_str().unwrap();
        assert!(addr.starts_with("10.95.0."), "{inst}");
        // 宿主经网桥、eth0 与 tap 的转发访问实例。
        exec(
            &ids[1],
            1,
            "cd /workspace && systemd-run -q python3 -m http.server 8000 --directory /workspace",
        )
        .await;
        let url = format!("http://{addr}:8000/pid1");
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        eventually_for(Duration::from_secs(15), || async {
            match http.get(&url).send().await {
                Ok(r) => r.text().await.is_ok_and(|t| t.trim() == "systemd"),
                Err(_) => false,
            }
        })
        .await;
        // 名称服务器取自宿主，每次开机都写：宿主换了网络后，旧的系统盘也跟着变。
        let dns = agent_os::supervisor::rootfs::resolv_conf();
        assert!(
            dns.starts_with("nameserver "),
            "宿主没有可用的 DNS：{dns:?}"
        );
        let cat = "cat /etc/resolv.conf";
        assert_eq!(exec(&ids[1], 1, cat).await.1, dns);
        let stale = "echo nameserver 192.0.2.1 > /etc/resolv.conf; sync";
        exec(&ids[1], 1, stale).await;
        exec(&ids[1], 1, "systemctl --no-block reboot").await;
        eventually_for(Duration::from_secs(60), || async {
            let inst = c.get(&format!("/api/instances/{}", ids[1])).await.body;
            inst["last_boot"]["boot"]["epoch"] == 2
        })
        .await;
        assert_eq!(exec(&ids[1], 2, cat).await.1, dns);
    }

    // 用量来自宿主的 cgroup。
    eventually_for(Duration::from_secs(15), || async {
        let st = &c.get(&format!("/api/instances/{}", ids[0])).await.body["stats"];
        st["memory_bytes"].as_u64().is_some_and(|m| m > 0)
    })
    .await;

    // 实例里重启和内核崩溃都结束本代，宿主按 init_crash 换代，系统盘里的改动保留。
    *fake.before.lock().unwrap() = String::new();
    let id = &ids[0];
    exec(id, 1, "echo kept > /root/kept; sync").await;
    for (epoch, script) in [
        (1, "systemctl --no-block reboot"),
        (
            2,
            "(sleep 1; echo 1 > /proc/sys/kernel/sysrq; echo c > /proc/sysrq-trigger) >/dev/null 2>&1 &",
        ),
    ] {
        exec(id, epoch, script).await;
        eventually_for(Duration::from_secs(60), || async {
            let inst = c.get(&format!("/api/instances/{id}")).await.body;
            let boot = &inst["last_boot"]["boot"];
            boot["reason"] == "init_crash" && boot["epoch"].as_i64() == Some(epoch + 1)
        })
        .await;
        assert_eq!(exec(id, epoch + 1, "cat /root/kept").await.1, "kept\n");
    }

    for id in &ids {
        let r = c
            .operate(id, &format!("stop-{id}"), json!({"kind": "stop"}))
            .await;
        let done = c.wait_op(r.body["id"].as_str().unwrap()).await;
        assert_eq!(done["phase"], "succeeded", "{done}");
        // 停机后工作区照常可读，宿主上不留进程、挂载和套接字。
        assert_eq!(read(&h.workspace(id), "pid1"), "systemd");
        assert!(processes(&format!("aos-{id}-e")).is_empty());
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        assert!(!mounts.contains(&format!("aos-{id}-e")), "{mounts}");
        let left = std::fs::read_dir("/run/agent-os/vm")
            .unwrap()
            .flatten()
            .any(|f| f.file_name().to_string_lossy().contains(id.as_str()));
        assert!(!left, "套接字目录或进程记录没有清理");
    }
}

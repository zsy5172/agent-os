//! A120、A122：runc 容器驱动的真实测试。需要 root、runc、用户命名空间和准备好的目录，
//! 默认跳过：
//!
//! ```sh
//! scripts/build-tools.sh "$DIR/tools"
//! scripts/build-rootfs.sh debian-13 "$DIR/images"
//! AGENT_OS_TEST_RUNC="$DIR" cargo test --test a122_container
//! ```
//!
//! `AGENT_OS_TEST_RUNC_BASE` 指定基础系统名（默认 `debian-13`）。设置
//! `AGENT_OS_TEST_RUNC_CNI`（CNI 插件目录）时第二个实例联网，检查固定地址和网卡。模型是
//! 本机回环地址上的假服务，只用合成数据。

mod common;

use std::time::Duration;

use common::fake::fake_model;
use common::*;
use reqwest::StatusCode;
use serde_json::json;

struct Env {
    dir: std::path::PathBuf,
    base: String,
    cni: Option<String>,
}

fn env() -> Option<Env> {
    let dir = std::env::var_os("AGENT_OS_TEST_RUNC")?;
    Some(Env {
        dir: dir.into(),
        base: std::env::var("AGENT_OS_TEST_RUNC_BASE").unwrap_or_else(|_| "debian-13".into()),
        cni: std::env::var("AGENT_OS_TEST_RUNC_CNI").ok(),
    })
}

async fn harness(e: &Env, model: &str) -> Harness {
    let key = e.dir.join("model-key");
    std::fs::write(&key, "synthetic-test-key\n").unwrap();
    let bases: &'static str = Box::leak(format!("[\"{}\"]", e.base).into_boxed_str());
    Harness::with(Opts {
        driver: "runsc",
        sim_echo: false,
        base_systems: bases,
        runtime_extra: format!(
            "runsc = \"/nonexistent/runsc\"\ntools_dir = \"{}\"\nimages_dir = \"{}\"\n{}",
            e.dir.join("tools").display(),
            e.dir.join("images").display(),
            e.cni.as_ref().map_or(String::new(), |d| format!(
                "\n[runtime.network]\nbridge = \"aostest1\"\nsubnet = \"10.91.0.0/24\"\ncni_bin_dir = \"{d}\"\n"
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

async fn delivered(c: &Client, id: &str, n: usize) {
    eventually_for(Duration::from_secs(60), || async {
        c.get(&format!("/api/instances/{id}/timeline?limit=500"))
            .await
            .body["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["type"] == "message.out" && i["status"] == "delivered")
            .count()
            >= n
    })
    .await;
}

fn read(ws: &std::path::Path, name: &str) -> String {
    std::fs::read_to_string(ws.join(name))
        .unwrap_or_default()
        .trim()
        .to_string()
}

const PROBE: &str = r#"
cat /proc/1/comm > /workspace/pid1
systemctl is-active agent > /workspace/agent-state
systemctl --failed --no-legend > /workspace/failed
id -u > /workspace/uid
awk '{print $2}' /proc/self/uid_map > /workspace/hostbase
echo 1 > /proc/sys/kernel/sysrq 2>/dev/null && echo yes > /workspace/sysctl || echo no > /workspace/sysctl
(mknod /tmp/mem c 1 1 && head -c1 /tmp/mem >/dev/null) 2>/dev/null && echo yes > /workspace/dev || echo no > /workspace/dev
ls /dev > /workspace/devlist
ip addr add 192.0.2.9/32 dev lo 2>/dev/null && echo yes > /workspace/netadmin || echo no > /workspace/netadmin
ip -o -4 addr show scope global > /workspace/addr 2>&1 || cat /proc/net/fib_trie > /workspace/addr
unshare -m true 2>/dev/null && echo yes > /workspace/unshare || echo no > /workspace/unshare
touch /workspace/made-inside
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a122_container_isolation_and_lifecycle() {
    let Some(e) = env() else {
        eprintln!("跳过：未设置 AGENT_OS_TEST_RUNC");
        return;
    };
    let (fake, base) = fake_model().await;
    *fake.before.lock().unwrap() = PROBE.into();
    let h = harness(&e, &base).await;
    let c = h.admin().await;

    let node = c.get("/api/nodes/local").await.body;
    assert!(
        node["isolation"]["available"]
            .as_array()
            .unwrap()
            .contains(&json!("container")),
        "{node}"
    );
    let mut ids = Vec::new();
    for name in ["甲", "乙"] {
        let lan = name == "乙" && e.cni.is_some();
        let v = c
            .create(
                name,
                json!({"start": true, "model_connection": "fake", "model": "fake-model",
                       "runtime": {"isolation": "container",
                                   "network": if lan { "lan" } else { "offline" },
                                   "memory_mb": 512}}),
            )
            .await;
        assert_eq!(v["isolation"], "container", "{v}");
        let op = v["operation"]["id"].as_str().unwrap().to_string();
        let done = c.wait_op(&op).await;
        assert_eq!(done["phase"], "succeeded", "{done}");
        let id = v["id"].as_str().unwrap().to_string();
        if lan {
            let inst = c.get(&format!("/api/instances/{id}")).await.body;
            let addr = inst["last_boot"]["boot"]["lan_address"]
                .as_str()
                .unwrap_or("");
            assert!(addr.starts_with("10.91.0."), "{inst}");
        }
        ids.push(id);
    }
    for (n, id) in ids.iter().enumerate() {
        let r = c
            .post(
                &format!("/api/instances/{id}/messages"),
                json!({"client_msg_id": format!("c-{n}"), "body": "示例"}),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        delivered(&c, id, 1).await;
    }
    let ws: Vec<_> = ids.iter().map(|id| h.workspace(id)).collect();
    for w in &ws {
        assert_eq!(read(w, "pid1"), "systemd");
        assert_eq!(read(w, "agent-state"), "active");
        assert_eq!(read(w, "failed"), "", "没有失败的服务");
        assert_eq!(read(w, "uid"), "0");
        assert_eq!(read(w, "sysctl"), "no", "不能改宿主内核参数");
        assert_eq!(read(w, "dev"), "no", "自建设备节点打不开");
        assert_eq!(read(w, "unshare"), "no", "seccomp 默认规则生效");
        let devs = read(w, "devlist");
        for host_dev in ["vda", "sda", "kvm", "mem"] {
            assert!(!devs.split_whitespace().any(|d| d == host_dev), "{devs}");
        }
        // 映射挂载：实例里 root 写的文件在宿主上仍属于 root。
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::metadata(w.join("made-inside")).unwrap().uid(), 0);
    }
    if e.cni.is_some() {
        let addr = read(&ws[1], "addr");
        assert!(addr.contains("10.91.0."), "{addr}");
        // 授权的 USB 网卡要由实例自己配置（24）。
        assert_eq!(read(&ws[1], "netadmin"), "yes", "能配置自己的网络");
    }
    let a: u64 = read(&ws[0], "hostbase").parse().unwrap();
    let b: u64 = read(&ws[1], "hostbase").parse().unwrap();
    assert!(a >= 1_073_741_824 && b >= 1_073_741_824, "{a} {b}");
    assert!(a.abs_diff(b) >= 65_536, "编号段不重叠：{a} {b}");

    // 用量、停止和再次启动。
    eventually_for(Duration::from_secs(15), || async {
        let st = &c.get(&format!("/api/instances/{}", ids[0])).await.body["stats"];
        st["memory_bytes"].as_u64().is_some_and(|m| m > 0)
    })
    .await;
    *fake.before.lock().unwrap() = String::new();
    for (n, op) in ["stop", "start"].iter().enumerate() {
        let r = c
            .operate(&ids[0], &format!("k-{n}"), json!({"kind": op}))
            .await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
        let done = c.wait_op(r.body["id"].as_str().unwrap()).await;
        assert_eq!(done["phase"], "succeeded", "{op}: {done}");
    }
    let inst = c.get(&format!("/api/instances/{}", ids[0])).await.body;
    assert_eq!(inst["epoch"], 2, "{inst}");
    for id in &ids {
        let r = c
            .operate(id, &format!("stop-{id}"), json!({"kind": "stop"}))
            .await;
        let done = c.wait_op(r.body["id"].as_str().unwrap()).await;
        assert_eq!(done["phase"], "succeeded", "{done}");
    }
    // 停止后不留映射挂载。
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(
        !ids.iter().any(|id| mounts.contains(&format!("aos-{id}-e"))),
        "{mounts}"
    );
}

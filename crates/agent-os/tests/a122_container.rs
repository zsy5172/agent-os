//! A23、A24、A120、A122：runc 容器驱动的真实测试。需要 root、runc、用户命名空间和准备好的目录，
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
    harness_with(e, model, &e.dir.join("tools")).await
}

async fn harness_with(e: &Env, model: &str, tools: &std::path::Path) -> Harness {
    let key = e.dir.join("model-key");
    std::fs::write(&key, "synthetic-test-key\n").unwrap();
    let bases: &'static str = Box::leak(format!("[\"{}\"]", e.base).into_boxed_str());
    Harness::with(Opts {
        driver: "real",
        sim_echo: false,
        base_systems: bases,
        runtime_extra: format!(
            "tools_dir = \"{}\"\nimages_dir = \"{}\"\n{}",
            tools.display(),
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
cat /etc/resolv.conf > /workspace/dns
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
    let dns = agent_os::supervisor::rootfs::resolv_conf();
    assert!(
        dns.starts_with("nameserver "),
        "宿主没有可用的 DNS：{dns:?}"
    );
    assert_eq!(read(&ws[1], "dns"), dns.trim());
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

/// 实例当前一代的沙箱 ID。
fn runtime_id(h: &Harness, id: &str) -> String {
    let inst = h.state.store.get_instance(id).unwrap();
    inst.runtime_id.expect("实例没有在运行")
}

fn runc_exec(h: &Harness, id: &str, command: &str) -> (bool, String) {
    let out = std::process::Command::new("runc")
        .arg("--root")
        .arg(h.dir.path().join("runc"))
        .args(["exec", &runtime_id(h, id), "/bin/bash", "-ec", command])
        .output()
        .unwrap();
    if !out.status.success() {
        eprintln!("{}", String::from_utf8_lossy(&out.stderr));
    }
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

/// 在运行中的容器里执行一段 Bash，返回标准输出。
fn sandbox_exec(h: &Harness, id: &str, command: &str) -> String {
    let (ok, out) = runc_exec(h, id, command);
    assert!(ok, "{command}：{out}");
    out
}

async fn say(c: &Client, id: &str, key: &str, body: &str) {
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": key, "body": body}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
}

async fn operate(c: &Client, id: &str, key: &str, body: serde_json::Value) {
    let r = c.operate(id, key, body).await;
    let op = r.body["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{}", r.text));
    let done = c.wait_op(op).await;
    assert_eq!(done["phase"], "succeeded", "{key}: {done}");
}

/// A24：daemon 退出时实例关机，宿主记为 `init_crash` 开始新一代，已执行的命令不重跑；
/// 宿主重启（boot_id 变化）后记为 `host_reboot`，固定地址不变。归档后不留沙箱、网络命名
/// 空间和每代的地址转换规则。
#[tokio::test(flavor = "multi_thread")]
async fn a24_container_crash_host_reboot_and_archive() {
    let Some(e) = env() else {
        eprintln!("跳过：未设置 AGENT_OS_TEST_RUNC");
        return;
    };
    let lan = e.cni.is_some();
    let (fake, base) = fake_model().await;
    let h = harness(&e, &base).await;
    let c = h.admin().await;
    let v = c
        .create(
            "浇水",
            json!({"start": true, "model_connection": "fake", "model": "fake-model",
                   "runtime": {"isolation": "container",
                               "network": if lan { "lan" } else { "offline" },
                               "memory_mb": 512}}),
        )
        .await;
    let id = v["id"].as_str().unwrap().to_string();
    let done = c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    let boot =
        || async { c.get(&format!("/api/instances/{id}")).await.body["last_boot"]["boot"].clone() };
    let b = boot().await;
    assert_eq!(b["reason"], "first_start", "{b}");
    let address = b["lan_address"].clone();
    assert_eq!(address.is_string(), lan, "{b}");

    let ws = h.workspace(&id);
    *fake.before.lock().unwrap() = "echo once >> /workspace/effect\nsleep 90\n".into();
    say(&c, &id, "crash", "一次性作业").await;
    eventually_for(Duration::from_secs(25), || async {
        ws.join("effect").exists()
    })
    .await;
    sandbox_exec(
        &h,
        &id,
        "test \"$(systemctl show agent -p Restart --value)\" = no",
    );
    *fake.before.lock().unwrap() = String::new();
    // 结束 daemon 后实例随即关机，这条命令可能来不及返回。
    runc_exec(
        &h,
        &id,
        "kill -KILL $(systemctl show agent -p MainPID --value)",
    );
    eventually_for(Duration::from_secs(60), || async {
        let b = boot().await;
        b["reason"] == "init_crash" && b["epoch"].as_i64() == Some(2)
    })
    .await;
    let b = boot().await;
    assert!(
        b["interrupted_jobs"]
            .as_array()
            .is_some_and(|j| !j.is_empty()),
        "{b}"
    );
    assert_eq!(b["lan_address"], address, "{b}");
    eventually_for(Duration::from_secs(15), || async {
        runc_exec(&h, &id, "agent version").0
    })
    .await;
    assert_eq!(read(&ws, "effect"), "once");

    // 停止再启动：工作区保留，原因 admin_restart。
    operate(&c, &id, "stop-1", json!({"kind": "stop"})).await;
    operate(&c, &id, "start-1", json!({"kind": "start"})).await;
    assert_eq!(boot().await["reason"], "admin_restart");
    assert_eq!(read(&ws, "effect"), "once");

    // 保持 Main 运行，模拟节点换了 Linux boot_id，旧 bridge 随沙箱一起消失。
    h.state
        .store
        .set_boot_id(&id, Some("previous-boot"))
        .unwrap();
    runc_exec(
        &h,
        &id,
        "kill -KILL $(systemctl show agent -p MainPID --value)",
    );
    eventually_for(Duration::from_secs(45), || async {
        let b = boot().await;
        b["reason"] == "host_reboot" && b["lan_address"] == address
    })
    .await;

    operate(
        &c,
        &id,
        "archive-1",
        json!({"kind": "archive", "force": true, "confirm_name": "浇水"}),
    )
    .await;
    let data = h.dir.path();
    let netns: Vec<_> = std::fs::read_dir(data.join("netns"))
        .map(|d| d.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(netns.is_empty(), "{netns:?}");
    let out = std::process::Command::new("runc")
        .arg("--root")
        .arg(data.join("runc"))
        .args(["list", "--quiet"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "");
    if lan {
        // 地址转换按网段由本项目的链做，每代不在宿主上留规则。
        let out = std::process::Command::new("iptables")
            .args(["-w", "5", "-t", "nat", "-S"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let nat = String::from_utf8_lossy(&out.stdout);
        assert!(!nat.contains(&format!("aos-{id}-e")), "{nat}");
        assert!(nat.contains("-A POSTROUTING -j AOS-POSTROUTING"), "{nat}");
        assert!(
            nat.lines().any(|l| l.starts_with("-A AOS-POSTROUTING -s ")
                && l.ends_with("! -d 224.0.0.0/4 -j MASQUERADE")),
            "{nat}"
        );
    }
}

fn tool_versions(data: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(data.join("tools"))
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// A23：升级工具目录后，运行中的实例继续用启动时固定的版本（bridge 重连也一样），
/// 作业照常；停启后换用新版本，工作区和系统目录里装的软件保留，旧版本被清理。
#[tokio::test(flavor = "multi_thread")]
async fn a23_upgrade_keeps_pinned_tools_until_restart() {
    let Some(e) = env() else {
        eprintln!("跳过：未设置 AGENT_OS_TEST_RUNC");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let tools = tmp.path().join("tools");
    std::fs::create_dir_all(tools.join("bin")).unwrap();
    for f in ["agent", "bash"] {
        std::fs::copy(e.dir.join("tools/bin").join(f), tools.join("bin").join(f)).unwrap();
    }
    std::fs::write(tools.join("release"), "v1\n").unwrap();

    let (fake, base) = fake_model().await;
    let h = harness_with(&e, &base, &tools).await;
    let c = h.admin().await;
    let v = c
        .create(
            "upgrade",
            json!({"start": true, "model_connection": "fake", "model": "fake-model",
                   "runtime": {"isolation": "container", "network": "offline"}}),
        )
        .await;
    let id = v["id"].as_str().unwrap().to_string();
    let done = c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    let data = h.dir.path().to_path_buf();
    let ws = h.workspace(&id);

    let st = c.get(&format!("/api/instances/{id}")).await.body["stats"].clone();
    let v1 = st["tools"].as_str().expect("工具版本").to_string();
    assert_eq!(st["protocol"], 3, "{st}");
    assert_eq!(tool_versions(&data), vec![v1.clone()]);
    assert_eq!(sandbox_exec(&h, &id, "cat /opt/agent-os/release"), "v1\n");
    // 管理员在实例里装的软件放在系统目录。
    sandbox_exec(
        &h,
        &id,
        "printf '#!/bin/sh\\necho installed\\n' > /usr/local/bin/mytool; chmod +x /usr/local/bin/mytool",
    );

    // 升级：替换宿主的工具目录（install.sh 的做法是改名替换）。
    let next = tmp.path().join("tools.new");
    std::fs::create_dir_all(next.join("bin")).unwrap();
    for f in ["agent", "bash"] {
        std::fs::copy(tools.join("bin").join(f), next.join("bin").join(f)).unwrap();
    }
    std::fs::write(next.join("release"), "v2\n").unwrap();
    std::fs::rename(&tools, tmp.path().join("tools.prev")).unwrap();
    std::fs::rename(&next, &tools).unwrap();
    std::fs::remove_dir_all(tmp.path().join("tools.prev")).unwrap();

    // 运行中的实例不受影响；断开 bridge 后重连用的仍是挂载中的同一版本。
    assert_eq!(sandbox_exec(&h, &id, "cat /opt/agent-os/release"), "v1\n");
    sandbox_exec(
        &h,
        &id,
        "for p in /proc/[0-9]*; do \
           if [ \"$(tr '\\0' ' ' < $p/cmdline 2>/dev/null)\" = '/opt/agent-os/bin/agent bridge ' ]; then kill ${p#/proc/}; fi; \
         done",
    );
    *fake.before.lock().unwrap() =
        "cat /opt/agent-os/release > /workspace/seen\nmytool >> /workspace/seen\n".into();
    say(&c, &id, "u-1", "升级后的作业").await;
    eventually_for(Duration::from_secs(60), || async {
        std::fs::read_to_string(ws.join("seen")).is_ok_and(|s| s.lines().count() == 2)
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(ws.join("seen")).unwrap(),
        "v1\ninstalled\n"
    );
    let st = c.get(&format!("/api/instances/{id}")).await.body["stats"].clone();
    assert_eq!(st["tools"], v1.as_str(), "{st}");

    // 停启：新一代换用新版本，系统目录和工作区保留，旧版本被清理。
    *fake.before.lock().unwrap() = String::new();
    operate(&c, &id, "stop-u", json!({"kind": "stop"})).await;
    assert_eq!(tool_versions(&data), vec![v1.clone()]);
    operate(&c, &id, "start-u", json!({"kind": "start"})).await;
    let st = c.get(&format!("/api/instances/{id}")).await.body["stats"].clone();
    let v2 = st["tools"].as_str().expect("工具版本").to_string();
    assert_ne!(v1, v2);
    assert_eq!(tool_versions(&data), vec![v2.clone()]);
    assert_eq!(sandbox_exec(&h, &id, "cat /opt/agent-os/release"), "v2\n");
    assert_eq!(sandbox_exec(&h, &id, "mytool"), "installed\n");
    assert!(ws.join("seen").exists());

    operate(
        &c,
        &id,
        "archive-u",
        json!({"kind": "archive", "force": true, "confirm_name": "upgrade"}),
    )
    .await;
    assert_eq!(tool_versions(&data), vec![v2]);
}

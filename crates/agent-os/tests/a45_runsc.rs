//! runsc（gVisor）驱动的真实沙箱测试。需要 root、runsc 和准备好的目录，默认跳过：
//!
//! ```sh
//! scripts/build-tools.sh "$DIR/tools"
//! scripts/build-rootfs.sh debian-13 "$DIR/images"
//! AGENT_OS_TEST_RUNSC="$DIR" AGENT_OS_TEST_RUNSC_BIN=/usr/local/bin/runsc cargo test --test a45_runsc
//! ```
//!
//! 模型是本机回环地址上的假服务，只用合成数据。

mod common;

use std::time::Duration;

use common::fake::fake_model;
use common::*;
use reqwest::StatusCode;
use serde_json::json;

struct Env {
    dir: std::path::PathBuf,
    runsc: String,
}

fn env() -> Option<Env> {
    let dir = std::env::var_os("AGENT_OS_TEST_RUNSC")?;
    Some(Env {
        dir: dir.into(),
        runsc: std::env::var("AGENT_OS_TEST_RUNSC_BIN")
            .unwrap_or_else(|_| "/usr/local/bin/runsc".into()),
    })
}

async fn harness(e: &Env, base: &str, network_subnet: &str) -> Harness {
    harness_with(e, base, network_subnet, &e.dir.join("tools"), "aostest0").await
}

async fn harness_with(
    e: &Env,
    base: &str,
    network_subnet: &str,
    tools: &std::path::Path,
    bridge: &str,
) -> Harness {
    let key = e.dir.join("model-key");
    std::fs::write(&key, "synthetic-test-key\n").unwrap();
    Harness::with(Opts {
        driver: "runsc",
        sim_echo: false,
        base_systems: r#"["debian-13"]"#,
        runtime_extra: format!(
            "runsc = \"{}\"\ntools_dir = \"{}\"\nimages_dir = \"{}\"\n\n[runtime.network]\nbridge = \"{bridge}\"\nsubnet = \"{network_subnet}\"\n",
            e.runsc,
            tools.display(),
            e.dir.join("images").display(),
        ),
        extra: format!(
            "[[model_connections]]\nname = \"fake\"\nmodels = [\"fake-model\"]\nkind = \"openai\"\n\
             base_url = \"{base}\"\napi_key_file = \"{}\"\n",
            key.display()
        ),
        ..Default::default()
    })
    .await
}

async fn timeline(c: &Client, id: &str) -> serde_json::Value {
    c.get(&format!("/api/instances/{id}/timeline?limit=500"))
        .await
        .body
}

#[tokio::test(flavor = "multi_thread")]
async fn runsc_sandbox_runs_model_scripts() {
    let Some(e) = env() else {
        eprintln!("跳过：未设置 AGENT_OS_TEST_RUNSC");
        return;
    };
    let (fake, base) = fake_model().await;
    *fake.before.lock().unwrap() =
        "cat /proc/1/comm > /workspace/pid1\nsystemctl is-active agent > /workspace/agent-state\nsystemctl --failed --no-legend > /workspace/failed\ndmesg > /workspace/dmesg.txt\nid -u > /workspace/uid.txt\n".into();
    let h = harness(&e, &base, "10.89.0.0/24").await;
    let c = h.admin().await;
    let v = c
        .create(
            "gvisor",
            json!({"start": true, "model_connection": "fake", "model": "fake-model"}),
        )
        .await;
    let id = v["id"].as_str().unwrap().to_string();
    let op = v["operation"]["id"].as_str().unwrap().to_string();
    let done = c.wait_op(&op).await;
    assert_eq!(done["phase"], "succeeded", "{done}");

    let inst = c.get(&format!("/api/instances/{id}")).await.body;
    let boot = &inst["last_boot"]["boot"];
    assert_eq!(boot["reason"], "first_start", "{inst}");
    let lan = boot["lan_address"].as_str().expect("LAN 地址");
    assert!(lan.starts_with("10.89.0."), "{lan}");

    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": "c-1", "body": "示例"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    eventually_for(Duration::from_secs(60), || async {
        timeline(&c, &id).await["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["type"] == "message.out" && i["status"] == "delivered")
    })
    .await;
    let ws = h.workspace(&id);
    let dmesg = std::fs::read_to_string(ws.join("dmesg.txt")).unwrap();
    assert!(dmesg.contains("gVisor"), "{dmesg}");
    assert_eq!(
        std::fs::read_to_string(ws.join("uid.txt")).unwrap().trim(),
        "0"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("pid1")).unwrap().trim(),
        "systemd"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("agent-state"))
            .unwrap()
            .trim(),
        "active"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("failed")).unwrap().trim(),
        ""
    );
    // daemon 退出时实例关机（A24）：宿主记为 init_crash 开始新一代，已执行的命令不重跑。
    let exec = |command: &str| {
        let root = h.dir.path().join("runsc");
        let out = std::process::Command::new(&e.runsc)
            .arg("--root")
            .arg(&root)
            .args(["list", "-quiet"])
            .output()
            .unwrap();
        let sandbox = String::from_utf8(out.stdout).unwrap();
        let out = std::process::Command::new(&e.runsc)
            .arg("--root")
            .arg(root)
            .args(["exec", sandbox.trim(), "/bin/bash", "-ec", command])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    *fake.before.lock().unwrap() = "echo once >> /workspace/effect\nsleep 90\n".into();
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id":"crash-test","body":"一次性作业"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    eventually_for(Duration::from_secs(25), || async {
        ws.join("effect").exists()
    })
    .await;
    exec("test \"$(systemctl show agent -p Restart --value)\" = no");
    exec("kill -KILL $(systemctl show agent -p MainPID --value)");
    *fake.before.lock().unwrap() = String::new();
    eventually_for(Duration::from_secs(60), || async {
        let inst = c.get(&format!("/api/instances/{id}")).await.body;
        inst["last_boot"]["boot"]["reason"] == "init_crash"
            && inst["last_boot"]["boot"]["epoch"].as_i64() == Some(2)
    })
    .await;
    let inst = c.get(&format!("/api/instances/{id}")).await.body;
    // 新一代有自己的网络命名空间，地址可能不同。
    let lan = inst["last_boot"]["boot"]["lan_address"]
        .as_str()
        .expect("LAN 地址")
        .to_string();
    assert!(
        inst["last_boot"]["boot"]["interrupted_jobs"]
            .as_array()
            .is_some_and(|j| !j.is_empty()),
        "{inst}"
    );
    eventually_for(Duration::from_secs(15), || async {
        exec("if agent version >/dev/null 2>&1; then echo ready; fi").contains("ready")
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(ws.join("effect")).unwrap(),
        "once\n"
    );

    // 驱动报告资源用量。
    eventually_for(Duration::from_secs(15), || async {
        let st = &c.get(&format!("/api/instances/{id}")).await.body["stats"];
        st["memory_bytes"].as_u64().is_some() && st["lan_address"] == lan
    })
    .await;

    // 停止再启动：工作区保留，原因 admin_restart。
    *fake.before.lock().unwrap() = String::new();
    let op = c.operate(&id, "stop-1", json!({"kind": "stop"})).await;
    let done = c.wait_op(op.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    let op = c.operate(&id, "start-1", json!({"kind": "start"})).await;
    let done = c.wait_op(op.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    let inst = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(
        inst["last_boot"]["boot"]["reason"], "admin_restart",
        "{inst}"
    );
    assert!(ws.join("dmesg.txt").exists());

    // 保持 Main 运行，模拟节点换了 Linux boot_id，旧 bridge 随沙箱一起消失。
    h.state
        .store
        .set_boot_id(&id, Some("previous-boot"))
        .unwrap();
    exec("kill -KILL $(systemctl show agent -p MainPID --value)");
    eventually_for(Duration::from_secs(45), || async {
        let inst = c.get(&format!("/api/instances/{id}")).await.body;
        inst["last_boot"]["boot"]["reason"] == "host_reboot"
            && inst["last_boot"]["boot"]["lan_address"] == lan
    })
    .await;

    // 收尾：强制停止并归档，释放沙箱和网络。
    let op = c
        .operate(
            &id,
            "archive-1",
            json!({"kind": "archive", "force": true, "confirm_name": "gvisor"}),
        )
        .await;
    assert!(op.body["id"].is_string(), "{}", op.text);
    let done = c.wait_op(op.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    // 沙箱、网络命名空间和捆绑目录都已清理。
    let data = h.dir.path();
    let netns: Vec<_> = std::fs::read_dir(data.join("netns"))
        .map(|d| d.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(netns.is_empty(), "{netns:?}");
    let out = std::process::Command::new(&e.runsc)
        .arg("--root")
        .arg(data.join("runsc"))
        .args(["list", "-quiet"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "");
    // 地址转换按网段由本项目的链做，每代不在宿主上留规则（runsc 把网卡地址移进
    // gVisor 后，CNI DEL 删不掉插件 ipMasq 建的规则）。两条用例并行时会重建这条链，
    // 所以只检查结构，不检查网段。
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

/// 在唯一运行中的沙箱里执行一段 Bash，返回标准输出。
fn sandbox_exec(e: &Env, data: &std::path::Path, command: &str) -> String {
    let root = data.join("runsc");
    let out = std::process::Command::new(&e.runsc)
        .arg("--root")
        .arg(&root)
        .args(["list", "-quiet"])
        .output()
        .unwrap();
    let sandbox = String::from_utf8(out.stdout).unwrap();
    let out = std::process::Command::new(&e.runsc)
        .arg("--root")
        .arg(root)
        .args(["exec", sandbox.trim(), "/bin/bash", "-ec", command])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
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
async fn runsc_upgrade_keeps_pinned_tools_until_restart() {
    let Some(e) = env() else {
        eprintln!("跳过：未设置 AGENT_OS_TEST_RUNSC");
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
    let h = harness_with(&e, &base, "10.90.0.0/24", &tools, "aostest1").await;
    let c = h.admin().await;
    let v = c
        .create(
            "upgrade",
            json!({"start": true, "model_connection": "fake", "model": "fake-model",
                   "runtime": {"network": "offline"}}),
        )
        .await;
    let id = v["id"].as_str().unwrap().to_string();
    let done = c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    let data = h.dir.path().to_path_buf();
    let ws = h.workspace(&id);

    let st = c.get(&format!("/api/instances/{id}")).await.body["stats"].clone();
    let detail = c.get(&format!("/api/instances/{id}")).await.text;
    let v1 = st["tools"]
        .as_str()
        .unwrap_or_else(|| panic!("{detail}"))
        .to_string();
    assert_eq!(st["protocol"], 3, "{st}");
    assert_eq!(tool_versions(&data), vec![v1.clone()]);
    assert_eq!(sandbox_exec(&e, &data, "cat /opt/agent-os/release"), "v1\n");
    // 管理员在实例里装的软件放在系统目录。
    sandbox_exec(
        &e,
        &data,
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
    assert_eq!(sandbox_exec(&e, &data, "cat /opt/agent-os/release"), "v1\n");
    sandbox_exec(
        &e,
        &data,
        "for p in /proc/[0-9]*; do \
           if [ \"$(tr '\\0' ' ' < $p/cmdline 2>/dev/null)\" = '/opt/agent-os/bin/agent bridge ' ]; then kill ${p#/proc/}; fi; \
         done",
    );
    *fake.before.lock().unwrap() =
        "cat /opt/agent-os/release > /workspace/seen\nmytool >> /workspace/seen\n".into();
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": "u-1", "body": "升级后的作业"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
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
    let op = c.operate(&id, "stop-u", json!({"kind": "stop"})).await;
    let done = c.wait_op(op.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    assert!(
        tool_versions(&data).is_empty(),
        "{:?}",
        tool_versions(&data)
    );
    let op = c.operate(&id, "start-u", json!({"kind": "start"})).await;
    let done = c.wait_op(op.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    let st = c.get(&format!("/api/instances/{id}")).await.body["stats"].clone();
    let v2 = st["tools"].as_str().expect("工具版本").to_string();
    assert_ne!(v1, v2);
    assert_eq!(tool_versions(&data), vec![v2]);
    assert_eq!(sandbox_exec(&e, &data, "cat /opt/agent-os/release"), "v2\n");
    assert_eq!(sandbox_exec(&e, &data, "mytool"), "installed\n");
    assert!(ws.join("seen").exists());

    let op = c
        .operate(
            &id,
            "archive-u",
            json!({"kind": "archive", "force": true, "confirm_name": "upgrade"}),
        )
        .await;
    let done = c.wait_op(op.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    assert!(tool_versions(&data).is_empty());
}

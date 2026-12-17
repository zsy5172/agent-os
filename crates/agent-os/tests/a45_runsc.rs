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
    let key = e.dir.join("model-key");
    std::fs::write(&key, "synthetic-test-key\n").unwrap();
    Harness::with(Opts {
        driver: "runsc",
        sim_echo: false,
        base_systems: r#"["debian-13"]"#,
        runtime_extra: format!(
            "runsc = \"{}\"\ntools_dir = \"{}\"\nimages_dir = \"{}\"\n\n[runtime.network]\nbridge = \"aostest0\"\nsubnet = \"{network_subnet}\"\n",
            e.runsc,
            e.dir.join("tools").display(),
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
}

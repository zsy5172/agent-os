//! 远端执行（18、19 第 3 批，A74–A78）：实例在同一进程里的远端节点上运行（进程启动器，
//! 不隔离），模型是本机回环地址上的假服务。只用合成数据。见 docs/implementation/nodes.md。

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agent_os::node::agent::{self as node, NodeEnv};
use common::fake::{fake_key, fake_model};
use common::*;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

fn exe(p: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// 检查项全部通过的节点目录，启动器是进程启动器。
fn node_env(dir: &Path, launcher: Arc<dyn agent_os::supervisor::launcher::Launcher>) -> NodeEnv {
    std::fs::create_dir_all(dir.join("tools/bin")).unwrap();
    std::fs::copy("/bin/true", dir.join("tools/bin/bash")).unwrap();
    let agent = dir.join("tools/bin/agent");
    if !agent.exists() {
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_agent"), agent).unwrap();
    }
    exe(&dir.join("cni/bridge"), "#!/bin/sh\n");
    exe(&dir.join("cni/static"), "#!/bin/sh\n");
    std::fs::create_dir_all(dir.join("images")).unwrap();
    let mut image =
        tar::Builder::new(std::fs::File::create(dir.join("images/remote-13.tar")).unwrap());
    image
        .append_path_with_name("/bin/bash", "usr/bin/bash")
        .unwrap();
    image.finish().unwrap();
    let mut rt = agent_os::config::RuntimeConfig {
        data_dir: dir.join("data"),
        tools_dir: dir.join("tools"),
        images_dir: dir.join("images"),
        base_systems: vec!["remote-13".into()],
        // 模拟硬件和运行方式：只提供容器，与测试机能不能运行容器、有没有 KVM 无关。
        driver: agent_os::config::Driver::Sim,
        isolation: Some(vec![agent_os::store::Isolation::Container]),
        ..Default::default()
    };
    rt.network.cni_bin_dir = dir.join("cni");
    let mut env = NodeEnv::new(rt);
    env.launcher = Some(launcher);
    env
}

fn launcher(dir: &Path) -> Arc<dyn agent_os::supervisor::launcher::Launcher> {
    Arc::new(agent_os::supervisor::launcher::ProcessLauncher::new(
        Path::new(env!("CARGO_BIN_EXE_agent")),
        Path::new("/bin/bash"),
        &dir.join("data"),
    ))
}

async fn harness(base: &str) -> Harness {
    let key = fake_key();
    let extra = format!(
        "[[model_connections]]\nname = \"fake\"\nmodels = [\"fake-model\"]\nkind = \"openai\"\n\
         base_url = \"{base}\"\napi_key_file = \"{}\"\n",
        key.display()
    );
    Harness::with(Opts {
        process: true,
        sim_echo: false,
        tls: "self-signed",
        extra,
        ..Default::default()
    })
    .await
}

/// 加入节点并启动 `serve`，等到节点可用。
async fn join(h: &Harness, c: &Client, env: &NodeEnv) -> String {
    let r = c
        .send(
            c.req(Method::PUT, "/api/node-endpoints")
                .json(&json!({"endpoints": [h.addr.to_string()]})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = c.post("/api/node-invites", json!({})).await;
    let text = r.body["invite"].as_str().unwrap().to_string();
    node::join(env, &text).await.expect("join").node_id
}

fn spawn_serve(
    dir: &Path,
    l: Arc<dyn agent_os::supervisor::launcher::Launcher>,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    let env = node_env(dir, l);
    tokio::spawn(async move { node::serve(&env).await })
}

async fn node_view(c: &Client, id: &str) -> Value {
    c.get(&format!("/api/nodes/{id}")).await.body
}

async fn create_on(c: &Client, nid: &str) -> String {
    // 上线后还要等 Main 分配网段、节点确认，才能创建实例。
    eventually(|| async {
        let nodes = c.get("/api/nodes").await.body;
        nodes["items"]
            .as_array()
            .is_some_and(|v| v.iter().any(|n| n["id"] == nid && n["available"] == true))
    })
    .await;
    let v = c
        .create(
            "远端",
            json!({"start": true, "model_connection": "fake", "model": "fake-model",
                   "node_id": nid, "runtime": {"base_system": "remote-13"}}),
        )
        .await;
    assert_eq!(v["node_id"], nid, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    let op = v["operation"]["id"].as_str().unwrap().to_string();
    let done = c.wait_op(&op).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    id
}

async fn send_and_wait(c: &Client, id: &str, cid: &str) {
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": cid, "body": "请记下示例任务"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let mid = r.body["message_id"].as_str().unwrap().to_string();
    let path = format!("/api/instances/{id}/timeline");
    eventually_for(Duration::from_secs(30), || async {
        let tl = c.get(&path).await.body;
        tl["items"].as_array().unwrap().iter().any(|i| {
            i["type"] == "message.out" && i["status"] == "delivered" && i.to_string().contains(&mid)
        })
    })
    .await;
}

fn booted(tl: &Value) -> usize {
    tl["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i.to_string().contains("system.booted"))
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn a74_remote_lifecycle_messages_and_memory() {
    let (_fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let nd = tempfile::tempdir().unwrap();
    let l = launcher(nd.path());
    let env = node_env(nd.path(), l.clone());
    let nid = join(&h, &c, &env).await;
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { node_view(&c, &nid).await["available"] == true }).await;
    let v = node_view(&c, &nid).await;
    assert_eq!(v["base_systems"], json!(["remote-13"]), "{v}");

    // 基础系统不在节点列表中被拒绝。
    let r = c
        .post(
            "/api/instances",
            json!({"name": "错镜像", "node_id": nid, "runtime": {"base_system": "alpine-3"}}),
        )
        .await;
    assert_eq!(r.code(), "invalid_field", "{}", r.text);

    // 新安装的本机网段来自地址池，节点确认了与本机不重叠的网段（20）。
    let local = h.state.store.node_subnet("local").unwrap().unwrap();
    assert_ne!(local.to_string(), agent_os::config::LEGACY_SUBNET);
    let ns = h.state.store.node_subnet(&nid).unwrap().unwrap();
    assert!(!agent_os::addresses::overlaps(&local, &ns), "{local} {ns}");
    assert!(
        v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "subnet" && c["ok"] == true),
        "{v}"
    );
    assert_eq!(
        std::fs::read_to_string(nd.path().join("data/network/subnet"))
            .unwrap()
            .trim(),
        ns.to_string()
    );

    // 在节点上新建、启动、收发消息：脚本在节点上运行，回信经 Main 送达。
    let id = create_on(&c, &nid).await;
    let ok = c
        .patch(
            &id,
            1,
            json!({"runtime":{"base_system":"remote-13","cpu":2}}),
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text);
    let bad = c
        .patch(&id, 2, json!({"runtime":{"base_system":"debian-13"}}))
        .await;
    assert_eq!(bad.code(), "invalid_field", "{}", bad.text);
    // 固定地址在节点的网段里，`agent peers` 能看到。
    let addr = h.state.store.get_instance(&id).unwrap().address.unwrap();
    assert!(
        ns.contains(&addr.parse::<std::net::IpAddr>().unwrap()),
        "{addr} {ns}"
    );
    let other = c.running("本机").await;
    let peers = h.cli(&other, &["peers"], "").await;
    assert!(
        peers.out.contains(&addr) && peers.out.contains("只通 TCP"),
        "{}",
        peers.out
    );
    let inst = c.get(&format!("/api/instances/{id}")).await.body;
    let ws_id = inst["workspace_id"].as_str().map(str::to_string);
    send_and_wait(&c, &id, "c-1").await;
    // 工作区在节点上，不在 Main 上。
    let ws = h.state.store.get_instance(&id).unwrap().workspace_id;
    assert!(nd.path().join("data/workspaces").join(&ws).is_dir());
    assert!(!h.state.store.workspace_path(&ws).exists());
    let _ = ws_id;

    // 大于节点帧上限的附件必须分块。非最后一块只写临时文件，偏移量跨上层块累加。
    let inbox = nd
        .path()
        .join("data/workspaces")
        .join(&ws)
        .join("inbox/m17");
    let bytes: Vec<u8> = (0..(4 * 1024 * 1024 + 37))
        .map(|i| (i % 251) as u8)
        .collect();
    let data = bytes.clone();
    h.state
        .ctl
        .with_ws(&id, move |w| {
            let split = 4 * 1024 * 1024;
            assert_eq!(
                w.inbox_put("m17", "report.bin", 0, &data[..split], false)
                    .unwrap(),
                None
            );
            assert_eq!(
                w.inbox_put("m17", "report.bin", split as u64, &data[split..], true)
                    .unwrap()
                    .as_deref(),
                Some("report.bin")
            );
            assert_eq!(
                w.inbox_put("m17", "empty", 0, &[], true)
                    .unwrap()
                    .as_deref(),
                Some("empty")
            );
            Ok(())
        })
        .await
        .unwrap();
    let received = std::fs::read(inbox.join("report.bin")).unwrap();
    assert!(received == bytes, "分块写入后内容不同");
    assert!(std::fs::read(inbox.join("empty")).unwrap().is_empty());
    assert!(!inbox.join(".report.bin.part").exists());

    // 记忆：条件写入在节点上完成，Main 看到同样的内容和版本。
    let mem = format!("/api/instances/{id}/memory");
    let r = c
        .put(
            &format!("{mem}/entries/demo"),
            json!({"content": "---\nname: demo\ndescription: 示例\n---\n只用示例数据。\n"}),
            ("if-none-match", "*"),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let sha = r.body["sha256"].as_str().unwrap().to_string();
    let on_node = std::fs::read_to_string(
        nd.path()
            .join("data/workspaces")
            .join(&ws)
            .join(".agent/memory/demo.md"),
    )
    .unwrap();
    assert!(on_node.contains("只用示例数据"));
    // 工作区用量在节点上统计。
    let r = c.get(&format!("/api/instances/{id}/workspace/usage")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.body["files"].as_u64().unwrap() >= 1, "{}", r.text);
    assert!(r.body["bytes"].as_u64().unwrap() > 0, "{}", r.text);
    let r = c.get(&format!("{mem}/entries/demo")).await;
    assert_eq!(r.body["sha256"], sha, "{}", r.text);
    let r = c
        .put(
            &format!("{mem}/entries/demo"),
            json!({"content": "x"}),
            ("if-match", &"0".repeat(64)),
        )
        .await;
    assert_eq!(r.code(), "version_conflict", "{}", r.text);
    let listing = c.get(&mem).await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.text);

    // 停机后节点在线时仍可编辑记忆。
    let r = c.operate(&id, "stop-1", json!({"kind": "stop"})).await;
    let done = c
        .wait_op(
            r.body["operation"]["id"]
                .as_str()
                .unwrap_or(r.body["id"].as_str().unwrap_or("")),
        )
        .await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    assert_eq!(
        c.get(&format!("/api/instances/{id}")).await.body["state"],
        "stopped"
    );
    assert_eq!(
        c.get(&format!("{mem}/entries/demo")).await.status,
        StatusCode::OK
    );

    // 节点离线：需要现场的操作返回 node_offline，记忆不可读但不会被覆盖。
    serve.abort();
    eventually(|| async { node_view(&c, &nid).await["online"] == false }).await;
    let r = c.get(&format!("{mem}/entries/demo")).await;
    assert_eq!(r.code(), "node_offline", "{}", r.text);
    let r = c.operate(&id, "start-off", json!({"kind": "start"})).await;
    let op = r.body["operation"]["id"]
        .as_str()
        .or(r.body["id"].as_str())
        .unwrap_or("")
        .to_string();
    if !op.is_empty() {
        let done = c.wait_op(&op).await;
        assert_eq!(done["phase"], "failed", "{done}");
    }

    // 节点回来后照常启动。
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { node_view(&c, &nid).await["available"] == true }).await;
    let r = c.operate(&id, "start-2", json!({"kind": "start"})).await;
    let op = r.body["operation"]["id"]
        .as_str()
        .or(r.body["id"].as_str())
        .unwrap()
        .to_string();
    let done = c.wait_op(&op).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    send_and_wait(&c, &id, "c-2").await;
    // 停启后地址不变。
    assert_eq!(
        h.state.store.get_instance(&id).unwrap().address.as_deref(),
        Some(addr.as_str())
    );
    serve.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a76_node_and_main_restart_keep_the_generation() {
    let (fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let nd = tempfile::tempdir().unwrap();
    let l = launcher(nd.path());
    let env = node_env(nd.path(), l.clone());
    let nid = join(&h, &c, &env).await;
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { node_view(&c, &nid).await["available"] == true }).await;
    let id = create_on(&c, &nid).await;
    send_and_wait(&c, &id, "c-1").await;
    let epoch = h.state.store.get_instance(&id).unwrap().epoch;
    let path = format!("/api/instances/{id}/timeline");
    let boots = booted(&c.get(&path).await.body);

    // 节点进程重启（沙箱留在同一个启动器里）：重连后同一代继续，没有新的开机事件。
    serve.abort();
    eventually(|| async { node_view(&c, &nid).await["online"] == false }).await;
    let st = c.get(&format!("/api/instances/{id}")).await.body;
    assert_ne!(st["state"], "error", "{st}");
    eventually(|| async { !h.state.ctl.life.sup.is_connected(&id) }).await;
    let count = fake.requests.lock().unwrap().len();
    let queued = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id":"offline","body":"离线来信"}),
        )
        .await;
    assert_eq!(queued.body["delivery"], "after_start", "{}", queued.text);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fake.requests.lock().unwrap().len(), count);
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { node_view(&c, &nid).await["online"] == true }).await;
    eventually(|| async {
        c.get(&path).await.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| {
                i["type"] == "message.out"
                    && i.to_string()
                        .contains(queued.body["message_id"].as_str().unwrap())
            })
    })
    .await;
    send_and_wait(&c, &id, "c-2").await;
    assert_eq!(h.state.store.get_instance(&id).unwrap().epoch, epoch);
    assert_eq!(booted(&c.get(&path).await.body), boots);

    // Main 重启：节点重连后接回同一代。测试里新的 Main 换了端口，节点用 set-endpoint 改地址。
    let h = h.restart().await;
    let c = h.admin().await;
    node::set_endpoint(&node_env(nd.path(), l.clone()), &h.addr.to_string()).unwrap();
    eventually_for(Duration::from_secs(30), || async {
        node_view(&c, &nid).await["online"] == true
    })
    .await;
    eventually_for(Duration::from_secs(30), || async {
        h.state.ctl.life.sup.is_alive(&id)
    })
    .await;
    send_and_wait(&c, &id, "c-3").await;
    assert_eq!(h.state.store.get_instance(&id).unwrap().epoch, epoch);
    assert_eq!(booted(&c.get(&path).await.body), boots);
    serve.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a78_newer_generation_on_node_pauses_and_forged_requests_rejected() {
    let (_fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let nd = tempfile::tempdir().unwrap();
    let l = launcher(nd.path());
    let env = node_env(nd.path(), l.clone());
    let nid = join(&h, &c, &env).await;
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { node_view(&c, &nid).await["available"] == true }).await;
    let id = create_on(&c, &nid).await;
    let epoch = h.state.store.get_instance(&id).unwrap().epoch;

    // 伪造的请求：节点拒绝路径、ID、代次和执行参数不符的请求，不在宿主运行命令。
    let hub = h.state.ctl.node_hub().unwrap().clone();
    let rl = hub.launcher(&nid).unwrap();
    use agent_os::supervisor::launcher::Launcher;
    let bad = format!("aos-{id}-e{}", epoch - 1 + 1000);
    assert!(
        rl.exec(
            &id,
            &format!("aos-{id}-e{epoch}"),
            &["bash".into(), "-c".into(), "id".into()]
        )
        .await
        .is_err()
    );
    assert!(rl.bridge("inst-../../etc", &bad).await.is_err());
    assert!(rl.bridge(&id, "aos-inst-otherxxxxxxx-e1").await.is_err());
    let req = agent_os::supervisor::StartRequest {
        instance: id.clone(),
        epoch: 1,
        runtime_id: format!("aos-{id}-e1"),
        workspace_id: "ws-aaaaaaaaaaaa".into(),
        workspace: "/etc".into(),
        address: None,
        runtime: h.state.store.get_instance(&id).unwrap().runtime_applied,
        reset_system: false,
        patience: 1,
    };
    let e = rl.launch(&req).await.unwrap_err();
    assert!(e.to_string().contains("invalid_request"), "{e}");

    // 模拟 Main 数据库恢复到较早的备份：记录的代次低于节点上的代次。
    let r = c.operate(&id, "stop-1", json!({"kind": "stop"})).await;
    let op = r.body["operation"]["id"]
        .as_str()
        .or(r.body["id"].as_str())
        .unwrap()
        .to_string();
    c.wait_op(&op).await;
    h.state
        .store
        .conn()
        .execute(
            "UPDATE instances SET epoch=0, runtime_id=NULL, enabled=1 WHERE id=?1",
            [&id],
        )
        .unwrap();
    serve.abort();
    eventually(|| async { node_view(&c, &nid).await["online"] == false }).await;
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { c.get(&format!("/api/instances/{id}")).await.body["state"] == "paused" })
        .await;
    let st = c.get(&format!("/api/instances/{id}")).await.body;
    assert!(st.to_string().contains("高于记录的代次"), "{st}");
    // 管理员启动：新代次高于节点报告的代次。
    let r = c
        .operate(&id, "start-after", json!({"kind": "start"}))
        .await;
    let op = r.body["operation"]["id"]
        .as_str()
        .or(r.body["id"].as_str())
        .unwrap()
        .to_string();
    let done = c.wait_op(&op).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    assert!(h.state.store.get_instance(&id).unwrap().epoch > epoch);

    // 14：节点上已写系统目录标识、还没启动的更高代次（只在现场，不在绑定里）。
    let r = c.operate(&id, "stop-2", json!({"kind": "stop"})).await;
    let op = r.body["operation"]["id"]
        .as_str()
        .or(r.body["id"].as_str())
        .unwrap()
        .to_string();
    c.wait_op(&op).await;
    let cur = h.state.store.get_instance(&id).unwrap().epoch;
    agent_os::supervisor::rootfs::write_marker(
        &nd.path().join("data/instances").join(&id),
        &agent_os::supervisor::rootfs::Marker {
            epoch: cur + 3,
            digest: "0".repeat(64),
            base_system: "remote-13".into(),
        },
    )
    .unwrap();
    h.state
        .store
        .conn()
        .execute("UPDATE instances SET enabled=1 WHERE id=?1", [&id])
        .unwrap();
    serve.abort();
    eventually(|| async { node_view(&c, &nid).await["online"] == false }).await;
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { c.get(&format!("/api/instances/{id}")).await.body["state"] == "paused" })
        .await;
    let r = c
        .operate(&id, "start-after-2", json!({"kind": "start"}))
        .await;
    let op = r.body["operation"]["id"]
        .as_str()
        .or(r.body["id"].as_str())
        .unwrap()
        .to_string();
    let done = c.wait_op(&op).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    assert!(h.state.store.get_instance(&id).unwrap().epoch > cur + 3);
    serve.abort();
}

/// 节点上正在运行的代次。
async fn running(l: &Arc<dyn agent_os::supervisor::launcher::Launcher>, id: &str) -> Vec<i64> {
    let mut v = Vec::new();
    for e in 1..10 {
        if l.state(&format!("aos-{id}-e{e}")).await
            == agent_os::supervisor::launcher::SandboxState::Running
        {
            v.push(e);
        }
    }
    v
}

async fn finish(c: &Client, id: &str, key: &str, kind: &str) -> Value {
    let r = c.operate(id, key, json!({ "kind": kind })).await;
    let op = r.body["id"].as_str().unwrap().to_string();
    c.wait_op(&op).await
}

/// 重启 Main 并让节点改连新地址。
async fn restart_main(h: Harness, env: &NodeEnv) -> (Harness, Client) {
    let h = h.restart().await;
    let c = h.admin().await;
    node::set_endpoint(env, &h.addr.to_string()).unwrap();
    (h, c)
}

/// 数据库恢复到第 1 代的备份，而节点上更新的一代仍在运行：核对只暂停；管理员停止时真正
/// 停掉它，启动时先停掉它，任何时候只有一个沙箱使用工作区。
#[tokio::test(flavor = "multi_thread")]
async fn a78_newer_running_sandbox_is_ended_by_stop_and_start() {
    let (_fake, base) = fake_model().await;
    let mut h = harness(&base).await;
    let mut c = h.admin().await;
    let nd = tempfile::tempdir().unwrap();
    let l = launcher(nd.path());
    let env = node_env(nd.path(), l.clone());
    let nid = join(&h, &c, &env).await;
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { node_view(&c, &nid).await["available"] == true }).await;
    let id = create_on(&c, &nid).await;
    assert_eq!(
        finish(&c, &id, "restart", "restart").await["phase"],
        "succeeded"
    );

    for (round, newest) in [("stop", 2), ("start", 3)] {
        assert_eq!(running(&l, &id).await, [newest]);
        h.state
            .store
            .conn()
            .execute(
                "UPDATE instances SET epoch=1, runtime_id='aos-' || id || '-e1' WHERE id=?1",
                [&id],
            )
            .unwrap();
        (h, c) = restart_main(h, &env).await;
        eventually_for(Duration::from_secs(30), || async {
            c.get(&format!("/api/instances/{id}")).await.body["state"] == "paused"
        })
        .await;
        assert_eq!(running(&l, &id).await, [newest], "{round}");

        let done = finish(&c, &id, round, round).await;
        assert_eq!(done["phase"], "succeeded", "{done}");
        if round == "stop" {
            assert!(running(&l, &id).await.is_empty(), "stopped but running");
            let done = finish(&c, &id, "start-after-stop", "start").await;
            assert_eq!(done["phase"], "succeeded", "{done}");
        }
        assert_eq!(running(&l, &id).await, [newest + 1], "{round}");
        assert_eq!(h.epoch(&id), newest + 1);
    }
    serve.abort();
}

/// Main 重启后节点还没回来时点启动：操作失败，不占用新代次；节点回来后接回原来的沙箱，
/// 不另起一代。
#[tokio::test(flavor = "multi_thread")]
async fn a78_start_while_node_offline_keeps_the_running_sandbox() {
    let (_fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let nd = tempfile::tempdir().unwrap();
    let l = launcher(nd.path());
    let env = node_env(nd.path(), l.clone());
    let nid = join(&h, &c, &env).await;
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { node_view(&c, &nid).await["available"] == true }).await;
    let id = create_on(&c, &nid).await;
    // 最后一次上报里有这个运行中的沙箱。
    serve.abort();
    eventually(|| async { node_view(&c, &nid).await["online"] == false }).await;
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { node_view(&c, &nid).await["available"] == true }).await;
    serve.abort();

    let (h, c) = restart_main(h, &env).await;
    let done = finish(&c, &id, "start", "start").await;
    assert_eq!(done["phase"], "failed", "{done}");
    assert!(done.to_string().contains("node_offline"), "{done}");
    let serve = spawn_serve(nd.path(), l.clone());
    eventually_for(Duration::from_secs(30), || async {
        h.state.ctl.life.sup.is_connected(&id)
    })
    .await;
    assert_eq!(running(&l, &id).await, [1]);
    assert_eq!(h.epoch(&id), 1);
    serve.abort();
}

/// Main 重启时节点还没连上：节点上停用的实例保持停用，不报出错。
#[tokio::test(flavor = "multi_thread")]
async fn a78_stopped_instance_stays_stopped_when_main_restarts() {
    let (_fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let nd = tempfile::tempdir().unwrap();
    let l = launcher(nd.path());
    let env = node_env(nd.path(), l.clone());
    let nid = join(&h, &c, &env).await;
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { node_view(&c, &nid).await["available"] == true }).await;
    let id = create_on(&c, &nid).await;
    assert_eq!(finish(&c, &id, "stop", "stop").await["phase"], "succeeded");
    serve.abort();

    let (h, c) = restart_main(h, &env).await;
    h.state.ctl.life.reconcile().await.unwrap();
    let view = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(view["state"], "stopped", "{view}");
    assert!(view["last_error"].is_null(), "{view}");
    drop(h);
}

#[tokio::test(flavor = "multi_thread")]
async fn a79_codex_account_shared_by_local_and_remote() {
    use agent_os::backend::codex::env_id;
    use common::codex::{account, console};
    let h = Harness::with(Opts {
        process: true,
        codex: true,
        tls: "self-signed",
        ..Default::default()
    })
    .await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    let nd = tempfile::tempdir().unwrap();
    let l = launcher(nd.path());
    let env = node_env(nd.path(), l.clone());
    let nid = join(&h, &c, &env).await;
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { node_view(&c, &nid).await["available"] == true }).await;

    let mut ids = Vec::new();
    for (name, node) in [("本机", None), ("远端", Some(nid.clone()))] {
        let mut body = json!({"start": true, "backend": "codex", "codex_account": "a1",
            "runtime": {"base_system": "debian-13"}});
        if let Some(n) = node {
            body["runtime"]["base_system"] = json!("remote-13");
            body["node_id"] = json!(n);
        }
        let v = c.create(name, body).await;
        let id = v["id"].as_str().unwrap().to_string();
        let done = c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
        assert_eq!(done["phase"], "succeeded", "{done}");
        ids.push(id);
    }
    // 两个实例各自注册了按工作区和代次绑定的执行环境：远端的执行服务经节点会话启动。
    let fake = h.fake("a1");
    for id in &ids {
        let e = env_id(id, h.epoch(id));
        eventually_for(Duration::from_secs(30), || async {
            fake.environment(&e).is_some()
        })
        .await;
    }
    // 两边都能收到回复。
    for (i, id) in ids.iter().enumerate() {
        console(&c, id, &format!("c-{i}"), "你好").await;
        eventually_for(Duration::from_secs(30), || async {
            !h.auto_replies(id).is_empty()
        })
        .await;
    }
    // 节点上没有中心的登录凭据。
    let leaked = std::process::Command::new("grep")
        .args(["-rl", "one@example.com"])
        .arg(nd.path())
        .output()
        .unwrap();
    assert!(
        leaked.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&leaked.stdout)
    );
    serve.abort();
}

/// 24：远端节点上报硬件，启用时由节点重新检查；节点关闭跨节点使用时拒绝授权给本机实例。
#[tokio::test(flavor = "multi_thread")]
async fn a108_remote_node_reports_and_checks_hardware() {
    let (_fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let nd = tempfile::tempdir().unwrap();
    let l = launcher(nd.path());
    let mut env = node_env(nd.path(), l.clone());
    let nid = join(&h, &c, &env).await;
    env.rt.hardware.allow_remote = false;
    let serve = tokio::spawn(async move { node::serve(&env).await });
    let path = format!("/api/nodes/{nid}/hardware");
    eventually(|| async { c.get(&path).await.body["reported"] == true }).await;
    let list = c.get(&path).await.body;
    assert_eq!(list["allow_remote"], false, "{list}");
    // 总管现查远端机器的资源和延迟。
    let m = c.running("总管").await;
    assert_eq!(c.set_manager(&m, true).await.status, StatusCode::OK);
    let r = h.cli(&m, &["admin", "nodes", "--json"], "").await;
    let v: Value = serde_json::from_str(r.out.trim()).unwrap();
    let n = v
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == nid.as_str())
        .unwrap();
    assert!(n["machine"]["cpus"].as_u64().unwrap() > 0, "{n}");
    assert!(n["latency_ms"].is_number(), "{n}");
    let key = list["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["serial_tail"] == "4F2A")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = c
        .post(&path, json!({"key": key, "name": "meter", "params": {}}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["node_id"], nid.as_str());
    let local = c.create("本机", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = c
        .put(
            &format!("/api/hardware/meter/grants/{local}"),
            json!({}),
            ("x-unused", "1"),
        )
        .await;
    assert_eq!(r.code(), "hardware_remote_closed", "{}", r.text);
    serve.abort();
}

/// A110：跨节点的硬件流。硬件在一个节点，实例在另一个节点，两边都用模拟的内核：
/// 导出、挂入、放入设备文件，设备一侧的字节经 Main 送到挂入一侧；收回后两端拆除。
#[tokio::test(flavor = "multi_thread")]
async fn a110_cross_node_usb_link() {
    use agent_os::hardware::host::fake;
    let (_fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    // 节点 A：硬件所在节点，允许其他节点上的实例使用。
    let da = tempfile::tempdir().unwrap();
    let mut ea = node_env(da.path(), launcher(da.path()));
    let na = join(&h, &c, &ea).await;
    ea.rt.hardware.allow_remote = true;
    let sa = tokio::spawn(async move { node::serve(&ea).await });
    // 节点 B：实例所在节点。
    let db = tempfile::tempdir().unwrap();
    let eb = node_env(db.path(), launcher(db.path()));
    let nb = join(&h, &c, &eb).await;
    let sb = tokio::spawn(async move { node::serve(&eb).await });

    let path = format!("/api/nodes/{na}/hardware");
    eventually(|| async { c.get(&path).await.body["reported"] == true }).await;
    let path_b = format!("/api/nodes/{nb}/hardware");
    eventually(|| async { c.get(&path_b).await.body["reported"] == true }).await;
    let list = c.get(&path).await.body;
    let key = list["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["serial_tail"] == "4F2A")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = c
        .post(&path, json!({"key": key, "name": "xmeter", "params": {}}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let inst = create_on(&c, &nb).await;
    let rid = c.get(&format!("/api/instances/{inst}")).await.body["runtime_id"]
        .as_str()
        .map(str::to_string);
    let r = c
        .put(
            &format!("/api/hardware/xmeter/grants/{inst}"),
            json!({}),
            ("x-unused", "1"),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);

    let export = format!("export {key}");
    eventually_for(Duration::from_secs(30), || async {
        let ev = fake().events();
        ev.contains(&export)
            && ev.iter().any(|e| e == "attach 0403:6001")
            && ev
                .iter()
                .any(|e| e.starts_with("inject ") && e.ends_with(" xmeter"))
            && ev.iter().any(|e| e.contains("fake-usbip-device"))
    })
    .await;
    if let Some(rid) = rid {
        assert!(
            fake().events().contains(&format!("inject {rid} xmeter")),
            "{:?}",
            fake().events()
        );
    }

    // 收回：Main 断开两条流，A 收回导出，B 拆除设备文件并断开。
    let r = c
        .delete(&format!("/api/hardware/xmeter/grants/{inst}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let release = format!("release {key}");
    eventually_for(Duration::from_secs(20), || async {
        let ev = fake().events();
        ev.contains(&release)
            && ev
                .iter()
                .any(|e| e.starts_with("remove ") && e.ends_with(" xmeter"))
            && ev.iter().any(|e| e == "detach 0")
    })
    .await;
    sa.abort();
    sb.abort();
}

/// A109：硬件和实例在同一个离线节点上时收回授权，节点重连后先断开再删除授权行。
#[tokio::test(flavor = "multi_thread")]
async fn a109_revoke_while_node_offline() {
    use agent_os::hardware::host::fake;
    let (_fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let dir = tempfile::tempdir().unwrap();
    let env = node_env(dir.path(), launcher(dir.path()));
    let nid = join(&h, &c, &env).await;
    let serve = tokio::spawn(async move { node::serve(&env).await });
    let path = format!("/api/nodes/{nid}/hardware");
    eventually(|| async { c.get(&path).await.body["reported"] == true }).await;
    let list = c.get(&path).await.body;
    let key = list["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["serial_tail"] == "4F2A")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = c
        .post(&path, json!({"key": key, "name": "offm", "params": {}}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let inst = create_on(&c, &nid).await;
    let r = c
        .put(
            &format!("/api/hardware/offm/grants/{inst}"),
            json!({}),
            ("x-unused", "1"),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let has = |prefix: &'static str| {
        fake()
            .events()
            .iter()
            .any(|e| e.starts_with(prefix) && e.ends_with(" offm"))
    };
    eventually_for(Duration::from_secs(30), || async { has("inject ") }).await;

    serve.abort();
    eventually_for(Duration::from_secs(30), || async {
        node_view(&c, &nid).await["online"] == false
    })
    .await;
    let r = c
        .delete(&format!("/api/hardware/offm/grants/{inst}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["grant"]["revoke_pending"], true, "{}", r.text);

    let env = node_env(dir.path(), launcher(dir.path()));
    let serve = tokio::spawn(async move { node::serve(&env).await });
    eventually_for(Duration::from_secs(30), || async {
        let v = c.get(&format!("/api/instances/{inst}/hardware")).await.body;
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["name"] == "offm" && i["grant"].is_null())
    })
    .await;
    serve.abort();
}

/// A118：登记在远端节点上的 USB/IP 来源，传给另一个节点上的实例。
#[tokio::test(flavor = "multi_thread")]
async fn a118_usbip_source_on_remote_node() {
    use agent_os::hardware::host::fake;
    let (sport, _srv) = agent_os::hardware::source::fake_server("3-2", 0x4321, 0x8765).unwrap();
    let (_fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let da = tempfile::tempdir().unwrap();
    let mut ea = node_env(da.path(), launcher(da.path()));
    let na = join(&h, &c, &ea).await;
    ea.rt.hardware.allow_remote = true;
    let sa = tokio::spawn(async move { node::serve(&ea).await });
    let db = tempfile::tempdir().unwrap();
    let eb = node_env(db.path(), launcher(db.path()));
    let nb = join(&h, &c, &eb).await;
    let sb = tokio::spawn(async move { node::serve(&eb).await });
    for n in [&na, &nb] {
        let p = format!("/api/nodes/{n}/hardware");
        eventually(|| async { c.get(&p).await.body["reported"] == true }).await;
    }
    let r = c
        .post(
            &format!("/api/nodes/{na}/usbip/list"),
            json!({"host":"127.0.0.1","port":sport}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.body,
        json!({"items":[{"busid":"3-2","vendor":0x4321,"product":0x8765}]})
    );
    let r = c
        .post(
            &format!("/api/nodes/{na}/usbip"),
            json!({"host": "127.0.0.1", "port": sport, "busid": "3-2"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let id = r.body["id"].as_str().unwrap().to_string();
    let r = c
        .post(
            &format!("/api/nodes/{na}/hardware"),
            json!({"key": id, "name": "far-cam", "params": {}}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let inst = create_on(&c, &nb).await;
    let r = c
        .put(
            &format!("/api/hardware/far-cam/grants/{inst}"),
            json!({}),
            ("x-unused", "1"),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    eventually_for(Duration::from_secs(30), || async {
        let ev = fake().events();
        ev.iter().any(|e| e == "attach 4321:8765")
            && ev
                .iter()
                .any(|e| e.starts_with("inject ") && e.ends_with(" far-cam"))
            && ev.iter().any(|e| e.contains("usbip-source-device"))
    })
    .await;
    sa.abort();
    sb.abort();
}

/// 09：程序版本不同时按节点协议协商。只会协议 1 的旧节点照常运行实例；没有共同版本时
/// 节点服务不退出，节点页写明双方的范围，更新后自己接上。
#[tokio::test(flavor = "multi_thread")]
async fn a74_node_of_another_version() {
    let (_fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let d = tempfile::tempdir().unwrap();
    let l = launcher(d.path());
    let old = |protocols: Vec<u32>| {
        let mut env = node_env(d.path(), l.clone());
        env.protocols = protocols;
        env.version = "0.3.0".into();
        env
    };

    // 没有共同版本：注册失败，邀请不消费。
    let r = c
        .send(
            c.req(Method::PUT, "/api/node-endpoints")
                .json(&json!({"endpoints": [h.addr.to_string()]})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = c.post("/api/node-invites", json!({})).await;
    let text = r.body["invite"].as_str().unwrap().to_string();
    let e = node::join(&old(vec![9]), &text).await.unwrap_err();
    let e = e.downcast_ref::<node::Rejected>().expect("rejected");
    assert_eq!(e.code, "protocol_unsupported");
    assert!(e.message.contains("节点协议 9"), "{}", e.message);
    assert!(e.message.contains("更新 Main"), "{}", e.message);
    let nid = node::join(&old(vec![1]), &text)
        .await
        .expect("join")
        .node_id;

    // 旧版本的节点：用协议 1，能新建和启动实例。
    let env = old(vec![1]);
    let serve = tokio::spawn(async move { node::serve(&env).await });
    let id = create_on(&c, &nid).await;
    let v = node_view(&c, &nid).await;
    assert_eq!(
        (&v["version"], &v["protocol"]),
        (&json!("0.3.0"), &json!(1))
    );
    let report = || h.state.store.get_node(&nid).unwrap().report;
    assert_eq!(report()["daemon_protocol"], Value::Null);
    send_and_wait(&c, &id, "c1").await;
    serve.abort();
    eventually(|| async { node_view(&c, &nid).await["online"] == false }).await;

    // 协议不兼容的节点：服务一直重连，原因写在节点页，实例不动。
    let env = old(vec![9]);
    let serve = tokio::spawn(async move { node::serve(&env).await });
    eventually(|| async {
        let p = node_view(&c, &nid).await["problem"].to_string();
        p.contains("节点支持节点协议 9") && p.contains("Main 支持 1、2")
    })
    .await;
    assert!(!serve.is_finished());
    assert!(h.state.store.get_instance(&id).unwrap().enabled);
    serve.abort();

    // 更新后接上，用协议 2，上报工具的范围。
    let env = node_env(d.path(), l.clone());
    let _serve = tokio::spawn(async move { node::serve(&env).await });
    eventually(|| async { node_view(&c, &nid).await["available"] == true }).await;
    assert_eq!(node_view(&c, &nid).await["protocol"], 2);
    let range = json!([
        agent_os::protocol::VERSION_MIN,
        agent_os::protocol::VERSION_MAX
    ]);
    assert_eq!(report()["daemon_protocol"], range);
    send_and_wait(&c, &id, "c2").await;

    // 实例工具太旧：写明范围，不能再新建。
    let mut r = report();
    r["daemon_protocol"] = json!([1, 2]);
    h.state
        .store
        .conn()
        .execute(
            "UPDATE nodes SET report=?2 WHERE id=?1",
            [nid.clone(), r.to_string()],
        )
        .unwrap();
    let v = node_view(&c, &nid).await;
    assert_eq!(v["available"], false);
    let p = v["problem"].as_str().unwrap();
    assert!(
        p.contains("实例工具支持协议 1–2") && p.contains("更新节点"),
        "{p}"
    );
}

/// A94：实例在远端节点上时，附件经节点写进它的工作区；节点离线时来信等着，重连后写入再交付，
/// 不丢也不重复。
#[tokio::test(flavor = "multi_thread")]
async fn a94_attachments_wait_for_the_node() {
    use agent_os::im::adapter::*;
    use common::im_mock::*;
    let (_fake, base) = fake_model().await;
    let h = harness(&base).await;
    let (mock, c) = setup(&h, MockAdapter::editable()).await;
    let dir = tempfile::tempdir().unwrap();
    let l = launcher(dir.path());
    let env = node_env(dir.path(), l.clone());
    let nid = join(&h, &c, &env).await;
    let serve = spawn_serve(dir.path(), l.clone());
    let id = create_on(&c, &nid).await;
    bind(&c, &mock, "c1", ChatKind::P2p, &id, "私聊").await;
    let letter = |msg: &'static str, file: &'static str| {
        let mock = &mock;
        async move {
            let body = format!("合成内容 {file}\n").into_bytes();
            mock.files.lock().unwrap().insert(file.into(), body);
            let InboundEvent::Message(mut m) = text("c1", ChatKind::P2p, "u-1", msg, msg) else {
                unreachable!()
            };
            m.attachments = vec![AttachmentRef {
                kind: AttachKind::File,
                file_name: Some(format!("{file}.txt")),
                resource: json!({"id": file}),
                ephemeral: None,
                note: None,
            }];
            mock.inject(InboundEvent::Message(m)).await.unwrap();
        }
    };
    let ws = h.state.store.get_instance(&id).unwrap().workspace_id;
    let ws = dir.path().join("data/workspaces").join(ws);
    let landed = |file: &str| -> Option<String> {
        let name = format!("{file}.txt");
        std::fs::read_dir(ws.join("inbox"))
            .ok()?
            .flatten()
            .find_map(|d| std::fs::read_to_string(d.path().join(&name)).ok())
    };
    let shown = |msg: &'static str| {
        let (c, id) = (&c, &id);
        async move { c.timeline_text(id).await.matches(msg).count() }
    };
    letter("在线的来信", "first").await;
    eventually_for(Duration::from_secs(30), || async {
        shown("在线的来信").await == 1
    })
    .await;
    assert_eq!(landed("first").as_deref(), Some("合成内容 first\n"));

    serve.abort();
    eventually_for(Duration::from_secs(30), || async {
        node_view(&c, &nid).await["online"] == false
    })
    .await;
    letter("离线的来信", "second").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(shown("离线的来信").await, 0, "附件没有写入前不交付");

    let serve = spawn_serve(dir.path(), l);
    // 每 30 秒重试一次。
    eventually_for(Duration::from_secs(60), || async {
        shown("离线的来信").await == 1
    })
    .await;
    assert_eq!(landed("second").as_deref(), Some("合成内容 second\n"));
    assert!(
        c.timeline_text(&id)
            .await
            .contains("second.txt, 文件, text/plain, ")
    );
    serve.abort();
}

/// Main 重启时节点还没连上，已持久化的远端重建等到现场上报后继续。
#[tokio::test(flavor = "multi_thread")]
async fn interrupted_remote_reset_waits_for_node_report() {
    let (_fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let nd = tempfile::tempdir().unwrap();
    let l = launcher(nd.path());
    let env = node_env(nd.path(), l.clone());
    let nid = join(&h, &c, &env).await;
    let serve = spawn_serve(nd.path(), l.clone());
    let id = create_on(&c, &nid).await;
    let store = &h.state.store;
    let (op, _) = store
        .create_operation("admin", &id, "reset", "r1", &json!({}))
        .unwrap();
    store.set_operation_phase(&op, "stopping").unwrap();
    store.set_enabled(&id, false).unwrap();
    store.set_state(&id, "resetting", None).unwrap();
    serve.abort();
    let (h, c) = restart_main(h, &env).await;
    assert_eq!(
        h.state.store.get_operation(&op.id).unwrap().phase,
        "stopping"
    );
    let serve = spawn_serve(nd.path(), l.clone());
    let done = c.wait_op(&op.id).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    assert_eq!(running(&l, &id).await, [2]);
    assert_eq!(h.epoch(&id), 2);
    serve.abort();
}

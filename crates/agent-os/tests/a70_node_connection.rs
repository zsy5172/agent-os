//! 节点接入（19 第 2 批，A70–A73、A80）：邀请、注册、日常会话、两种入口、地址列表、撤销和退出。
//! Node 端在同一进程里运行。见 docs/implementation/nodes.md。

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agent_os::node::agent::{self as node, NodeEnv, Rejected};
use agent_os::node::identity::Identity;
use agent_os::node::invite::Invite;
use agent_os::node::wire::{self, Msg};
use common::*;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

fn node_env(dir: &Path) -> NodeEnv {
    let mut rt = agent_os::config::RuntimeConfig {
        data_dir: dir.to_path_buf(),
        runc: dir.join("no-runc"),
        // 有 KVM 的机器上也要报告“节点缺少”。
        vm: agent_os::config::VmConfig {
            cloud_hypervisor: dir.join("no-cloud-hypervisor"),
            ..Default::default()
        },
        tools_dir: dir.join("tools"),
        images_dir: dir.join("images"),
        base_systems: vec!["debian-13".into()],
        ..Default::default()
    };
    rt.network.cni_bin_dir = dir.join("cni");
    NodeEnv::new(rt)
}

async fn set_endpoints(c: &Client, list: Value) -> Resp {
    c.send(
        c.req(Method::PUT, "/api/node-endpoints")
            .json(&json!({ "endpoints": list })),
    )
    .await
}

async fn new_invite(c: &Client) -> String {
    let r = c.post("/api/node-invites", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["status"], "ready");
    r.body["invite"].as_str().unwrap().to_string()
}

fn direct(h: &Harness) -> String {
    h.addr.to_string()
}

fn rejected(e: &anyhow::Error) -> Option<&str> {
    e.downcast_ref::<Rejected>().map(|r| r.code.as_str())
}

async fn node_view(c: &Client, id: &str) -> Value {
    c.get(&format!("/api/nodes/{id}")).await.body
}

fn db_text(h: &Harness, sql: &str) -> String {
    let conn = h.state.store.conn();
    let rows: Vec<String> = conn
        .prepare(sql)
        .unwrap()
        .query_map((), |r| r.get::<Option<String>>(0))
        .unwrap()
        .map(|r| r.unwrap().unwrap_or_default())
        .collect();
    rows.join("\n")
}

fn tls_opts() -> Opts {
    Opts {
        tls: "self-signed",
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a70_invites() {
    let h = Harness::start().await;
    let c = h.admin().await;

    // 没有地址时不能创建邀请。
    let r = c.post("/api/node-invites", json!({})).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert_eq!(r.code(), "no_endpoints");
    for bad in [
        json!(["host"]),
        json!(["a:1", "a:1"]),
        json!(["https://a/b"]),
        json!(["::1:7700"]),
    ] {
        let r = set_endpoints(&c, bad.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad} {}", r.text);
    }
    let r = set_endpoints(
        &c,
        json!(["192.0.2.1:7700", "wss://main.example/node/v1/connect"]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let digest = r.body["digest"].as_str().unwrap().to_string();
    assert_eq!(c.get("/api/node-endpoints").await.body["digest"], digest);

    // 16 的路径与管理页共享邀请状态，答复只这一次含邀请文本。
    let r = c.post("/api/node-invitations", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.header("cache-control").as_deref(), Some("no-store"));
    let text = r.body["invite"].as_str().unwrap().to_string();
    let inv = Invite::decode(&text).unwrap();
    assert_eq!(inv.invite_id, r.body["id"]);
    assert_eq!(inv.endpoints.len(), 2);
    assert_eq!(inv.main_key, h.state.ctl.node_hub().unwrap().main_key());
    let list = c.get("/api/node-invites").await;
    assert_eq!(c.get("/api/node-invitations").await.body, list.body);
    assert!(!list.text.contains(&inv.token), "{}", list.text);
    assert!(!list.text.contains("agent-os://"), "{}", list.text);
    assert_eq!(list.body["items"][0]["status"], "ready");

    // 管理 Agent 发起：待领取，按幂等键重试返回原回执。普通实例没有管理权。
    let m = c.running("总管").await;
    let other = c.running("新闻").await;
    assert_eq!(c.set_manager(&m, true).await.status, StatusCode::OK);
    assert_eq!(
        h.cli(&other, &["admin", "node", "invite"], "").await.code,
        77
    );
    let r1 = h
        .cli(
            &m,
            &["admin", "node", "invite", "--key", "k-inv", "--json"],
            "",
        )
        .await;
    assert_eq!(r1.code, 0, "{r1:?}");
    let v1: Value = serde_json::from_str(&r1.out).unwrap();
    assert_eq!(v1["status"], "pending_claim");
    assert!(v1.get("invite").is_none(), "{v1}");
    let r2 = h
        .cli(
            &m,
            &["admin", "node", "invite", "--key", "k-inv", "--json"],
            "",
        )
        .await;
    let v2: Value = serde_json::from_str(&r2.out).unwrap();
    assert_eq!(v1["id"], v2["id"]);
    let id = v1["id"].as_str().unwrap();
    // 管理 Agent 没有领取和撤销命令。
    assert_ne!(h.cli(&m, &["admin", "node", "claim", id], "").await.code, 0);
    assert_ne!(
        h.cli(&m, &["admin", "node", "revoke", id], "").await.code,
        0
    );
    let agent = agent_os::manage::Actor::Agent {
        id: m.clone(),
        epoch: h.epoch(&m),
    };
    assert_eq!(
        h.state.ctl.claim_node_invite(&agent, id).unwrap_err().code,
        "admin_only"
    );
    assert_eq!(
        h.state.ctl.revoke_node_invite(&agent, id).unwrap_err().code,
        "admin_only"
    );

    // 网页领取：只能领一次。
    let r = c
        .post(&format!("/api/node-invitations/{id}/claim"), json!({}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let claimed = Invite::decode(r.body["invite"].as_str().unwrap()).unwrap();
    assert_eq!(claimed.invite_id, id);
    let r = c
        .post(&format!("/api/node-invites/{id}/claim"), json!({}))
        .await;
    assert_eq!(r.code(), "invite_not_claimable", "{}", r.text);

    // 撤销：待用的可以，已撤销的不行。
    let r = c.delete(&format!("/api/node-invitations/{id}"), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = c
        .post(&format!("/api/node-invites/{id}/revoke"), json!({}))
        .await;
    assert_eq!(r.code(), "invite_not_revocable", "{}", r.text);

    // 过期：领取期限已过的不能领取，显示为 expired。
    let r = h
        .cli(
            &m,
            &["admin", "node", "invite", "--key", "k-inv-2", "--json"],
            "",
        )
        .await;
    let old: Value = serde_json::from_str(&r.out).unwrap();
    let old_id = old["id"].as_str().unwrap();
    h.state
        .store
        .conn()
        .execute(
            "UPDATE node_invites SET claim_deadline='2000-01-01T00:00:00.000Z' WHERE id=?1",
            [old_id],
        )
        .unwrap();
    let r = c
        .post(&format!("/api/node-invites/{old_id}/claim"), json!({}))
        .await;
    assert_eq!(r.code(), "invite_not_claimable");
    let list = c.get("/api/node-invites").await.body;
    let shown = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == old_id)
        .unwrap()
        .clone();
    assert_eq!(shown["status"], "expired");

    // 令牌和邀请文本不进审计和操作记录。
    let stored = format!(
        "{}\n{}",
        db_text(&h, "SELECT detail FROM admin_audit"),
        db_text(
            &h,
            "SELECT COALESCE(result, '') || COALESCE(params, '') FROM operations"
        )
    );
    for secret in [&inv.token, &claimed.token, &text] {
        assert!(!stored.contains(secret.as_str()));
    }
    for action in [
        "node_invite_create",
        "node_invite_claim",
        "node_invite_revoke",
        "node_endpoints",
    ] {
        assert!(
            h.count("SELECT COUNT(*) FROM admin_audit WHERE action=?1", action) > 0,
            "{action}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a71_join_session_and_endpoints() {
    let h = Harness::with(tls_opts()).await;
    let c = h.admin().await;
    // 另一个 Main：公钥不同，作为“公钥不符”的地址。
    let other = Harness::with(tls_opts()).await;
    let good = direct(&h);
    let r = set_endpoints(
        &c,
        json!(["127.0.0.1:1", other.addr.to_string(), good.clone()]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let text = new_invite(&c).await;

    // 两把公钥抢同一个邀请：先到的成功，后到的 invite_used。
    let d1 = tempfile::tempdir().unwrap();
    let d2 = tempfile::tempdir().unwrap();
    let n1 = node_env(d1.path());
    let n2 = node_env(d2.path());
    let b = node::join(&n1, &text).await.expect("join");
    assert_eq!(b.last_good.as_deref(), Some(good.as_str()));
    assert_eq!(
        b.main_id,
        agent_os::node::identity::fingerprint(&h.state.ctl.node_hub().unwrap().main_key_raw())
    );
    let e = node::join(&n2, &text).await.unwrap_err();
    assert_eq!(rejected(&e), Some("invite_used"), "{e:#}");

    // 回包丢失后用同一身份重试：取回同一个节点 ID。
    std::fs::remove_file(d1.path().join("node/binding.json")).unwrap();
    let again = node::join(&n1, &text).await.expect("retry");
    assert_eq!(again.node_id, b.node_id);
    // 已加入同一个 Main：不重新注册。
    assert_eq!(node::join(&n1, &text).await.unwrap().node_id, b.node_id);

    let nid = b.node_id.clone();
    let v = node_view(&c, &nid).await;
    assert_eq!(v["kind"], "remote", "{v}");
    assert_eq!(v["online"], false);
    assert_eq!(v["available"], false);
    assert!(v["problem"].as_str().unwrap().contains("未连接"), "{v}");

    // 日常会话：上线、上报检查项。
    let serve = tokio::spawn(async move { node::serve(&n1).await });
    eventually(|| async { node_view(&c, &nid).await["online"] == true }).await;
    eventually(|| async {
        node_view(&c, &nid).await["checks"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    })
    .await;
    let v = node_view(&c, &nid).await;
    assert_eq!(v["available"], false);
    let problem = v["problem"].as_str().unwrap();
    assert!(
        problem.contains("节点缺少") && problem.contains("tools"),
        "{v}"
    );
    assert_eq!(v["endpoints_synced"], true, "{v}");
    // 新建实例按 node_offline 拒绝。
    let r = c
        .post("/api/instances", json!({"name": "远端", "node_id": nid}))
        .await;
    assert_eq!(r.code(), "node_offline", "{}", r.text);
    // 浏览器在同一端口看到的仍是管理页证书。
    let r = c.get("/api/session").await;
    assert_eq!(r.status, StatusCode::OK);
    let admin_cert = agent_os::tls::SelfSigned::new(h.dir.path()).cert_path();
    let pem = std::fs::read_to_string(admin_cert).unwrap();
    assert!(r.peer_cert.is_some());
    assert!(pem.contains("BEGIN CERTIFICATE"));

    // 修改地址列表：推送给节点，节点保存后摘要一致。
    let r = set_endpoints(&c, json!([good.clone(), "127.0.0.1:2"])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let n1b = node_env(d1.path());
    eventually(|| async {
        n1b.binding().unwrap().unwrap().endpoints == vec![good.clone(), "127.0.0.1:2".to_string()]
    })
    .await;
    eventually(|| async { node_view(&c, &nid).await["endpoints_synced"] == true }).await;

    // set-endpoint 放到最前面。
    let b = node::set_endpoint(&n1b, "127.0.0.1:3").unwrap();
    assert_eq!(b.endpoints[0], "127.0.0.1:3");
    assert_eq!(node::dial_order(&b)[0], good, "上次成功的地址优先");

    // 撤销：会话关闭，节点以拒绝结束，之后的 hello 被拒。
    let r = c.post(&format!("/api/nodes/{nid}/revoke"), json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["status"], "revoked");
    let res = tokio::time::timeout(Duration::from_secs(20), serve)
        .await
        .expect("serve ends")
        .unwrap();
    assert_eq!(rejected(&res.unwrap_err()), Some("node_revoked"));
    let e = node::serve(&n1b).await.unwrap_err();
    assert_eq!(rejected(&e), Some("node_revoked"), "{e:#}");
    let r = c.post("/api/nodes/local/revoke", json!({})).await;
    assert_eq!(r.code(), "local_node");
    assert!(
        h.count(
            "SELECT COUNT(*) FROM admin_audit WHERE action=?1",
            "node_revoke"
        ) > 0
    );
    drop(other);
}

#[tokio::test(flavor = "multi_thread")]
async fn a72_unregistered_and_expired_cert() {
    let h = Harness::with(tls_opts()).await;
    let hub = h.state.ctl.node_hub().unwrap().clone();
    // 节点证书“已过期”，也没有注册：握手成功，hello 得到 node_unknown。
    let past = time::OffsetDateTime::now_utc() - time::Duration::days(400);
    let id = Identity::generate("node")
        .unwrap()
        .with_validity(past - time::Duration::days(1), past, "node")
        .unwrap();
    let cfg = agent_os::node::tls::client_config(&id, hub.main_key_raw()).unwrap();
    let tcp = tokio::net::TcpStream::connect(h.addr).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("x").unwrap();
    let tls = tokio_rustls::TlsConnector::from(cfg)
        .connect(name, tcp)
        .await
        .expect("handshake ignores validity");
    use tokio_util::compat::TokioAsyncReadCompatExt;
    let (mux, _in, _t) =
        agent_os::node::mux::Mux::spawn(tls.compat(), agent_os::node::mux::Mode::Client);
    let mut s = mux.open().await.unwrap();
    wire::write(
        &mut s,
        &Msg::Hello {
            protocol: vec![1],
            node_id: "node-x".into(),
            version: "0".into(),
            arch: "x86_64".into(),
            boot_id: String::new(),
            endpoints_digest: String::new(),
        },
    )
    .await
    .unwrap();
    match wire::read(&mut s).await.unwrap() {
        Msg::Error { code, .. } => assert_eq!(code, "node_unknown"),
        other => panic!("{other:?}"),
    }
}

/// 只做 TLS 终止的反向代理：把解密后的字节转发给明文的 Main（WSS 入口经过反向代理的场景）。
async fn tls_proxy(upstream: std::net::SocketAddr) -> (u16, rustls::RootCertStore) {
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ck.cert.der().clone()).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::try_from(ck.signing_key.serialize_der()).unwrap();
    let cfg = rustls::ServerConfig::builder_with_provider(agent_os::tls::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![ck.cert.der().clone()], key)
        .unwrap();
    let acc = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = l.accept().await else { return };
            let acc = acc.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acc.accept(s).await else {
                    return;
                };
                let Ok(mut up) = tokio::net::TcpStream::connect(upstream).await else {
                    return;
                };
                let _ = tokio::io::copy_bidirectional(&mut tls, &mut up).await;
            });
        }
    });
    (port, roots)
}

#[tokio::test(flavor = "multi_thread")]
async fn a73_wss_and_leave() {
    // 明文 Main 也提供 WSS 入口，外层 TLS 由反向代理终止。
    let h = Harness::start().await;
    let c = h.admin().await;
    let (port, roots) = tls_proxy(h.addr).await;
    let ep = format!("wss://localhost:{port}/node/v1/connect");
    assert_eq!(
        set_endpoints(&c, json!([ep.clone()])).await.status,
        StatusCode::OK
    );
    let text = new_invite(&c).await;
    let d = tempfile::tempdir().unwrap();
    let mut n = node_env(d.path());
    n.roots = Arc::new(roots.clone());
    let b = node::join(&n, &text).await.expect("join over wss");
    let nid = b.node_id.clone();
    let serve = tokio::spawn(async move { node::serve(&n).await });
    eventually(|| async { node_view(&c, &nid).await["online"] == true }).await;

    // WSS 入口不经过来源检查：节点不带 Cookie 和 Origin 也能升级。
    // 退出：停掉服务后发 leave，Main 记为 left，之后的 hello 被拒。
    serve.abort();
    eventually(|| async { node_view(&c, &nid).await["online"] == false }).await;
    let mut n2 = node_env(d.path());
    n2.roots = Arc::new(roots);
    assert!(node::leave(&n2).await.unwrap(), "Main 收到 leave");
    let v = node_view(&c, &nid).await;
    assert_eq!(v["status"], "left", "{v}");
    assert!(v["problem"].as_str().unwrap().contains("已退出"));
    assert!(!d.path().join("node/binding.json").exists());
    assert!(!d.path().join("node/key.pem").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a80_pending_limit_and_deadline() {
    let h = Harness::with(tls_opts()).await;
    let hub = h.state.ctl.node_hub().unwrap().clone();
    // 拿满未认证名额后，新的节点连接被立即关闭。
    let permits: Vec<_> = (0..agent_os::node::hub::MAX_PENDING)
        .map(|_| hub.permit().unwrap())
        .collect();
    assert!(hub.permit().is_none());
    let id = Identity::generate("node").unwrap();
    let cfg = agent_os::node::tls::client_config(&id, hub.main_key_raw()).unwrap();
    let tcp = tokio::net::TcpStream::connect(h.addr).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("x").unwrap();
    let r = tokio_rustls::TlsConnector::from(cfg.clone())
        .connect(name.clone(), tcp)
        .await;
    assert!(r.is_err(), "名额满时握手不应完成");
    drop(permits);
    // 名额释放后可以连接；不发第一条请求会在期限后被关闭（期限本身不在测试里等待）。
    let tcp = tokio::net::TcpStream::connect(h.addr).await.unwrap();
    assert!(
        tokio_rustls::TlsConnector::from(cfg)
            .connect(name, tcp)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn a80_wss_rejects_text_and_expires_unauthenticated_connections() {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message};
    let h = Harness::start().await;
    let url = format!("ws://{}/node/v1/connect", h.addr);
    for send_text in [true, false] {
        let (mut ws, _) = connect_async(&url).await.unwrap();
        let start = tokio::time::Instant::now();
        if send_text {
            ws.send(Message::Text("no TLS".into())).await.unwrap();
        }
        let end = tokio::time::timeout(
            Duration::from_secs(if send_text { 3 } else { 19 }),
            ws.next(),
        )
        .await
        .unwrap();
        assert!(matches!(
            end,
            None | Some(Err(_)) | Some(Ok(Message::Close(_)))
        ));
        if !send_text {
            assert!(start.elapsed() >= Duration::from_secs(14));
        }
    }
}

//! 跨节点 TCP（20 第 5 批，A82–A85 在本环境能覆盖的部分）：Main 和节点在同一进程里，
//! 进程启动器，没有真实网桥。实例的固定地址在截获端里替换成本机回环地址上的测试服务，
//! 截获后的连接直接交给截获端。只用合成数据。见 docs/implementation/nodes.md。

mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agent_os::node::agent::{self as node, NodeEnv};
use agent_os::relay::Mesh;
use common::fake::{fake_key, fake_model};
use common::*;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn exe(p: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn node_env(dir: &Path, launcher: Arc<dyn agent_os::supervisor::launcher::Launcher>) -> NodeEnv {
    std::fs::create_dir_all(dir.join("tools/bin")).unwrap();
    for tool in ["agent", "bash"] {
        std::fs::copy("/bin/true", dir.join("tools/bin").join(tool)).unwrap();
    }
    exe(&dir.join("cni/bridge"), "#!/bin/sh\n");
    exe(&dir.join("cni/static"), "#!/bin/sh\n");
    std::fs::create_dir_all(dir.join("images")).unwrap();
    let mut image =
        tar::Builder::new(std::fs::File::create(dir.join("images/debian-13.tar")).unwrap());
    image
        .append_path_with_name("/bin/bash", "usr/bin/bash")
        .unwrap();
    image.finish().unwrap();
    let mut rt = agent_os::config::RuntimeConfig {
        data_dir: dir.join("data"),
        tools_dir: dir.join("tools"),
        images_dir: dir.join("images"),
        base_systems: vec!["debian-13".into()],
        // 运行方式的检查用模拟结果，与测试机能不能运行容器无关。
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

async fn create(c: &Client, name: &str, node: Option<&str>) -> String {
    let mut body = json!({"start": true, "model_connection": "fake", "model": "fake-model",
        "runtime": {"base_system": "debian-13", "network": "lan"}});
    if let Some(n) = node {
        body["node_id"] = json!(n);
    }
    let v = c.create(name, body).await;
    let id = v["id"].as_str().unwrap().to_string();
    let done = c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    id
}

async fn operate(c: &Client, id: &str, key: &str, kind: &str) {
    let r = c.operate(id, key, json!({ "kind": kind })).await;
    let op = r.body["operation"]["id"]
        .as_str()
        .or(r.body["id"].as_str())
        .unwrap()
        .to_string();
    let done = c.wait_op(&op).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
}

/// 回显服务：读到结束后关闭写方向（半关闭对应传递）。
async fn echo() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (s, _) = l.accept().await.unwrap();
            tokio::spawn(async move {
                let (mut r, mut w) = s.into_split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
                let _ = w.shutdown().await;
            });
        }
    });
    a
}

/// 模拟一次截获：实例一端是返回的连接，另一端交给截获端。
async fn intercept(mesh: &Arc<Mesh>, src: Ipv4Addr, dst: SocketAddrV4) -> TcpStream {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
    let (server, _) = l.accept().await.unwrap();
    let m = mesh.clone();
    tokio::spawn(async move { m.intercepted(server, IpAddr::V4(src), dst).await });
    client
}

/// 发一段数据、关闭写方向，读回全部。
async fn roundtrip(mut s: TcpStream, data: &[u8]) -> Vec<u8> {
    let (mut r, mut w) = s.split();
    let write = async {
        w.write_all(data).await.unwrap();
        w.shutdown().await.unwrap();
    };
    let read = async {
        let mut out = Vec::new();
        r.read_to_end(&mut out).await.map(|_| out)
    };
    let ((), out) = tokio::join!(write, read);
    out.expect("读回数据")
}

/// 连接被对端关掉：读到重置或结束。
async fn closed(s: &mut TcpStream) -> bool {
    let mut b = [0u8; 16];
    match tokio::time::timeout(Duration::from_secs(15), s.read(&mut b)).await {
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionReset => true,
        other => {
            eprintln!("没有被重置：{other:?}");
            false
        }
    }
}

/// 连接被重置（不是正常结束）。
async fn reset(mut s: TcpStream) {
    let mut b = [0u8; 16];
    let r = tokio::time::timeout(Duration::from_secs(15), s.read(&mut b))
        .await
        .expect("没有及时关闭");
    match r {
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset, "{e}"),
        Ok(n) => panic!("应被重置，读到 {n} 字节"),
    }
}

/// 一问一答，确认连接仍然可用。
async fn ping(s: &mut TcpStream) {
    s.write_all(b"ping").await.unwrap();
    let mut b = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut b))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&b, b"ping");
}

fn addr(h: &Harness, id: &str) -> Ipv4Addr {
    h.state
        .store
        .get_instance(id)
        .unwrap()
        .address
        .unwrap()
        .parse()
        .unwrap()
}

/// 两边都确认了对方的网段。
async fn confirmed(h: &Harness, c: &Client, nid: &str, main: &Arc<Mesh>, nodem: &Arc<Mesh>) {
    let local = h.state.store.node_subnet("local").unwrap().unwrap();
    let ns = h.state.store.node_subnet(nid).unwrap().unwrap();
    eventually_for(Duration::from_secs(30), || async {
        let relay = node_view(c, nid).await["relay"].clone();
        let rev = h.state.ctl.node_hub().unwrap().relay().unwrap().table().0;
        main.table().intercept().contains(&ns)
            && nodem.table().intercept().contains(&local)
            && relay["revision"] == json!(rev)
            && relay["intercept"]
                .as_array()
                .is_some_and(|a| a.contains(&json!(local.to_string())))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a82_cross_node_tcp() {
    let (_fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let nd = tempfile::tempdir().unwrap();
    let l = launcher(nd.path());
    let env = node_env(nd.path(), l.clone());
    let nid = join(&h, &c, &env).await;
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { node_view(&c, &nid).await["available"] == true }).await;

    let a = create(&c, "本机", None).await;
    let b = create(&c, "远端", Some(&nid)).await;
    let (aa, ba) = (addr(&h, &a), addr(&h, &b));
    let main = Mesh::for_dir(h.dir.path());
    let nodem = Mesh::for_dir(&nd.path().join("data"));
    confirmed(&h, &c, &nid, &main, &nodem).await;

    // 实例的服务：远端实例的 8080 和本机实例的 8080。
    let (sa, sb) = (echo().await, echo().await);
    nodem.redirect(SocketAddrV4::new(ba, 8080), sb);
    main.redirect(SocketAddrV4::new(aa, 8080), sa);
    // 没有监听的端口。
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };
    nodem.redirect(SocketAddrV4::new(ba, 9), dead);

    // A82：双向主动访问，大数据和半关闭。
    let data: Vec<u8> = (0..4_000_000u32).map(|i| (i % 253) as u8).collect();
    let out = roundtrip(
        intercept(&main, aa, SocketAddrV4::new(ba, 8080)).await,
        &data,
    )
    .await;
    assert_eq!(out.len(), data.len());
    assert!(out == data);
    let out = roundtrip(
        intercept(&nodem, ba, SocketAddrV4::new(aa, 8080)).await,
        b"from node",
    )
    .await;
    assert_eq!(out, b"from node");

    // 8 条并发连接。
    let mut tasks = Vec::new();
    for i in 0..8u8 {
        let m = main.clone();
        tasks.push(tokio::spawn(async move {
            let d = vec![i; 200_000];
            let out = roundtrip(intercept(&m, aa, SocketAddrV4::new(ba, 8080)).await, &d).await;
            assert_eq!(out, d);
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    eventually(|| async { main.flow_count() == 0 && nodem.flow_count() == 0 }).await;

    // A83/A84：伪造来源、没有实例的地址、端口没有监听都被重置。
    let local = h.state.store.node_subnet("local").unwrap().unwrap();
    let forged = match local {
        ipnet::IpNet::V4(n) => n.hosts().nth(200).unwrap(),
        _ => unreachable!(),
    };
    reset(intercept(&main, forged, SocketAddrV4::new(ba, 8080)).await).await;
    let ns = h.state.store.node_subnet(&nid).unwrap().unwrap();
    let empty = match ns {
        ipnet::IpNet::V4(n) => n.hosts().nth(200).unwrap(),
        _ => unreachable!(),
    };
    reset(intercept(&main, aa, SocketAddrV4::new(empty, 8080)).await).await;
    reset(intercept(&main, aa, SocketAddrV4::new(ba, 9)).await).await;
    // 远端实例申请的网页端口（A125）：经同一条节点会话打开。
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    nodem.redirect(SocketAddrV4::new(ba, 3000), site.local_addr().unwrap());
    let app = axum::Router::new().fallback(|| async { vec![b'x'; 3_000_000] });
    tokio::spawn(async move { axum::serve(site, app).await });
    let r = h
        .cli(&b, &["port", "open", "3000", "--as", "17890"], "")
        .await;
    assert!(r.err.contains("登录管理页后"), "{}", r.err);
    let cookie = c.cookie.lock().unwrap().clone().unwrap();
    let page = c.http.get(r.out.trim_end()).header("cookie", cookie);
    let page = c.send(page).await;
    assert_eq!((page.status, page.text.len()), (StatusCode::OK, 3_000_000));
    let r = h.cli(&b, &["port", "open", "9", "--as", "17891"], "").await;
    assert!(r.err.contains("0.0.0.0"), "{}", r.err);
    eventually(|| async { nodem.flow_count() == 0 }).await;

    // 不在截获范围里的目标（本机网段）。
    reset(intercept(&main, aa, SocketAddrV4::new(aa, 8080)).await).await;

    // A85：目标实例停止后已有连接关闭、新连接被重置；启动后新代可连。
    let mut live = intercept(&main, aa, SocketAddrV4::new(ba, 8080)).await;
    ping(&mut live).await;
    let epoch = h.state.store.get_instance(&b).unwrap().epoch;
    operate(&c, &b, "stop-1", "stop").await;
    assert!(closed(&mut live).await);
    reset(intercept(&main, aa, SocketAddrV4::new(ba, 8080)).await).await;
    operate(&c, &b, "start-1", "start").await;
    assert!(h.state.store.get_instance(&b).unwrap().epoch > epoch);
    assert_eq!(addr(&h, &b), ba);
    let mut live = intercept(&main, aa, SocketAddrV4::new(ba, 8080)).await;
    ping(&mut live).await;

    // 节点会话断开：已有连接关闭；重连后新连接可用，代次不变。
    let epoch = h.state.store.get_instance(&b).unwrap().epoch;
    serve.abort();
    eventually(|| async { node_view(&c, &nid).await["online"] == false }).await;
    assert!(closed(&mut live).await);
    reset(intercept(&main, aa, SocketAddrV4::new(ba, 8080)).await).await;
    let serve = spawn_serve(nd.path(), l.clone());
    eventually(|| async { node_view(&c, &nid).await["available"] == true }).await;
    confirmed(&h, &c, &nid, &main, &nodem).await;
    eventually_for(Duration::from_secs(30), || async {
        h.state.ctl.life.sup.is_alive(&b)
    })
    .await;
    let mut live = intercept(&main, aa, SocketAddrV4::new(ba, 8080)).await;
    ping(&mut live).await;
    assert_eq!(h.state.store.get_instance(&b).unwrap().epoch, epoch);

    // 撤销节点：它的连接立即中断，之后不能再对接。
    let r = c.post(&format!("/api/nodes/{nid}/revoke"), json!({})).await;
    assert_eq!(r.body["status"], "revoked", "{}", r.text);
    assert!(closed(&mut live).await);
    reset(intercept(&main, aa, SocketAddrV4::new(ba, 8080)).await).await;
    let _ = serve.await;
}

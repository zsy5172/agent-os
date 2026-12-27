//! A126：实例执行 `agent call`，用户对着它的麦克风说话（docs/implementation/live.md 的“从设备上通话”）。
//! 实例用进程启动器，固定地址换成本机回环地址；上游是模拟的，只用合成数据。

mod common;

use std::net::SocketAddrV4;
use std::time::Duration;

use agent_os::relay::Mesh;
use agent_os::voice::{Packet, read, write};
use common::fake::{fake_key, fake_model};
use common::*;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{WebSocketStream, accept_async};

type Up = WebSocketStream<TcpStream>;

const PORT: u16 = 41_000;

async fn setup(live: bool) -> (Harness, Client, TcpListener) {
    let (_fake, base) = fake_model().await;
    let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = fake_key().display().to_string();
    let mut extra = format!(
        "[[model_connections]]\nname = \"fake\"\nmodels = [\"fake-model\"]\nkind = \"openai\"\n\
         base_url = \"{base}\"\napi_key_file = \"{key}\"\n"
    );
    if live {
        let addr = up.local_addr().unwrap();
        extra += &format!("[live]\napi_key_file = \"{key}\"\nurl = \"ws://{addr}/live\"\n");
    }
    let h = Harness::with(Opts {
        process: true,
        sim_echo: false,
        extra,
        ..Default::default()
    })
    .await;
    let c = h.admin().await;
    (h, c, up)
}

async fn create(c: &Client, name: &str, network: &str) -> String {
    let body = json!({"start": true, "model_connection": "fake", "model": "fake-model",
        "runtime": {"base_system": "debian-13", "network": network}});
    let v = c.create(name, body).await;
    let done = c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    v["id"].as_str().unwrap().to_string()
}

/// 实例里等 Main 连过来的 `agent call`。
async fn phone(h: &Harness, id: &str) -> TcpListener {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ip = h.state.store.get_instance(id).unwrap().address.unwrap();
    let from = SocketAddrV4::new(ip.parse().unwrap(), PORT);
    Mesh::for_dir(h.dir.path()).redirect(from, l.local_addr().unwrap());
    l
}

async fn dial(h: &Harness, id: &str, token: &str, idle: &str) -> Cli {
    h.cli(id, &["call", "dial", &PORT.to_string(), token, idle], "")
        .await
}

async fn accept(l: &TcpListener) -> TcpStream {
    timeout(Duration::from_secs(5), l.accept())
        .await
        .unwrap()
        .unwrap()
        .0
}

async fn note(s: &mut TcpStream) -> Value {
    match timeout(Duration::from_secs(8), read(s))
        .await
        .unwrap()
        .unwrap()
    {
        Some(Packet::Note(v)) => v,
        other => panic!("{other:?}"),
    }
}

async fn event(up: &mut Up) -> Value {
    let m = timeout(Duration::from_secs(8), up.next()).await.unwrap();
    serde_json::from_str(m.unwrap().unwrap().to_text().unwrap()).unwrap()
}

async fn send(up: &mut Up, v: Value) {
    up.send(Message::Text(v.to_string().into())).await.unwrap();
}

/// 接通的电话：实例一端和上游一端。
async fn connected(h: &Harness, id: &str, up: &TcpListener, idle: &str) -> (TcpStream, Up) {
    let phone = phone(h, id).await;
    let r = dial(h, id, "secret-token", idle).await;
    assert_eq!(r.code, 0, "{}", r.err);
    let mut dev = accept(&phone).await;
    assert_eq!(
        note(&mut dev).await,
        json!({"type":"hello","token":"secret-token"})
    );
    let mut ws = accept_async(accept(up).await).await.unwrap();
    assert_eq!(event(&mut ws).await["type"], "session.start");
    send(
        &mut ws,
        json!({"type":"session.started","session":{"id":"s"}}),
    )
    .await;
    assert_eq!(note(&mut dev).await["type"], "ready");
    (dev, ws)
}

fn heard(text: &str, ms: u64) -> Value {
    json!({"type":"session.input_transcript.delta","end_ms":ms,"delta":text})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a126_spoken_request_reaches_the_instance_and_the_answer_comes_back() {
    let (h, c, l) = setup(true).await;
    let id = create(&c, "音箱", "lan").await;
    let (mut dev, mut up) = connected(&h, &id, &l, "60").await;

    // 同一台电脑同时只有一通。
    let r = dial(&h, &id, "other", "60").await;
    assert!(r.code != 0 && r.err.contains("正在通话"), "{}", r.err);

    // 声音两个方向都原样转发。
    write(&mut dev, &Packet::Audio(vec![0, 0, 255, 127]))
        .await
        .unwrap();
    assert_eq!(
        event(&mut up).await,
        json!({"type":"session.input_audio.append","audio":"AAD/fw=="})
    );
    send(
        &mut up,
        json!({"type":"session.output_audio.delta","delta":"AAD/fw=="}),
    )
    .await;
    assert_eq!(
        read(&mut dev).await.unwrap(),
        Some(Packet::Audio(vec![0, 0, 255, 127]))
    );

    // 交代的事成为一封来信，回复念给用户听。
    send(&mut up, heard("看一下磁盘还剩多少", 900)).await;
    assert_eq!(
        note(&mut dev).await,
        json!({"type":"caption","role":"user","delta":"看一下磁盘还剩多少"})
    );
    send(
        &mut up,
        json!({"type":"session.delegation.created","offset_ms":1000,
            "delegation":{"target":"client","id":"d1"}}),
    )
    .await;
    let requests = || {
        let mut all = h.events(&id);
        all.retain(|e| e.0 == "console");
        all
    };
    eventually(|| async { !requests().is_empty() }).await;
    let (_, sender, body, wake) = requests().remove(0);
    assert_eq!(
        (sender.as_deref(), body.as_str(), wake),
        (Some("麦克风"), "看一下磁盘还剩多少", true)
    );
    let last = "SELECT MAX(seq) FROM events WHERE instance_id=?1 AND source='console'";
    let seq = h.count(last, &id);
    h.state
        .store
        .record_outbound(&id, "reply", &format!("m{seq}"), "还剩一半。")
        .unwrap();
    // 实例自己的模型也会回复，只看我们写的这一条。
    let said = event(&mut up).await;
    assert_eq!(said["type"], "session.commentary.append");
    assert_eq!(said["delegation_id"], "d1");

    // 告别后稍等就挂断，审计记下这一通。
    send(&mut up, heard("好的，再见。", 20_000)).await;
    assert_eq!(note(&mut dev).await["type"], "caption");
    loop {
        let e = event(&mut up).await;
        if e["type"] == "session.close" {
            break;
        }
        assert_eq!(e["type"], "session.commentary.append");
    }
    send(&mut up, json!({"type":"session.closed"})).await;
    assert_eq!(
        note(&mut dev).await,
        json!({"type":"closed","reason":"用户告别"})
    );
    assert_eq!(read(&mut dev).await.unwrap(), None);
    let calls = "SELECT COUNT(*) FROM admin_audit WHERE instance_id=?1 AND action='voice_call'";
    eventually(|| async { h.count(calls, &id) == 1 }).await;

    // 挂断后可以再打。没有人说话时到时间挂断。
    let (mut dev, mut up) = connected(&h, &id, &l, "5").await;
    assert_eq!(event(&mut up).await["type"], "session.close");
    drop(up);
    assert_eq!(note(&mut dev).await["reason"], "没有人说话");

    // 设备那边的程序结束就是挂断。
    let (dev, mut up) = connected(&h, &id, &l, "60").await;
    drop(dev);
    assert_eq!(event(&mut up).await["type"], "session.close");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a126_reasons_for_not_connecting_reach_the_instance() {
    let (h, c, l) = setup(true).await;
    let id = create(&c, "音箱", "lan").await;

    // 上游拒绝，原因原样告诉拨打的程序。
    let phone = phone(&h, &id).await;
    assert_eq!(dial(&h, &id, "t", "15").await.code, 0);
    let mut dev = accept(&phone).await;
    note(&mut dev).await;
    let mut up = accept_async(accept(&l).await).await.unwrap();
    event(&mut up).await;
    send(
        &mut up,
        json!({"type":"error","error":{"code":"credit_balance_exhausted","message":"no credit"}}),
    )
    .await;
    let v = note(&mut dev).await;
    assert_eq!(v["type"], "error");
    let why = v["message"].as_str().unwrap();
    assert!(
        why.contains("credit_balance_exhausted") && !why.contains("synthetic"),
        "{why}"
    );

    // 用法和范围。
    for idle in ["4", "301", "x"] {
        assert_eq!(dial(&h, &id, "t", idle).await.code, 2);
    }
    // 端口上没有程序。
    drop(phone);
    eventually(|| async { dial(&h, &id, "t", "15").await.err.contains("连不到") }).await;

    // 不联网的实例。
    let off = create(&c, "离线", "offline").await;
    let r = dial(&h, &off, "t", "15").await;
    assert!(r.code != 0 && r.err.contains("没有联网"), "{}", r.err);

    // 没有配置语音。
    let mut cfg = (*h.state.config()).clone();
    cfg.live = None;
    h.state.replace_config(cfg);
    let r = dial(&h, &id, "t", "15").await;
    assert!(r.code != 0 && r.err.contains("[live]"), "{}", r.err);
}

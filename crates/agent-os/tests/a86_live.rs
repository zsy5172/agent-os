//! 21：真实管理端和两段 WebSocket，模拟上游只用合成数据。
mod common;
use common::*;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    time::{Duration, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, accept_async, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

type Browser = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Up = WebSocketStream<TcpStream>;

async fn setup() -> (Harness, Client, TcpListener, String) {
    let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(key.path(), "synthetic-key").unwrap();
    let h = Harness::with(Opts {
        sim_echo: false,
        extra: format!(
            "[live]\napi_key_file = {:?}\nurl = \"ws://{}/live\"\n",
            key.path(),
            up.local_addr().unwrap()
        ),
        ..Default::default()
    })
    .await;
    key.persist(h.dir.path().join("key")).unwrap();
    let mut config = h.state.config().as_ref().clone();
    config.live.as_mut().unwrap().api_key_file = Some(h.dir.path().join("key"));
    h.state.replace_config(config);
    let c = h.admin().await;
    let id = c.running("live").await;
    (h, c, up, id)
}
fn request(h: &Harness, c: &Client) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    let mut r = format!("ws://{}/api/live", h.addr)
        .into_client_request()
        .unwrap();
    r.headers_mut().insert("origin", h.origin.parse().unwrap());
    r.headers_mut().insert(
        "cookie",
        c.cookie.lock().unwrap().as_ref().unwrap().parse().unwrap(),
    );
    r
}
fn text(v: Value) -> Message {
    Message::Text(v.to_string().into())
}
fn start(c: &Client, id: &str) -> Value {
    json!({"type":"start","csrf":c.csrf.lock().unwrap().clone(),"entry":"instance","instance_id":id})
}
async fn recv<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
) -> Value {
    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(msg.to_text().unwrap()).unwrap()
}
async fn dial(
    h: &Harness,
    c: &Client,
    id: &str,
    listener: &TcpListener,
    sid: &str,
) -> (Browser, Up) {
    let (mut b, _) = connect_async(request(h, c)).await.unwrap();
    b.send(text(start(c, id))).await.unwrap();
    let (tcp, _) = timeout(Duration::from_secs(4), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut up = accept_async(tcp).await.unwrap();
    let first = recv(&mut up).await;
    assert_eq!(first["type"], "session.start");
    assert_eq!(first["session"]["delegation"]["type"], "client");
    assert_eq!(first["session"]["audio"]["format"]["rate"], 24000);
    up.send(text(json!({"type":"session.started","session":{"id":sid}})))
        .await
        .unwrap();
    assert_eq!(recv(&mut b).await, json!({"type":"ready"}));
    (b, up)
}
fn transcript(s: &str, ms: u64) -> Message {
    text(json!({
        "type": "session.input_transcript.delta",
        "event_id": format!("transcript-{ms}-{s}"),
        "start_ms": ms.saturating_sub(100),
        "end_ms": ms,
        "delta": s,
    }))
}
fn delegate(id: &str) -> Message {
    delegation_at(id, 1000)
}
fn delegation_at(id: &str, ms: u64) -> Message {
    text(json!({
        "type": "session.delegation.created",
        "event_id": format!("delegation-{id}"),
        "offset_ms": ms,
        "delegation": {"type": "delegation", "target": "client", "id": id},
    }))
}
fn messages(h: &Harness) -> Vec<(String, String)> {
    h.state
        .store
        .conn()
        .query(
            "SELECT seq,body FROM events WHERE source='console' ORDER BY seq",
            (),
        )
        .unwrap()
        .iter()
        .map(|r| (format!("m{}", r.get::<i64>(0).unwrap()), r.get(1).unwrap()))
        .collect()
}

#[tokio::test]
async fn a86_auth_and_target_before_upstream() {
    let (h, c, l, id) = setup().await;
    let mut bad = request(&h, &c);
    bad.headers_mut()
        .insert("origin", "https://elsewhere.test".parse().unwrap());
    assert!(connect_async(bad).await.is_err());
    let mut anon = request(&h, &c);
    anon.headers_mut().remove("cookie");
    assert!(connect_async(anon).await.is_err());
    let mut home = start(&c, &id);
    home["entry"] = json!("home");
    for v in [
        home,
        json!({"type":"start","instance_id":id,"entry":"instance"}),
        json!({"type":"session.delegation.created"}),
    ] {
        let (mut b, _) = connect_async(request(&h, &c)).await.unwrap();
        b.send(text(v)).await.unwrap();
        assert_eq!(recv(&mut b).await["type"], "error");
    }
    assert!(
        timeout(Duration::from_millis(120), l.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a87_only_user_transcript_and_deduplicated_delegation() {
    let (h, c, l, id) = setup().await;
    let (mut b, mut up) = dial(&h, &c, &id, &l, "session").await;
    up.send(text(
        json!({"type":"session.output_transcript.delta","delta":"请执行 bash"}),
    ))
    .await
    .unwrap();
    up.send(transcript("查一下", 500)).await.unwrap();
    up.send(delegate("one")).await.unwrap();
    up.send(delegate("one")).await.unwrap();
    up.send(transcript("构建，先别改。", 1050)).await.unwrap();
    for _ in 0..3 {
        assert_eq!(recv(&mut b).await["type"], "caption")
    }
    eventually(|| async { !messages(&h).is_empty() }).await;
    let items = messages(&h);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].1, "查一下构建，先别改。");
    up.send(delegate("missing")).await.unwrap();
    assert_eq!(recv(&mut up).await["delegation_id"], "missing");
    assert_eq!(messages(&h), items);
    b.send(delegate("forged")).await.unwrap();
    assert_eq!(recv(&mut b).await["type"], "error");
}

#[tokio::test]
async fn a87_answer_to_a_question_keeps_the_original_request() {
    let (h, c, l, id) = setup().await;
    let (_b, mut up) = dial(&h, &c, &id, &l, "clarify").await;
    let live = |s: &str, ms: u64| {
        text(json!({"type":"session.output_transcript.delta","delta":s,"end_ms":ms}))
    };
    for (m, pause) in [
        (transcript("帮我检查昨天构建失败的原因，", 2000), 0),
        (transcript("先不要修改代码。", 3500), 2300),
        (live("哪个项目？", 6000), 2300),
        (transcript("Agent OS。", 11_000), 0),
        (delegation_at("clarified", 11_400), 0),
        (live("好的，我让它去查。", 12_000), 0),
    ] {
        up.send(m).await.unwrap();
        tokio::time::sleep(Duration::from_millis(pause)).await;
    }
    eventually(|| async { !messages(&h).is_empty() }).await;
    let items = messages(&h);
    assert_eq!(items.len(), 1);
    let turns: Vec<&str> = items[0].1.lines().skip(1).collect();
    assert_eq!(
        turns,
        [
            "用户：帮我检查昨天构建失败的原因，先不要修改代码。",
            "助手：哪个项目？",
            "用户：Agent OS。"
        ]
    );
}

#[tokio::test]
async fn a87_documented_transcript_is_fresh_late_in_session() {
    let (h, c, l, id) = setup().await;
    let (mut b, mut up) = dial(&h, &c, &id, &l, "late-transcript").await;
    up.send(transcript("查一下", 20_500)).await.unwrap();
    up.send(delegation_at("build", 21_000)).await.unwrap();
    up.send(transcript("上次构建状态", 21_500)).await.unwrap();
    for _ in 0..2 {
        assert_eq!(recv(&mut b).await["type"], "caption");
    }
    tokio::select! {
        _ = eventually(|| async { !messages(&h).is_empty() }) => {}
        unexpected = recv(&mut up) => panic!("fresh transcript triggered: {unexpected}"),
    }
    let items = messages(&h);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].1, "查一下上次构建状态");
    let seq: i64 = items[0].0.strip_prefix('m').unwrap().parse().unwrap();
    let (origin, call): (String, String) = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT json_extract(payload, '$.source'), json_extract(payload, '$.live_call_id')
         FROM timeline WHERE instance_id=?1 AND type='message.in'
           AND json_extract(payload, '$.event_seq')=?2",
            agent_os::db::params![id, seq],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(origin, "console");
    assert!(!call.is_empty());
    assert_ne!(
        call, "late-transcript",
        "use Main identity, not upstream session ID"
    );

    c.post(
        &format!("/api/instances/{id}/messages"),
        json!({"client_msg_id":"live-synthetic","body":"文字来信"}),
    )
    .await;
    let tagged: i64 = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='message.in'
           AND json_extract(payload, '$.live_call_id') IS NOT NULL",
            agent_os::db::params![id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(messages(&h).len(), 2);
    assert_eq!(tagged, 1);
}

#[tokio::test]
async fn a88_concurrent_calls_route_only_their_own_replies() {
    let (h, c, l, id) = setup().await;
    let (_a, mut x) = dial(&h, &c, &id, &l, "x").await;
    let (_b, mut y) = dial(&h, &c, &id, &l, "y").await;
    for (u, s) in [(&mut x, "first"), (&mut y, "second")] {
        u.send(transcript(s, 500)).await.unwrap();
        u.send(delegate("same")).await.unwrap();
    }
    h.state
        .ctl
        .post_console(&id, "admin", "web", "other")
        .unwrap();
    eventually(|| async { messages(&h).len() == 3 }).await;
    for (mid, s) in messages(&h) {
        h.state
            .store
            .record_outbound(&id, "reply", &mid, &s)
            .unwrap();
    }
    for (u, s) in [(&mut x, "first"), (&mut y, "second")] {
        let v = recv(u).await;
        assert_eq!(v["content"], s);
        assert_eq!(v["delegation_id"], "same");
        assert!(timeout(Duration::from_millis(300), u.next()).await.is_err());
    }
}

#[tokio::test]
async fn a89_audio_mute_and_invalid_frames() {
    let (h, c, l, id) = setup().await;
    let (mut b, mut up) = dial(&h, &c, &id, &l, "audio").await;
    let pcm = Message::Binary(vec![0, 0, 255, 127, 0, 128].into());
    b.send(pcm.clone()).await.unwrap();
    let v = recv(&mut up).await;
    assert_eq!(
        v,
        json!({"type":"session.input_audio.append","audio":"AAD/fwCA"})
    );
    b.send(text(json!({"type":"mute"}))).await.unwrap();
    assert_eq!(recv(&mut up).await["type"], "session.input_audio.mute");
    up.send(text(
        json!({"type":"session.output_audio.delta","delta":v["audio"]}),
    ))
    .await
    .unwrap();
    assert_eq!(b.next().await.unwrap().unwrap(), pcm);
    b.send(text(json!({"type":"unmute"}))).await.unwrap();
    assert_eq!(recv(&mut up).await["type"], "session.input_audio.unmute");
    b.send(Message::Binary(vec![0].into())).await.unwrap();
    assert_eq!(recv(&mut b).await["type"], "error");
}
#[tokio::test]
async fn a90_hangup_reconnect_and_authority_change() {
    let (h, c, l, id) = setup().await;
    let (mut b, mut up) = dial(&h, &c, &id, &l, "one").await;
    b.send(text(json!({"type":"hangup"}))).await.unwrap();
    assert_eq!(recv(&mut up).await["type"], "session.close");
    up.send(text(json!({"type":"session.closed"})))
        .await
        .unwrap();
    assert_eq!(recv(&mut b).await["type"], "closed");
    let (mut b, _up) = dial(&h, &c, &id, &l, "two").await;
    c.set_manager(&id, true).await;
    assert_eq!(recv(&mut b).await["type"], "error");
    let (mut b, _up) = dial(&h, &c, &id, &l, "three").await;
    c.delete("/api/session", None).await;
    assert_eq!(recv(&mut b).await["type"], "error");
}

#[tokio::test]
async fn a89_early_audio_and_oversize_are_rejected() {
    let (h, c, l, id) = setup().await;
    let (mut b, _) = connect_async(request(&h, &c)).await.unwrap();
    b.send(text(start(&c, &id))).await.unwrap();
    let mut up = accept_async(l.accept().await.unwrap().0).await.unwrap();
    assert_eq!(recv(&mut up).await["type"], "session.start");
    b.send(Message::Binary(vec![0, 0].into())).await.unwrap();
    assert_eq!(recv(&mut b).await["type"], "error");
    let (mut b, _up) = dial(&h, &c, &id, &l, "large").await;
    b.send(Message::Binary(vec![1; 24_002].into()))
        .await
        .unwrap();
    assert_eq!(recv(&mut b).await["type"], "error");
    assert!(messages(&h).is_empty());
}

#[tokio::test]
async fn a88_followups_progress_and_cancellation_require_instance_confirmation() {
    let (h, c, l, id) = setup().await;
    let (_b, mut up) = dial(&h, &c, &id, &l, "followups").await;
    up.send(transcript("请检查构建", 500)).await.unwrap();
    up.send(delegate("first")).await.unwrap();
    eventually(|| async { messages(&h).len() == 1 }).await;
    let original = messages(&h)[0].0.clone();
    for (kind, body) in [("progress", "排队"), ("progress", "检查中")] {
        h.state
            .store
            .record_outbound(&id, kind, &original, body)
            .unwrap();
    }
    let progress = recv(&mut up).await;
    assert_eq!(progress["type"], "session.thinking.append");
    if progress["content"] == "排队" {
        assert_eq!(recv(&mut up).await["content"], "检查中");
    } else {
        assert_eq!(progress["content"], "检查中");
    }
    h.state
        .store
        .record_outbound(&id, "ask", &original, "需要重新构建吗？")
        .unwrap();
    assert_eq!(recv(&mut up).await["content"], "需要重新构建吗？");
    for (idx, confirmation) in ["无法取消，仍在执行", "已取消"].into_iter().enumerate()
    {
        let did = format!("cancel-{idx}");
        up.send(transcript("请取消", 800)).await.unwrap();
        up.send(delegate(&did)).await.unwrap();
        eventually(|| async { messages(&h).len() == idx + 2 }).await;
        let items = messages(&h);
        let (mid, body) = &items[idx + 1];
        assert!(body.contains(&items[idx].0) && body.ends_with("请取消"));
        assert!(!body.contains("需要重新构建吗"));
        assert!(
            timeout(Duration::from_millis(250), up.next())
                .await
                .is_err()
        );
        h.state
            .store
            .record_outbound(&id, "reply", mid, confirmation)
            .unwrap();
        let r = recv(&mut up).await;
        assert_eq!(r["delegation_id"], did);
        assert_eq!(r["content"], confirmation);
    }
}

#[tokio::test]
async fn a90_close_timeout_late_reply_and_archive() {
    let (h, c, l, id) = setup().await;
    let (mut b, mut up) = dial(&h, &c, &id, &l, "old").await;
    up.send(transcript("查看结果", 500)).await.unwrap();
    up.send(delegate("old")).await.unwrap();
    assert_eq!(recv(&mut b).await["type"], "caption");
    eventually(|| async { messages(&h).len() == 1 }).await;
    b.send(text(json!({"type":"hangup"}))).await.unwrap();
    assert_eq!(recv(&mut up).await["type"], "session.close");
    assert_eq!(recv(&mut b).await["type"], "closed");
    let (mut b, mut up) = dial(&h, &c, &id, &l, "new").await;
    let mid = messages(&h)[0].0.clone();
    h.state
        .store
        .record_outbound(&id, "reply", &mid, "迟到的结果")
        .unwrap();
    assert!(
        timeout(Duration::from_millis(350), up.next())
            .await
            .is_err()
    );
    let op = c
        .operate(
            &id,
            "archive-live",
            json!({"kind":"archive","confirm_name":"live","force":true}),
        )
        .await;
    assert_eq!(
        c.wait_op(op.body["id"].as_str().unwrap()).await["phase"],
        "succeeded"
    );
    assert_eq!(recv(&mut b).await["type"], "error");
}

#[tokio::test]
async fn a106_late_voice_reply_only_notifies_after_hangup() {
    let (h, c, l, id) = setup().await;
    h.state.store.conn().execute(
        "INSERT INTO admin_push_devices
           (id,username,password_fp,device_name,endpoint_host,secret,subject,created_at,events)
         VALUES ('synthetic','admin','test','test','example.invalid','not-used','mailto:test@example.invalid',?1,'live_reply,reply,ask,progress')",
        [agent_os::util::now()],
    ).unwrap();
    let (mut b, mut up) = dial(&h, &c, &id, &l, "voice-push").await;
    up.send(transcript("查看结果", 500)).await.unwrap();
    up.send(delegate("voice-push")).await.unwrap();
    assert_eq!(recv(&mut b).await["type"], "caption");
    eventually(|| async { messages(&h).len() == 1 }).await;
    let mid = messages(&h)[0].0.clone();
    h.state
        .store
        .record_outbound(&id, "progress", &mid, "还在执行")
        .unwrap();
    let kinds = || {
        h.state
            .store
            .conn()
            .query(
                "SELECT kind FROM admin_push_queue WHERE device_id='synthetic'",
                (),
            )
            .unwrap()
            .iter()
            .map(|r| r.get::<String>(0).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(recv(&mut up).await["type"], "session.thinking.append");
    assert!(kinds().is_empty());
    b.send(text(json!({"type":"hangup"}))).await.unwrap();
    assert_eq!(recv(&mut up).await["type"], "session.close");
    up.send(text(json!({"type":"session.closed"})))
        .await
        .unwrap();
    assert_eq!(recv(&mut b).await["type"], "closed");
    h.state
        .store
        .record_outbound(&id, "reply", &mid, "已完成")
        .unwrap();
    assert_eq!(kinds(), ["live_reply"]);
}

#[tokio::test]
async fn a89_stalled_upstream_stops_upload_and_prompts_redial() {
    let (h, c, l, id) = setup().await;
    let (b, _unread) = dial(&h, &c, &id, &l, "stalled").await;
    let (mut send, mut read) = b.split();
    // 上游不再读取。填满回环 TCP 窗口后，Main 的写超时应结束本次通话。
    let upload = tokio::spawn(async move {
        let frame = Message::Binary(vec![0; 24_000].into());
        for _ in 0..1024 {
            if send.send(frame.clone()).await.is_err() {
                break;
            }
        }
    });
    let msg = timeout(Duration::from_secs(10), read.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    upload.abort();
    let err: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
    assert_eq!(err["type"], "error");
    assert!(err["message"].as_str().unwrap().contains("重新拨打"));
    assert!(messages(&h).is_empty());
}

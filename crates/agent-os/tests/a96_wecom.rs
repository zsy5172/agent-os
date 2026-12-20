//! A96：企业微信智能机器人适配器对本地模拟的长连接：订阅、心跳、被替换、各消息类型、
//! AES-256-CBC 解密、24 小时内外的发送方式、流式进度（22，im-entry.md“企业微信适配器”）。
//! 不连真实企业微信。

mod common;
#[path = "common/wecom_mock.rs"]
mod wecom_mock;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use agent_os::im::wecom::WecomFactory;
use agent_os::im::wecom::crypto::encrypt_for_test;
use common::*;
use serde_json::{Value, json};
use wecom_mock::*;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDRsynthetic";
const OTHER_KEY: &str = "ZmVkY2JhOTg3NjU0MzIxMGZlZGNiYTk4NzY1NDMyMTA=";

async fn setup(secret: &str) -> (Harness, MockWecom, Client) {
    let h = Harness::start().await;
    h.state
        .ctl
        .im
        .set_progress_every(Duration::from_millis(300));
    let wc = MockWecom::start().await;
    h.state.ctl.im.register(
        "wecom-bot",
        Arc::new(WecomFactory {
            url: wc.url.clone(),
            ping: Duration::from_millis(300),
        }),
    );
    agent_os::im::Gateway::spawn(h.state.ctl.clone());
    let c = h.admin().await;
    let r = c
        .post(
            "/api/im/entries",
            json!({"name": "wc", "adapter": "wecom-bot", "public_id": BOT_ID, "secret": secret,
                   "max_attachment_bytes": 1024 * 1024}),
        )
        .await;
    assert_eq!(r.status, reqwest::StatusCode::OK, "{}", r.text);
    (h, wc, c)
}

async fn wait_chat(h: &Harness, chat: &str) -> String {
    for _ in 0..300 {
        let kind: Option<String> = h
            .state
            .store
            .conn()
            .query_row(
                "SELECT kind FROM im_chats WHERE entry='wc' AND chat_key=?1",
                [chat],
                |r| r.get(0),
            )
            .ok();
        if let Some(k) = kind {
            return k;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("会话 {chat} 没有出现");
}

async fn bind(c: &Client, chat: &str, id: &str) {
    let r = c
        .send(
            c.req(
                reqwest::Method::PUT,
                &format!("/api/im/chats/wc/{chat}/binding"),
            )
            .json(&json!({"instance_id": id, "label": "企业微信"})),
        )
        .await;
    assert_eq!(r.status, reqwest::StatusCode::OK, "{}", r.text);
}

async fn wait_text(c: &Client, id: &str, needle: &str) -> String {
    let mut t = String::new();
    for _ in 0..300 {
        t = c.timeline_text(id).await;
        if t.contains(needle) {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("会话记录里没有“{needle}”：{t}");
}

async fn wait_state(h: &Harness, want: &str) {
    for _ in 0..300 {
        if h.state.ctl.im.status("wc").is_some_and(|s| s.state == want) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("入口状态是 {:?}，不是 {want}", h.state.ctl.im.status("wc"));
}

fn single(msgid: &str, user: &str, msgtype: &str, extra: Value) -> Value {
    let mut b = json!({"msgid": msgid, "aibotid": BOT_ID, "chattype": "single",
                       "from": {"userid": user}, "msgtype": msgtype});
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

#[tokio::test]
async fn subscribes_receives_and_decrypts_attachments() {
    let (h, wc, c) = setup(SECRET).await;
    wc.wait_conns(1).await;
    let sub = wc.frames("aibot_subscribe");
    assert_eq!(sub[0]["body"]["bot_id"], BOT_ID);
    assert!(
        sub[0]["headers"]["req_id"]
            .as_str()
            .unwrap()
            .starts_with("aibot_subscribe_")
    );
    wait_state(&h, "connected").await;
    let pings = wc.wait_frames("ping", 2).await;
    assert!(
        pings[0]["headers"]["req_id"]
            .as_str()
            .unwrap()
            .starts_with("ping_")
    );

    // enter_chat：私聊出现在未绑定列表。
    wc.push(&json!({"cmd": "aibot_event_callback", "headers": {"req_id": "ev-1"},
        "body": {"msgid": "e1", "aibotid": BOT_ID, "chattype": "single", "from": {"userid": "zhang"},
                 "msgtype": "event", "event": {"eventtype": "enter_chat"}}}));
    assert_eq!(wait_chat(&h, "u:zhang").await, "p2p");
    let id = c.create("dev", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    bind(&c, "u:zhang", &id).await;

    {
        let mut m = wc.st.media.lock().unwrap();
        m.insert("img".into(), (None, encrypt_for_test(AESKEY, PNG)));
        m.insert(
            "log".into(),
            (
                Some("build.log".into()),
                encrypt_for_test(AESKEY, "构建失败：超时\n".as_bytes()),
            ),
        );
        m.insert(
            "big".into(),
            (None, encrypt_for_test(AESKEY, &vec![b'x'; 2 * 1024 * 1024])),
        );
        m.insert("wrongkey".into(), (None, encrypt_for_test(OTHER_KEY, PNG)));
    }
    let url = |n: &str| format!("{}/media/{n}", wc.http);
    // 图文混排：文字成为正文，图片解密后写入工作区。
    wc.push(&callback(
        "rid-1",
        single(
            "w1",
            "zhang",
            "mixed",
            json!({"mixed": {"msg_item": [
            {"msgtype": "text", "text": {"content": "看下这个报错"}},
            {"msgtype": "image", "image": {"url": url("img"), "aeskey": AESKEY}}]}}),
        ),
    ));
    let t = wait_text(&c, &id, "看下这个报错").await;
    assert!(t.contains("image/png"), "{t}");
    // 文件名取下载响应头。
    let file = callback(
        "rid-2",
        single(
            "w2",
            "zhang",
            "file",
            json!({"file": {"url": url("log"), "aeskey": AESKEY}}),
        ),
    );
    wc.push(&file);
    wc.push(&file);
    let t = wait_text(&c, &id, "build.log").await;
    assert!(t.contains("文件, text/plain"), "{t}");
    // 超过上限、密钥不对、地址过期：各写一行说明。
    wc.push(&callback(
        "rid-3",
        single(
            "w3",
            "zhang",
            "video",
            json!({"video": {"url": url("big"), "aeskey": AESKEY}}),
        ),
    ));
    wait_text(&c, &id, "超过单个附件上限 1.0 MB，视频").await;
    wc.push(&callback(
        "rid-4",
        single(
            "w4",
            "zhang",
            "image",
            json!({"image": {"url": url("wrongkey"), "aeskey": AESKEY}}),
        ),
    ));
    wait_text(&c, &id, "下载失败，图片").await;
    wc.push(&callback(
        "rid-5",
        single(
            "w5",
            "zhang",
            "image",
            json!({"image": {"url": url("gone"), "aeskey": AESKEY}}),
        ),
    ));
    wait_text(&c, &id, "下载地址已过期，图片").await;
    let n: i64 = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE instance_id=?1 AND external_id='w2'",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1, "同一 msgid 只记一次");
    // 下载地址不进数据库。
    let leaked: i64 = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM im_pending WHERE payload LIKE '%/media/%')
                  + (SELECT COUNT(*) FROM timeline WHERE payload LIKE '%/media/%')",
            (),
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(leaked, 0);

    // 语音转写和引用摘要。
    wc.push(&callback(
        "rid-6",
        single(
            "w6",
            "zhang",
            "voice",
            json!({"voice": {"content": "明天再说"},
            "quote": {"msgtype": "text", "text": {"content": "要不要现在修"}}}),
        ),
    ));
    let t = wait_text(&c, &id, "[语音转写] 明天再说").await;
    assert!(t.contains("要不要现在修"), "{t}");

    // 群消息：先出现在未绑定列表，绑定后去掉开头的 @名字。
    let group = |msgid: &str, rid: &str, text: &str| {
        callback(
            rid,
            json!({"msgid": msgid, "aibotid": BOT_ID, "chatid": "wrc1", "chattype": "group",
            "from": {"userid": "li"}, "msgtype": "text", "text": {"content": text}}),
        )
    };
    wc.push(&group("g1", "rid-g1", "@agent-os 早"));
    assert_eq!(wait_chat(&h, "g:wrc1").await, "group");
    let gid = c.create("ops", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    bind(&c, "g:wrc1", &gid).await;
    wc.push(&group("g2", "rid-g2", "@agent-os 帮忙看看构建"));
    let t = wait_text(&c, &gid, "帮忙看看构建").await;
    assert!(!t.contains("@agent-os"), "{t}");

    // 服务端关闭后重新订阅。
    wc.close();
    wc.wait_conns(2).await;
    assert_eq!(wc.frames("aibot_subscribe").len(), 2);
}

async fn letter(
    h: &Harness,
    c: &Client,
    wc: &MockWecom,
    id: &str,
    msgid: &str,
    rid: &str,
    body: &str,
) -> String {
    wc.push(&callback(
        rid,
        single(msgid, "zhang", "text", json!({"text": {"content": body}})),
    ));
    wait_text(c, id, body).await;
    let seq: i64 = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT seq FROM events WHERE instance_id=?1 AND external_id=?2",
            agent_os::db::params![id, msgid],
            |r| r.get(0),
        )
        .unwrap();
    format!("m{seq}")
}

fn status(h: &Harness, out: &str) -> String {
    let id: i64 = out[1..].parse().unwrap();
    h.state
        .store
        .conn()
        .query_row("SELECT status FROM outbox WHERE id=?1", [id], |r| r.get(0))
        .unwrap()
}

async fn wait_status(h: &Harness, out: &str, want: &str) {
    for _ in 0..400 {
        if status(h, out) == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{out} 的状态是 {}，不是 {want}", status(h, out));
}

/// 把来信的收到时间改到 25 小时前，模拟回复窗口已过。
fn age_letter(h: &Harness, id: &str, msgid: &str) {
    let rows: Vec<(i64, String)> = {
        let conn = h.state.store.conn();
        let st = conn
            .prepare("SELECT seq, payload FROM timeline WHERE instance_id=?1 AND type='message.in'")
            .unwrap();
        st.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    for (seq, p) in rows {
        let mut v: Value = serde_json::from_str(&p).unwrap();
        if v["im"]["platform_msg_id"] == msgid {
            let old = chrono::Utc::now() - chrono::Duration::hours(25);
            v["im"]["received_at"] =
                json!(old.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            h.state
                .store
                .conn()
                .execute(
                    "UPDATE timeline SET payload=?2 WHERE seq=?1",
                    agent_os::db::params![seq, v.to_string()],
                )
                .unwrap();
            return;
        }
    }
    panic!("没有找到来信 {msgid}");
}

#[tokio::test]
async fn replies_streams_and_sends_directly() {
    let (h, wc, c) = setup(SECRET).await;
    wc.wait_conns(1).await;
    let id = c.create("dev", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    wc.push(
        &json!({"cmd": "aibot_event_callback", "headers": {"req_id": "ev-1"},
        "body": {"msgid": "e1", "chattype": "single", "from": {"userid": "zhang"},
                 "msgtype": "event", "event": {"eventtype": "enter_chat"}}}),
    );
    wait_chat(&h, "u:zhang").await;
    bind(&c, "u:zhang", &id).await;
    let st = &h.state.store;

    // 回复原消息：带原回调的 req_id，正文为 Markdown。
    let m = letter(&h, &c, &wc, &id, "t1", "rid-1", "查一下构建").await;
    let (r1, _) = st.record_outbound(&id, "reply", &m, "构建超时了").unwrap();
    wait_status(&h, &r1, "delivered").await;
    let f = wc.frames("aibot_respond_msg");
    assert_eq!(f[0]["headers"]["req_id"], "rid-1");
    assert_eq!(f[0]["body"]["msgtype"], "markdown");
    assert_eq!(f[0]["body"]["markdown"]["content"], "构建超时了");

    // 流式进度：同一 stream.id 刷新，最终回复收尾。
    let m2 = letter(&h, &c, &wc, &id, "t2", "rid-2", "再查一次").await;
    let (p1, _) = st.record_outbound(&id, "progress", &m2, "开始查").unwrap();
    wait_status(&h, &p1, "delivered").await;
    tokio::time::sleep(Duration::from_millis(350)).await;
    let (p2, _) = st
        .record_outbound(&id, "progress", &m2, "开始查\n还在查")
        .unwrap();
    wait_status(&h, &p2, "delivered").await;
    let (r2, _) = st
        .record_outbound(&id, "reply", &m2, "查完了：是网络超时")
        .unwrap();
    wait_status(&h, &r2, "delivered").await;
    let streams: Vec<Value> = wc
        .frames("aibot_respond_msg")
        .into_iter()
        .filter(|f| f["headers"]["req_id"] == "rid-2")
        .collect();
    assert_eq!(streams.len(), 3, "{streams:?}");
    let sid = format!("ao{}", &p1[1..]);
    for (i, f) in streams.iter().enumerate() {
        assert_eq!(f["body"]["msgtype"], "stream");
        assert_eq!(f["body"]["stream"]["id"], sid);
        assert_eq!(f["body"]["stream"]["finish"], i == 2);
    }
    assert_eq!(
        streams[2]["body"]["stream"]["content"],
        "查完了：是网络超时"
    );

    // 超过 24 小时：直接发到会话，正文前带原消息开头。
    let m3 = letter(&h, &c, &wc, &id, "t3", "rid-3", "昨天的问题").await;
    age_letter(&h, &id, "t3");
    let (r3, _) = st.record_outbound(&id, "reply", &m3, "已经修好").unwrap();
    wait_status(&h, &r3, "delivered").await;
    let s = wc.frames("aibot_send_msg");
    assert_eq!(s.len(), 1);
    assert_eq!(s[0]["body"]["chatid"], "zhang");
    assert_eq!(s[0]["body"]["chat_type"], 1);
    let content = s[0]["body"]["markdown"]["content"].as_str().unwrap();
    assert!(content.starts_with("回复：昨天的问题"), "{content}");
    assert!(
        s[0]["headers"]["req_id"]
            .as_str()
            .unwrap()
            .starts_with("aibot_send_msg_")
    );

    // 回复原消息被拒：改为直接发送一次。
    let m4 = letter(&h, &c, &wc, &id, "t4", "rid-4", "再问一个").await;
    wc.st.script.lock().unwrap().push_back(600039);
    let (r4, _) = st.record_outbound(&id, "reply", &m4, "回答").unwrap();
    wait_status(&h, &r4, "delivered").await;
    assert_eq!(wc.frames("aibot_send_msg").len(), 2);

    // 平台限流：等待后重试。
    wc.st.script.lock().unwrap().push_back(45009);
    let before = wc.frames("aibot_respond_msg").len();
    let (r5, _) = st.record_outbound(&id, "reply", &m4, "限流后").unwrap();
    wait_status(&h, &r5, "delivered").await;
    assert_eq!(wc.frames("aibot_respond_msg").len(), before + 2);
}

#[tokio::test]
async fn replay_keeps_original_instance_after_chat_rebind() {
    let (h, wc, c) = setup(SECRET).await;
    wc.wait_conns(1).await;
    let a = c.create("old", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let b = c.create("new", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    wc.push(&callback(
        "discovery",
        single(
            "discovery",
            "zhang",
            "text",
            json!({"text": {"content": "发现会话"}}),
        ),
    ));
    wait_chat(&h, "u:zhang").await;
    bind(&c, "u:zhang", &a).await;
    letter(&h, &c, &wc, &a, "same", "first", "首次来信").await;

    let r = c.delete("/api/im/chats/wc/u:zhang/binding", None).await;
    assert!(r.status.is_success(), "{}", r.text);
    bind(&c, "u:zhang", &b).await;
    wc.push(&callback(
        "retry-token",
        single(
            "same",
            "zhang",
            "text",
            json!({"text": {"content": "首次来信"}}),
        ),
    ));
    letter(
        &h,
        &c,
        &wc,
        &b,
        "genuinely-new",
        "new-token",
        "换绑之后的来信",
    )
    .await;

    // 同一 WebSocket 的回调按顺序受理；新来信已经过落盘和发布。
    let conn = h.state.store.conn();
    let owner: String = conn
        .query_row(
            "SELECT e.instance_id FROM im_inbound_receipts r JOIN events e ON e.seq=r.event_seq
         WHERE r.entry='wc' AND r.platform_msg_id='same'",
            (),
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(owner, a);
    let total: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE source='wc' AND external_id='same'",
            (),
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(total, 1);
}

#[tokio::test]
async fn accepted_without_ack_is_not_resent_after_entry_restart() {
    let (h, wc, c) = setup(SECRET).await;
    wc.wait_conns(1).await;
    let id = c.create("dev", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    wc.push(&callback(
        "discovery",
        single(
            "discovery",
            "zhang",
            "text",
            json!({"text": {"content": "发现会话"}}),
        ),
    ));
    wait_chat(&h, "u:zhang").await;
    bind(&c, "u:zhang", &id).await;
    let m = letter(&h, &c, &wc, &id, "lost", "lost-token", "查询状态").await;
    wc.st.lose_next_send_ack.store(true, Ordering::SeqCst);
    let (reply, _) = h
        .state
        .store
        .record_outbound(&id, "reply", &m, "状态已确认")
        .unwrap();
    wc.wait_frames("aibot_respond_msg", 1).await;
    assert_eq!(status(&h, &reply), "queued");
    let reply_id: i64 = reply[1..].parse().unwrap();
    let attempt: String = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT attempt_mode FROM im_deliveries WHERE outbox_id=?1",
            [reply_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(attempt, "reply");

    // 停止入口会取消等待中的发送任务；保持同一持久化状态，启动新的投递任务。
    for (enabled, state) in [(false, "stopped"), (true, "connected")] {
        let r = c
            .send(
                c.req(reqwest::Method::PUT, "/api/im/entries/wc")
                    .json(&json!({"enabled": enabled})),
            )
            .await;
        assert!(r.status.is_success(), "{}", r.text);
        wait_state(&h, state).await;
    }
    wait_status(&h, &reply, "unknown").await;

    // 另一个从未尝试的任务仍可发送；第一条始终只有一帧。
    let m2 = letter(&h, &c, &wc, &id, "fresh", "fresh-token", "再查询一次").await;
    let (fresh, _) = h
        .state
        .store
        .record_outbound(&id, "reply", &m2, "新的结果")
        .unwrap();
    wait_status(&h, &fresh, "delivered").await;
    let frames = wc.frames("aibot_respond_msg");
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(frames[0]["headers"]["req_id"], "lost-token");
    assert_eq!(frames[1]["headers"]["req_id"], "fresh-token");
}

#[tokio::test]
async fn replaced_connection_stops() {
    let (h, wc, _c) = setup(SECRET).await;
    wc.wait_conns(1).await;
    wait_state(&h, "connected").await;
    wc.push(
        &json!({"cmd": "aibot_event_callback", "headers": {"req_id": "ev-9"},
        "body": {"msgid": "e9", "create_time": 1700000000, "aibotid": BOT_ID, "msgtype": "event",
                 "event": {"eventtype": "disconnected_event"}}}),
    );
    wait_state(&h, "replaced").await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(wc.st.conns.load(Ordering::SeqCst), 1, "被替换后不再重连");
    assert_eq!(wc.frames("aibot_subscribe").len(), 1);
}

#[tokio::test]
async fn wrong_secret_stops_without_reconnecting() {
    let (h, wc, _c) = setup("wrong-secret").await;
    wait_state(&h, "error").await;
    let s = h.state.ctl.im.status("wc").unwrap();
    assert!(s.last_error.unwrap_or_default().contains("凭据被拒绝"));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(wc.frames("aibot_subscribe").len(), 1);
    assert_eq!(wc.st.conns.load(Ordering::SeqCst), 0);
}

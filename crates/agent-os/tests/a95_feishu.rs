//! A95：飞书适配器对本地模拟的开放平台：长连接帧、分包、心跳、确认、重连、收信映射、
//! 资源下载、发信和错误分类（22，im-entry.md“飞书适配器”）。不连真实飞书。

mod common;
#[path = "common/feishu_mock.rs"]
mod feishu_mock;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use agent_os::im::feishu::FeishuFactory;
use common::*;
use feishu_mock::*;
use serde_json::{Value, json};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDRsynthetic";

async fn setup(secret: &str) -> (Harness, MockFeishu, Client) {
    let h = Harness::start().await;
    h.state
        .ctl
        .im
        .set_progress_every(Duration::from_millis(300));
    let fs = MockFeishu::start().await;
    h.state.ctl.im.register(
        "feishu",
        Arc::new(FeishuFactory {
            base: fs.base.clone(),
        }),
    );
    agent_os::im::Gateway::spawn(h.state.ctl.clone());
    let c = h.admin().await;
    let r = c
        .post(
            "/api/im/entries",
            json!({"name": "fs", "adapter": "feishu", "public_id": APP_ID, "secret": secret,
                   "max_attachment_bytes": 1024 * 1024}),
        )
        .await;
    assert_eq!(r.status, reqwest::StatusCode::OK, "{}", r.text);
    (h, fs, c)
}

async fn wait_chat(h: &Harness, chat: &str) -> String {
    for _ in 0..300 {
        let kind: Option<String> = h
            .state
            .store
            .conn()
            .query_row(
                "SELECT kind FROM im_chats WHERE entry='fs' AND chat_key=?1",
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
                &format!("/api/im/chats/fs/{chat}/binding"),
            )
            .json(&json!({"instance_id": id, "label": "飞书私聊"})),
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

fn ack_of<'a>(
    frames: &'a [agent_os::im::feishu::frame::Frame],
    msg_id: &str,
) -> Vec<&'a agent_os::im::feishu::frame::Frame> {
    frames
        .iter()
        .filter(|f| f.method == 1 && f.header("message_id") == Some(msg_id))
        .collect()
}

#[tokio::test]
async fn long_connection_receives_acks_and_reconnects() {
    let (h, fs, c) = setup(SECRET).await;
    fs.wait_conns(1).await;
    // 取地址请求带凭据和 locale 头；令牌按 app_id 取。
    let ep = fs.reqs("/callback/ws/endpoint");
    assert_eq!(ep[0].body["AppID"], APP_ID);
    assert_eq!(ep[0].headers.get("locale").unwrap(), "zh");
    let tok = fs.reqs("/open-apis/auth/v3/tenant_access_token/internal");
    assert_eq!(tok[0].body["app_id"], APP_ID);
    for _ in 0..100 {
        if h.state
            .ctl
            .im
            .status("fs")
            .is_some_and(|s| s.state == "connected")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(h.state.ctl.im.status("fs").unwrap().state, "connected");

    // 心跳：按服务端下发的 1 秒间隔发 ping，service 取地址里的 service_id。
    let ping = fs
        .wait_frame(|f| f.method == 0 && f.header("type") == Some("ping"))
        .await;
    assert_eq!(ping.service, SERVICE);

    // 机器人进群：出现未绑定的群会话，确认帧保留原帧并带 biz_rt。
    fs.push(&event_frame(
        "fm-1",
        &json!({"schema": "2.0", "header": {"event_type": "im.chat.member.bot.added_v1"},
                "event": {"chat_id": "oc_group", "name": "研发群"}}),
    ));
    assert_eq!(wait_chat(&h, "oc_group").await, "group");
    let ack = fs
        .wait_frame(|f| f.method == 1 && f.header("message_id") == Some("fm-1"))
        .await;
    assert_eq!(ack.payload, b"{\"code\":200}");
    assert!(ack.header("biz_rt").is_some());
    assert_eq!((ack.seq_id, ack.log_id, ack.service), (7, 9, SERVICE));
    assert_eq!(ack.log_id_new, "log-new");
    assert_eq!(ack.header("trace_id"), Some("t-1"));

    // 私聊消息分两包到达：拼齐后才处理，会话先以未绑定出现。
    let ev = message_event("om_1", "oc_p2p", "p2p", "text", json!({"text": "你好"}));
    let body = ev.to_string().into_bytes();
    let (a, b) = body.split_at(body.len() / 2);
    fs.push(&data_frame("fm-2", "event", 2, 1, b));
    fs.push(&data_frame("fm-2", "event", 2, 0, a));
    assert_eq!(wait_chat(&h, "oc_p2p").await, "p2p");
    fs.wait_frame(|f| {
        f.method == 1 && f.header("message_id") == Some("fm-2") && f.payload == b"{\"code\":200}"
    })
    .await;

    // 绑定后的富文本带图片和文件：附件下载写入工作区，来信只有附件行。
    let id = c.create("dev", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    bind(&c, "oc_p2p", &id).await;
    {
        let mut f = fs.st.files.lock().unwrap();
        f.insert("img_v3_1".into(), PNG.to_vec());
        f.insert("file_v3_2".into(), "构建失败：超时\n".as_bytes().to_vec());
        f.insert("file_v3_big".into(), vec![b'x'; 2 * 1024 * 1024]);
    }
    let post = message_event(
        "om_2",
        "oc_p2p",
        "p2p",
        "post",
        json!({"title": "", "content": [[{"tag": "text", "text": "看看这张图 "},
                                          {"tag": "img", "image_key": "img_v3_1"}]]}),
    );
    fs.push(&event_frame("fm-3", &post));
    let t = wait_text(&c, &id, "看看这张图").await;
    assert!(t.contains("[附件 1:"), "{t}");
    let file = message_event(
        "om_3",
        "oc_p2p",
        "p2p",
        "file",
        json!({"file_key": "file_v3_2", "file_name": "build.log"}),
    );
    fs.push(&event_frame("fm-4", &file));
    // 重推同一消息：只记一次。
    fs.push(&event_frame("fm-4b", &file));
    let big = message_event(
        "om_4",
        "oc_p2p",
        "p2p",
        "media",
        json!({"file_key": "file_v3_big", "file_name": "录屏.mp4", "image_key": "img_x"}),
    );
    fs.push(&event_frame("fm-5", &big));
    let t = wait_text(&c, &id, "超过单个附件上限 1.0 MB，视频").await;
    assert!(t.contains("/workspace/inbox/"), "{t}");
    let t = wait_text(&c, &id, "build.log").await;
    assert!(t.contains("文件, text/plain"), "{t}");
    let n: i64 = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE instance_id=?1 AND external_id='om_3'",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
    let dl = fs.reqs("/open-apis/im/v1/messages/om_2/resources/");
    assert_eq!(
        dl[0].path,
        "/open-apis/im/v1/messages/om_2/resources/img_v3_1?type=image"
    );
    let dl = fs.reqs("/open-apis/im/v1/messages/om_3/resources/");
    assert!(dl[0].path.ends_with("?type=file"));
    {
        let frames = fs.st.frames.lock().unwrap();
        assert!(
            ack_of(&frames, "fm-4b")
                .iter()
                .all(|f| f.payload == b"{\"code\":200}")
        );
    }

    // 卡片帧回 200 不处理；无法解析的事件也回 200。
    fs.push(&data_frame("fm-6", "card", 1, 0, b"{}"));
    fs.wait_frame(|f| f.header("message_id") == Some("fm-6"))
        .await;
    fs.push(&data_frame("fm-7", "event", 1, 0, b"not json"));
    let a = fs
        .wait_frame(|f| f.header("message_id") == Some("fm-7"))
        .await;
    assert_eq!(a.payload, b"{\"code\":200}");

    // pong 带新参数时按新心跳间隔；服务端关闭后重新取地址重连。
    *fs.st.pong_config.lock().unwrap() = Some(json!({"PingInterval": 2}));
    fs.close();
    fs.wait_conns(2).await;
    assert!(fs.st.endpoint_calls.load(Ordering::SeqCst) >= 2);
    // 连接断开期间到达的消息由平台重推，重连后照常处理。
    let late = message_event(
        "om_5",
        "oc_p2p",
        "p2p",
        "text",
        json!({"text": "重连后的消息"}),
    );
    fs.push(&event_frame("fm-8", &late));
    wait_text(&c, &id, "重连后的消息").await;
}

async fn letter(
    h: &Harness,
    c: &Client,
    fs: &MockFeishu,
    id: &str,
    msg_id: &str,
    body: &str,
) -> String {
    let ev = message_event(msg_id, "oc_p2p", "p2p", "text", json!({"text": body}));
    fs.push(&event_frame(&format!("f-{msg_id}"), &ev));
    wait_text(c, id, body).await;
    let seq: i64 = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT seq FROM events WHERE instance_id=?1 AND external_id=?2",
            agent_os::db::params![id, msg_id],
            |r| r.get(0),
        )
        .unwrap();
    format!("m{seq}")
}

fn status(h: &Harness, out: &str) -> (String, Option<String>) {
    let id: i64 = out[1..].parse().unwrap();
    let st: String = h
        .state
        .store
        .conn()
        .query_row("SELECT status FROM outbox WHERE id=?1", [id], |r| r.get(0))
        .unwrap();
    let code: Option<String> = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT error_code FROM im_deliveries WHERE outbox_id=?1",
            [id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    (st, code)
}

async fn wait_status(h: &Harness, out: &str, want: &str) {
    for _ in 0..400 {
        if status(h, out).0 == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{out} 的状态是 {:?}，不是 {want}", status(h, out));
}

fn md(req: &feishu_mock::Req) -> String {
    let c: Value = serde_json::from_str(req.body["content"].as_str().unwrap()).unwrap();
    c["zh_cn"]["content"][0][0]["text"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn sends_replies_edits_and_classifies_errors() {
    let (h, fs, c) = setup(SECRET).await;
    fs.wait_conns(1).await;
    let id = c.create("dev", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    fs.push(&event_frame(
        "fm-0",
        &message_event("om_0", "oc_p2p", "p2p", "text", json!({"text": "hi"})),
    ));
    wait_chat(&h, "oc_p2p").await;
    bind(&c, "oc_p2p", &id).await;
    let m = letter(&h, &c, &fs, &id, "om_1", "查一下构建").await;
    let st = &h.state.store;

    // 回复原消息：富文本 md 段落，uuid 为请求键。
    let (r1, _) = st.record_outbound(&id, "reply", &m, "构建超时了").unwrap();
    wait_status(&h, &r1, "delivered").await;
    let sent = fs.reqs("/open-apis/im/v1/messages/om_1/reply");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, "POST");
    assert_eq!(sent[0].body["msg_type"], "post");
    assert_eq!(md(&sent[0]), "构建超时了");
    assert_eq!(sent[0].body["uuid"], format!("ao-fs-{}", &r1[1..]));
    assert!(
        sent[0]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("Bearer t-")
    );

    // 进度：首条回复原消息，之后编辑同一条。
    let (p1, _) = st.record_outbound(&id, "progress", &m, "开始查").unwrap();
    wait_status(&h, &p1, "delivered").await;
    tokio::time::sleep(Duration::from_millis(350)).await;
    let (p2, _) = st.record_outbound(&id, "progress", &m, "还在查").unwrap();
    wait_status(&h, &p2, "delivered").await;
    let edits: Vec<_> = fs
        .reqs("/open-apis/im/v1/messages/om_sent_")
        .into_iter()
        .filter(|r| r.method == "PUT")
        .collect();
    assert_eq!(edits.len(), 1, "{edits:?}");
    assert_eq!(edits[0].path, "/open-apis/im/v1/messages/om_sent_2");
    assert_eq!(md(&edits[0]), "还在查");
    assert!(edits[0].body.get("uuid").is_none());

    // 编辑次数用尽：之后的进度记失败，不再发送。
    fs.script(400, &[], json!({"code": 230072, "msg": "edit limit"}));
    tokio::time::sleep(Duration::from_millis(350)).await;
    let (p3, _) = st.record_outbound(&id, "progress", &m, "第三次").unwrap();
    wait_status(&h, &p3, "failed").await;
    assert_eq!(status(&h, &p3).1.as_deref(), Some("update_exhausted"));

    // 限流：按 x-ogw-ratelimit-reset 等待后重试成功。
    fs.script(
        429,
        &[("x-ogw-ratelimit-reset", "1")],
        json!({"code": 99991400, "msg": "rate"}),
    );
    let before = fs.reqs("/open-apis/im/v1/messages/om_1/reply").len();
    let (r2, _) = st.record_outbound(&id, "reply", &m, "限流后").unwrap();
    wait_status(&h, &r2, "delivered").await;
    let replies = fs.reqs("/open-apis/im/v1/messages/om_1/reply");
    assert_eq!(replies.len(), before + 2);

    // 令牌失效：刷新令牌后重试一次。
    let tokens = fs.st.token_calls.load(Ordering::SeqCst);
    fs.script(400, &[], json!({"code": 99991663, "msg": "token invalid"}));
    let (r3, _) = st.record_outbound(&id, "reply", &m, "换令牌").unwrap();
    wait_status(&h, &r3, "delivered").await;
    assert_eq!(fs.st.token_calls.load(Ordering::SeqCst), tokens + 1);

    // 平台 5xx：结果不明，带同一 uuid 重发。
    fs.script(502, &[], json!({"code": 1, "msg": "bad gateway"}));
    let (r4, _) = st.record_outbound(&id, "reply", &m, "五百").unwrap();
    wait_status(&h, &r4, "delivered").await;
    let replies = fs.reqs("/open-apis/im/v1/messages/om_1/reply");
    let tail: Vec<_> = replies.iter().rev().take(2).collect();
    assert_eq!(tail[0].body["uuid"], tail[1].body["uuid"]);
    assert_eq!(tail[0].body["uuid"], format!("ao-fs-{}", &r4[1..]));

    // 明确失败：机器人不在群里。
    fs.script(400, &[], json!({"code": 230002, "msg": "bot not in chat"}));
    let (r5, _) = st.record_outbound(&id, "reply", &m, "发不出去").unwrap();
    wait_status(&h, &r5, "failed").await;
    assert_eq!(status(&h, &r5).1.as_deref(), Some("230002"));

    // 超过 30 KB 的回复改发纯文本。
    let long = "长".repeat(12_000);
    let (r6, _) = st.record_outbound(&id, "reply", &m, &long).unwrap();
    wait_status(&h, &r6, "delivered").await;
    let last = fs
        .reqs("/open-apis/im/v1/messages/om_1/reply")
        .pop()
        .unwrap();
    assert_eq!(last.body["msg_type"], "text");
    let c: Value = serde_json::from_str(last.body["content"].as_str().unwrap()).unwrap();
    assert_eq!(c["text"].as_str().unwrap(), long);
}

#[tokio::test]
async fn wrong_secret_stops_without_reconnecting() {
    let (h, fs, _c) = setup("wrong-secret").await;
    for _ in 0..200 {
        if h.state
            .ctl
            .im
            .status("fs")
            .is_some_and(|s| s.state == "error")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let s = h.state.ctl.im.status("fs").unwrap();
    assert_eq!(s.state, "error", "{s:?}");
    assert!(s.last_error.unwrap_or_default().contains("凭据被拒绝"));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let calls =
        fs.st.endpoint_calls.load(Ordering::SeqCst) + fs.st.token_calls.load(Ordering::SeqCst);
    assert_eq!(calls, 1, "凭据被拒后不再重连");
    assert_eq!(fs.st.conns.load(Ordering::SeqCst), 0);
}

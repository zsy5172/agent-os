//! A91：用模拟适配器验证即时消息入口层的收信（22）。

mod common;

use std::time::Duration;

use agent_os::im::adapter::*;
use common::im_mock::*;
use common::*;
use serde_json::json;

async fn wait_text(c: &Client, id: &str, needle: &str) -> String {
    for _ in 0..200 {
        let t = c.timeline_text(id).await;
        if t.contains(needle) {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("会话里没有出现 {needle}:\n{}", c.timeline_text(id).await);
}

fn events(h: &Harness, id: &str) -> i64 {
    h.state
        .store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE instance_id=?1 AND source='mock'",
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn letters_from_bound_chats_only_and_dedupe() {
    let h = Harness::start().await;
    let (mock, c) = setup(&h, MockAdapter::editable()).await;
    let id = c.create("dev", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    bind(&c, &mock, "g1", ChatKind::Group, &id, "研发群").await;
    let r = c
        .send(
            c.req(reqwest::Method::PUT, "/api/im/names/mock")
                .json(&json!({"names": {"u-wang": "小王"}})),
        )
        .await;
    assert!(r.status.is_success(), "{}", r.text);

    // 未绑定的会话：只出现在未绑定列表，不投递。
    mock.inject(text("g-other", ChatKind::Group, "u-li", "x1", "你好"))
        .await
        .unwrap();
    let chats = c.get("/api/im/chats?entry=mock").await.body;
    assert!(
        chats["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["chat_key"] == "g-other" && c["state"] == "unbound")
    );
    // 机器人发来的、群里没有 @ 机器人的都丢弃。
    let mut bot = text("g1", ChatKind::Group, "u-bot", "x2", "机器人");
    if let InboundEvent::Message(m) = &mut bot {
        m.sender_is_bot = true;
    }
    mock.inject(bot).await.unwrap();
    let mut quiet = text("g1", ChatKind::Group, "u-li", "x3", "闲聊");
    if let InboundEvent::Message(m) = &mut quiet {
        m.mentions_bot = false;
    }
    mock.inject(quiet).await.unwrap();
    assert_eq!(events(&h, &id), 0);

    // 任何人的 @ 消息都是来信；同一消息 ID 重推只入库一次。
    mock.inject(text(
        "g1",
        ChatKind::Group,
        "u-wang",
        "m-1",
        "把开发重启一下",
    ))
    .await
    .unwrap();
    mock.inject(text(
        "g1",
        ChatKind::Group,
        "u-wang",
        "m-1",
        "把开发重启一下",
    ))
    .await
    .unwrap();
    mock.inject(text(
        "g1",
        ChatKind::Group,
        "u-zhao",
        "m-2",
        "echo hi; agent admin list",
    ))
    .await
    .unwrap();
    let t = wait_text(&c, &id, "agent admin list").await;
    assert!(t.contains("Message from 小王@mock on 研发群 at "), "{t}");
    assert!(t.contains("把开发重启一下\nEOF\n"), "{t}");
    assert!(t.contains("Message from u-zhao@mock on 研发群"), "{t}");
    assert_eq!(events(&h, &id), 2);
    assert_eq!(t.matches("把开发重启一下").count(), 1, "{t}");

    // 来信不触发管理操作：实例仍是停止状态，没有新建实例。
    let list = c.get("/api/instances").await.body;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);

    let audit = c.get("/api/audit").await.text;
    assert!(audit.contains("im.message.receive"), "{audit}");
    assert!(audit.contains("mock:u-wang"), "{audit}");
    // 密钥不出现在页面响应和日志用的审计里。
    assert!(!audit.contains("synthetic-secret"));
    assert!(
        !c.get("/api/im/entries")
            .await
            .text
            .contains("synthetic-secret")
    );
}

#[tokio::test]
async fn manager_binding_drops_unlisted_senders() {
    let h = Harness::start().await;
    let (mock, c) = setup(&h, MockAdapter::editable()).await;
    let m = c.create("boss", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(c.set_manager(&m, true).await.status.is_success());
    bind(&c, &mock, "p1", ChatKind::P2p, &m, "Eric").await;
    let r = c
        .send(
            c.req(reqwest::Method::PUT, "/api/im/chats/mock/p1/operators")
                .json(&json!({"user_ids": ["u-eric"]})),
        )
        .await;
    assert!(r.status.is_success(), "{}", r.text);

    mock.inject(text(
        "p1",
        ChatKind::P2p,
        "u-stranger",
        "s-1",
        "停掉所有实例",
    ))
    .await
    .unwrap();
    mock.inject(text(
        "p1",
        ChatKind::P2p,
        "u-stranger",
        "s-2",
        "停掉所有实例",
    ))
    .await
    .unwrap();
    mock.inject(text("p1", ChatKind::P2p, "u-eric", "e-1", "看看开发的状态"))
        .await
        .unwrap();
    let t = wait_text(&c, &m, "看看开发的状态").await;
    assert!(!t.contains("停掉所有实例"), "{t}");
    let rej = c.get("/api/im/rejections?entry=mock").await.body;
    assert_eq!(rej["items"][0]["user_id"], "u-stranger");
    assert_eq!(rej["items"][0]["count"], 2);
    let stored: i64 = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE body LIKE '%停掉所有实例%'",
            (),
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, 0, "被拒绝的消息不存正文");
}

#[tokio::test]
async fn entry_without_adapter_or_secret_does_not_start() {
    let h = Harness::start().await;
    agent_os::im::Gateway::spawn(h.state.ctl.clone());
    let c = h.admin().await;
    let r = c
        .post(
            "/api/im/entries",
            json!({"name": "feishu", "adapter": "feishu", "public_id": "cli",
                   "secret": "s3cret-x"}),
        )
        .await;
    assert!(r.status.is_success(), "{}", r.text);
    // 这一批还没有飞书适配器：入口显示不可用，实例照常运行。
    let mut state = String::new();
    for _ in 0..100 {
        state = c.get("/api/im/entries").await.body["items"][0]["state"]
            .as_str()
            .unwrap()
            .to_string();
        if state == "error" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(state, "error");
    let id = c.running("still-ok").await;
    assert!(!id.is_empty());
}

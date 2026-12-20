//! A93：按适配器能力发送回复、进度和提问（22）。

mod common;

use std::time::Duration;

use agent_os::im::adapter::*;
use common::im_mock::*;
use common::*;
use serde_json::json;

async fn letter(
    h: &Harness,
    c: &Client,
    mock: &MockAdapter,
    id: &str,
    msg_id: &str,
    body: &str,
) -> String {
    mock.inject(text("c1", ChatKind::P2p, "u-1", msg_id, body))
        .await
        .unwrap();
    for _ in 0..200 {
        let seq: Option<i64> = h
            .state
            .store
            .conn()
            .query_row(
                "SELECT seq FROM events WHERE instance_id=?1 AND external_id=?2",
                agent_os::db::params![id, msg_id],
                |r| r.get(0),
            )
            .ok();
        if let Some(s) = seq {
            let m = format!("m{s}");
            if c.timeline_text(id).await.contains(&format!("[id={m}]")) {
                return m;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = c;
    panic!("来信没有发布");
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
    for _ in 0..250 {
        if status(h, out) == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{out} 的状态是 {}，不是 {want}", status(h, out));
}

async fn setup_with(caps: Capabilities) -> (Harness, std::sync::Arc<MockAdapter>, Client, String) {
    let h = Harness::start().await;
    h.state
        .ctl
        .im
        .set_progress_every(Duration::from_millis(300));
    let (mock, c) = setup(&h, caps).await;
    let id = c.create("dev", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    bind(&c, &mock, "c1", ChatKind::P2p, &id, "私聊").await;
    (h, mock, c, id)
}

#[tokio::test]
async fn editable_platform_replies_merges_progress_and_retries() {
    let (h, mock, c, id) = setup_with(MockAdapter::editable()).await;
    let m = letter(&h, &c, &mock, &id, "p-1", "查一下构建").await;
    let st = &h.state.store;

    let (p1, _) = st.record_outbound(&id, "progress", &m, "开始查").unwrap();
    wait_status(&h, &p1, "delivered").await;
    let (p2, _) = st.record_outbound(&id, "progress", &m, "还在查 1").unwrap();
    let (p3, _) = st.record_outbound(&id, "progress", &m, "还在查 2").unwrap();
    wait_status(&h, &p3, "delivered").await;
    assert_eq!(status(&h, &p2), "delivered", "被后一条合并");
    let sent = mock.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[0].mode, SendMode::Reply);
    assert_eq!(sent[0].reply_to_msg_id, "p-1");
    assert_eq!(sent[1].mode, SendMode::Update);
    assert_eq!(sent[1].update_target.as_deref(), Some("pm-1"));
    assert_eq!(sent[1].text, "还在查 2");

    let (a, _) = st.record_outbound(&id, "ask", &m, "要修吗").unwrap();
    wait_status(&h, &a, "delivered").await;
    let last = mock.sent().last().cloned().unwrap();
    assert!(last.text.starts_with("提问：要修吗"), "{}", last.text);
    assert_eq!(last.mode, SendMode::Reply);
    assert_eq!(
        last.idem_key.as_deref(),
        Some(&*format!("ao-mock-{}", &a[1..]))
    );

    // 用户引用这条提问作答：信头带出站编号。
    let mut ans = text("c1", ChatKind::P2p, "u-1", "p-2", "先别修");
    if let InboundEvent::Message(mm) = &mut ans {
        mm.quote = Some(Quote::Platform("pm-3".into()));
    }
    mock.inject(ans).await.unwrap();
    let mut t = String::new();
    for _ in 0..100 {
        t = c.timeline_text(&id).await;
        if t.contains("先别修") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(t.contains(&format!("[reply to {a}]\n先别修")), "{t}");

    // 限流后重试；结果不明但在去重有效期内也重试。
    mock.push(Err(AdapterError::RateLimited {
        retry_after: Some(Duration::from_millis(100)),
    }));
    mock.push(Err(AdapterError::Unknown("timeout".into())));
    let (r1, _) = st
        .record_outbound(&id, "reply", &m, "原因是缓存过期")
        .unwrap();
    wait_status(&h, &r1, "delivered").await;
    let tries: Vec<_> = mock
        .sent()
        .into_iter()
        .filter(|s| s.text == "原因是缓存过期")
        .collect();
    assert_eq!(tries.len(), 3);
    assert!(tries.iter().all(|t| t.idem_key == tries[0].idem_key));

    // 明确失败记 failed，不重试。
    mock.push(Err(AdapterError::Permanent {
        code: "230002".into(),
    }));
    let (r2, _) = st.record_outbound(&id, "reply", &m, "第二条").unwrap();
    wait_status(&h, &r2, "failed").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(mock.sent().iter().filter(|s| s.text == "第二条").count(), 1);

    // 超长回复截断并注明。
    let long = "长".repeat(200);
    let (r3, _) = st.record_outbound(&id, "reply", &m, &long).unwrap();
    wait_status(&h, &r3, "delivered").await;
    let last = mock.sent().last().cloned().unwrap();
    assert!(last.text.len() <= 200, "{}", last.text.len());
    assert!(last.text.contains("全文较长，已截断"), "{}", last.text);
}

#[tokio::test]
async fn windowed_platform_sends_directly_after_window() {
    let (h, mock, c, id) = setup_with(MockAdapter::windowed(Duration::from_millis(200))).await;
    let m = letter(&h, &c, &mock, &id, "w-1", "帮我看看日志").await;
    let st = &h.state.store;
    let (p1, _) = st.record_outbound(&id, "progress", &m, "在看").unwrap();
    wait_status(&h, &p1, "delivered").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let (p2, _) = st.record_outbound(&id, "progress", &m, "快好了").unwrap();
    wait_status(&h, &p2, "delivered").await;
    let (r, _) = st
        .record_outbound(&id, "reply", &m, "日志里是超时")
        .unwrap();
    wait_status(&h, &r, "delivered").await;
    let sent = mock.sent();
    assert_eq!(sent[0].mode, SendMode::Reply, "窗口内回复原消息");
    assert!(sent[0].is_progress);
    assert_eq!(sent[1].mode, SendMode::Update, "流式刷新");
    // 最终回复给流式消息收尾。
    assert_eq!(sent[2].mode, SendMode::Update);
    assert!(!sent[2].is_progress);
    assert!(sent.iter().all(|s| s.idem_key.is_none()));

    // 窗口已过、没有进行中的流式消息：直接发到会话，开头注明回复哪条。
    let m2 = letter(&h, &c, &mock, &id, "w-2", "再查一件事").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (r2, _) = st.record_outbound(&id, "reply", &m2, "查完了").unwrap();
    wait_status(&h, &r2, "delivered").await;
    let last = mock.sent().last().cloned().unwrap();
    assert_eq!(last.mode, SendMode::Direct);
    assert!(
        last.text.starts_with("回复：再查一件事\n查完了"),
        "{}",
        last.text
    );

    // 不可去重的发送结果不明时记 unknown，不重发。
    mock.push(Err(AdapterError::Unknown("cut".into())));
    let (r3, _) = st.record_outbound(&id, "reply", &m2, "第三条").unwrap();
    wait_status(&h, &r3, "unknown").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        mock.sent()
            .iter()
            .filter(|s| s.text.contains("第三条"))
            .count(),
        1
    );
}

#[tokio::test]
async fn limited_platform_backlogs_until_next_letter() {
    let (h, mock, c, id) = setup_with(MockAdapter::limited(Duration::from_millis(150))).await;
    let m = letter(&h, &c, &mock, &id, "l-1", "跑个长任务").await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let st = &h.state.store;
    let (r, _) = st.record_outbound(&id, "reply", &m, "任务完成").unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(status(&h, &r), "queued");
    assert!(mock.sent().is_empty());

    let _m2 = letter(&h, &c, &mock, &id, "l-2", "好了吗").await;
    wait_status(&h, &r, "delivered").await;
    let sent = mock.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].mode, SendMode::Reply);
    assert_eq!(sent[0].reply_to_msg_id, "l-2", "按新信回复");
    assert_eq!(sent[0].text, "任务完成");
}

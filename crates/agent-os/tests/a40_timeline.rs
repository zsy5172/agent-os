//! A40：会话视图的终端渲染、分页、大输出与事件流续传。

mod common;

use agent_os::store::Observation;
use common::*;
use reqwest::{Method, StatusCode};
use serde_json::json;

#[tokio::test]
async fn control_characters_are_escaped_in_terminal_text() {
    let h = Harness::with(Opts {
        sim_echo: false,
        ..Opts::default()
    })
    .await;
    let c = h.admin().await;
    let id = c.running("esc").await;
    c.post(
        &format!("/api/instances/{id}/messages"),
        json!({"client_msg_id": "e-1", "body": "red \u{1b}[31mtext\u{1b}[0m and \u{7f}"}),
    )
    .await;
    let tl = c.get(&format!("/api/instances/{id}/timeline")).await.body;
    let text = terminal(&tl);
    assert!(!text.contains('\u{1b}'));
    assert!(text.contains("red ^[[31mtext^[[0m and ^?"), "{text}");
    // 原文仍在结构化字段里。
    let msg = tl["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "message.in")
        .unwrap();
    assert!(msg["body"].as_str().unwrap().contains('\u{1b}'));
}

#[tokio::test]
async fn large_output_is_trimmed_for_display_only() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let id = c.running("big").await;
    let big = format!("HEAD{}TAIL", "x".repeat(200 * 1024));
    let seq = h
        .state
        .store
        .record_observation(
            &id,
            &Observation {
                script_id: "s-big".into(),
                stdout: big.clone(),
                exit: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
    let tl = c
        .get(&format!("/api/instances/{id}/timeline?after={}", seq - 1))
        .await
        .body;
    let item = &tl["items"][0];
    assert_eq!(item["display_truncated"], true);
    assert_eq!(item["stdout_total"].as_u64(), Some(big.len() as u64));
    assert!(item["stdout"].as_str().unwrap().starts_with("HEAD"));
    assert!(item["stdout_tail"].as_str().unwrap().ends_with("TAIL"));
    assert!(item["stdout"].as_str().unwrap().len() <= 8 * 1024);
}

#[tokio::test]
async fn timeline_pages_backwards_and_forwards() {
    let h = Harness::with(Opts {
        sim_echo: false,
        ..Opts::default()
    })
    .await;
    let c = h.admin().await;
    let id = c.running("pages").await;
    for i in 0..5 {
        c.post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": format!("p{i}"), "body": format!("第 {i} 条")}),
        )
        .await;
    }
    let base = format!("/api/instances/{id}/timeline");
    let last = c.get(&format!("{base}?limit=2")).await.body;
    assert_eq!(last["items"].as_array().unwrap().len(), 2);
    assert_eq!(last["has_more"], true);
    let latest = last["latest_seq"].as_i64().unwrap();
    assert_eq!(last["items"][1]["seq"].as_i64(), Some(latest));
    let first = last["items"][0]["seq"].as_i64().unwrap();
    let older = c.get(&format!("{base}?limit=2&before={first}")).await.body;
    assert!(
        older["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["seq"].as_i64().unwrap() < first)
    );
    let newer = c.get(&format!("{base}?after={first}")).await.body;
    assert_eq!(newer["items"].as_array().unwrap().len(), 1);
    assert_eq!(newer["has_more"], false);
    let r = c.get(&format!("{base}?after=1&before=3")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = c.get(&format!("{base}?cursor=1")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn stream_sends_new_items_and_resumes_from_last_event_id() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let id = c.running("stream").await;
    let stream = format!("/api/instances/{id}/stream");

    // 未登录不能订阅。
    let anon = h.client();
    let (s, _) = read_sse(anon.req(Method::GET, &stream), |_| true).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let before = c.get(&format!("/api/instances/{id}/timeline")).await.body["latest_seq"]
        .as_i64()
        .unwrap();
    let sub = c.req(Method::GET, &stream);
    let reader = tokio::spawn(read_sse(sub, |ev| {
        ev.iter()
            .any(|e| e.event == "item" && e.data["type"] == "observation")
    }));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    c.post(
        &format!("/api/instances/{id}/messages"),
        json!({"client_msg_id": "s-1", "body": "流"}),
    )
    .await;
    let (status, events) = reader.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    let items: Vec<_> = events.iter().filter(|e| e.event == "item").collect();
    assert!(items.len() >= 3, "{events:?}");
    let seqs: Vec<i64> = items
        .iter()
        .map(|e| e.id.as_ref().unwrap().parse().unwrap())
        .collect();
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "事件按序号递增：{seqs:?}"
    );
    assert!(seqs[0] > before, "只推送订阅之后的记录");
    assert_eq!(items[0].data["type"], "message.in");
    assert!(events.iter().any(|e| e.event == "state"));

    // 断线后用 Last-Event-ID 续传，不重复、不遗漏。
    let resume_from = seqs[0];
    let rb = c
        .req(Method::GET, &stream)
        .header("last-event-id", resume_from.to_string());
    let want = seqs.len() - 1;
    let (_, again) = read_sse(rb, |ev| {
        ev.iter().filter(|e| e.event == "item").count() >= want
    })
    .await;
    let again: Vec<i64> = again
        .iter()
        .filter(|e| e.event == "item")
        .map(|e| e.id.as_ref().unwrap().parse().unwrap())
        .collect();
    assert_eq!(again, seqs[1..].to_vec());
}

#[tokio::test]
async fn logout_ends_the_open_stream_before_the_next_item() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let id = c.create("logout", json!({"start": false})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut stream = c
        .req(Method::GET, &format!("/api/instances/{id}/stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    assert_eq!(
        c.delete("/api/session", None).await.status,
        StatusCode::NO_CONTENT
    );
    h.state
        .store
        .record_system(&id, json!({"kind": "test"}), false, false)
        .unwrap();
    let next = tokio::time::timeout(std::time::Duration::from_secs(3), stream.chunk())
        .await
        .unwrap()
        .unwrap();
    assert!(next.is_none());
}

#[tokio::test]
async fn job_output_reports_gaps() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let id = c.running("output").await;
    let st = &h.state.store;
    st.start_job(&id, "j1", "make demo").unwrap();
    st.append_job_output(&id, "j1", 0, "stdout", "第一块\n".as_bytes())
        .unwrap();
    st.append_job_output(&id, "j1", 3, "stdout", "第四块\n".as_bytes())
        .unwrap();
    st.add_job_output_gap(&id, "j1", 1, 2).unwrap();
    let r = c.get(&format!("/api/instances/{id}/jobs/j1/output")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["blocks"].as_array().unwrap().len(), 2);
    assert_eq!(r.body["gaps"], json!([{"from": 1, "to": 2}]));
    let r = c
        .get(&format!("/api/instances/{id}/jobs/j1/output?after=0"))
        .await;
    assert_eq!(r.body["blocks"].as_array().unwrap().len(), 1);
}

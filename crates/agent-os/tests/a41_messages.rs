//! A41：从管理端发消息，按 02 的终端格式显示，去重，停止的实例先入库。

mod common;

use common::*;
use reqwest::StatusCode;
use serde_json::json;

#[tokio::test]
async fn console_message_reaches_running_instance_and_reply_is_shown() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let id = c.running("chat").await;
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": "c-1", "body": "汇总示例数据"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_eq!(r.body["delivery"], "now");
    assert_eq!(r.body["duplicate"], false);
    let mid = r.body["message_id"].as_str().unwrap().to_string();
    assert!(mid.starts_with('m'));

    let path = format!("/api/instances/{id}/timeline");
    eventually(|| async { terminal(&c.get(&path).await.body).contains("[delivered r") }).await;
    let tl = c.get(&path).await.body;
    let text = terminal(&tl);
    assert!(
        text.contains("Message from admin@console on console at "),
        "{text}"
    );
    assert!(
        text.contains(&format!("[id={mid}]\n汇总示例数据\nEOF\n")),
        "{text}"
    );
    assert!(
        text.contains("root@device:/workspace# agent reply --to "),
        "{text}"
    );
    assert!(text.contains("[exit 0]"), "{text}");
    let out = tl["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "message.out")
        .unwrap();
    assert_eq!(out["status"], "delivered");
    assert_eq!(out["terminal"], "");

    let audit = c.get("/api/audit").await.body;
    let sent = audit["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["action"] == "message.send")
        .unwrap()
        .clone();
    assert!(
        !sent.to_string().contains("汇总示例数据"),
        "审计不记消息正文"
    );
}

#[tokio::test]
async fn duplicate_client_msg_id_is_stored_once() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let id = c.running("dup").await;
    let path = format!("/api/instances/{id}/messages");
    let a = c
        .post(&path, json!({"client_msg_id": "same", "body": "一次"}))
        .await;
    let b = c
        .post(&path, json!({"client_msg_id": "same", "body": "一次"}))
        .await;
    assert_eq!(a.status, StatusCode::CREATED);
    assert_eq!(b.status, StatusCode::OK);
    assert_eq!(b.body["duplicate"], true);
    assert_eq!(a.body["message_id"], b.body["message_id"]);
    let tl = c.get(&format!("/api/instances/{id}/timeline")).await.body;
    let n = tl["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "message.in")
        .count();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn stopped_instance_keeps_message_for_later() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let v = c.create("later", json!({})).await;
    let id = v["id"].as_str().unwrap();
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": "l-1", "body": "启动后再看"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.body["delivery"], "after_start");
    assert_eq!(r.body["state"], "stopped");
    let tl = c.get(&format!("/api/instances/{id}/timeline")).await.body;
    assert!(terminal(&tl).contains("启动后再看"));
    assert!(!terminal(&tl).contains("agent reply"));
}

#[tokio::test]
async fn message_fields_are_validated() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let v = c.create("v", json!({})).await;
    let path = format!("/api/instances/{}/messages", v["id"].as_str().unwrap());
    for body in [
        json!({"client_msg_id": "", "body": "x"}),
        json!({"client_msg_id": "has space", "body": "x"}),
        json!({"client_msg_id": "a".repeat(129), "body": "x"}),
        json!({"client_msg_id": "ok", "body": "   "}),
        json!({"client_msg_id": "ok", "body": "x".repeat(64 * 1024 + 1)}),
        json!({"client_msg_id": "ok", "body": "x", "source": "slack"}),
    ] {
        let r = c.post(&path, body.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}");
    }
}

//! A91（入口与密钥部分）、A92：即时消息入口的管理接口、密钥加密、绑定规则和审计（22）。

mod common;

use agent_os::db::params;
use common::*;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

async fn put(c: &Client, path: &str, body: Value) -> Resp {
    c.send(c.req(Method::PUT, path).json(&body)).await
}

fn discover(h: &Harness, entry: &str, key: &str, kind: &str) {
    h.state
        .store
        .conn()
        .execute(
            "INSERT INTO im_chats (entry, chat_key, kind, label, first_seen, state)
             VALUES (?1, ?2, ?3, NULL, '2026-12-20T00:00:00.000Z', 'unbound')",
            params![entry, key, kind],
        )
        .unwrap();
}

async fn new_entry(c: &Client, name: &str) -> Resp {
    c.post(
        "/api/im/entries",
        json!({"name": name, "adapter": "feishu", "public_id": "cli_test",
               "secret": "app-secret-9876", "enabled": false}),
    )
    .await
}

#[tokio::test]
async fn entry_secret_is_write_only_and_encrypted_at_rest() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let r = new_entry(&c, "feishu").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["secret_set"], true);
    assert_eq!(r.body["secret_hint"], "9876");
    assert_eq!(r.body["state"], "stopped");
    assert!(!r.text.contains("app-secret"), "{}", r.text);

    for bad in [
        json!({"name": "console", "adapter": "feishu", "public_id": "x", "secret": "y"}),
        json!({"name": "Bad", "adapter": "feishu", "public_id": "x", "secret": "y"}),
        json!({"name": "ok", "adapter": "slack", "public_id": "x", "secret": "y"}),
        json!({"name": "ok", "adapter": "feishu", "public_id": "x", "secret": ""}),
    ] {
        let r = c.post("/api/im/entries", bad.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad} -> {}", r.text);
    }
    assert_eq!(new_entry(&c, "feishu").await.code(), "entry_exists");

    let stored: String = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT secret FROM im_entries WHERE name='feishu'",
            (),
            |r| r.get(0),
        )
        .unwrap();
    assert!(stored.starts_with("v1:"), "{stored}");
    assert!(!stored.contains("app-secret"));

    let list = c.get("/api/im/entries").await;
    assert!(!list.text.contains("app-secret"));
    assert_eq!(list.body["items"][0]["name"], "feishu");

    let r = put(
        &c,
        "/api/im/entries/feishu",
        json!({"secret": "rotated-1111", "enabled": true}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["secret_hint"], "1111");

    let audit = c.get("/api/audit").await;
    assert!(audit.text.contains("im.entry.create"));
    assert!(audit.text.contains("im.entry.update"));
    assert!(!audit.text.contains("rotated-1111"));
    assert!(!audit.text.contains("app-secret"));

    // 缺少本机密钥文件时入口显示需要重新填写。
    std::fs::remove_file(agent_os::im::secret::key_path(h.state.store.data_dir())).unwrap();
    let list = c.get("/api/im/entries").await;
    assert_eq!(list.body["items"][0]["state"], "needs_secret");
    assert_eq!(list.body["items"][0]["secret_set"], true);
    assert_eq!(list.body["items"][0]["secret_hint"], Value::Null);
}

#[tokio::test]
async fn bindings_conflict_rebind_and_archive_release() {
    let h = Harness::start().await;
    let c = h.admin().await;
    assert_eq!(new_entry(&c, "feishu").await.status, StatusCode::OK);
    let a = c.running("a").await;
    let b = c.running("b").await;
    discover(&h, "feishu", "oc_group1", "group");

    let path = "/api/im/chats/feishu/oc_group1/binding";
    let r = put(&c, path, json!({"instance_id": a, "label": "研发群"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["route"], "feishu:oc_group1");
    let r = put(&c, path, json!({"instance_id": b})).await;
    assert_eq!(r.code(), "chat_bound");
    // 未发现的会话不能绑定。
    let r = put(
        &c,
        "/api/im/chats/feishu/oc_nope/binding",
        json!({"instance_id": a}),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    let chats = c.get("/api/im/chats?entry=feishu").await.body;
    assert_eq!(chats["items"][0]["state"], "bound");
    assert_eq!(chats["items"][0]["instance_id"], a.as_str());
    assert_eq!(chats["items"][0]["label"], "研发群");

    // 有绑定时不能删除入口。
    let r = c.delete("/api/im/entries/feishu", None).await;
    assert_eq!(r.code(), "entry_bound");

    // 实例设置里的入口列表不覆盖即时消息绑定，也不能手写即时消息路由。
    let d = c.get(&format!("/api/instances/{a}")).await.body;
    let rev = d["config_rev"].as_i64().unwrap();
    let r = c.patch(&a, rev, json!({"routes": ["team"]})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let d = c.get(&format!("/api/instances/{a}")).await.body;
    assert_eq!(d["routes"], json!(["feishu:oc_group1", "team"]));
    let rev = d["config_rev"].as_i64().unwrap();
    let r = c
        .patch(&a, rev, json!({"routes": ["feishu:oc_other"]}))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);

    // 解绑后可以换绑。
    let r = c.delete(path, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = put(&c, path, json!({"instance_id": b})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);

    // 归档释放即时消息路由，恢复归档不还原。
    let r = c
        .operate(&b, "a-1", json!({"kind": "archive", "confirm_name": "b"}))
        .await;
    let done = c.wait_op(r.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    let chats = c.get("/api/im/chats").await.body;
    assert_eq!(chats["items"][0]["state"], "unbound");
    assert_eq!(chats["items"][0]["instance_id"], Value::Null);
    let r = c
        .post(&format!("/api/instances/{b}/unarchive"), json!({}))
        .await;
    assert!(r.status.is_success(), "{}", r.text);
    let d = c.get(&format!("/api/instances/{b}")).await.body;
    assert!(
        !d["routes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r.as_str().unwrap().starts_with("feishu:")),
        "{d}"
    );

    let audit = c.get("/api/audit").await.text;
    assert!(audit.contains("im.chat.bind"));
    assert!(audit.contains("im.chat.unbind"));
}

#[tokio::test]
async fn manager_binding_requires_private_chat_and_named_operators() {
    let h = Harness::start().await;
    let c = h.admin().await;
    assert_eq!(new_entry(&c, "feishu").await.status, StatusCode::OK);
    let m = c.running("boss").await;
    assert_eq!(c.set_manager(&m, true).await.status, StatusCode::OK);
    discover(&h, "feishu", "oc_group", "group");
    discover(&h, "feishu", "oc_p2p", "p2p");

    let r = put(
        &c,
        "/api/im/chats/feishu/oc_group/binding",
        json!({"instance_id": m}),
    )
    .await;
    assert_eq!(r.code(), "manager_requires_p2p");
    let r = put(
        &c,
        "/api/im/chats/feishu/oc_p2p/binding",
        json!({"instance_id": m}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);

    let ops = "/api/im/chats/feishu/oc_p2p/operators";
    let r = put(
        &c,
        ops,
        json!({"user_ids": ["ou_eric", "ou_eric", "ou_li"]}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["items"].as_array().unwrap().len(), 2);
    let r = put(&c, ops, json!({"user_ids": ["bad id"]})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    let r = put(
        &c,
        "/api/im/names/feishu",
        json!({"names": {"ou_eric": "Eric"}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["items"][0]["name"], "Eric");
    let r = put(
        &c,
        "/api/im/names/feishu",
        json!({"names": {"ou_eric": "a@b"}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    let audit = c.get("/api/audit").await.text;
    assert!(audit.contains("im.operators.set"));
    assert!(audit.contains("im.names.set"));
}

#[tokio::test]
async fn one_enabled_entry_per_bot_allows_disabled_standby() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let first = "/api/im/entries/first";
    let second = "/api/im/entries/second";
    assert!(new_entry(&c, "first").await.status.is_success());
    assert!(
        put(&c, first, json!({"enabled": true}))
            .await
            .status
            .is_success()
    );
    let conflict = c
        .post(
            "/api/im/entries",
            json!({"name":"second","adapter":"feishu",
        "public_id":"cli_test","secret":"synthetic"}),
        )
        .await;
    assert_eq!(conflict.code(), "bot_already_enabled");
    assert!(new_entry(&c, "second").await.status.is_success());
    assert_eq!(
        put(&c, second, json!({"enabled": true})).await.code(),
        "bot_already_enabled"
    );
    assert!(
        put(&c, second, json!({"enabled": true, "public_id": "other"}))
            .await
            .status
            .is_success()
    );
    assert_eq!(
        put(&c, second, json!({"public_id": "cli_test"}))
            .await
            .code(),
        "bot_already_enabled"
    );
    assert!(
        put(&c, first, json!({"enabled": false}))
            .await
            .status
            .is_success()
    );
    assert!(
        put(&c, second, json!({"public_id": "cli_test"}))
            .await
            .status
            .is_success()
    );
}

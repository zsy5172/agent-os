//! A105: side effects queue opaque notifications only at the owning state transition.
//! A synthetic stored device avoids contacting any push service.
mod common;

use agent_os::runtime::store_backend::NewSession;
use common::*;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

fn subscribe(h: &Harness) {
    h.state.store.conn().execute(
        "INSERT INTO admin_push_devices
         (id, username, password_fp, device_name, endpoint_host, secret, subject, created_at, events)
         VALUES ('synthetic', 'test', 'test', 'test', 'push.invalid', 'unused', 'mailto:test@example.invalid',
                 '', 'peer_paused,codex_blocked,node_invite,node_offline,attention')",
        (),
    ).unwrap();
}

fn queued(h: &Harness, kind: &str) -> Vec<(String, Option<String>)> {
    h.state
        .store
        .conn()
        .prepare(
            "SELECT event_key, instance_id FROM admin_push_queue
         WHERE device_id='synthetic' AND kind=?1 ORDER BY event_key",
        )
        .unwrap()
        .query_map([kind], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn peer_pause_transition_and_pending_agent_invite_queue_once() {
    let h = Harness::with(Opts {
        extra: "[messages]\npeer_per_hour = 1\n".into(),
        ..Default::default()
    })
    .await;
    subscribe(&h);
    let c = h.admin().await;
    let a = c.running("甲").await;
    let b = c.running("乙").await;
    for (key, status) in [
        ("one", "delivered"),
        ("two", "held"),
        ("three", "held"),
        ("two", "held"),
    ] {
        let r = h
            .cli(&a, &["send", &b, "--key", key], "不可进入通知正文")
            .await;
        assert_eq!(r.code, 0, "{r:?}");
        assert!(r.out.starts_with(status), "{r:?}");
    }
    let pause = queued(&h, "peer_paused");
    assert_eq!(pause.len(), 1);
    assert!(pause[0].0.starts_with("peer-pause:"));
    assert_eq!(pause[0].1.as_deref(), Some(a.as_str()));

    let r = c
        .send(
            c.req(Method::PUT, "/api/node-endpoints")
                .json(&json!({"endpoints": ["192.0.2.1:7700"]})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = c.post("/api/node-invites", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["status"], "ready");
    assert!(queued(&h, "node_invite").is_empty());

    assert_eq!(c.set_manager(&a, true).await.status, StatusCode::OK);
    let mut expected = None;
    for _ in 0..2 {
        let r = h
            .cli(
                &a,
                &["admin", "node", "invite", "--key", "same", "--json"],
                "",
            )
            .await;
        assert_eq!(r.code, 0, "{r:?}");
        let pending: Value = serde_json::from_str(&r.out).unwrap();
        assert_eq!(pending["status"], "pending_claim");
        assert!(pending.get("invite").is_none());
        let id = pending["id"].as_str().unwrap();
        let key = format!("node-invite:{id}");
        assert_eq!(expected.get_or_insert(key.clone()), &key);
    }
    assert_eq!(queued(&h, "node_invite"), vec![(expected.unwrap(), None)]);
    assert!(queued(&h, "node_offline").is_empty());
}

#[tokio::test]
async fn codex_push_observes_transitions_without_instance_suppression() {
    let h = Harness::start().await;
    subscribe(&h);
    let c = h.admin().await;
    let id = c.running("本地实例").await;
    let store = &h.state.store;
    let epoch = store.get_instance(&id).unwrap().epoch;
    let s = store
        .create_backend_session(&NewSession {
            instance: &id,
            role: "sub",
            parent: None,
            backend: "codex",
            version: "synthetic",
            account: None,
            identity: None,
            cwd: "/workspace",
            epoch,
            instructions_sha: None,
            handoff_summary: None,
        })
        .unwrap();
    for (status, changed, count) in [
        ("running", true, 0),
        ("blocked", true, 1),
        ("blocked", false, 1),
        ("idle", true, 1),
        ("blocked", true, 2),
        ("closed", true, 2),
        ("blocked", false, 2),
    ] {
        assert_eq!(
            store.set_backend_session_status(s.id, status).unwrap(),
            changed
        );
        let entries = queued(&h, "codex_blocked");
        assert_eq!(entries.len(), count);
        assert!(
            entries
                .iter()
                .all(|(key, instance)| key.starts_with("codex-block:") && instance.is_none())
        );
    }
}

#[tokio::test]
async fn automatic_pause_queues_once_per_real_transition() {
    let h = Harness::start().await;
    subscribe(&h);
    let c = h.admin().await;
    let id = c.running("本地实例").await;
    let store = &h.state.store;
    let epoch = store.get_instance(&id).unwrap().epoch;
    assert!(
        store
            .pause_loop(&id, epoch, "不应出现在推送中的错误详情")
            .unwrap()
    );
    assert!(!store.pause_loop(&id, epoch, "没有状态变化").unwrap());
    assert_eq!(queued(&h, "attention").len(), 1);
    assert!(store.resume_paused(&id, Some(epoch)).unwrap());
    assert!(store.pause_loop(&id, epoch, "二次进入暂停").unwrap());
    let events = queued(&h, "attention");
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .all(|(key, instance)| key.starts_with("attention:")
                && instance.as_deref() == Some(id.as_str()))
    );
}

#[tokio::test]
async fn every_entry_into_error_or_paused_queues_attention_once() {
    let h = Harness::start().await;
    subscribe(&h);
    let c = h.admin().await;
    let id = c.running("出错的实例").await;
    let store = &h.state.store;
    store
        .set_state(&id, "error", Some("不应出现在推送中的错误详情"))
        .unwrap();
    store.set_state(&id, "error", Some("仍在出错")).unwrap();
    assert_eq!(queued(&h, "attention").len(), 1, "已经出错时再写不推");
    store.set_state(&id, "paused", Some("现场不明")).unwrap();
    assert_eq!(queued(&h, "attention").len(), 2, "从出错换成暂停也要处理");
    store.set_state(&id, "waiting", None).unwrap();
    assert_eq!(queued(&h, "attention").len(), 2, "恢复不推");
    store.set_state(&id, "error", Some("再次出错")).unwrap();
    let events = queued(&h, "attention");
    assert_eq!(events.len(), 3);
    assert!(
        events
            .iter()
            .all(|(key, instance)| key.starts_with("attention:")
                && instance.as_deref() == Some(id.as_str()))
    );
}

#[tokio::test]
async fn push_api_defaults_to_available_without_subscribing_devices() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let r = c.get("/api/push").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["enabled"], true);
    assert!(r.body["public_key"].as_str().is_some_and(|k| !k.is_empty()));
    assert_eq!(r.body["devices"], json!([]));
    assert_eq!(r.body["detail"], "name");
    assert_eq!(r.body["public_key_id"].as_str().unwrap().len(), 64);
    assert_eq!(
        c.get("/api/push/subscriptions").await.body["items"],
        json!([])
    );

    let h = Harness::with(Opts {
        extra: "[admin.push]\nenabled = false\n".into(),
        ..Default::default()
    })
    .await;
    let r = h.admin().await.get("/api/push").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["enabled"], false);
    assert!(r.body.get("public_key").is_none());
}

#[tokio::test]
async fn push_subscriptions_can_patch_names_and_events_separately() {
    let h = Harness::with(Opts {
        extra: "[admin.push]\ndetail = \"none\"\n".into(),
        ..Default::default()
    })
    .await;
    let c = h.admin().await;
    let info = c.get("/api/push").await;
    assert_eq!(info.body["detail"], "none");
    subscribe(&h);
    h.state
        .store
        .conn()
        .execute(
            "UPDATE admin_push_devices SET username=(SELECT username FROM admin_sessions LIMIT 1),
         password_fp=(SELECT password_fp FROM admin_sessions LIMIT 1) WHERE id='synthetic'",
            (),
        )
        .unwrap();
    let list = "/api/push/subscriptions";
    let id = "/api/push/subscriptions/synthetic";
    let r = c.get(list).await;
    assert_eq!(r.body["items"][0]["id"], "synthetic", "{}", r.text);
    assert!(r.body["items"][0].get("secret").is_none());
    let events = &r.body["items"][0]["events"];
    let r = c
        .send(
            c.req(Method::PATCH, id)
                .json(&json!({"name": " 测试设备 "})),
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text);
    assert_eq!(&c.get(list).await.body["items"][0]["events"], events);
    let r = c
        .send(c.req(Method::PATCH, id).json(&json!({"events": ["ask"]})))
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text);
    let updated = c.get("/api/push").await;
    assert_eq!(updated.body["devices"][0]["name"], "测试设备");
    assert_eq!(updated.body["devices"][0]["events"], json!(["ask"]));
    let r = c
        .send(
            c.req(Method::PATCH, id)
                .json(&json!({"events": ["unknown"]})),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // 合成设备没有有效的公钥标记，不会接触任何推送服务。
    let r = c.post(&format!("{id}/test"), json!({})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text);
    assert_eq!(
        c.send(c.req(Method::DELETE, id)).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(c.get(list).await.body["items"], json!([]));
}

//! A39：新建、修改、启停、重建、归档，操作的幂等与冲突，取消作业。

mod common;

use std::os::unix::fs::PermissionsExt;

use common::*;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

fn booted(items: &Value) -> Vec<Value> {
    items["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "system" && i["kind"] == "booted")
        .cloned()
        .collect()
}

#[tokio::test]
async fn create_uses_defaults_and_makes_private_workspace() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let v = c.create("demo-1", json!({})).await;
    assert_eq!(v["model_connection"], "demo");
    assert_eq!(v["model"], "demo-model");
    assert_eq!(v["backend"], "native");
    assert_eq!(v["auto_memory"], true);
    assert_eq!(v["model_proxy"], false);
    assert_eq!(v["prompt_is_default"], true);
    assert_eq!(v["state"], "stopped");
    assert_eq!(v["enabled"], false);
    assert_eq!(v["runtime"]["base_system"], "debian-13");
    assert_eq!(v["console_route"], "console");
    let id = v["id"].as_str().unwrap();
    let ws = h.workspace(id);
    assert_eq!(
        std::fs::metadata(&ws).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let list = c.get("/api/instances").await;
    assert_eq!(list.body["items"].as_array().unwrap().len(), 1);
    let meta = c.get("/api/meta").await;
    assert_eq!(meta.status, StatusCode::OK);
    assert_eq!(meta.body["driver"], "sim");
    assert!(!meta.text.contains("password_hash"));
}

#[tokio::test]
async fn create_validates_fields() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let cases = [
        json!({"name": "x", "colour": "red"}),
        json!({"name": ""}),
        json!({"name": "bad\u{7}name"}),
        json!({"name": "x", "model": "missing-model"}),
        json!({"name": "x", "model_connection": "nope"}),
        json!({"name": "x", "backend": "other"}),
        json!({"name": "x", "routes": ["console"]}),
        json!({"name": "x", "routes": ["a", "a"]}),
        json!({"name": "x", "runtime": {"cpu": 0}}),
        json!({"name": "x", "runtime": {"memory_mb": 1}}),
        json!({"name": "x", "runtime": {"base_system": "unknown"}}),
        json!({"name": "x", "runtime": {"network": "internet"}}),
        json!({"name": "x", "prompt": "p".repeat(64 * 1024 + 1)}),
    ];
    for body in cases {
        let r = c.post("/api/instances", body.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body} -> {}", r.text);
    }
    // 模型列表为空的连接接受任意模型名。
    let v = c
        .create(
            "free",
            json!({"model_connection": "other", "model": "anything", "routes": ["team", "ops"]}),
        )
        .await;
    assert_eq!(v["routes"], json!(["ops", "team"]));
    assert_eq!(
        c.get("/api/instances").await.body["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn patch_needs_matching_config_rev() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let v = c.create("p", json!({})).await;
    let id = v["id"].as_str().unwrap();
    let rev = v["config_rev"].as_i64().unwrap();
    let path = format!("/api/instances/{id}");

    let r = c
        .send(c.req(Method::PATCH, &path).json(&json!({"name": "q"})))
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_REQUIRED);

    let r = c
        .send(
            c.req(Method::PATCH, &path)
                .header("if-match", rev.to_string())
                .json(&json!({"name": "q", "auto_memory": false})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["name"], "q");
    assert_eq!(r.body["config_rev"].as_i64(), Some(rev + 1));

    let r = c
        .send(
            c.req(Method::PATCH, &path)
                .header("if-match", rev.to_string())
                .json(&json!({"name": "z"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.code(), "config_conflict");
    assert_eq!(r.body["current"]["name"], "q");

    // 运行参数改动先记为待生效。
    let r = c
        .send(
            c.req(Method::PATCH, &path)
                .header("if-match", (rev + 1).to_string())
                .json(&json!({"runtime": {"cpu": 4}})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["runtime_pending"]["cpu"], 4.0);
    assert_eq!(r.body["pending_runtime"], true);
    assert_eq!(r.body["runtime_diff"][0]["field"], "cpu");
}

#[tokio::test]
async fn start_stop_restart_write_boot_events() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let id = c.running("life").await;
    let d = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(d["enabled"], true);
    assert_eq!(d["epoch"], 1);
    assert_eq!(d["last_boot"]["boot"]["reason"], "first_start");

    let r = c.operate(&id, "stop-1", json!({"kind": "stop"})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let done = c.wait_op(r.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded");
    let d = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(d["state"], "stopped");
    assert_eq!(d["enabled"], false);
    assert!(!h.sim_alive(&id));

    let r = c.operate(&id, "start-2", json!({"kind": "start"})).await;
    c.wait_op(r.body["id"].as_str().unwrap()).await;
    let r = c
        .operate(&id, "restart-1", json!({"kind": "restart"}))
        .await;
    c.wait_op(r.body["id"].as_str().unwrap()).await;

    let tl = c.get(&format!("/api/instances/{id}/timeline")).await.body;
    let reasons: Vec<String> = booted(&tl)
        .iter()
        .map(|b| b["reason"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(
        reasons,
        ["first_start", "admin_restart", "admin_restart"],
        "{tl}"
    );
    let d = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(d["epoch"], 3);
}

#[tokio::test]
async fn operations_are_idempotent_and_conflict_while_in_flight() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let id = c.running("ops").await;

    let r = c
        .send(
            c.req(Method::POST, &format!("/api/instances/{id}/operations"))
                .json(&json!({"kind": "stop"})),
        )
        .await;
    assert_eq!(r.code(), "idempotency_key_required");

    h.sim().hang_on_stop(&id, true);
    let a = c.operate(&id, "k-1", json!({"kind": "stop"})).await;
    assert_eq!(a.status, StatusCode::ACCEPTED);
    let again = c.operate(&id, "k-1", json!({"kind": "stop"})).await;
    assert_eq!(again.status, StatusCode::ACCEPTED);
    assert_eq!(
        a.body["id"], again.body["id"],
        "同一个 Idempotency-Key 返回同一个操作"
    );

    let other = c.operate(&id, "k-2", json!({"kind": "restart"})).await;
    assert_eq!(other.status, StatusCode::CONFLICT);
    assert_eq!(other.code(), "operation_in_flight");
    assert_eq!(other.body["operation"]["id"], a.body["id"]);

    let done = c.wait_op(a.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "failed");
    assert_eq!(done["error"], "stop_timed_out");

    let forced = c
        .operate(&id, "k-3", json!({"kind": "stop", "force": true}))
        .await;
    let done = c.wait_op(forced.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    assert!(!h.sim_alive(&id));

    let audit = c.get("/api/audit").await.body;
    let stops = audit["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["action"] == "instance.stop")
        .count();
    assert_eq!(stops, 2, "重复提交同一操作只记一次审计");
}

#[tokio::test]
async fn reset_and_archive_need_confirmation() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let id = c.running("danger").await;

    let r = c.operate(&id, "r-0", json!({"kind": "reset"})).await;
    assert_eq!(r.code(), "confirmation_required");
    let r = c
        .operate(&id, "r-1", json!({"kind": "start", "force": true}))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = c
        .operate(
            &id,
            "r-2",
            json!({"kind": "reset", "confirm": true, "skip_boot_script": true}),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let done = c.wait_op(r.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    let d = c.get(&format!("/api/instances/{id}")).await.body;
    let boot = &d["last_boot"]["boot"];
    assert_eq!(boot["reason"], "admin_reset");
    assert_eq!(boot["system_kept"], false);
    assert_eq!(boot["skip_boot_script"], true);
    assert_eq!(boot["boot_script"], "skipped");

    let r = c
        .operate(
            &id,
            "a-0",
            json!({"kind": "archive", "confirm_name": "wrong"}),
        )
        .await;
    assert_eq!(r.code(), "confirmation_required");
    let r = c
        .operate(
            &id,
            "a-1",
            json!({"kind": "archive", "confirm_name": "danger"}),
        )
        .await;
    let done = c.wait_op(r.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    let d = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(d["archived"], true);
    assert!(h.workspace(&id).exists(), "归档保留工作区");
    assert_eq!(
        c.get("/api/instances").await.body["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let archived = c.get("/api/instances?archived=true").await.body;
    assert!(
        archived["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == id.as_str())
    );
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": "x", "body": "hi"}),
        )
        .await;
    assert_eq!(r.code(), "archived");
}

#[tokio::test]
async fn cancel_job_writes_cancelled_event() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let id = c.running("jobs").await;
    h.state.store.start_job(&id, "j1", "sleep 600").unwrap();

    let jobs = c.get(&format!("/api/instances/{id}/jobs")).await.body;
    assert_eq!(jobs["items"][0]["state"], "running");

    let r = c
        .post(&format!("/api/instances/{id}/jobs/j1/cancel"), json!({}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let jobs = c.get(&format!("/api/instances/{id}/jobs")).await.body;
    assert_eq!(jobs["items"][0]["state"], "done");
    assert_eq!(jobs["items"][0]["cancelled_by_admin"], true);
    let tl = c.get(&format!("/api/instances/{id}/timeline")).await.body;
    let text: String = tl["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["terminal"].as_str().unwrap_or(""))
        .collect();
    assert!(text.contains("[job j1 cancelled by admin]"), "{text}");

    let wake: i64 = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT wake FROM events WHERE instance_id=?1 AND source='system.job_cancelled'",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(wake, 0, "取消事件不单独触发推理");

    let r = c
        .post(&format!("/api/instances/{id}/jobs/j1/cancel"), json!({}))
        .await;
    assert_eq!(r.code(), "job_not_running");
    let r = c
        .post(&format!("/api/instances/{id}/jobs/j9/cancel"), json!({}))
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    h.state.store.start_job(&id, "j2", "sleep 600").unwrap();
    let r = c.operate(&id, "s", json!({"kind": "stop"})).await;
    c.wait_op(r.body["id"].as_str().unwrap()).await;
    let jobs = c.get(&format!("/api/instances/{id}/jobs")).await.body;
    let j2 = jobs["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["job_id"] == "j2")
        .unwrap()
        .clone();
    assert_eq!(j2["state"], "interrupted");
    let r = c
        .post(&format!("/api/instances/{id}/jobs/j2/cancel"), json!({}))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn restart_after_host_reboot_uses_host_reboot_reason() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let id = c.running("reboot").await;
    // 模拟宿主机重启：驱动里的实例消失，数据库仍记着启用。
    h.sim().forget(&id);
    h.state.life.reconcile().await.unwrap();
    let d = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(d["last_boot"]["boot"]["reason"], "host_reboot");
    assert!(h.sim_alive(&id));
}

#[tokio::test]
async fn unknown_instance_is_404() {
    let h = Harness::start().await;
    let c = h.admin().await;
    for path in [
        "/api/instances/nope",
        "/api/instances/nope/timeline",
        "/api/instances/nope/memory",
    ] {
        assert_eq!(c.get(path).await.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(
        c.get("/api/does-not-exist").await.status,
        StatusCode::NOT_FOUND
    );
}

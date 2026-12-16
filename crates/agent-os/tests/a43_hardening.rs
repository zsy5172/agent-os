//! A43：接口只接受列出的字段，页面安全头，审计不含密码、消息正文和文件内容。

mod common;

use common::*;
use reqwest::{Method, StatusCode};
use serde_json::json;

#[tokio::test]
async fn host_level_fields_are_rejected() {
    let h = Harness::start().await;
    let c = h.admin().await;
    for extra in [
        json!({"workspace_path": "/srv/data"}),
        json!({"oci": {"mounts": []}}),
        json!({"runsc_args": ["--network=host"]}),
        json!({"runtime": {"mounts": ["/"]}}),
        json!({"runtime": {"privileged": true}}),
    ] {
        let mut body = json!({"name": "x"});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let r = c.post("/api/instances", body.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(r.code(), "invalid_body");
    }
    let v = c.create("ok", json!({})).await;
    let id = v["id"].as_str().unwrap();
    let r = c
        .send(
            c.req(Method::PATCH, &format!("/api/instances/{id}"))
                .header("if-match", v["config_rev"].to_string())
                .json(&json!({"runsc_args": ["--debug"]})),
        )
        .await;
    assert_eq!(r.code(), "invalid_body");

    // 只有三类记忆文件可以访问。
    for path in [
        "notes",
        "entries",
        "entries/..%2Fsecret",
        "entries/a%2Fb",
        "..%2F..%2Fetc",
    ] {
        let r = c.get(&format!("/api/instances/{id}/memory/{path}")).await;
        assert!(
            r.status == StatusCode::NOT_FOUND || r.status == StatusCode::BAD_REQUEST,
            "{path}: {}",
            r.status
        );
    }
    let r = c
        .post(
            "/api/session",
            json!({"username": USER, "password": PASSWORD, "remember": true}),
        )
        .await;
    assert_eq!(r.code(), "invalid_body");
}

#[tokio::test]
async fn csp_forbids_inline_and_external_resources() {
    let h = Harness::start().await;
    let c = h.client();
    let r = c.get("/").await;
    let csp = r.header("content-security-policy").unwrap();
    assert!(csp.contains("default-src 'self'"));
    assert!(csp.contains("script-src 'self'"));
    assert!(!csp.contains("unsafe-inline"));
    assert!(!csp.contains("http"));
    assert!(!r.text.contains("<script>"), "占位页不含内联脚本");
}

#[tokio::test]
async fn audit_and_database_hold_no_secrets() {
    let h = Harness::start().await;
    let c = h.client();
    c.login(USER, "wrong-synthetic-password").await;
    let r = c.login(USER, PASSWORD).await;
    assert_eq!(r.status, StatusCode::OK);
    let token = c
        .cookie
        .lock()
        .unwrap()
        .clone()
        .unwrap()
        .split_once('=')
        .unwrap()
        .1
        .to_string();
    let csrf = c.csrf.lock().unwrap().clone().unwrap();

    let v = c.create("audit", json!({"start": true})).await;
    let id = v["id"].as_str().unwrap();
    c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
    c.post(
        &format!("/api/instances/{id}/messages"),
        json!({"client_msg_id": "a-1", "body": "合成正文 BODY-MARKER"}),
    )
    .await;
    c.put(
        &format!("/api/instances/{id}/memory/agents"),
        json!({"content": "合成文件内容 FILE-MARKER"}),
        ("if-none-match", "*"),
    )
    .await;
    let r = c.operate(id, "audit-stop", json!({"kind": "stop"})).await;
    c.wait_op(r.body["id"].as_str().unwrap()).await;

    let audit = c.get("/api/audit?limit=500").await;
    assert_eq!(audit.status, StatusCode::OK);
    let actions: Vec<&str> = audit.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["action"].as_str().unwrap())
        .collect();
    for want in [
        "login",
        "instance.create",
        "instance.start",
        "message.send",
        "memory.write",
        "instance.stop",
    ] {
        assert!(actions.contains(&want), "缺少审计 {want}: {actions:?}");
    }
    for secret in [
        PASSWORD,
        "wrong-synthetic-password",
        "BODY-MARKER",
        "FILE-MARKER",
        token.as_str(),
        csrf.as_str(),
    ] {
        assert!(!audit.text.contains(secret), "审计里出现了 {secret}");
    }

    // 数据库只存令牌的哈希，不存令牌和密码。
    let conn = h.state.store.conn();
    let dump: String = conn
        .prepare("SELECT token_hash || csrf || password_fp || username FROM admin_sessions")
        .unwrap()
        .query_map((), |r| r.get::<String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>()
        .join("|");
    assert!(!dump.contains(&token));
    assert!(!dump.contains(PASSWORD));
    assert!(dump.contains(&agent_os::util::sha256_hex(token.as_bytes())));
}

#[tokio::test]
async fn idle_and_expired_sessions_are_refused() {
    let h = Harness::start().await;
    let c = h.admin().await;
    assert_eq!(c.get("/api/instances").await.status, StatusCode::OK);
    h.state
        .store
        .conn()
        .execute(
            "UPDATE admin_sessions SET last_seen_at='2000-01-01T00:00:00Z'",
            (),
        )
        .unwrap();
    assert_eq!(
        c.get("/api/instances").await.status,
        StatusCode::UNAUTHORIZED
    );

    let c = h.admin().await;
    h.state
        .store
        .conn()
        .execute(
            "UPDATE admin_sessions SET created_at='2000-01-01T00:00:00Z'",
            (),
        )
        .unwrap();
    assert_eq!(
        c.get("/api/instances").await.status,
        StatusCode::UNAUTHORIZED
    );
}

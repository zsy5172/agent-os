//! Codex 账号的管理（13）：A68 中管理端的部分。设备码登录、官方密钥引用、自定义地址在
//! 读密钥前拒绝、退出、删除仍被引用的账号。账号进程是进程内的模拟 app-server，模拟驱动。
//! 只用合成数据。

mod common;

use common::*;
use reqwest::StatusCode;
use serde_json::json;

fn opts(key_file: &std::path::Path) -> Opts {
    Opts {
        codex: true,
        extra: format!(
            r#"[[model_connections]]
name = "official"
kind = "openai"
api_key_file = "{}"
models = ["gpt-5"]

[[model_connections]]
name = "custom"
kind = "openai"
base_url = "https://proxy.example.com/v1"
api_key_file = "/nonexistent/should-not-be-read"
models = ["gpt-5"]
"#,
            key_file.display()
        ),
        ..Opts::default()
    }
}

async fn status(c: &Client, id: &str) -> String {
    c.get(&format!("/api/codex/accounts/{id}")).await.body["status"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a68_device_login_logout_and_delete() {
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("key");
    std::fs::write(&key, "sk-synthetic").unwrap();
    let h = Harness::with(opts(&key)).await;
    let c = h.admin().await;

    let meta = c.get("/api/meta").await.body;
    assert_eq!(meta["codex"]["configured"], json!(true));
    assert!(
        meta["backends"]
            .as_array()
            .unwrap()
            .contains(&json!("codex"))
    );

    let r = c
        .post(
            "/api/accounts",
            json!({"id": "work", "name": "工作", "method": "chatgpt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_eq!(r.body["status"], json!("logged_out"));
    let r = c
        .post(
            "/api/codex/accounts",
            json!({"id": "work", "method": "chatgpt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let r = c
        .post(
            "/api/codex/accounts",
            json!({"id": "Bad Id", "method": "chatgpt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // 设备码：地址和代码只在这次响应里。
    let r = c
        .post("/api/accounts/work/login", json!({"type": "chatgpt"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let url = r.body["verification_url"].as_str().unwrap().to_string();
    let code = r.body["user_code"].as_str().unwrap().to_string();
    assert!(url.starts_with("https://auth.openai.com/"));
    assert_eq!(status(&c, "work").await, "pending");
    h.fake("work").complete_login("eric@example.com", true);
    eventually(|| async { status(&c, "work").await == "ready" }).await;
    // 另一个账号的进程、凭据各自独立：不随 work 登录。
    let r = c
        .post(
            "/api/codex/accounts",
            json!({"id": "home", "method": "chatgpt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    eventually(|| async {
        c.get("/api/codex/accounts/home").await.body["process"] == json!("running")
    })
    .await;
    assert_eq!(status(&c, "home").await, "logged_out");
    assert_ne!(
        r.body["uid"],
        c.get("/api/codex/accounts/work").await.body["uid"]
    );
    let d = c.get("/api/codex/accounts/work").await;
    assert_eq!(d.body["identity"]["email"], json!("eric@example.com"));
    assert!(!d.text.contains(&code) && !d.text.contains(&url));
    let audit = c.get("/api/audit").await;
    assert!(audit.text.contains("codex.account.login"));
    assert!(!audit.text.contains(&code) && !audit.text.contains(&url));

    // 实例引用账号时不能删除。
    let inst = c
        .create("助手", json!({"backend": "codex", "codex_account": "work"}))
        .await;
    let id = inst["id"].as_str().unwrap();
    assert_eq!(inst["codex_account"], json!("work"));
    let r = c.delete("/api/codex/accounts/work", None).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.code(), "account_in_use");
    assert_eq!(r.body["users"], json!([id]));

    // 退出。
    let accounts = c.get("/api/accounts").await;
    assert_eq!(accounts.status, StatusCode::OK);
    assert_eq!(accounts.body["items"].as_array().unwrap().len(), 2);
    let r = c.delete("/api/accounts/work/login", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["status"], json!("logged_out"));

    // 没有实例引用后可以删除。
    let rev = inst["config_rev"].as_i64().unwrap();
    let r = c
        .patch(id, rev, json!({"backend": "native", "codex_account": ""}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = c.delete("/api/codex/accounts/work", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text);
    assert_eq!(
        c.get("/api/codex/accounts/work").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a68_api_key_reference() {
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("key");
    std::fs::write(&key, "sk-synthetic").unwrap();
    let h = Harness::with(opts(&key)).await;
    let c = h.admin().await;

    // 自定义地址：在读取密钥前拒绝（连接的密钥文件不存在也不报读取错误）。
    let r = c
        .post(
            "/api/codex/accounts",
            json!({"id": "proxy", "method": "api_key", "api_key_connection": "custom"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(r.text.contains("自定义地址"), "{}", r.text);
    assert!(!r.text.contains("nonexistent"));

    let r = c
        .post(
            "/api/codex/accounts",
            json!({"id": "key", "method": "api_key", "api_key_connection": "official"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    // 登录方式必须与账号一致。
    let r = c
        .post("/api/codex/accounts/key/login", json!({"type": "chatgpt"}))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = c
        .post("/api/codex/accounts/key/login", json!({"type": "api_key"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["account"]["status"], json!("ready"));
    assert!(!r.text.contains("sk-synthetic"));
    let login = &h.fake("key").calls("account/login/start")[0];
    assert_eq!(login["apiKey"], json!("sk-synthetic"));
    let audit = c.get("/api/audit").await;
    assert!(!audit.text.contains("sk-synthetic"));
}

#[tokio::test(flavor = "multi_thread")]
async fn codex_unavailable_without_config() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let r = c
        .post(
            "/api/codex/accounts",
            json!({"id": "a", "method": "chatgpt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.code(), "codex_unavailable");
    let r = c
        .post(
            "/api/instances",
            json!({"name": "x", "backend": "codex", "codex_account": "a"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    let r = c
        .post("/api/instances", json!({"name": "x", "backend": "codex"}))
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(c.get("/api/codex/accounts").await.body["items"], json!([]));
}

/// 缺 `codex-code-mode-host` 这类不妨碍启动的问题：`/api/meta` 和账号详情写明原因，
/// 账号进程照常启动；问题消失后两处都不再显示。
#[tokio::test(flavor = "multi_thread")]
async fn codex_problem_shown_in_meta_and_account() {
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("key");
    std::fs::write(&key, "sk-synthetic").unwrap();
    let h = Harness::with(opts(&key)).await;
    let c = h.admin().await;
    let r = c
        .post(
            "/api/codex/accounts",
            json!({"id": "a1", "method": "chatgpt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let why = "找不到可执行的 codex-code-mode-host（/opt/codex/codex-code-mode-host）";
    h.fakes.as_ref().unwrap().set_problem(Some(why));

    let meta = c.get("/api/meta").await.body;
    assert_eq!(meta["codex"]["problem"], json!(why));
    let a = c.get("/api/codex/accounts/a1").await.body;
    assert_eq!(a["diagnostic"], json!(why));
    // 只报告：账号进程照常运行，登录照常进行。
    let r = c
        .post("/api/codex/accounts/a1/login", json!({"type": "chatgpt"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    h.fake("a1").complete_login("one@example.com", true);
    eventually(|| async { status(&c, "a1").await == "ready" }).await;
    let items = c.get("/api/codex/accounts").await.body;
    assert_eq!(items["items"][0]["diagnostic"], json!(why));
    assert_eq!(items["items"][0]["process"], json!("running"));

    h.fakes.as_ref().unwrap().set_problem(None);
    assert_eq!(
        c.get("/api/meta").await.body["codex"]["problem"],
        json!(null)
    );
    assert_eq!(
        c.get("/api/codex/accounts/a1").await.body["diagnostic"],
        json!(null)
    );
}

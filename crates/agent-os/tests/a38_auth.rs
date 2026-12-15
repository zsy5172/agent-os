//! A38：登录、会话、限速、CSRF、Origin、Cookie 与 TLS。

mod common;

use std::net::SocketAddr;
use std::time::Duration;

use agent_os::admin::{self, ListenerInfo};
use agent_os::config::Config;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode as S};
use common::*;
use http_body_util::BodyExt;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

#[tokio::test]
async fn unconfigured_admin_reports_problem_and_refuses_login() {
    let h = Harness::with(Opts {
        credentials: false,
        ..Opts::default()
    })
    .await;
    let c = h.client();
    let r = c.get("/api/session").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["configured"], false);
    assert!(r.body["problem"].as_str().unwrap().contains("username"));
    let r = c.login(USER, PASSWORD).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.code(), "admin_not_configured");
    let r = c.get("/api/instances").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[test]
fn plaintext_password_in_config_is_a_startup_problem() {
    let cfg = Config::parse(
        "[admin]\nusername = \"admin\"\npassword = \"plain\"\ntls = \"off\"\nlisten = \"127.0.0.1:7700\"\n",
    )
    .unwrap();
    assert!(cfg.admin.startup_problem.is_some());
    assert!(cfg.admin.credentials.is_none());
}

#[test]
fn non_argon2id_hash_is_rejected() {
    let cfg = Config::parse(
        "[admin]\nusername = \"admin\"\npassword_hash = \"$argon2i$v=19$m=16,t=2,p=1$c29tZXNhbHQ$Yh0Dxs7f5x2tQ7Nq2Qm0Zw\"\ntls = \"off\"\nlisten = \"127.0.0.1:7700\"\n",
    )
    .unwrap();
    assert!(cfg.admin.credentials.is_none());
    assert!(cfg.admin.credentials_problem.is_some());
}

#[test]
fn tls_off_requires_loopback_or_proxy() {
    let cfg = Config::parse("[admin]\ntls = \"off\"\n").unwrap();
    assert!(
        cfg.admin.startup_problem.is_some(),
        "默认监听全部地址，关闭 TLS 应当拒绝启动"
    );
    let cfg = Config::parse("[admin]\ntls = \"off\"\ntrusted_proxies = [\"10.0.0.1\"]\n").unwrap();
    assert!(cfg.admin.startup_problem.is_none());
}

#[tokio::test]
async fn login_sets_plain_cookie_on_loopback_and_logout_ends_session() {
    let h = Harness::start().await;
    let c = h.client();
    let r = c.get("/api/instances").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.code(), "unauthenticated");

    let r = c.login(USER, PASSWORD).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let cookie = r.header("set-cookie").unwrap();
    assert!(cookie.starts_with("aos_session="), "{cookie}");
    assert!(cookie.contains("HttpOnly"));
    assert!(cookie.contains("SameSite=Strict"));
    assert!(!cookie.contains("Secure"));
    assert_eq!(r.body["authenticated"], true);
    assert_eq!(r.body["username"], USER);
    assert!(r.body["csrf_token"].as_str().unwrap().len() >= 32);
    assert!(!r.text.contains(PASSWORD));

    let r = c.get("/api/session").await;
    assert_eq!(r.body["authenticated"], true);
    assert_eq!(c.get("/api/instances").await.status, StatusCode::OK);

    let old = c.cookie.lock().unwrap().clone();
    let r = c.send(c.req(Method::DELETE, "/api/session")).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    *c.cookie.lock().unwrap() = old;
    let r = c.get("/api/instances").await;
    assert_eq!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "注销后旧 Cookie 不应再有效"
    );
}

#[tokio::test]
async fn wrong_user_or_password_both_fail_the_same_way() {
    let h = Harness::start().await;
    let c = h.client();
    let a = c.login(USER, "wrong").await;
    let b = c.login("nobody", PASSWORD).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    assert_eq!(b.status, StatusCode::UNAUTHORIZED);
    assert_eq!(a.body, b.body);
    assert!(a.header("set-cookie").is_none());
}

#[tokio::test]
async fn account_failures_add_delay_without_lockout() {
    let h = Harness::start().await;
    let c = h.client();
    for _ in 0..5 {
        assert_eq!(
            c.login(USER, "wrong").await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    let r = c.login(USER, PASSWORD).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.code(), "rate_limited");
    let wait: u64 = r.header("retry-after").unwrap().parse().unwrap();
    assert!((1..=2).contains(&wait), "{wait}");
    assert_eq!(r.body["retry_after"].as_u64(), Some(wait));
    // 失败计数存在数据库里，重启服务不清零。
    let h = h.restart().await;
    let c = h.client();
    let r = c.login(USER, PASSWORD).await;
    assert_eq!(
        r.status,
        StatusCode::TOO_MANY_REQUESTS,
        "重启后仍在延迟期内"
    );
    tokio::time::sleep(Duration::from_millis(1100 * wait)).await;
    let r = c.login(USER, PASSWORD).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "延迟过后正确密码可以登录：{}",
        r.text
    );
}

#[tokio::test]
async fn address_is_blocked_after_ten_failures() {
    let h = Harness::start().await;
    let c = h.client();
    for i in 0..10 {
        let r = c.login(&format!("user{i}"), "wrong").await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    let r = c.login(USER, PASSWORD).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = r.header("retry-after").unwrap().parse().unwrap();
    assert!(wait > 14 * 60 && wait <= 15 * 60, "{wait}");
    let audit: Vec<String> = {
        let conn = h.state.store.conn();
        let mut st = conn
            .prepare("SELECT result FROM admin_audit WHERE action='login'")
            .unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(audit.iter().filter(|r| *r == "failure").count(), 10);
    assert!(audit.iter().any(|r| r == "rate_limited"));

    // 其他地址不受影响（经 TLS 监听器模拟另一台机器）。
    let req = Request::post("/api/session")
        .header("host", h.addr.to_string())
        .header("origin", format!("https://{}", h.addr))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"username": USER, "password": PASSWORD}).to_string(),
        ))
        .unwrap();
    let (s, v) = oneshot(&h, "198.51.100.20:6000", true, req).await;
    assert_eq!(s, S::OK, "{v}");
}

#[tokio::test]
async fn mutating_requests_need_csrf_and_matching_origin() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let body = json!({"name": "csrf-test"});
    let session_cookie = c.cookie.lock().unwrap().clone().unwrap();

    let no_csrf = c
        .send(
            c.bare(Method::POST, "/api/instances")
                .header("cookie", session_cookie.clone())
                .header("origin", c.origin.clone())
                .json(&body),
        )
        .await;
    assert_eq!(no_csrf.status, StatusCode::FORBIDDEN);
    assert_eq!(no_csrf.code(), "csrf_failed");

    let wrong_csrf = c
        .send(
            c.bare(Method::POST, "/api/instances")
                .header("cookie", session_cookie.clone())
                .header("origin", c.origin.clone())
                .header("x-csrf-token", "0".repeat(43))
                .json(&body),
        )
        .await;
    assert_eq!(wrong_csrf.code(), "csrf_failed");

    let csrf = c.csrf.lock().unwrap().clone().unwrap();
    let cookie = c.cookie.lock().unwrap().clone().unwrap();
    for origin in [None, Some("http://evil.example"), Some("https://127.0.0.1")] {
        let mut rb = c
            .bare(Method::POST, "/api/instances")
            .header("cookie", cookie.clone())
            .header("x-csrf-token", csrf.clone())
            .json(&body);
        if let Some(o) = origin {
            rb = rb.header("origin", o);
        }
        let r = c.send(rb).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{origin:?}");
        assert_eq!(r.code(), "bad_origin");
    }
    // 登录本身也要校验 Origin。
    let r = c
        .send(
            c.bare(Method::POST, "/api/session")
                .header("origin", "http://evil.example")
                .json(&json!({"username": USER, "password": PASSWORD})),
        )
        .await;
    assert_eq!(r.code(), "bad_origin");

    assert_eq!(
        c.post("/api/instances", body).await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn host_must_be_an_ip_on_the_listener_port() {
    let h = Harness::start().await;
    let c = h.client();
    for host in [
        "evil.example".to_string(),
        format!("127.0.0.1:{}", h.addr.port() + 1),
    ] {
        let r = c
            .send(
                c.bare(Method::GET, "/api/session")
                    .header("host", host.clone()),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{host}");
        assert_eq!(r.code(), "bad_host");
    }
}

#[tokio::test]
async fn public_origin_allows_named_host() {
    let h = Harness::with(Opts {
        extra_admin: "public_origin = \"http://admin.example.test:7700\"\n".into(),
        ..Opts::default()
    })
    .await;
    let c = h.client();
    let r = c
        .send(
            c.bare(Method::GET, "/api/session")
                .header("host", "admin.example.test:7700"),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = c.send(c.bare(Method::GET, "/api/session")).await;
    assert_eq!(
        r.code(),
        "bad_host",
        "设置 public_origin 后 IP 访问不在名单内"
    );
}

#[tokio::test]
async fn security_headers_are_present() {
    let h = Harness::start().await;
    let c = h.client();
    for path in ["/api/session", "/", "/instances/x"] {
        let r = c.get(path).await;
        assert!(
            r.header("content-security-policy")
                .unwrap()
                .contains("frame-ancestors 'none'")
        );
        assert_eq!(
            r.header("x-content-type-options").as_deref(),
            Some("nosniff")
        );
        assert_eq!(r.header("referrer-policy").as_deref(), Some("no-referrer"));
        assert_eq!(r.header("x-frame-options").as_deref(), Some("DENY"));
        assert!(r.header("strict-transport-security").is_none());
    }
    assert_eq!(
        c.get("/api/session")
            .await
            .header("cache-control")
            .as_deref(),
        Some("no-store")
    );
}

#[tokio::test]
async fn self_signed_tls_uses_secure_host_cookie_and_matches_fingerprint() {
    let h = Harness::with(Opts {
        tls: "self-signed",
        ..Opts::default()
    })
    .await;
    let c = h.client();
    let r = c.login(USER, PASSWORD).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let cookie = r.header("set-cookie").unwrap();
    assert!(cookie.starts_with("__Host-aos_session="), "{cookie}");
    assert!(cookie.contains("; Secure"));
    assert!(cookie.contains("Path=/"));
    assert!(
        r.header("strict-transport-security").is_none(),
        "自签名模式不发 HSTS"
    );

    let der = r.peer_cert.expect("peer cert");
    let expected = agent_os::tls::fingerprint(h.cert_pem.as_ref().unwrap()).unwrap();
    let got: Vec<String> = Sha256::digest(&der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
    assert_eq!(expected, format!("SHA256:{}", got.join(":")));

    let key = std::fs::metadata(agent_os::tls::SelfSigned::new(h.dir.path()).key_path()).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(key.permissions().mode() & 0o777, 0o600);

    // HTTPS 会话的 Cookie 在明文请求上无效（secure 标记不同），这里直接验证会话可用。
    assert_eq!(c.get("/api/instances").await.status, StatusCode::OK);
}

#[tokio::test]
async fn reloading_with_new_password_ends_old_sessions() {
    let h = Harness::start().await;
    let c = h.admin().await;
    assert_eq!(c.get("/api/instances").await.status, StatusCode::OK);
    let new_hash = admin::hash_password("another-synthetic-password").unwrap();
    let text = config_text(h.dir.path(), &Opts::default()).replace(password_hash(), &new_hash);
    h.state.replace_config(Config::parse(&text).unwrap());
    assert_eq!(
        c.get("/api/instances").await.status,
        StatusCode::UNAUTHORIZED
    );
    let c2 = h.client();
    assert_eq!(
        c2.login(USER, "another-synthetic-password").await.status,
        StatusCode::OK
    );
}

/// 不经过网络，直接把请求交给路由，模拟其他来源地址。
async fn oneshot(h: &Harness, peer: &str, tls: bool, req: Request<Body>) -> (S, Value) {
    let peer: SocketAddr = peer.parse().unwrap();
    let app = admin::router(h.state.clone())
        .layer(axum::Extension(ListenerInfo { tls, local: h.addr }))
        .layer(axum::Extension(ConnectInfo(peer)));
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn plain_http_from_other_hosts_is_refused() {
    let h = Harness::start().await;
    let host = h.addr.to_string();
    let req = Request::get("/api/session")
        .header("host", &host)
        .body(Body::empty())
        .unwrap();
    let (s, v) = oneshot(&h, "192.0.2.10:5555", false, req).await;
    assert_eq!(s, S::BAD_REQUEST);
    assert_eq!(v["error"], "insecure_transport");

    let req = Request::get("/api/session")
        .header("host", &host)
        .body(Body::empty())
        .unwrap();
    let (s, _) = oneshot(&h, "192.0.2.10:5555", true, req).await;
    assert_eq!(s, S::OK, "TLS 连接可以来自任何地址");

    let req = Request::get("/api/session")
        .header("host", &host)
        .body(Body::empty())
        .unwrap();
    let (s, _) = oneshot(&h, "[::ffff:127.0.0.1]:5555", false, req).await;
    assert_eq!(s, S::OK, "映射的回环地址按回环处理");
}

#[tokio::test]
async fn trusted_proxy_forwarding() {
    let h = Harness::with(Opts {
        extra_admin:
            "trusted_proxies = [\"192.0.2.1\"]\npublic_origin = \"https://admin.example.test\"\n"
                .into(),
        ..Opts::default()
    })
    .await;
    let mk = |proto: &str, xff: &str| {
        Request::get("/api/session")
            .header("host", "admin.example.test")
            .header("x-forwarded-proto", proto)
            .header("x-forwarded-for", xff)
            .body(Body::empty())
            .unwrap()
    };
    let (s, v) = oneshot(&h, "192.0.2.1:4000", false, mk("https", "198.51.100.7")).await;
    assert_eq!(s, S::OK, "{v}");
    let (_, v) = oneshot(&h, "192.0.2.1:4000", false, mk("http", "198.51.100.7")).await;
    assert_eq!(v["error"], "insecure_transport");
    // 非可信来源的转发头被忽略。
    let (_, v) = oneshot(&h, "203.0.113.9:4000", false, mk("https", "127.0.0.1")).await;
    assert_eq!(v["error"], "insecure_transport");
}

#[test]
fn example_config_parses() {
    let text = include_str!("../../../configs/agent-os.example.toml");
    let cfg = Config::parse(text).unwrap();
    assert!(
        cfg.admin.startup_problem.is_none(),
        "{:?}",
        cfg.admin.startup_problem
    );
}

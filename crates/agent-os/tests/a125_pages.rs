//! A125：Agent 申请网页端口，登录后的浏览器能打开它做的网页（docs/implementation/pages.md）。
//! 实例用进程启动器，固定地址在截获端里替换成本机回环地址上的测试网站。只用合成数据。

mod common;

use std::net::{SocketAddr, SocketAddrV4};
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_os::relay::Mesh;
use axum::extract::ws::{WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::{any, get};
use common::fake::{fake_key, fake_model};
use common::*;
use futures::{SinkExt, StreamExt};
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// 实例里的测试网站。
async fn site() -> SocketAddr {
    async fn echo(headers: HeaderMap, uri: axum::http::Uri, body: axum::body::Bytes) -> Value2 {
        let h = |n: &str| {
            headers
                .get(n)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let mut out = HeaderMap::new();
        out.append("set-cookie", HeaderValue::from_static("theme=dark; Path=/"));
        out.append(
            "set-cookie",
            HeaderValue::from_static("aos_session=stolen; Path=/"),
        );
        out.insert(
            "strict-transport-security",
            HeaderValue::from_static("max-age=9"),
        );
        let v = json!({
            "uri": uri.to_string(), "cookie": h("cookie"), "host": h("host"),
            "proto": h("x-forwarded-proto"), "for": h("x-forwarded-for"), "bytes": body.len(),
        });
        (out, axum::Json(v))
    }
    type Value2 = (HeaderMap, axum::Json<Value>);
    async fn ws(up: WebSocketUpgrade) -> impl IntoResponse {
        up.on_upgrade(|mut s: WebSocket| async move {
            while let Some(Ok(m)) = s.recv().await {
                if s.send(m).await.is_err() {
                    break;
                }
            }
        })
    }
    /// 先发一条，之后一直不结束。
    async fn events() -> impl IntoResponse {
        let s = futures::stream::once(async { Ok::<_, std::io::Error>("data: 1\n\n") })
            .chain(futures::stream::pending());
        (
            [("content-type", "text/event-stream")],
            axum::body::Body::from_stream(s),
        )
    }
    let app = axum::Router::new()
        .route("/ws", any(ws))
        .route("/events", get(events))
        .fallback(echo)
        .layer(axum::extract::DefaultBodyLimit::disable());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await });
    a
}

/// 各个测试申请的端口互不相同（17800-17899），同时跑时不会互相占用。
async fn harness(tls: &'static str) -> Harness {
    let (_fake, base) = fake_model().await;
    Harness::with(Opts {
        process: true,
        sim_echo: false,
        tls,
        extra: format!(
            "[[model_connections]]\nname = \"fake\"\nmodels = [\"fake-model\"]\nkind = \"openai\"\n\
             base_url = \"{base}\"\napi_key_file = \"{}\"\n",
            fake_key().display()
        ),
        ..Default::default()
    })
    .await
}

fn page_ports(h: &Harness, ports: Option<RangeInclusive<u16>>) {
    let mut cfg = (*h.state.config()).clone();
    cfg.admin.page_ports = ports;
    h.state.replace_config(cfg);
}

async fn create(c: &Client, name: &str, network: &str) -> String {
    let body = json!({"start": true, "model_connection": "fake", "model": "fake-model",
        "runtime": {"base_system": "debian-13", "network": network}});
    let v = c.create(name, body).await;
    let done = c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    v["id"].as_str().unwrap().to_string()
}

async fn operate(c: &Client, id: &str, kind: &str, extra: Value) {
    let mut body = json!({"kind": kind});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let r = c.operate(id, &format!("{kind}-1"), body).await;
    let op = r.body["operation"]["id"]
        .as_str()
        .or(r.body["id"].as_str())
        .unwrap_or_else(|| panic!("{}", r.text))
        .to_string();
    let done = c.wait_op(&op).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
}

/// 实例的 `port` 端口就是 `to`。
fn serve_at(h: &Harness, data: &Path, id: &str, port: u16, to: SocketAddr) {
    let ip = h.state.store.get_instance(id).unwrap().address.unwrap();
    Mesh::for_dir(data).redirect(SocketAddrV4::new(ip.parse().unwrap(), port), to);
}

fn flows(h: &Harness) -> usize {
    h.state
        .ctl
        .node_hub()
        .unwrap()
        .relay()
        .unwrap()
        .flow_count()
}

/// 浏览器：带着 `c` 的登录 Cookie（`login` 为真时）访问完整网址。
async fn visit(c: &Client, url: &str, login: bool, html: bool) -> Resp {
    let mut rb = c.http.get(url);
    if login {
        let cookie = c.cookie.lock().unwrap().clone().unwrap();
        rb = rb.header("cookie", format!("own=1; {cookie}"));
    }
    if html {
        rb = rb.header("accept", "text/html,*/*");
    }
    let jar = c.cookie.lock().unwrap().clone();
    let r = c.send(rb).await;
    *c.cookie.lock().unwrap() = jar;
    r
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a125_page_opens_after_login() {
    let h = harness("self-signed").await;
    let c = h.admin().await;
    let id = create(&c, "报表", "lan").await;
    serve_at(&h, h.dir.path(), &id, 8080, site().await);

    let args = ["port", "open", "8080", "--as", "17800", "--name", "日报"];
    let r = h.cli(&id, &args, "").await;
    assert_eq!(r.code, 0, "{}", r.err);
    let url = r.out.trim_end().to_string();
    assert_eq!(url, "https://127.0.0.1:17800/");
    assert!(r.err.contains("登录管理页后"), "{}", r.err);
    let port = 17800;

    // 没有登录：网页转到管理页，其他请求直接拒绝；实例收不到请求。
    let r = visit(&c, &format!("{url}a?b=1"), false, true).await;
    assert_eq!(r.status, StatusCode::FOUND);
    assert_eq!(
        r.header("location").unwrap(),
        format!("{}/open?port={port}&path=%2Fa%3Fb%3D1", h.origin)
    );
    assert_eq!(
        visit(&c, &url, false, false).await.status,
        StatusCode::UNAUTHORIZED
    );
    // 换个主机名访问（DNS 重绑定）被拒。
    let r = c
        .send(
            c.http
                .get(&url)
                .header("host", format!("evil.example:{port}")),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // 登录后打开：登录 Cookie 不给实例，实例也改不了它。
    let r = visit(&c, &format!("{url}a?b=1"), true, true).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["uri"], "/a?b=1");
    assert_eq!(r.body["cookie"], "own=1");
    assert_eq!(r.body["host"], format!("127.0.0.1:{port}"));
    assert_eq!(r.body["proto"], "https");
    assert_eq!(r.body["for"], "127.0.0.1");
    let set: Vec<_> = r.headers.get_all("set-cookie").iter().collect();
    assert_eq!(set, ["theme=dark; Path=/"]);
    assert!(r.header("strict-transport-security").is_none());

    // 大的上传。
    let cookie = c.cookie.lock().unwrap().clone().unwrap();
    let r = c
        .http
        .post(&url)
        .header("cookie", &cookie)
        .body(vec![7u8; 5_000_000])
        .send()
        .await
        .unwrap();
    assert_eq!(r.json::<Value>().await.unwrap()["bytes"], 5_000_000);

    // 流式输出立刻到达；浏览器关掉后到实例的连接随即关闭。
    let mut r = c
        .http
        .get(format!("{url}events"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(5), r.chunk())
        .await
        .unwrap();
    assert_eq!(&first.unwrap().unwrap()[..], b"data: 1\n\n");
    assert!(flows(&h) > 0);
    drop(r);
    eventually(|| async { flows(&h) == 0 }).await;

    // 注销后不能再打开。
    let r = c.send(c.req(Method::DELETE, "/api/session")).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    *c.cookie.lock().unwrap() = Some(cookie);
    assert_eq!(
        visit(&c, &url, true, false).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a125_websocket_ends_when_port_is_closed() {
    let h = harness("off").await;
    let c = h.admin().await;
    let id = create(&c, "看板", "lan").await;
    serve_at(&h, h.dir.path(), &id, 3000, site().await);
    let args = ["port", "open", "3000", "--as", "17801"];
    let r = h.cli(&id, &args, "").await;
    let url = r.out.trim_end().to_string();
    let cookie = c.cookie.lock().unwrap().clone().unwrap();

    let ws_url = format!("{}ws", url.replace("http://", "ws://"));
    let mut req = ws_url.as_str().into_client_request().unwrap();
    assert!(
        tokio_tungstenite::connect_async(req.clone()).await.is_err(),
        "没有登录"
    );
    req.headers_mut().insert("cookie", cookie.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws.send(Message::Text("hi".into())).await.unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap(),
        Message::Text("hi".into())
    );

    // 管理员在网页上收回：要 CSRF 令牌；连接断开，端口不再监听。
    let path = format!("/api/instances/{id}/ports/3000");
    let r = c
        .send(
            c.bare(Method::DELETE, &path)
                .header("origin", &c.origin)
                .header("cookie", &cookie),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(c.delete(&path, None).await.status, StatusCode::OK);
    let end = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("连接没有断开");
    assert!(!matches!(end, Some(Ok(Message::Text(_)))), "{end:?}");
    let host = url.trim_start_matches("http://").trim_end_matches('/');
    eventually(|| async { tokio::net::TcpStream::connect(host).await.is_err() }).await;
    eventually(|| async { flows(&h) == 0 }).await;
    let r = h.cli(&id, &["port", "close", "3000"], "").await;
    assert_eq!(r.code, 1, "{}", r.err);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a125_port_follows_the_instance() {
    let h = harness("off").await;
    let c = h.admin().await;
    let id = create(&c, "网站", "lan").await;

    // 程序还没启动：先给网址，并说明原因。
    let args = ["port", "open", "8080", "--as", "17802"];
    let r = h.cli(&id, &args, "").await;
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("0.0.0.0"), "{}", r.err);
    let url = r.out.trim_end().to_string();
    let host = url[7..].trim_end_matches('/').to_string();
    let r = visit(&c, &url, true, true).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY);
    assert!(r.text.contains("网站"), "{}", r.text);

    // 重复申请不换端口，可以改名；列表和管理页都看得到。
    serve_at(&h, h.dir.path(), &id, 8080, site().await);
    let r = h
        .cli(&id, &["port", "open", "8080", "--name", "首页"], "")
        .await;
    assert_eq!(r.out.trim_end(), url);
    let r = h.cli(&id, &["port", "list"], "").await;
    assert!(r.out.contains(&url) && r.out.contains("首页"), "{}", r.out);
    let v = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(v["ports"][0]["url"], url);
    assert_eq!(v["ports"][0]["listening"], true);

    // 停止实例时，还开着的连接断开；之后给出说明，再启动后原网址可用。
    let cookie = c.cookie.lock().unwrap().clone().unwrap();
    let mut live = c
        .http
        .get(format!("{url}events"))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    assert!(live.chunk().await.unwrap().is_some());
    operate(&c, &id, "stop", json!({})).await;
    let end = tokio::time::timeout(Duration::from_secs(5), live.chunk())
        .await
        .expect("连接没有断开");
    assert!(!matches!(end, Ok(Some(_))), "{end:?}");
    let r = visit(&c, &url, true, true).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    operate(&c, &id, "start", json!({})).await;
    assert_eq!(visit(&c, &url, true, true).await.status, StatusCode::OK);

    // 重启服务后网址不变。配置里关闭时停用，改回来后恢复。
    let h = h.restart().await;
    let c = h.admin().await;
    eventually(|| async { visit(&c, &url, true, true).await.status == StatusCode::OK }).await;

    page_ports(&h, None);
    eventually(|| async { tokio::net::TcpStream::connect(&host).await.is_err() }).await;
    let r = h.cli(&id, &["port", "open", "8080"], "").await;
    assert_eq!(r.code, 77, "{}", r.err);
    page_ports(&h, Some(1025..=65535));
    assert_eq!(visit(&c, &url, true, true).await.status, StatusCode::OK);

    // 归档时收回。
    operate(&c, &id, "archive", json!({"confirm_name": "网站"})).await;
    eventually(|| async { tokio::net::TcpStream::connect(&host).await.is_err() }).await;
    // 模拟申请已开始、保存晚于归档提交。迟到的请求不能把已释放的端口重新写回。
    assert!(h.state.store.save_port(17802, &id, 8080, "首页").is_err());
    assert!(h.state.store.list_ports().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a125_limits_and_bad_requests() {
    let h = harness("off").await;
    let c = h.admin().await;
    let off = create(&c, "离线", "offline").await;
    let r = h.cli(&off, &["port", "open", "80"], "").await;
    assert_eq!(r.code, 3, "{}", r.err);

    let id = create(&c, "很多", "lan").await;
    for bad in [
        &["port"][..],
        &["port", "open"],
        &["port", "open", "0"],
        &["port", "open", "70000"],
        &["port", "open", "80", "--public", "1"],
        &["port", "list", "--name", "x"],
    ] {
        let r = h.cli(&id, bad, "").await;
        assert_eq!(r.code, 2, "{bad:?} {}", r.err);
        assert!(r.err.contains("agent port open PORT"), "{}", r.err);
    }
    // 写错的循环：到上限后要先收回。
    for p in 1..=100 {
        h.state.store.save_port(1024 + p, &id, p, "").unwrap();
    }
    let args = ["port", "open", "101", "--as", "17803"];
    let r = h.cli(&id, &args, "").await;
    assert_eq!(r.code, 3, "{}", r.err);
    assert_eq!(h.cli(&id, &["port", "close", "3"], "").await.code, 0);
    let r = h.cli(&id, &args, "").await;
    assert_eq!(r.code, 0, "{}", r.err);
}

/// 默认用同一个端口号；不能用时说明原因并给出能用的，由 Agent 用 --as 换。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a125_agent_picks_another_port() {
    let h = harness("off").await;
    let c = h.admin().await;
    let id = create(&c, "甲", "lan").await;
    let other = create(&c, "乙", "lan").await;
    let open = async |id: &str, args: &str| {
        let args: Vec<_> = ["port", "open"]
            .into_iter()
            .chain(args.split(' '))
            .collect();
        h.cli(id, &args, "").await
    };
    let refused = async |id: &str, args: &str, why: &str, next: &str| {
        let r = open(id, args).await;
        assert_eq!((r.code, r.out.as_str()), (3, ""), "{args} {}", r.err);
        assert!(r.err.contains(why) && r.err.contains(next), "{}", r.err);
    };

    let r = open(&id, "17810").await;
    assert_eq!(r.out, "http://127.0.0.1:17810/\n", "{}", r.err);

    // 已经申请过的、别的程序占用的，建议都跳过。
    let busy = tokio::net::TcpListener::bind("127.0.0.1:17811")
        .await
        .unwrap();
    let next = "agent port open 17810 --as 17812";
    refused(&other, "17810", "另一个实例", next).await;
    refused(&other, "17811", "别的程序", "--as 17812").await;
    refused(&id, "5000 --as 17810", "本机 17810 端口", "--as 17812").await;
    refused(&other, "17810 --as 80", "1025-65535", "--as 80").await;
    refused(&other, "80", "1025-65535", "agent port open 80 --as 80").await;
    refused(&other, "6000", "浏览器", "--as 60").await;
    let relay = h.state.config().runtime.network.relay_port.to_string();
    refused(&other, &relay, "Agent OS", "--as").await;
    assert!(h.state.store.instance_ports(&other).unwrap().is_empty());
    let r = open(&other, "17810 --as 17812").await;
    assert_eq!(r.out, "http://127.0.0.1:17812/\n", "{}", r.err);

    // 换端口：旧网址停用，名称留着；换不成时旧网址照常。
    let r = open(&id, "17810 --as 17813 --name 首页").await;
    assert_eq!(r.out, "http://127.0.0.1:17813/\n", "{}", r.err);
    refused(&id, "17810 --as 17811", "别的程序", "--as").await;
    let r = open(&id, "17810").await;
    assert_eq!(r.out, "http://127.0.0.1:17813/\n", "{}", r.err);
    let list = h.cli(&id, &["port", "list"], "").await.out;
    assert!(list.contains(":17813/") && list.contains("首页"), "{list}");
    assert!(!list.contains(":17810/"), "{list}");
    let up = |p: u16| tokio::net::TcpStream::connect(("127.0.0.1", p));
    eventually(|| async { up(17810).await.is_err() }).await;
    assert!(up(17813).await.is_ok());

    // 管理员缩小范围：不影响已有的，新申请只能用范围里的。
    page_ports(&h, Some(17814..=17815));
    assert!(up(17813).await.is_ok());
    refused(&id, "5000", "17814-17815", "--as 17814").await;
    page_ports(&h, Some(17811..=17811));
    refused(&id, "5000", "17811-17811", "--as 端口").await;

    // 重启时端口被占用：注明没有生效，重新申请时说明原因。
    drop(busy);
    h.state.ctl.pages().unwrap().shutdown();
    let busy = loop {
        match tokio::net::TcpListener::bind("127.0.0.1:17813").await {
            Ok(l) => break l,
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    let h = h.restart().await;
    let r = h.cli(&id, &["port", "list"], "").await;
    assert!(r.out.contains("没有生效"), "{}", r.out);
    let r = h.cli(&id, &["port", "open", "17810"], "").await;
    assert_eq!(r.code, 3, "{}", r.err);
    assert!(r.err.contains("别的程序"), "{}", r.err);
    drop(busy);
    let r = h.cli(&id, &["port", "open", "17810"], "").await;
    assert_eq!(r.out, "http://127.0.0.1:17813/\n", "{}", r.err);
}

/// 用完的连接正常关闭，不重置：否则保持长连接的网页服务会反复记错误。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a125_connections_close_cleanly() {
    let h = harness("off").await;
    let c = h.admin().await;
    let id = create(&c, "长连接", "lan").await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    serve_at(&h, h.dir.path(), &id, 8080, l.local_addr().unwrap());
    let ends = Arc::new(Mutex::new(Vec::new()));
    let seen = ends.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match s.read(&mut buf).await {
                        Ok(0) => break seen.lock().unwrap().push("closed".to_string()),
                        Ok(_) => {
                            let r = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                            s.write_all(r).await.unwrap();
                        }
                        Err(e) => break seen.lock().unwrap().push(e.to_string()),
                    }
                }
            });
        }
    });
    let args = ["port", "open", "8080", "--as", "17804"];
    let r = h.cli(&id, &args, "").await;
    let url = r.out.trim_end();
    for _ in 0..3 {
        assert_eq!(visit(&c, url, true, true).await.text, "ok");
    }
    // 申请时试连一次，加上三次请求。
    eventually(|| async { ends.lock().unwrap().len() == 4 }).await;
    assert_eq!(*ends.lock().unwrap(), ["closed"; 4]);
    eventually(|| async { flows(&h) == 0 }).await;
}

#[test]
fn a125_page_ports_config() {
    let cfg = |s: &str| {
        agent_os::config::Config::parse(&format!(
            "[admin]\ntls = \"off\"\nlisten = \"127.0.0.1:7700\"\n{s}"
        ))
        .unwrap()
        .admin
    };
    assert_eq!(cfg("").page_ports, Some(1025..=65535));
    assert_eq!(
        cfg("page_ports = \"9000-9001\"").page_ports,
        Some(9000..=9001)
    );
    assert_eq!(cfg("page_ports = \"off\"").page_ports, None);
    for bad in ["9001-9000", "0-5", "x", "80"] {
        assert!(
            cfg(&format!("page_ports = \"{bad}\""))
                .startup_problem
                .is_some(),
            "{bad}"
        );
    }
}

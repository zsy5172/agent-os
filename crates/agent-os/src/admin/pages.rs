//! 网页端口（pages.md）：Agent 用 `agent port open` 申请 Main 上的一个端口，已登录管理页的
//! 浏览器经它打开实例里的网页。每个端口单独监听，请求核对登录后转给实例。

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version, header};
use axum::response::{Html, IntoResponse, Response};
use axum_server::Handle;
use axum_server::tls_rustls::RustlsConfig;
use hyper_util::rt::TokioIo;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

use super::guard::{ListenerInfo, PageCtx, check_page};
use super::{AppState, ReqCtx, auth};
use crate::config::{PublicOrigin, canonical_ip, default_port, format_authority};
use crate::node::relay::OpenError;
use crate::store::{PortRow, Store};

/// 管理员最近一次打开管理页用的来源，拼给 Agent 的网址用。
const ORIGIN_KEY: &str = "admin_origin";
/// 有记录但没有监听的端口多久再试一次（自定）。
const RETRY: Duration = Duration::from_secs(30);
/// 长连接多久核对一次登录是否还有效（自定）。
const RECHECK: Duration = Duration::from_secs(60);

struct Listener {
    instance: String,
    handles: Vec<Handle<SocketAddr>>,
    cancel: CancellationToken,
}

/// 正在监听的网页端口。地址和证书与管理页相同。
pub struct Pages {
    state: Weak<AppState>,
    tls: Option<RustlsConfig>,
    ips: Vec<IpAddr>,
    admin_port: u16,
    open: Mutex<HashMap<u16, Listener>>,
    /// 申请、收回和同步配置依次进行，锁内没有异步操作。
    pub(crate) gate: Mutex<()>,
}

impl Pages {
    /// 按数据库里的记录开始监听，并登记到 `Control`。`addrs` 是管理页实际监听的地址。
    pub fn start(
        state: &Arc<AppState>,
        tls: Option<RustlsConfig>,
        addrs: &[SocketAddr],
    ) -> Arc<Self> {
        let me = Arc::new(Self {
            state: Arc::downgrade(state),
            tls,
            ips: addrs.iter().map(SocketAddr::ip).collect(),
            admin_port: addrs.first().map_or(0, SocketAddr::port),
            open: Mutex::default(),
            gate: Default::default(),
        });
        me.apply(false);
        state.ctl.set_pages(me.clone());
        // 实例归档时记录已经删除，这里停止监听。启动时端口暂时被占用的，之后再试。
        let mut changes = state.store.subscribe();
        let weak = Arc::downgrade(&me);
        tokio::spawn(async move {
            let mut retry = tokio::time::interval(RETRY);
            retry.tick().await;
            loop {
                let changed = tokio::select! {
                    _ = retry.tick() => {
                        let Some(me) = weak.upgrade() else { return };
                        me.apply(true);
                        continue;
                    }
                    r = changes.recv() => match r {
                        Ok(crate::store::Notice::State { instance }) => Some(instance),
                        Ok(_) => continue,
                        Err(RecvError::Lagged(_)) => None,
                        Err(RecvError::Closed) => return,
                    },
                };
                let Some(me) = weak.upgrade() else { return };
                // 申请时先监听、后写记录，两步之间不能清理。
                let _gate = me.gate.lock().unwrap();
                me.sweep(changed.as_deref());
            }
        });
        me
    }

    /// 按配置监听已有的记录；`page_ports = "off"` 时全部停下，记录留着。
    /// `again` 是定时重试，不再重复警告。
    pub(super) fn apply(&self, again: bool) {
        let _gate = self.gate.lock().unwrap();
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if state.config().admin.page_ports.is_none() {
            return self.shutdown();
        }
        for r in state.store.list_ports().unwrap_or_default() {
            if let Err(e) = self.listen(r.port, &r.instance_id)
                && !again
            {
                tracing::warn!("网页端口 {} 不能监听，之后再试：{e}", r.port);
            }
        }
    }

    /// 在管理页的各个地址上占用 `port`。没有 IPv6 之类的地址跳过，一个都不行才算失败。
    fn bind(&self, port: u16) -> io::Result<Vec<std::net::TcpListener>> {
        let mut sockets = Vec::new();
        let mut last = io::Error::other("管理页没有监听地址");
        for ip in &self.ips {
            match crate::service::bind(SocketAddr::new(*ip, port)) {
                Ok(l) => sockets.push(l),
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Err(e),
                Err(e) => last = e,
            }
        }
        if sockets.is_empty() {
            return Err(last);
        }
        Ok(sockets)
    }

    /// 现在有没有程序占用 `port`。
    pub fn free(&self, port: u16) -> bool {
        self.bind(port).is_ok()
    }

    /// 在 `port` 上提供 `instance` 的网页。已为同一实例监听时什么也不做。
    pub fn listen(&self, port: u16, instance: &str) -> io::Result<()> {
        let state = self
            .state
            .upgrade()
            .ok_or_else(|| io::Error::other("服务正在停止"))?;
        let mut open = self.open.lock().unwrap();
        if open.get(&port).is_some_and(|l| l.instance == instance) {
            return Ok(());
        }
        // 前一实例的归档通知可能尚未处理。先断开旧连接，再为新实例监听。
        if let Some(previous) = open.remove(&port) {
            previous.stop();
        }
        let sockets = self.bind(port)?;
        let cancel = CancellationToken::new();
        let mut handles = Vec::new();
        for l in sockets {
            let local = l.local_addr()?;
            l.set_nonblocking(true)?;
            let app = axum::Router::new()
                .fallback(serve)
                .with_state(Page {
                    state: state.clone(),
                    instance: instance.to_owned(),
                    port,
                    admin_port: self.admin_port,
                    cancel: cancel.clone(),
                })
                .layer(axum::Extension(ListenerInfo {
                    tls: self.tls.is_some(),
                    local,
                }))
                .into_make_service_with_connect_info::<SocketAddr>();
            let handle = Handle::new();
            handles.push(handle.clone());
            let server = axum_server::from_tcp(l)?;
            let tls = self.tls.clone();
            tokio::spawn(async move {
                let r = match tls {
                    Some(cfg) => {
                        let acceptor = axum_server::tls_rustls::RustlsAcceptor::new(cfg);
                        server.acceptor(acceptor).handle(handle).serve(app).await
                    }
                    None => server.handle(handle).serve(app).await,
                };
                if let Err(e) = r {
                    tracing::error!("网页端口 {port} 停止：{e}");
                }
            });
        }
        open.insert(
            port,
            Listener {
                instance: instance.to_string(),
                handles,
                cancel,
            },
        );
        Ok(())
    }

    pub fn listening(&self, port: u16) -> bool {
        self.open.lock().unwrap().contains_key(&port)
    }

    /// 停止监听，断开这个端口上的全部连接。
    pub fn close(&self, port: u16) {
        if let Some(l) = self.open.lock().unwrap().remove(&port) {
            l.stop();
        }
    }

    pub fn shutdown(&self) {
        for (_, l) in self.open.lock().unwrap().drain() {
            l.stop();
        }
    }

    /// 停掉记录已经不在的端口。`instance` 为空时检查全部。
    fn sweep(&self, instance: Option<&str>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let ports: Vec<u16> = self
            .open
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, l)| instance.is_none_or(|i| i == l.instance))
            .map(|(p, _)| *p)
            .collect();
        for p in ports {
            if matches!(state.store.get_port(p), Ok(None)) {
                self.close(p);
            }
        }
    }

    /// 给用户的网址：主机取管理员最近打开管理页用的，没有记录时按配置和本机地址推出。
    pub fn url(&self, port: u16) -> String {
        let (scheme, host) = self.host();
        let authority = format_authority(&host, port, default_port(&scheme));
        format!("{scheme}://{authority}/")
    }

    fn host(&self) -> (String, String) {
        if let Some(state) = self.state.upgrade() {
            let known = &state.config().admin.public_origin;
            let last = last_origin(&state.store).filter(|o| {
                known.is_empty()
                    || known
                        .iter()
                        .any(|k| k.scheme == o.scheme && k.host == o.host)
            });
            if let Some(o) = last.or_else(|| known.first().cloned()) {
                return (o.scheme, o.host);
            }
        }
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        let fixed = self
            .ips
            .iter()
            .find(|ip| !ip.is_unspecified() && !ip.is_loopback());
        let any = self.ips.iter().any(IpAddr::is_unspecified);
        let ip = fixed
            .copied()
            .or_else(|| any.then(outward_ip).flatten())
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        (scheme.into(), ip.to_string())
    }
}

impl Listener {
    fn stop(self) {
        self.cancel.cancel();
        for h in self.handles {
            h.shutdown();
        }
    }
}

/// 默认路由所在网卡的地址。UDP 的 connect 只选路由，不发送数据。
fn outward_ip() -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    Some(s.local_addr().ok()?.ip())
}

fn last_origin(store: &Store) -> Option<PublicOrigin> {
    PublicOrigin::parse(&store.setting(ORIGIN_KEY).ok()??).ok()
}

/// 记下管理员打开管理页用的来源。经回环地址访问（例如 SSH 转发）时不记。
pub(super) fn remember_origin(store: &Store, ctx: &ReqCtx) {
    let Ok(o) = PublicOrigin::parse(&ctx.origin) else {
        return;
    };
    let loopback = |ip: IpAddr| canonical_ip(ip).is_loopback();
    if o.host.parse().is_ok_and(loopback) || o.host == "localhost" {
        return;
    }
    if store.setting(ORIGIN_KEY).ok().flatten().as_ref() == Some(&ctx.origin) {
        return;
    }
    if let Err(e) = store.set_setting(ORIGIN_KEY, &ctx.origin) {
        tracing::warn!("保存管理页地址失败：{e}");
    }
}

#[derive(Clone)]
struct Page {
    state: Arc<AppState>,
    instance: String,
    port: u16,
    admin_port: u16,
    cancel: CancellationToken,
}

async fn serve(State(page): State<Page>, req: Request) -> Response {
    let cfg = page.state.config();
    let seen = match check_page(&cfg.admin, &req, page.port) {
        Ok(s) => s,
        Err(e) => return message(e.status, &e.message),
    };
    if cfg.admin.credentials.is_none() {
        return message(
            StatusCode::SERVICE_UNAVAILABLE,
            &auth::not_configured(&page.state).message,
        );
    }
    match auth::current_session(&page.state, req.headers(), &seen.ctx) {
        Ok(Some(_)) => {}
        Ok(None) => return page.ask_login(&req, &seen),
        Err(e) => return message(e.status, &e.message),
    }
    let row = match page.state.store.get_port(page.port) {
        Ok(Some(r)) if r.instance_id == page.instance && !page.cancel.is_cancelled() => r,
        Ok(_) => return message(StatusCode::NOT_FOUND, "这个端口已经收回。"),
        Err(e) => return message(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    page.forward(req, &seen, &row).await
}

impl Page {
    /// 没有登录：打开网页时转到管理页的 `/open`，登录后回到这里；其他请求返回 401。
    /// 从别的网站点进来时浏览器不带 `SameSite=Strict` 的 Cookie，经管理页转一次就会带上。
    fn ask_login(&self, req: &Request, seen: &PageCtx) -> Response {
        let get = |n: &str| req.headers().get(n).and_then(|v| v.to_str().ok());
        let page = req.method() == Method::GET
            && get("accept").is_some_and(|a| a.contains("text/html"))
            && get("sec-fetch-dest").is_none_or(|d| d == "document");
        if !page {
            return message(StatusCode::UNAUTHORIZED, "请先登录管理页。");
        }
        let path = req.uri().path_and_query().map_or("/", |p| p.as_str());
        let target = reqwest::Url::parse_with_params(
            &format!("{}/open", self.admin_origin(seen)),
            [("port", self.port.to_string().as_str()), ("path", path)],
        );
        match target {
            Ok(u) => (
                StatusCode::FOUND,
                [
                    (header::LOCATION, u.to_string()),
                    (header::CACHE_CONTROL, "no-store".into()),
                ],
            )
                .into_response(),
            Err(_) => message(StatusCode::UNAUTHORIZED, "请先登录管理页。"),
        }
    }

    /// 管理页在同一主机上的来源。
    fn admin_origin(&self, seen: &PageCtx) -> String {
        let same = |o: &PublicOrigin| o.scheme == seen.scheme && o.host == seen.host;
        let known = self.state.config().admin.public_origin.clone();
        known
            .into_iter()
            .find(same)
            .or_else(|| last_origin(&self.state.store).filter(same))
            .map(|o| o.origin())
            .unwrap_or_else(|| {
                let port = default_port(seen.scheme);
                let authority = format_authority(&seen.host, self.admin_port, port);
                format!("{}://{authority}", seen.scheme)
            })
    }

    async fn forward(&self, mut req: Request, seen: &PageCtx, row: &PortRow) -> Response {
        let name = self
            .state
            .store
            .get_instance(&row.instance_id)
            .map(|i| i.name)
            .unwrap_or_default();
        let Some(relay) = self.state.ctl.node_hub().and_then(|h| h.relay()) else {
            return message(StatusCode::SERVICE_UNAVAILABLE, "服务还没有准备好。");
        };
        let conn = match relay.open(&row.instance_id, row.target).await {
            Ok(c) => c,
            Err(OpenError::Stopped) => {
                return message(
                    StatusCode::SERVICE_UNAVAILABLE,
                    &format!("“{name}”没有运行，启动后再打开。"),
                );
            }
            Err(OpenError::Failed(e)) => {
                return message(
                    StatusCode::BAD_GATEWAY,
                    &format!(
                        "“{name}”的 {} 端口打不开：{e}。程序可能还没启动，或者只监听了 127.0.0.1。",
                        row.target
                    ),
                );
            }
        };
        let bad = |e: hyper::Error| {
            message(
                StatusCode::BAD_GATEWAY,
                &format!("“{name}”的 {} 端口没有返回网页：{e}", row.target),
            )
        };

        let session = req.headers().clone();
        let upgrade = upgrade_of(req.headers());
        let browser = upgrade.is_some().then(|| hyper::upgrade::on(&mut req));
        let (mut parts, body) = req.into_parts();
        parts.version = Version::HTTP_11;
        parts.uri = parts
            .uri
            .path_and_query()
            .map_or("/", |p| p.as_str())
            .parse()
            .unwrap_or_default();
        request_headers(&mut parts.headers, seen, upgrade.as_ref());

        let (mut tx, driver) = match hyper::client::conn::http1::handshake(TokioIo::new(conn)).await
        {
            Ok(x) => x,
            Err(e) => return bad(e),
        };
        tokio::spawn(async move {
            let _ = driver.with_upgrades().await;
        });
        let mut resp = match tx.send_request(Request::from_parts(parts, body)).await {
            Ok(r) => r,
            Err(e) => return bad(e),
        };
        if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
            response_headers(resp.headers_mut(), None);
            return resp.map(Body::new);
        }
        let Some(browser) = browser else {
            return message(StatusCode::BAD_GATEWAY, "实例返回了没有请求的协议切换。");
        };
        let app = hyper::upgrade::on(&mut resp);
        let (state, cancel, ctx) = (self.state.clone(), self.cancel.clone(), seen.ctx.clone());
        tokio::spawn(async move {
            let Ok((b, a)) = tokio::try_join!(browser, app) else {
                return;
            };
            let (mut b, mut a) = (TokioIo::new(b), TokioIo::new(a));
            let logged_out = async {
                loop {
                    tokio::time::sleep(RECHECK).await;
                    if !auth::session_alive(&state, &session, &ctx) {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut b, &mut a) => {}
                _ = cancel.cancelled() => {}
                _ = logged_out => {}
            }
        });
        let upgrade = upgrade_of(resp.headers());
        response_headers(resp.headers_mut(), upgrade.as_ref());
        resp.map(|_| Body::empty())
    }
}

/// `Connection: upgrade` 时要切换的协议。
fn upgrade_of(h: &HeaderMap) -> Option<HeaderValue> {
    let on = h
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|t| t.trim().eq_ignore_ascii_case("upgrade"));
    on.then(|| h.get(header::UPGRADE).cloned()).flatten()
}

/// 去掉只对一段连接有效的头；要切换协议时重新写上。
fn hop_by_hop(h: &mut HeaderMap, upgrade: Option<&HeaderValue>) {
    let listed: Vec<HeaderName> = h
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|t| t.trim().parse().ok())
        .collect();
    for n in listed {
        h.remove(n);
    }
    for n in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        h.remove(n);
    }
    if let Some(u) = upgrade {
        h.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        h.insert(header::UPGRADE, u.clone());
    }
}

fn is_session_cookie(pair: &str) -> bool {
    // 没有名字的 Cookie（`=aos_session=…`）发回来时与真名无法区分。
    let pair = pair.trim_start_matches(|c: char| c == '=' || c.is_whitespace());
    let name = pair.split('=').next().unwrap_or_default().trim();
    name == auth::SECURE_COOKIE || name == auth::PLAIN_COOKIE
}

/// 管理页和网页同一主机，浏览器会把登录 Cookie 一起发来：不能交给实例。
fn request_headers(h: &mut HeaderMap, seen: &PageCtx, upgrade: Option<&HeaderValue>) {
    hop_by_hop(h, upgrade);
    let kept: Vec<&[u8]> = h
        .get_all(header::COOKIE)
        .iter()
        .flat_map(|v| v.as_bytes().split(|b| *b == b';'))
        .map(<[u8]>::trim_ascii)
        .filter(|p| !p.is_empty() && !is_session_cookie(&String::from_utf8_lossy(p)))
        .collect();
    let cookie = kept.join(&b"; "[..]);
    h.remove(header::COOKIE);
    if !cookie.is_empty()
        && let Ok(v) = HeaderValue::from_bytes(&cookie)
    {
        h.insert(header::COOKIE, v);
    }
    for n in ["forwarded", "x-real-ip", "expect"] {
        h.remove(n);
    }
    let mut set = |n: &'static str, v: &str| {
        if let Ok(v) = HeaderValue::from_str(v) {
            h.insert(n, v);
        }
    };
    set("host", &seen.authority);
    set("x-forwarded-host", &seen.authority);
    set("x-forwarded-proto", seen.scheme);
    set("x-forwarded-for", &seen.ctx.client_ip.to_string());
}

/// 实例的网页不能改动管理页的登录 Cookie，也不能设置影响整个主机的头。
fn response_headers(h: &mut HeaderMap, upgrade: Option<&HeaderValue>) {
    hop_by_hop(h, upgrade);
    h.remove(header::STRICT_TRANSPORT_SECURITY);
    h.remove("clear-site-data");
    let cookies: Vec<HeaderValue> = h.get_all(header::SET_COOKIE).iter().cloned().collect();
    h.remove(header::SET_COOKIE);
    for c in cookies {
        if !is_session_cookie(&String::from_utf8_lossy(c.as_bytes())) {
            h.append(header::SET_COOKIE, c);
        }
    }
}

/// Main 自己给出的说明页。
fn message(status: StatusCode, text: &str) -> Response {
    let text = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let html = format!(
        "<!doctype html><html lang=\"zh-CN\"><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width\"><title>Agent OS</title>\
         <p>{text}</p></html>"
    );
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Html(html),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(list: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in list {
            h.append(k.parse::<HeaderName>().unwrap(), v.parse().unwrap());
        }
        h
    }

    fn seen() -> PageCtx {
        PageCtx {
            ctx: ReqCtx {
                https: true,
                client_ip: "198.51.100.7".parse().unwrap(),
                origin: "https://192.0.2.10:7801".into(),
            },
            scheme: "https",
            host: "192.0.2.10".into(),
            authority: "192.0.2.10:7801".into(),
        }
    }

    #[test]
    fn login_cookie_never_reaches_the_instance() {
        let mut h = headers(&[
            ("cookie", "a=1; __Host-aos_session=secret; b=2"),
            ("cookie", "aos_session=secret"),
            ("x-forwarded-for", "203.0.113.9"),
            ("x-real-ip", "203.0.113.9"),
            ("connection", "keep-alive, x-private"),
            ("x-private", "1"),
        ]);
        request_headers(&mut h, &seen(), None);
        assert_eq!(h.get_all("cookie").iter().count(), 1);
        assert_eq!(h["cookie"], "a=1; b=2");
        assert_eq!(h["host"], "192.0.2.10:7801");
        assert_eq!(h["x-forwarded-for"], "198.51.100.7");
        assert_eq!(h["x-forwarded-proto"], "https");
        for n in ["x-real-ip", "connection", "x-private"] {
            assert!(!h.contains_key(n), "{n}");
        }
    }

    #[test]
    fn instance_cannot_touch_host_wide_state() {
        let mut h = headers(&[
            ("set-cookie", "__Host-aos_session=evil; Path=/; Secure"),
            ("set-cookie", " aos_session =evil"),
            ("set-cookie", "=aos_session=evil"),
            ("set-cookie", "theme=dark; Path=/"),
            ("strict-transport-security", "max-age=1"),
            ("clear-site-data", "\"cookies\""),
            ("transfer-encoding", "chunked"),
        ]);
        response_headers(&mut h, None);
        let left: Vec<_> = h.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        assert_eq!(
            left,
            vec![("set-cookie", "theme=dark; Path=/".parse().unwrap())]
        );
    }

    #[test]
    fn upgrade_survives_hop_by_hop_cleanup() {
        let mut h = headers(&[
            ("connection", "keep-alive, Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-key", "k"),
        ]);
        let u = upgrade_of(&h);
        request_headers(&mut h, &seen(), u.as_ref());
        assert_eq!(h["connection"], "upgrade");
        assert_eq!(h["upgrade"], "websocket");
        assert_eq!(h["sec-websocket-key"], "k");
        assert!(upgrade_of(&headers(&[("upgrade", "h2c")])).is_none());
    }
}

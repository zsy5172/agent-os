//! 每个请求的来源校验：协议判断、来源地址、`Host` 与 `Origin`，以及安全响应头（16）。

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use super::{ApiError, AppState};
use crate::config::{
    AdminConfig, TlsMode, canonical_ip, default_port, format_authority, split_authority,
};

pub const CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; connect-src 'self'; worker-src 'self'; manifest-src 'self'; frame-ancestors 'none'";

/// 监听器的属性，由 `serve` 注入。
#[derive(Debug, Clone, Copy)]
pub struct ListenerInfo {
    pub tls: bool,
    pub local: SocketAddr,
}

/// 校验后的请求上下文。
#[derive(Debug, Clone)]
pub struct ReqCtx {
    pub https: bool,
    pub client_ip: IpAddr,
    /// 本次请求应当来自的 `Origin`。
    pub origin: String,
}

pub fn is_mutating(m: &Method) -> bool {
    !matches!(*m, Method::GET | Method::HEAD | Method::OPTIONS)
}

pub async fn guard(State(state): State<Arc<AppState>>, mut req: Request, next: Next) -> Response {
    let cfg = state.config();
    let is_api = req.uri().path().starts_with("/api/") || req.uri().path() == "/api";
    let res = check(&cfg.admin, &req);
    let hsts = matches!(cfg.admin.tls, TlsMode::Files { .. });
    let mut resp = match res {
        Ok(ctx) => {
            let https = ctx.https;
            req.extensions_mut().insert(ctx);
            let mut r = next.run(req).await;
            if hsts && https {
                r.headers_mut().insert(
                    header::STRICT_TRANSPORT_SECURITY,
                    HeaderValue::from_static("max-age=31536000"),
                );
            }
            r
        }
        Err(e) => e.into_response(),
    };
    let h = resp.headers_mut();
    // Send both the common policy and any stricter route policy (e.g. media sandbox).
    h.append(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    if is_api {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    resp
}

/// 从连接和代理头里认出的协议、来源地址，和请求的 `Host`。
struct Seen {
    https: bool,
    scheme: &'static str,
    client_ip: IpAddr,
    host: String,
    port: u16,
    via_proxy: bool,
    listener: ListenerInfo,
}

fn seen(cfg: &AdminConfig, req: &Request) -> Result<Seen, ApiError> {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| canonical_ip(c.0.ip()))
        .ok_or_else(|| ApiError::internal("缺少连接信息"))?;
    let listener = req
        .extensions()
        .get::<ListenerInfo>()
        .copied()
        .ok_or_else(|| ApiError::internal("缺少监听器信息"))?;
    let headers = req.headers();
    let via_proxy = !listener.tls && cfg.is_trusted_proxy(peer);

    let https = if listener.tls {
        true
    } else if via_proxy {
        match single(headers, "x-forwarded-proto")?.map(|s| s.trim().to_ascii_lowercase()) {
            Some(p) if p == "https" => true,
            Some(p) if p == "http" => false,
            Some(_) => {
                return Err(ApiError::bad_request(
                    "bad_forwarded",
                    "X-Forwarded-Proto 无效",
                ));
            }
            None => false,
        }
    } else {
        false
    };
    let client_ip = if via_proxy {
        forwarded_client(cfg, headers)?.unwrap_or(peer)
    } else {
        peer
    };
    if !https && !client_ip.is_loopback() {
        return Err(ApiError::bad_request(
            "insecure_transport",
            "明文 HTTP 只接受本机回环地址的访问，请使用 HTTPS",
        ));
    }

    let scheme = if https { "https" } else { "http" };
    let host = request_host(req)?;
    let (h, port) = split_authority(&host, default_port(scheme))
        .ok_or_else(|| ApiError::bad_request("bad_host", "Host 无效"))?;
    Ok(Seen {
        https,
        scheme,
        client_ip,
        host: h,
        port,
        via_proxy,
        listener,
    })
}

/// 没有设置 `public_origin` 时，`Host` 只能是 IP 地址。
fn ip_host(h: &str) -> Result<IpAddr, ApiError> {
    h.parse()
        .map_err(|_| ApiError::bad_request("bad_host", "未设置 public_origin 时只接受 IP 地址访问"))
}

/// 网页端口（pages.md）上的请求：主机与管理页相同，端口就是这个端口。
pub(super) fn check_page(cfg: &AdminConfig, req: &Request, port: u16) -> Result<PageCtx, ApiError> {
    let s = seen(cfg, req)?;
    if cfg.public_origin.is_empty() {
        ip_host(&s.host)?;
    } else if !cfg
        .public_origin
        .iter()
        .any(|o| o.scheme == s.scheme && o.host == s.host)
    {
        return Err(ApiError::bad_request(
            "bad_host",
            "Host 不在 public_origin 中",
        ));
    }
    if s.port != port {
        return Err(ApiError::bad_request(
            "bad_host",
            "Host 的端口与网页端口不一致",
        ));
    }
    let authority = format_authority(&s.host, port, default_port(s.scheme));
    Ok(PageCtx {
        ctx: ReqCtx {
            https: s.https,
            client_ip: s.client_ip,
            origin: format!("{}://{authority}", s.scheme),
        },
        scheme: s.scheme,
        host: s.host,
        authority,
    })
}

pub(super) struct PageCtx {
    pub ctx: ReqCtx,
    pub scheme: &'static str,
    /// 不带端口的主机名或地址。
    pub host: String,
    /// 转给实例的 `Host`。
    pub authority: String,
}

fn check(cfg: &AdminConfig, req: &Request) -> Result<ReqCtx, ApiError> {
    let Seen {
        https,
        scheme,
        client_ip,
        host: h,
        port,
        via_proxy,
        listener,
    } = seen(cfg, req)?;
    let headers = req.headers();
    let origin = if cfg.public_origin.is_empty() {
        let ip = ip_host(&h)?;
        if !via_proxy && port != listener.local.port() {
            return Err(ApiError::bad_request(
                "bad_host",
                "Host 的端口与监听端口不一致",
            ));
        }
        format!(
            "{scheme}://{}",
            format_authority(&ip.to_string(), port, default_port(scheme))
        )
    } else {
        let o = cfg
            .public_origin
            .iter()
            .find(|o| o.scheme == scheme && o.host == h && o.port == port)
            .ok_or_else(|| ApiError::bad_request("bad_host", "Host 不在 public_origin 中"))?;
        o.origin()
    };

    if is_mutating(req.method()) || req.uri().path() == "/api/live" {
        let got = single(headers, "origin")?.ok_or_else(|| {
            ApiError::new(StatusCode::FORBIDDEN, "bad_origin", "修改请求缺少 Origin")
        })?;
        if !got.eq_ignore_ascii_case(&origin) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "bad_origin",
                "Origin 与访问地址不一致",
            ));
        }
    }
    Ok(ReqCtx {
        https,
        client_ip,
        origin,
    })
}

/// 读取最多出现一次的头。
fn single<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ApiError> {
    let mut it = headers.get_all(name).iter();
    let first = it.next();
    if it.next().is_some() {
        return Err(ApiError::bad_request(
            "duplicate_header",
            format!("{name} 重复"),
        ));
    }
    match first {
        None => Ok(None),
        Some(v) => v
            .to_str()
            .map(Some)
            .map_err(|_| ApiError::bad_request("bad_header", format!("{name} 无效"))),
    }
}

/// `Host` 与 HTTP/2 的 `:authority` 只能有一个值，同时存在时必须相同。
fn request_host(req: &Request) -> Result<String, ApiError> {
    let host = single(req.headers(), "host")?.map(str::to_ascii_lowercase);
    let authority = req
        .uri()
        .authority()
        .map(|a| a.as_str().to_ascii_lowercase());
    match (host, authority) {
        (Some(h), Some(a)) if h != a => Err(ApiError::bad_request(
            "bad_host",
            "Host 与 :authority 不一致",
        )),
        (Some(h), _) => Ok(h),
        (None, Some(a)) => Ok(a),
        (None, None) => Err(ApiError::bad_request("bad_host", "缺少 Host")),
    }
}

/// 从右向左跳过可信代理，取第一个外部地址。
fn forwarded_client(cfg: &AdminConfig, headers: &HeaderMap) -> Result<Option<IpAddr>, ApiError> {
    let mut addrs = Vec::new();
    for v in headers.get_all("x-forwarded-for") {
        let s = v
            .to_str()
            .map_err(|_| ApiError::bad_request("bad_forwarded", "X-Forwarded-For 无效"))?;
        for part in s.split(',') {
            let ip: IpAddr = part
                .trim()
                .parse()
                .map_err(|_| ApiError::bad_request("bad_forwarded", "X-Forwarded-For 无效"))?;
            addrs.push(canonical_ip(ip));
        }
    }
    Ok(addrs
        .into_iter()
        .rev()
        .find(|ip| !cfg.is_trusted_proxy(*ip)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A05：请求目标只能有一个。HTTP/2 的 `:authority` 与 `Host` 不同、`Host` 重复或缺失时拒绝。
    #[test]
    fn one_request_target() {
        let req = |uri: &str, hosts: &[&str]| {
            let mut b = Request::builder().uri(uri);
            for h in hosts {
                b = b.header("host", *h);
            }
            request_host(&b.body(axum::body::Body::empty()).unwrap())
        };
        assert_eq!(req("/", &["Box.example:7700"]).unwrap(), "box.example:7700");
        let h2 = "https://box.example:7700/api/me";
        assert_eq!(req(h2, &[]).unwrap(), "box.example:7700");
        assert_eq!(req(h2, &["BOX.example:7700"]).unwrap(), "box.example:7700");
        for bad in [
            req(h2, &["other.example:7700"]),
            req(h2, &["box.example"]),
            req("/", &["box.example", "box.example"]),
            req("/", &["box.example", "other.example"]),
            req("/", &[]),
        ] {
            let status = bad.unwrap_err().into_response().status();
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
    }
}

//! 飞书开放平台的 HTTP 接口：令牌、机器人信息、长连接地址、发信、资源下载和错误分类
//! （im-entry.md“飞书适配器”）。

use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::im::adapter::AdapterError;

/// 令牌剩余不足 30 分钟时刷新（22）。
const TOKEN_MARGIN: Duration = Duration::from_secs(30 * 60);
/// 令牌失效的错误码，刷新后重试一次。
const TOKEN_INVALID: &[i64] = &[99991661, 99991663];
/// 富文本超过 30 KB 时改发纯文本（22）。
pub const POST_MAX: usize = 30 * 1024;

/// 服务端下发的长连接参数，单位秒。
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ClientConfig {
    #[serde(default)]
    pub reconnect_count: i64,
    #[serde(default)]
    pub reconnect_interval: u64,
    #[serde(default)]
    pub reconnect_nonce: u64,
    #[serde(default)]
    pub ping_interval: u64,
}

impl Default for ClientConfig {
    /// oapi-sdk-go 的默认值。
    fn default() -> Self {
        Self {
            reconnect_count: -1,
            reconnect_interval: 120,
            reconnect_nonce: 30,
            ping_interval: 120,
        }
    }
}

impl ClientConfig {
    /// 用服务端给出的非零值覆盖。
    pub fn merge(&mut self, other: &ClientConfig) {
        if other.ping_interval > 0 {
            self.ping_interval = other.ping_interval;
        }
        if other.reconnect_interval > 0 {
            self.reconnect_interval = other.reconnect_interval;
        }
        self.reconnect_nonce = other.reconnect_nonce;
        self.reconnect_count = other.reconnect_count;
    }
}

pub struct Api {
    base: String,
    app_id: String,
    app_secret: String,
    http: reqwest::Client,
    token: tokio::sync::Mutex<Option<(String, Instant)>>,
}

/// 一次发信的结果，便于 `send` 按方式解释错误码。
pub enum Reply {
    Ok(Value),
    Err(AdapterError),
}

impl Api {
    pub fn new(base: &str, app_id: &str, app_secret: &str) -> Self {
        let base = base.trim_end_matches('/').to_string();
        let mut b = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("agent-os/", env!("CARGO_PKG_VERSION")));
        if is_loopback(&base) {
            b = b.no_proxy();
        }
        Self {
            base,
            app_id: app_id.to_string(),
            app_secret: app_secret.to_string(),
            http: b.build().expect("reqwest client"),
            token: tokio::sync::Mutex::new(None),
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// 取 `tenant_access_token`，剩余不足 30 分钟时刷新。`force` 时一定重取。
    pub async fn token(&self, force: bool) -> Result<String, AdapterError> {
        let mut t = self.token.lock().await;
        if !force
            && let Some((tok, exp)) = t.as_ref()
            && exp.saturating_duration_since(Instant::now()) > TOKEN_MARGIN
        {
            return Ok(tok.clone());
        }
        let resp = self
            .http
            .post(format!(
                "{}/open-apis/auth/v3/tenant_access_token/internal",
                self.base
            ))
            .json(&json!({"app_id": self.app_id, "app_secret": self.app_secret}))
            .send()
            .await
            .map_err(|e| AdapterError::Transient(format!("取令牌失败：{}", e.without_url())))?;
        let status = resp.status();
        let v: Value = resp
            .json()
            .await
            .map_err(|_| AdapterError::Transient(format!("取令牌失败：HTTP {status}")))?;
        let code = v["code"].as_i64().unwrap_or(-1);
        if code != 0 {
            if status.is_server_error() {
                return Err(AdapterError::Transient(format!(
                    "取令牌失败：HTTP {status}"
                )));
            }
            return Err(AdapterError::Auth(format!(
                "取令牌失败：{code} {}",
                v["msg"].as_str().unwrap_or("")
            )));
        }
        let tok = v["tenant_access_token"]
            .as_str()
            .ok_or_else(|| AdapterError::Transient("令牌响应缺少 tenant_access_token".into()))?
            .to_string();
        let expire = v["expire"].as_u64().unwrap_or(7200);
        *t = Some((tok.clone(), Instant::now() + Duration::from_secs(expire)));
        Ok(tok)
    }

    /// 机器人的 `open_id`。
    pub async fn bot_open_id(&self) -> Result<String, AdapterError> {
        let v = self
            .call(reqwest::Method::GET, "/open-apis/bot/v3/info", None)
            .await;
        match v {
            Reply::Ok(v) => v["bot"]["open_id"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| AdapterError::Transient("机器人信息缺少 open_id".into())),
            Reply::Err(AdapterError::Permanent { code }) => {
                Err(AdapterError::Auth(format!("取机器人信息失败：{code}")))
            }
            Reply::Err(e) => Err(e),
        }
    }

    /// 取长连接地址和参数。
    pub async fn endpoint(&self) -> Result<(String, Option<ClientConfig>), AdapterError> {
        let resp = self
            .http
            .post(format!("{}/callback/ws/endpoint", self.base))
            .header("locale", "zh")
            .json(&json!({"AppID": self.app_id, "AppSecret": self.app_secret}))
            .send()
            .await
            .map_err(|e| {
                AdapterError::Transient(format!("取长连接地址失败：{}", e.without_url()))
            })?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(AdapterError::Transient(format!(
                "取长连接地址失败：HTTP {status}"
            )));
        }
        let code = v["code"].as_i64().unwrap_or(-1);
        let msg = v["msg"].as_str().unwrap_or("").to_string();
        match code {
            0 => {}
            1 | 1000040343 => {
                return Err(AdapterError::Transient(format!(
                    "取长连接地址失败：平台繁忙（{code}）"
                )));
            }
            1000040350 => {
                return Err(AdapterError::Transient(
                    "取长连接地址失败：这个应用的长连接数已达上限".into(),
                ));
            }
            _ => {
                return Err(AdapterError::Auth(format!(
                    "取长连接地址失败：{code} {msg}"
                )));
            }
        }
        let url = v["data"]["URL"]
            .as_str()
            .filter(|u| !u.is_empty())
            .ok_or_else(|| AdapterError::Transient("长连接地址为空".into()))?
            .to_string();
        let cfg = serde_json::from_value(v["data"]["ClientConfig"].clone()).ok();
        Ok((url, cfg))
    }

    /// 调用开放平台接口。令牌失效时刷新重试一次。错误码按 im-entry.md 分类。
    pub async fn call(&self, method: reqwest::Method, path: &str, body: Option<&Value>) -> Reply {
        for attempt in 0..2 {
            let tok = match self.token(attempt > 0).await {
                Ok(t) => t,
                Err(AdapterError::Auth(m)) => return Reply::Err(AdapterError::Transient(m)),
                Err(e) => return Reply::Err(e),
            };
            let mut req = self
                .http
                .request(method.clone(), format!("{}{}", self.base, path))
                .bearer_auth(&tok);
            if let Some(b) = body {
                req = req.json(b);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) if e.is_connect() || e.is_builder() => {
                    return Reply::Err(AdapterError::Transient(e.without_url().to_string()));
                }
                Err(e) => return Reply::Err(AdapterError::Unknown(e.without_url().to_string())),
            };
            let status = resp.status();
            let reset = retry_after(resp.headers());
            let v: Value = match resp.json().await {
                Ok(v) => v,
                Err(_) if status.is_server_error() => {
                    return Reply::Err(AdapterError::Unknown(format!("HTTP {status}")));
                }
                Err(_) if status == reqwest::StatusCode::TOO_MANY_REQUESTS => {
                    return Reply::Err(AdapterError::RateLimited { retry_after: reset });
                }
                Err(_) => {
                    return Reply::Err(AdapterError::Permanent {
                        code: format!("http_{}", status.as_u16()),
                    });
                }
            };
            let code = v["code"].as_i64().unwrap_or(-1);
            if code == 0 && status.is_success() {
                return Reply::Ok(v);
            }
            if TOKEN_INVALID.contains(&code) && attempt == 0 {
                continue;
            }
            return Reply::Err(classify(status, code, reset));
        }
        Reply::Err(AdapterError::Transient("令牌失效".into()))
    }

    /// 下载消息中的资源，流式写入 `dest`。
    pub async fn download(
        &self,
        message_id: &str,
        key: &str,
        kind: &str,
        limit: i64,
        dest: &mut (dyn AsyncWrite + Unpin + Send),
    ) -> Result<(), AdapterError> {
        let path = format!(
            "/open-apis/im/v1/messages/{}/resources/{}?type={}",
            enc(message_id),
            enc(key),
            kind
        );
        for attempt in 0..2 {
            let tok = self.token(attempt > 0).await.map_err(|e| match e {
                AdapterError::Auth(m) => AdapterError::Transient(m),
                e => e,
            })?;
            let resp = self
                .http
                .get(format!("{}{}", self.base, path))
                .bearer_auth(&tok)
                .send()
                .await
                .map_err(|e| AdapterError::Transient(e.without_url().to_string()))?;
            let status = resp.status();
            let is_json = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|c| c.starts_with("application/json"));
            if !status.is_success() || is_json {
                let reset = retry_after(resp.headers());
                let v: Value = resp.json().await.unwrap_or(Value::Null);
                let code = v["code"].as_i64().unwrap_or(-1);
                if TOKEN_INVALID.contains(&code) && attempt == 0 {
                    continue;
                }
                return Err(match classify(status, code, reset) {
                    AdapterError::Unknown(m) => AdapterError::Transient(m),
                    e => e,
                });
            }
            if resp
                .content_length()
                .is_some_and(|n| n > limit.max(0) as u64)
            {
                return Err(AdapterError::Permanent {
                    code: "too_large".into(),
                });
            }
            let mut stream = resp.bytes_stream();
            let mut total: i64 = 0;
            while let Some(chunk) = stream.next().await {
                let chunk =
                    chunk.map_err(|e| AdapterError::Transient(e.without_url().to_string()))?;
                total += chunk.len() as i64;
                if total > limit {
                    return Err(AdapterError::Permanent {
                        code: "too_large".into(),
                    });
                }
                dest.write_all(&chunk).await.map_err(|e| {
                    if crate::im::attach::is_too_large(&e) {
                        AdapterError::Permanent {
                            code: "too_large".into(),
                        }
                    } else {
                        AdapterError::Transient(e.to_string())
                    }
                })?;
            }
            return Ok(());
        }
        Err(AdapterError::Transient("令牌失效".into()))
    }
}

/// 按 HTTP 状态和错误码分类（im-entry.md“错误分类”）。
pub fn classify(status: reqwest::StatusCode, code: i64, reset: Option<Duration>) -> AdapterError {
    match code {
        230020 | 99991400 => AdapterError::RateLimited { retry_after: reset },
        230072 | 230075 => AdapterError::UpdateExhausted,
        _ if status == reqwest::StatusCode::TOO_MANY_REQUESTS => {
            AdapterError::RateLimited { retry_after: reset }
        }
        _ if status.is_server_error() => AdapterError::Unknown(format!("HTTP {status}，{code}")),
        -1 => AdapterError::Permanent {
            code: format!("http_{}", status.as_u16()),
        },
        c => AdapterError::Permanent {
            code: c.to_string(),
        },
    }
}

/// `x-ogw-ratelimit-reset`：距离限流重置的秒数。
fn retry_after(h: &reqwest::header::HeaderMap) -> Option<Duration> {
    h.get("x-ogw-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| Duration::from_secs(s.clamp(1, 600)))
}

/// 路径段编码：平台 ID 只含字母、数字、`_` 和 `-`，其余字符按百分号编码。
pub fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(crate) fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| match u.host_str() {
        Some("localhost") => true,
        Some(h) => h
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    })
}

/// 发信正文：富文本的 `md` 段落，超过 30 KB 改纯文本。返回 `(msg_type, content)`。
pub fn content(text: &str) -> (&'static str, String) {
    let post = json!({"zh_cn": {"content": [[{"tag": "md", "text": text}]]}}).to_string();
    if post.len() <= POST_MAX {
        ("post", post)
    } else {
        ("text", json!({"text": text}).to_string())
    }
}

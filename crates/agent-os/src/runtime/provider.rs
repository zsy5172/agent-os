//! 模型接口适配（04）：`openai` 为 chat completions，`anthropic` 为 messages。
//! 只请求一个候选，不使用流式。密钥只在发起请求时读取，不进入日志、会话记录或
//! 接口响应（05）。

use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{ModelConnection, ProviderKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub system: String,
    pub messages: Vec<(Role, String)>,
    pub max_tokens: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

#[derive(Debug, Clone)]
pub enum Outcome {
    /// 完整的回答正文。
    Text(String, Usage),
    /// 长度截断，不执行（A07）。
    Truncated(Usage),
    /// 提供方拒绝回答。
    Refused(Usage),
    /// 没有正文。
    Empty(Usage),
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ProviderError {
    /// 连接失败、超时、5xx、429：退避重试。
    #[error("{message}")]
    Retryable {
        message: String,
        retry_after: Option<Duration>,
    },
    /// 上下文超长：压缩后重试一次。
    #[error("上下文超长：{0}")]
    ContextTooLong(String),
    /// 其他错误：写失败记录，不重发。
    #[error("{0}")]
    Fatal(String),
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) fn read_key(conn: &ModelConnection) -> Result<String, ProviderError> {
    if let Some(var) = &conn.api_key_env {
        return std::env::var(var)
            .ok()
            .filter(|k| !k.trim().is_empty())
            .map(|k| k.trim().to_string())
            .ok_or_else(|| {
                ProviderError::Fatal(format!(
                    "模型连接 {} 的密钥环境变量 {var} 未设置",
                    conn.name
                ))
            });
    }
    if let Some(path) = &conn.api_key_file {
        return std::fs::read_to_string(path)
            .ok()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                ProviderError::Fatal(format!(
                    "模型连接 {} 的密钥文件 {} 无法读取",
                    conn.name,
                    path.display()
                ))
            });
    }
    Err(ProviderError::Fatal(format!(
        "模型连接 {} 没有配置密钥（api_key_env 或 api_key_file）",
        conn.name
    )))
}

fn is_loopback(url: &str) -> bool {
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

pub struct Client {
    proxied: reqwest::Client,
    direct: reqwest::Client,
}

impl Client {
    pub fn new() -> anyhow::Result<Self> {
        let build = |direct: bool| {
            let mut b = reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .connect_timeout(Duration::from_secs(30))
                .user_agent(concat!("agent-os/", env!("CARGO_PKG_VERSION")));
            if direct {
                b = b.no_proxy();
            }
            b.build()
        };
        Ok(Self {
            proxied: build(false)?,
            direct: build(true)?,
        })
    }

    fn http(&self, url: &str) -> &reqwest::Client {
        if is_loopback(url) {
            &self.direct
        } else {
            &self.proxied
        }
    }

    pub async fn complete(
        &self,
        conn: &ModelConnection,
        model: &str,
        req: &ChatRequest,
    ) -> Result<Outcome, ProviderError> {
        let base = conn
            .base_url
            .as_deref()
            .ok_or_else(|| {
                ProviderError::Fatal(format!("模型连接 {} 没有配置 base_url", conn.name))
            })?
            .trim_end_matches('/');
        let key = read_key(conn)?;
        let (url, body) = match conn.kind {
            ProviderKind::Openai => (format!("{base}/chat/completions"), openai_body(model, req)),
            ProviderKind::Anthropic => (format!("{base}/messages"), anthropic_body(model, req)),
        };
        let mut rb = self.http(&url).post(&url).json(&body);
        rb = match conn.kind {
            ProviderKind::Openai => rb.bearer_auth(&key),
            ProviderKind::Anthropic => rb
                .header("x-api-key", &key)
                .header("anthropic-version", "2023-06-01"),
        };
        let resp = rb.send().await.map_err(|e| ProviderError::Retryable {
            message: format!("请求失败：{}", without_url(e)),
            retry_after: None,
        })?;
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let text = resp.text().await.map_err(|e| ProviderError::Retryable {
            message: format!("读取响应失败：{}", without_url(e)),
            retry_after: None,
        })?;
        if !status.is_success() {
            let detail: String = text.chars().take(500).collect();
            if status.as_u16() == 429 || status.is_server_error() {
                return Err(ProviderError::Retryable {
                    message: format!("HTTP {status}: {detail}"),
                    retry_after,
                });
            }
            let lower = detail.to_lowercase();
            if lower.contains("context") && (lower.contains("length") || lower.contains("long"))
                || lower.contains("too many tokens")
                || lower.contains("prompt is too long")
            {
                return Err(ProviderError::ContextTooLong(format!("HTTP {status}")));
            }
            return Err(ProviderError::Fatal(format!("HTTP {status}: {detail}")));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|_| ProviderError::Fatal("响应不是 JSON".into()))?;
        Ok(match conn.kind {
            ProviderKind::Openai => parse_openai(&v),
            ProviderKind::Anthropic => parse_anthropic(&v),
        })
    }
}

/// reqwest 的错误信息可能带完整地址；地址不含密钥，但仍只保留错误类型。
fn without_url(e: reqwest::Error) -> String {
    let kind = if e.is_timeout() {
        "超时"
    } else if e.is_connect() {
        "无法连接"
    } else {
        "网络错误"
    };
    format!("{kind}（{}）", e.without_url())
}

fn openai_body(model: &str, req: &ChatRequest) -> Value {
    let mut messages = vec![json!({"role": "system", "content": req.system})];
    for (role, text) in &req.messages {
        messages.push(json!({
            "role": match role { Role::User => "user", Role::Assistant => "assistant" },
            "content": text,
        }));
    }
    json!({
        "model": model,
        "messages": messages,
        "max_tokens": req.max_tokens,
        "n": 1,
        "stream": false,
    })
}

fn anthropic_body(model: &str, req: &ChatRequest) -> Value {
    let messages: Vec<Value> = req
        .messages
        .iter()
        .map(|(role, text)| {
            json!({
                "role": match role { Role::User => "user", Role::Assistant => "assistant" },
                "content": text,
            })
        })
        .collect();
    json!({
        "model": model,
        "system": req.system,
        "messages": messages,
        "max_tokens": req.max_tokens,
    })
}

fn parse_openai(v: &Value) -> Outcome {
    let usage = Usage {
        input_tokens: v["usage"]["prompt_tokens"].as_u64(),
        output_tokens: v["usage"]["completion_tokens"].as_u64(),
    };
    let choice = &v["choices"][0];
    let text = choice["message"]["content"].as_str().unwrap_or("");
    match choice["finish_reason"].as_str() {
        Some("length") => return Outcome::Truncated(usage),
        Some("content_filter") => return Outcome::Refused(usage),
        _ => {}
    }
    if choice["message"]["refusal"]
        .as_str()
        .is_some_and(|r| !r.is_empty())
    {
        return Outcome::Refused(usage);
    }
    if text.trim().is_empty() {
        Outcome::Empty(usage)
    } else {
        Outcome::Text(text.to_string(), usage)
    }
}

fn parse_anthropic(v: &Value) -> Outcome {
    let usage = Usage {
        input_tokens: v["usage"]["input_tokens"].as_u64(),
        output_tokens: v["usage"]["output_tokens"].as_u64(),
    };
    match v["stop_reason"].as_str() {
        Some("max_tokens") => return Outcome::Truncated(usage),
        Some("refusal") => return Outcome::Refused(usage),
        _ => {}
    }
    let mut text = String::new();
    for b in v["content"].as_array().into_iter().flatten() {
        if b["type"] == "text" {
            text.push_str(b["text"].as_str().unwrap_or(""));
        }
    }
    if text.trim().is_empty() {
        Outcome::Empty(usage)
    } else {
        Outcome::Text(text, usage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_shapes() {
        let o = parse_openai(&json!({
            "choices": [{"message": {"content": "echo hi\n"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 3}
        }));
        assert!(matches!(o, Outcome::Text(t, _) if t == "echo hi\n"));
        let o = parse_openai(
            &json!({"choices": [{"message": {"content": "ec"}, "finish_reason": "length"}]}),
        );
        assert!(matches!(o, Outcome::Truncated(_)));
        let o = parse_anthropic(&json!({
            "content": [{"type": "text", "text": "ls"}, {"type": "text", "text": " -l"}],
            "stop_reason": "end_turn"
        }));
        assert!(matches!(o, Outcome::Text(t, _) if t == "ls -l"));
        let o = parse_anthropic(&json!({"content": [], "stop_reason": "refusal"}));
        assert!(matches!(o, Outcome::Refused(_)));
        assert!(is_loopback("http://127.0.0.1:9/v1"));
        assert!(!is_loopback("https://api.example.test/v1"));
    }
}

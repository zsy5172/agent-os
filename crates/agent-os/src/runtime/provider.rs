//! 模型接口适配（04）：`openai` 为 chat completions，`anthropic` 为 messages，
//! `responses` 为 Responses（按输出项与消息阶段读取，01）。只请求一个候选，不使用
//! 流式。按模型开启时只注册一个 `bash` 工具（01）。密钥只在发起请求时读取，不进入
//! 日志、会话记录或接口响应（05）。

use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{ModelConnection, ProviderKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

/// 一条对话消息。`call` 在 assistant 消息上是这条脚本的 `bash` 调用 ID，在 user
/// 消息上是这段终端记录回答的调用；`phase` 只用于 assistant 消息（Responses）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub text: String,
    pub call: Option<String>,
    pub phase: Option<String>,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            text: text.into(),
            call: None,
            phase: None,
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            text: text.into(),
            call: None,
            phase: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub system: String,
    pub messages: Vec<Message>,
    pub max_tokens: u64,
    /// 注册单一 `bash` 工具（01）。关闭时带调用 ID 的脚本按普通文本重放。
    pub bash_tool: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

/// 一次生成得到的脚本。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Script {
    pub body: String,
    /// `bash` 工具调用 ID。
    pub call: Option<String>,
    /// Responses 消息阶段，只在回答带阶段字段时有值。
    pub phase: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Kind {
    /// 可执行的脚本。
    Script(Script),
    /// 长度截断，不执行（A07）。
    Truncated,
    /// 提供方拒绝回答。
    Refused,
    /// 没有正文（工具模式下没有工具调用）。
    Empty,
    /// 协议冲突，不执行（01）。
    Conflict(String),
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub kind: Kind,
    pub usage: Usage,
    /// Responses `commentary` 阶段的文本：只记录，不执行。
    pub commentary: Option<String>,
    /// 工具模式下与调用一起出现的普通文本：只记录，不执行。
    pub text: Option<String>,
}

impl Outcome {
    fn new(kind: Kind, usage: Usage) -> Self {
        Self {
            kind,
            usage,
            commentary: None,
            text: None,
        }
    }

    /// 普通文本回答。
    pub fn plain(body: impl Into<String>, usage: Usage) -> Self {
        Self::new(
            Kind::Script(Script {
                body: body.into(),
                ..Default::default()
            }),
            usage,
        )
    }

    /// 摘要请求等只要正文的场合。
    pub fn into_text(self) -> Option<String> {
        match self.kind {
            Kind::Script(s) => Some(s.body),
            _ => None,
        }
    }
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
            ProviderKind::Responses => (format!("{base}/responses"), responses_body(model, req)),
        };
        let mut rb = self.http(&url).post(&url).json(&body);
        rb = match conn.kind {
            ProviderKind::Openai | ProviderKind::Responses => rb.bearer_auth(&key),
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
            ProviderKind::Openai => parse_openai(&v, req.bash_tool),
            ProviderKind::Anthropic => parse_anthropic(&v, req.bash_tool),
            ProviderKind::Responses => parse_responses(&v, req.bash_tool),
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

const TOOL: &str = "bash";
const TOOL_DESCRIPTION: &str = "在终端执行一段 Bash 脚本。script 是脚本原文，与直接回答脚本相同。";

fn tool_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {"script": {"type": "string"}},
        "required": ["script"],
        "additionalProperties": false,
    })
}

fn tool_arguments(body: &str) -> String {
    json!({"script": body}).to_string()
}

/// 重放时实际使用的调用 ID：只有开启工具时才按工具调用重放。
fn call_of(req: &ChatRequest, m: &Message) -> Option<String> {
    if req.bash_tool { m.call.clone() } else { None }
}

fn openai_body(model: &str, req: &ChatRequest) -> Value {
    let mut messages = vec![json!({"role": "system", "content": req.system})];
    for m in &req.messages {
        messages.push(match (m.role, call_of(req, m)) {
            (Role::Assistant, Some(id)) => json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": {"name": TOOL, "arguments": tool_arguments(&m.text)},
                }],
            }),
            (Role::User, Some(id)) => {
                json!({"role": "tool", "tool_call_id": id, "content": m.text})
            }
            (Role::User, None) => json!({"role": "user", "content": m.text}),
            (Role::Assistant, None) => json!({"role": "assistant", "content": m.text}),
        });
    }
    let mut body = json!({
        "model": model,
        "messages": messages,
        "max_tokens": req.max_tokens,
        "n": 1,
        "stream": false,
    });
    if req.bash_tool {
        body["tools"] = json!([{
            "type": "function",
            "function": {"name": TOOL, "description": TOOL_DESCRIPTION, "parameters": tool_parameters()},
        }]);
        body["tool_choice"] = json!("auto");
        body["parallel_tool_calls"] = json!(false);
    }
    body
}

fn anthropic_body(model: &str, req: &ChatRequest) -> Value {
    let messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| match (m.role, call_of(req, m)) {
            (Role::Assistant, Some(id)) => json!({
                "role": "assistant",
                "content": [{"type": "tool_use", "id": id, "name": TOOL, "input": {"script": m.text}}],
            }),
            (Role::User, Some(id)) => json!({
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": id, "content": m.text}],
            }),
            (Role::User, None) => json!({"role": "user", "content": m.text}),
            (Role::Assistant, None) => json!({"role": "assistant", "content": m.text}),
        })
        .collect();
    let mut body = json!({
        "model": model,
        "system": req.system,
        "messages": messages,
        "max_tokens": req.max_tokens,
    });
    if req.bash_tool {
        body["tools"] = json!([{
            "name": TOOL,
            "description": TOOL_DESCRIPTION,
            "input_schema": tool_parameters(),
        }]);
        body["tool_choice"] = json!({"type": "auto", "disable_parallel_tool_use": true});
    }
    body
}

fn responses_body(model: &str, req: &ChatRequest) -> Value {
    let mut input = Vec::new();
    for m in &req.messages {
        input.push(match (m.role, call_of(req, m)) {
            (Role::Assistant, Some(id)) => json!({
                "type": "function_call",
                "call_id": id,
                "name": TOOL,
                "arguments": tool_arguments(&m.text),
            }),
            (Role::User, Some(id)) => json!({
                "type": "function_call_output",
                "call_id": id,
                "output": m.text,
            }),
            (Role::User, None) => json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": m.text}],
            }),
            (Role::Assistant, None) => {
                let mut v = json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": m.text}],
                });
                if let Some(p) = &m.phase {
                    v["phase"] = json!(p);
                }
                v
            }
        });
    }
    let mut body = json!({
        "model": model,
        "instructions": req.system,
        "input": input,
        "max_output_tokens": req.max_tokens,
        "store": false,
        "stream": false,
    });
    if req.bash_tool {
        body["tools"] = json!([{
            "type": "function",
            "name": TOOL,
            "description": TOOL_DESCRIPTION,
            "parameters": tool_parameters(),
        }]);
        body["tool_choice"] = json!("auto");
        body["parallel_tool_calls"] = json!(false);
    }
    body
}

/// 一次工具调用：名字、调用 ID 和参数（JSON 文本或已解析的对象）。
struct Call<'a> {
    name: &'a str,
    id: &'a str,
    args: Result<Value, ()>,
}

/// 工具模式下的判定（01）：恰好一次 `bash` 调用且参数只含字符串 `script`。
fn tool_outcome(calls: &[Call], text: String, usage: Usage) -> Outcome {
    let text = (!text.trim().is_empty()).then_some(text);
    let kind = match calls {
        [] => Kind::Empty,
        [c] if c.name != TOOL => Kind::Conflict(format!("工具名不是 bash：{}", c.name)),
        [c] => match &c.args {
            Ok(Value::Object(o))
                if o.len() == 1 && o.get("script").is_some_and(Value::is_string) =>
            {
                Kind::Script(Script {
                    body: o["script"].as_str().unwrap_or("").to_string(),
                    call: Some(c.id.to_string()),
                    phase: None,
                })
            }
            _ => Kind::Conflict("bash 调用的参数不是只含字符串 script 的对象".into()),
        },
        _ => Kind::Conflict(format!("一次回答里有 {} 次工具调用", calls.len())),
    };
    Outcome {
        text,
        ..Outcome::new(kind, usage)
    }
}

fn parse_args(v: &Value) -> Result<Value, ()> {
    match v {
        Value::String(s) => serde_json::from_str(s).map_err(|_| ()),
        _ => Err(()),
    }
}

fn text_outcome(text: String, usage: Usage) -> Outcome {
    if text.trim().is_empty() {
        Outcome::new(Kind::Empty, usage)
    } else {
        Outcome::plain(text, usage)
    }
}

fn parse_openai(v: &Value, tool: bool) -> Outcome {
    let usage = Usage {
        input_tokens: v["usage"]["prompt_tokens"].as_u64(),
        output_tokens: v["usage"]["completion_tokens"].as_u64(),
    };
    let choice = &v["choices"][0];
    let text = choice["message"]["content"].as_str().unwrap_or("");
    match choice["finish_reason"].as_str() {
        Some("length") => return Outcome::new(Kind::Truncated, usage),
        Some("content_filter") => return Outcome::new(Kind::Refused, usage),
        _ => {}
    }
    if choice["message"]["refusal"]
        .as_str()
        .is_some_and(|r| !r.is_empty())
    {
        return Outcome::new(Kind::Refused, usage);
    }
    if !tool {
        return text_outcome(text.to_string(), usage);
    }
    let calls: Vec<Call> = choice["message"]["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| Call {
            name: c["function"]["name"].as_str().unwrap_or(""),
            id: c["id"].as_str().unwrap_or(""),
            args: parse_args(&c["function"]["arguments"]),
        })
        .collect();
    tool_outcome(&calls, text.to_string(), usage)
}

fn parse_anthropic(v: &Value, tool: bool) -> Outcome {
    let usage = Usage {
        input_tokens: v["usage"]["input_tokens"].as_u64(),
        output_tokens: v["usage"]["output_tokens"].as_u64(),
    };
    match v["stop_reason"].as_str() {
        Some("max_tokens") => return Outcome::new(Kind::Truncated, usage),
        Some("refusal") => return Outcome::new(Kind::Refused, usage),
        _ => {}
    }
    let mut text = String::new();
    let mut calls = Vec::new();
    for b in v["content"].as_array().into_iter().flatten() {
        if b["type"] == "text" {
            text.push_str(b["text"].as_str().unwrap_or(""));
        } else if b["type"] == "tool_use" {
            calls.push(Call {
                name: b["name"].as_str().unwrap_or(""),
                id: b["id"].as_str().unwrap_or(""),
                args: Ok(b["input"].clone()),
            });
        }
    }
    if tool {
        tool_outcome(&calls, text, usage)
    } else {
        text_outcome(text, usage)
    }
}

/// Responses（01 通道映射）：逐项读取 `output`，不用 `output_text` 聚合字段。
fn parse_responses(v: &Value, tool: bool) -> Outcome {
    let usage = Usage {
        input_tokens: v["usage"]["input_tokens"].as_u64(),
        output_tokens: v["usage"]["output_tokens"].as_u64(),
    };
    if v["status"] == "incomplete" {
        return match v["incomplete_details"]["reason"].as_str() {
            Some("max_output_tokens") => Outcome::new(Kind::Truncated, usage),
            Some("content_filter") => Outcome::new(Kind::Refused, usage),
            other => Outcome::new(
                Kind::Conflict(format!("回答未完成：{}", other.unwrap_or("原因未知"))),
                usage,
            ),
        };
    }
    // (阶段, 正文)；含 refusal 片段的消息项直接记为拒绝。
    let mut messages: Vec<(Option<&str>, String)> = Vec::new();
    let mut calls = Vec::new();
    for item in v["output"].as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("message") => {
                let mut text = String::new();
                for part in item["content"].as_array().into_iter().flatten() {
                    match part["type"].as_str() {
                        Some("output_text") => text.push_str(part["text"].as_str().unwrap_or("")),
                        Some("refusal") => return Outcome::new(Kind::Refused, usage),
                        _ => {}
                    }
                }
                messages.push((item["phase"].as_str(), text));
            }
            Some("function_call") => calls.push(Call {
                name: item["name"].as_str().unwrap_or(""),
                id: item["call_id"].as_str().unwrap_or(""),
                args: parse_args(&item["arguments"]),
            }),
            Some("reasoning") => {}
            Some(other) if other.ends_with("_call") => {
                return Outcome::new(
                    Kind::Conflict(format!("未注册的工具调用项：{other}")),
                    usage,
                );
            }
            _ => {}
        }
    }
    let phased = messages.iter().any(|(p, _)| p.is_some());
    let commentary: Vec<&str> = messages
        .iter()
        .filter(|(p, _)| *p == Some("commentary"))
        .map(|(_, t)| t.as_str())
        .collect();
    let commentary = (!commentary.is_empty()).then(|| commentary.join("\n"));
    let mut out = if tool {
        // 工具模式：脚本来自调用；阶段只用于区分说明文字。
        let text: Vec<&str> = messages
            .iter()
            .filter(|(p, _)| *p != Some("commentary"))
            .map(|(_, t)| t.as_str())
            .collect();
        tool_outcome(&calls, text.join("\n"), usage)
    } else if !calls.is_empty() {
        Outcome::new(Kind::Conflict("没有注册工具时出现了工具调用".into()), usage)
    } else if phased {
        let finals: Vec<&String> = messages
            .iter()
            .filter(|(p, _)| *p == Some("final_answer"))
            .map(|(_, t)| t)
            .collect();
        match finals.as_slice() {
            [] => Outcome::new(Kind::Empty, usage),
            [t] if t.trim().is_empty() => Outcome::new(Kind::Empty, usage),
            [t] => Outcome::new(
                Kind::Script(Script {
                    body: (*t).clone(),
                    call: None,
                    phase: Some("final_answer".into()),
                }),
                usage,
            ),
            _ => Outcome::new(
                Kind::Conflict(format!("一次回答里有 {} 个 final_answer 项", finals.len())),
                usage,
            ),
        }
    } else {
        match messages.as_slice() {
            [] => Outcome::new(Kind::Empty, usage),
            [(_, t)] => text_outcome(t.clone(), usage),
            _ => Outcome::new(
                Kind::Conflict(format!("没有阶段字段时有 {} 个 message 项", messages.len())),
                usage,
            ),
        }
    };
    out.commentary = commentary;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(o: &Outcome) -> Option<&Script> {
        match &o.kind {
            Kind::Script(s) => Some(s),
            _ => None,
        }
    }

    fn body(o: &Outcome) -> Option<&str> {
        script(o).map(|s| s.body.as_str())
    }

    fn conflict(o: &Outcome) -> bool {
        matches!(o.kind, Kind::Conflict(_))
    }

    #[test]
    fn parses_both_shapes() {
        let o = parse_openai(
            &json!({
                "choices": [{"message": {"content": "echo hi\n"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 3}
            }),
            false,
        );
        assert_eq!(body(&o), Some("echo hi\n"));
        assert_eq!(o.usage.output_tokens, Some(3));
        let o = parse_openai(
            &json!({"choices": [{"message": {"content": "ec"}, "finish_reason": "length"}]}),
            false,
        );
        assert!(matches!(o.kind, Kind::Truncated));
        let o = parse_anthropic(
            &json!({
                "content": [{"type": "text", "text": "ls"}, {"type": "text", "text": " -l"}],
                "stop_reason": "end_turn"
            }),
            false,
        );
        assert_eq!(body(&o), Some("ls -l"));
        let o = parse_anthropic(&json!({"content": [], "stop_reason": "refusal"}), false);
        assert!(matches!(o.kind, Kind::Refused));
        assert!(is_loopback("http://127.0.0.1:9/v1"));
        assert!(!is_loopback("https://api.example.test/v1"));
    }

    fn msg(phase: Option<&str>, parts: Value) -> Value {
        let mut v = json!({"type": "message", "role": "assistant", "content": parts});
        if let Some(p) = phase {
            v["phase"] = json!(p);
        }
        v
    }

    fn resp(output: Vec<Value>) -> Value {
        json!({
            "status": "completed",
            "output": output,
            "output_text": "不应读取这个聚合字段",
            "usage": {"input_tokens": 7, "output_tokens": 2}
        })
    }

    fn text_part(t: &str) -> Value {
        json!({"type": "output_text", "text": t})
    }

    /// 01：没有阶段字段时取唯一的 message 项，片段按顺序拼接，不用聚合字段。
    #[test]
    fn responses_without_phase() {
        let o = parse_responses(
            &resp(vec![
                json!({"type": "reasoning", "summary": []}),
                msg(None, json!([text_part("echo "), text_part("hi\n")])),
            ]),
            false,
        );
        let s = script(&o).unwrap();
        assert_eq!(s.body, "echo hi\n");
        assert_eq!(s.phase, None);
        assert_eq!(o.usage.input_tokens, Some(7));
        assert_eq!(o.commentary, None);

        let two = parse_responses(
            &resp(vec![
                msg(None, json!([text_part("a")])),
                msg(None, json!([text_part("b")])),
            ]),
            false,
        );
        assert!(conflict(&two));
        let none = parse_responses(&resp(vec![]), false);
        assert!(matches!(none.kind, Kind::Empty));
    }

    /// 01：有阶段字段时 final_answer 是脚本，commentary 只记录。
    #[test]
    fn responses_with_phase() {
        let o = parse_responses(
            &resp(vec![
                msg(Some("commentary"), json!([text_part("先看看目录")])),
                msg(Some("final_answer"), json!([text_part("ls\n")])),
            ]),
            false,
        );
        let s = script(&o).unwrap();
        assert_eq!(s.body, "ls\n");
        assert_eq!(s.phase.as_deref(), Some("final_answer"));
        assert_eq!(o.commentary.as_deref(), Some("先看看目录"));

        let only_commentary = parse_responses(
            &resp(vec![msg(Some("commentary"), json!([text_part("想一想")]))]),
            false,
        );
        assert!(matches!(only_commentary.kind, Kind::Empty));
        assert_eq!(only_commentary.commentary.as_deref(), Some("想一想"));

        let two = parse_responses(
            &resp(vec![
                msg(Some("final_answer"), json!([text_part("a")])),
                msg(Some("final_answer"), json!([text_part("b")])),
            ]),
            false,
        );
        assert!(conflict(&two));
    }

    #[test]
    fn responses_incomplete_refusal_and_stray_calls() {
        let trunc = json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": []});
        assert!(matches!(
            parse_responses(&trunc, false).kind,
            Kind::Truncated
        ));
        let filt = json!({"status": "incomplete", "incomplete_details": {"reason": "content_filter"}, "output": []});
        assert!(matches!(parse_responses(&filt, false).kind, Kind::Refused));
        let other =
            json!({"status": "incomplete", "incomplete_details": {"reason": "x"}, "output": []});
        assert!(conflict(&parse_responses(&other, false)));
        let refused = resp(vec![msg(
            None,
            json!([{"type": "refusal", "refusal": "不行"}]),
        )]);
        assert!(matches!(
            parse_responses(&refused, false).kind,
            Kind::Refused
        ));
        let stray = resp(vec![
            json!({"type": "function_call", "call_id": "c", "name": "bash", "arguments": "{}"}),
        ]);
        assert!(conflict(&parse_responses(&stray, false)));
        let builtin = resp(vec![json!({"type": "web_search_call", "id": "w"})]);
        assert!(conflict(&parse_responses(&builtin, true)));
    }

    /// 01：工具模式下恰好一次 bash 调用才执行；文本只记录。三种接口一致。
    #[test]
    fn tool_calls_in_all_three_shapes() {
        let args = r#"{"script":"echo hi\n"}"#;
        let oa = |calls: Value, content: Value| {
            parse_openai(
                &json!({"choices": [{"message": {"content": content, "tool_calls": calls}, "finish_reason": "tool_calls"}]}),
                true,
            )
        };
        let call = |id: &str, name: &str, a: &str| json!({"id": id, "type": "function", "function": {"name": name, "arguments": a}});
        let o = oa(json!([call("c1", "bash", args)]), json!("我来看看"));
        let s = script(&o).unwrap();
        assert_eq!(
            (s.body.as_str(), s.call.as_deref()),
            ("echo hi\n", Some("c1"))
        );
        assert_eq!(o.text.as_deref(), Some("我来看看"));
        assert!(matches!(
            oa(json!(null), json!("只有文字")).kind,
            Kind::Empty
        ));
        assert!(conflict(&oa(
            json!([call("a", "bash", args), call("b", "bash", args)]),
            json!(null)
        )));
        assert!(conflict(&oa(json!([call("a", "sh", args)]), json!(null))));
        assert!(conflict(&oa(
            json!([call("a", "bash", "not json")]),
            json!(null)
        )));
        assert!(conflict(&oa(
            json!([call("a", "bash", r#"{"script":"x","cwd":"/"}"#)]),
            json!(null)
        )));
        assert!(conflict(&oa(
            json!([call("a", "bash", r#"{"script":1}"#)]),
            json!(null)
        )));
        // 未开启工具时只看正文。
        let plain = parse_openai(
            &json!({"choices": [{"message": {"content": "ls", "tool_calls": [call("a", "bash", args)]}}]}),
            false,
        );
        assert_eq!(body(&plain), Some("ls"));

        let an = parse_anthropic(
            &json!({"content": [
                {"type": "text", "text": "先列目录"},
                {"type": "tool_use", "id": "tu1", "name": "bash", "input": {"script": "ls\n"}}
            ], "stop_reason": "tool_use"}),
            true,
        );
        let s = script(&an).unwrap();
        assert_eq!((s.body.as_str(), s.call.as_deref()), ("ls\n", Some("tu1")));
        assert_eq!(an.text.as_deref(), Some("先列目录"));
        let two = parse_anthropic(
            &json!({"content": [
                {"type": "tool_use", "id": "a", "name": "bash", "input": {"script": "a"}},
                {"type": "tool_use", "id": "b", "name": "bash", "input": {"script": "b"}}
            ], "stop_reason": "tool_use"}),
            true,
        );
        assert!(conflict(&two));

        let rs = parse_responses(
            &resp(vec![
                msg(Some("commentary"), json!([text_part("说明")])),
                json!({"type": "function_call", "id": "fc_1", "call_id": "call_9", "name": "bash", "arguments": args}),
            ]),
            true,
        );
        let s = script(&rs).unwrap();
        assert_eq!(
            (s.body.as_str(), s.call.as_deref(), s.phase.as_deref()),
            ("echo hi\n", Some("call_9"), None)
        );
        assert_eq!(rs.commentary.as_deref(), Some("说明"));
        assert_eq!(rs.text, None);
        assert!(matches!(
            parse_responses(&resp(vec![]), true).kind,
            Kind::Empty
        ));
    }

    fn replay_request(tool: bool) -> ChatRequest {
        ChatRequest {
            system: "sys".into(),
            messages: vec![
                Message::user("$ "),
                Message {
                    call: Some("c1".into()),
                    ..Message::assistant("ls\n")
                },
                Message {
                    call: Some("c1".into()),
                    ..Message::user("a b\n$ ")
                },
                Message {
                    phase: Some("final_answer".into()),
                    ..Message::assistant("pwd\n")
                },
                Message::user("/\n$ "),
            ],
            max_tokens: 100,
            bash_tool: tool,
        }
    }

    /// 带调用 ID 的脚本在开启工具时重放为工具调用，关闭时重放为普通文本。
    #[test]
    fn replays_tool_calls_and_phases() {
        let b = openai_body("m", &replay_request(true));
        let m = &b["messages"];
        assert_eq!(m[2]["tool_calls"][0]["id"], "c1");
        assert_eq!(
            m[2]["tool_calls"][0]["function"]["arguments"],
            r#"{"script":"ls\n"}"#
        );
        assert_eq!(m[3]["role"], "tool");
        assert_eq!(m[3]["tool_call_id"], "c1");
        assert_eq!(m[3]["content"], "a b\n$ ");
        assert_eq!(m[4], json!({"role": "assistant", "content": "pwd\n"}));
        assert_eq!(b["parallel_tool_calls"], false);
        assert_eq!(b["tools"][0]["function"]["name"], "bash");

        let b = openai_body("m", &replay_request(false));
        assert_eq!(
            b["messages"][2],
            json!({"role": "assistant", "content": "ls\n"})
        );
        assert_eq!(
            b["messages"][3],
            json!({"role": "user", "content": "a b\n$ "})
        );
        assert!(b.get("tools").is_none());

        let b = anthropic_body("m", &replay_request(true));
        let m = &b["messages"];
        assert_eq!(
            m[1]["content"][0],
            json!({"type": "tool_use", "id": "c1", "name": "bash", "input": {"script": "ls\n"}})
        );
        assert_eq!(m[2]["content"][0]["type"], "tool_result");
        assert_eq!(m[2]["content"][0]["tool_use_id"], "c1");
        assert_eq!(b["tool_choice"]["disable_parallel_tool_use"], true);

        let b = responses_body("m", &replay_request(true));
        let i = &b["input"];
        assert_eq!(b["instructions"], "sys");
        assert_eq!(b["store"], false);
        assert_eq!(b["max_output_tokens"], 100);
        assert_eq!(
            i[0]["content"][0],
            json!({"type": "input_text", "text": "$ "})
        );
        assert_eq!(
            i[1],
            json!({"type": "function_call", "call_id": "c1", "name": "bash", "arguments": r#"{"script":"ls\n"}"#})
        );
        assert_eq!(
            i[2],
            json!({"type": "function_call_output", "call_id": "c1", "output": "a b\n$ "})
        );
        assert_eq!(i[3]["phase"], "final_answer");
        assert_eq!(
            i[3]["content"][0],
            json!({"type": "output_text", "text": "pwd\n"})
        );
        assert_eq!(b["tools"][0]["name"], "bash");

        let b = responses_body("m", &replay_request(false));
        assert_eq!(b["input"][1]["type"], "message");
        assert!(b["input"][1].get("phase").is_none());
        assert_eq!(b["input"][2]["role"], "user");
    }
}

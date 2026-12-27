//! 假的 OpenAI 兼容模型服务，监听本机回环地址。只用合成数据。

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use serde_json::{Value, json};

/// 假模型：按请求里最后一条来信的 id 回复；已经回复过或没有来信时执行 `agent wait`。
/// 记录每次请求，供测试检查上下文。
#[derive(Clone, Default)]
pub struct Fake {
    pub requests: Arc<Mutex<Vec<Value>>>,
    /// 回复正文前执行的命令，用于测试长时间运行的前台脚本。
    pub before: Arc<Mutex<String>>,
    /// 按来信内容指定的脚本：（来信里的一段文字，脚本）。请求里出现这段文字时用一次，脚本里的
    /// `{M}` 换成最后一条来信的编号。之后照常回复和等待。
    pub scripts: Arc<Mutex<Vec<(String, String)>>>,
    /// 下一次带着推理的 Responses 请求回 400：解不开加密内容。
    pub reject_reasoning: Arc<Mutex<bool>>,
}

/// 假模型的密钥文件：每个测试程序写一次，放在构建目录里，不会每次测试都留下一个临时目录。
pub fn fake_key() -> std::path::PathBuf {
    static KEY: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        let p = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(concat!("fake-key-", env!("CARGO_CRATE_NAME")));
        // 同一个测试程序可能同时跑两份（两种数据库），改名使另一份读不到写了一半的文件。
        let tmp = p.with_extension(std::process::id().to_string());
        std::fs::write(&tmp, "synthetic-test-key\n").unwrap();
        std::fs::rename(&tmp, &p).unwrap();
        p
    })
    .clone()
}

fn last_message_id(text: &str) -> Option<String> {
    let i = text.rfind("[id=m")?;
    let rest = &text[i + 4..];
    let end = rest.find(']')?;
    Some(rest[..end].to_string())
}

/// 请求里所有字符串依次拼接（含工具调用参数），用于找来信与已回复的记录。
fn strings(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => {
            out.push_str(s);
            out.push('\n');
        }
        Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        Value::Object(o) => o.values().for_each(|x| strings(x, out)),
        _ => {}
    }
}

fn next_script(f: &Fake, req: &Value) -> String {
    let mut all = String::new();
    strings(req, &mut all);
    let mut scripts = f.scripts.lock().unwrap();
    if let Some(i) = scripts.iter().position(|(mark, _)| all.contains(mark)) {
        let id = last_message_id(&all).unwrap_or_default();
        return scripts.remove(i).1.replace("{M}", &id);
    }
    drop(scripts);
    match last_message_id(&all) {
        Some(id) if !all.contains(&format!("agent reply --to {id}")) => {
            let before = f.before.lock().unwrap().clone();
            format!(
                "{before}agent reply --to {id} <<'EOF'\n收到，示例任务已记下。\nEOF\nagent wait"
            )
        }
        _ => "agent wait".to_string(),
    }
}

fn has_tools(req: &Value) -> bool {
    req["tools"].as_array().is_some_and(|t| !t.is_empty())
}

async fn chat(State(f): State<Fake>, Json(req): Json<Value>) -> Json<Value> {
    // 压缩请求与本轮请求共用来信前缀。摘要不能提前消耗为来信排好的脚本。
    let summary = req["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .and_then(|last| last["content"].as_str())
        .is_some_and(|text| text.contains("[压缩上下文]"))
        || req["messages"][0]["content"].as_str().is_some_and(|text| {
            text.starts_with("你在为一个运行在 Linux 终端里的智能体压缩上下文")
        });
    let script = if summary {
        "摘要：\n继续处理下一批。".to_string()
    } else {
        next_script(&f, &req)
    };
    let tools = !summary && has_tools(&req);
    let n = {
        let mut r = f.requests.lock().unwrap();
        r.push(req);
        r.len()
    };
    let message = if tools {
        json!({"role": "assistant", "content": "我来处理。", "tool_calls": [{
            "id": format!("call_{n}"),
            "type": "function",
            "function": {"name": "bash", "arguments": json!({"script": script}).to_string()},
        }]})
    } else {
        json!({"role": "assistant", "content": script})
    };
    Json(json!({
        "id": "chatcmpl-test",
        "object": "chat.completion",
        "choices": [{"index": 0, "message": message, "finish_reason": if tools { "tool_calls" } else { "stop" }}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 20}
    }))
}

/// Responses 接口：带消息阶段回答（先一条 commentary，再一条 final_answer）；
/// 请求注册了工具时用一次 `bash` 调用回答。
async fn responses(
    State(f): State<Fake>,
    Json(req): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let script = next_script(&f, &req);
    let tools = has_tools(&req);
    let reasoned = req["input"]
        .as_array()
        .is_some_and(|i| i.iter().any(|v| v["type"] == "reasoning"));
    let n = {
        let mut r = f.requests.lock().unwrap();
        r.push(req);
        r.len()
    };
    if reasoned && std::mem::take(&mut *f.reject_reasoning.lock().unwrap()) {
        let error = json!({"type": "invalid_request_error", "code": "invalid_encrypted_content",
            "message": "The encrypted content could not be verified."});
        return Err((StatusCode::BAD_REQUEST, Json(json!({"error": error}))));
    }
    let reasoning = json!({"type": "reasoning", "id": format!("rs_{n}"), "summary": [],
        "encrypted_content": format!("enc_{n}"), "status": null});
    let commentary = json!({"type": "message", "role": "assistant", "phase": "commentary",
        "content": [{"type": "output_text", "text": "先看看有没有新来信。"}]});
    let output = if tools {
        vec![
            reasoning,
            commentary,
            json!({"type": "function_call", "id": format!("fc_{n}"), "call_id": format!("call_{n}"),
                "name": "bash", "arguments": json!({"script": script}).to_string()}),
        ]
    } else {
        vec![
            reasoning,
            commentary,
            json!({"type": "message", "role": "assistant", "phase": "final_answer",
                "content": [{"type": "output_text", "text": script}]}),
        ]
    };
    Ok(Json(json!({
        "id": format!("resp_{n}"),
        "object": "response",
        "status": "completed",
        "output": output,
        "usage": {"input_tokens": 100, "output_tokens": 20,
            "output_tokens_details": {"reasoning_tokens": 12}}
    })))
}

impl Fake {
    /// 收到含 `mark` 的来信时执行 `script`。
    pub fn on(&self, mark: &str, script: &str) {
        let mut s = self.scripts.lock().unwrap();
        s.push((mark.into(), script.into()));
    }
}

pub async fn fake_model() -> (Fake, String) {
    let f = Fake::default();
    let app = axum::Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/responses", post(responses))
        .with_state(f.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (f, format!("http://{addr}/v1"))
}

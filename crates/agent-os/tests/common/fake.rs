//! 假的 OpenAI 兼容模型服务，监听本机回环地址。只用合成数据。

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::State;
use axum::routing::post;
use serde_json::{Value, json};

/// 假模型：按请求里最后一条来信的 id 回复；已经回复过或没有来信时执行 `agent wait`。
/// 记录每次请求，供测试检查上下文。
#[derive(Clone, Default)]
pub struct Fake {
    pub requests: Arc<Mutex<Vec<Value>>>,
    /// 回复正文前执行的命令，用于测试长时间运行的前台脚本。
    pub before: Arc<Mutex<String>>,
}

fn last_message_id(text: &str) -> Option<String> {
    let i = text.rfind("[id=m")?;
    let rest = &text[i + 4..];
    let end = rest.find(']')?;
    Some(rest[..end].to_string())
}

async fn chat(State(f): State<Fake>, Json(req): Json<Value>) -> Json<Value> {
    let all: String = req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["content"].as_str().unwrap_or("").to_string())
        .collect::<Vec<_>>()
        .join("\n");
    f.requests.lock().unwrap().push(req);
    let script = match last_message_id(&all) {
        Some(id) if !all.contains(&format!("agent reply --to {id}")) => {
            let before = f.before.lock().unwrap().clone();
            format!(
                "{before}agent reply --to {id} <<'EOF'\n收到，示例任务已记下。\nEOF\nagent wait"
            )
        }
        _ => "agent wait".to_string(),
    };
    Json(json!({
        "id": "chatcmpl-test",
        "object": "chat.completion",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": script}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 20}
    }))
}

pub async fn fake_model() -> (Fake, String) {
    let f = Fake::default();
    let app = axum::Router::new()
        .route("/v1/chat/completions", post(chat))
        .with_state(f.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (f, format!("http://{addr}/v1"))
}

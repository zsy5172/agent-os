//! 用到的 Codex app-server 协议字段（13），对照 Codex 0.178.0 的 `app-server-protocol` v2。
//! 只构造与解析本后端需要的部分，其余字段原样忽略。

use serde_json::{Value, json};

/// 开发者说明改过后，新说明前面的一句：说清楚旧的作废，新说明里没有的要求不再照做。
pub const INSTRUCTIONS_CHANGED: &str = "Your developer instructions have changed. \
Every developer instruction above, including earlier updates like this one, no longer applies: \
do not follow anything that is missing below. The complete current instructions are:";

/// `initialize` 的参数。
pub fn initialize_params() -> Value {
    json!({
        "clientInfo": {"name": "agent-os", "version": env!("CARGO_PKG_VERSION")},
        "capabilities": {"experimentalApi": true},
    })
}

/// 从 `userAgent`（如 `codex_cli_rs/0.178.0 (Linux; x86_64) …`）取版本号。
pub fn user_agent_version(ua: &str) -> Option<String> {
    let first = ua.split_whitespace().next()?;
    let (_, v) = first.rsplit_once('/')?;
    v.chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit())
        .then(|| v.to_string())
}

/// 从 `codex --version` 的输出（如 `codex-cli 0.178.0`）取版本号。
pub fn cli_version(out: &str) -> Option<String> {
    out.split_whitespace()
        .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .map(str::to_string)
}

/// 选定本代唯一环境的参数。
pub fn environments(env_id: &str, cwd: &str) -> Value {
    json!([{"environmentId": env_id, "cwd": cwd}])
}

/// `thread/start` 的参数。
pub fn thread_start(cwd: &str, instructions: &str, env_id: &str) -> Value {
    json!({
        "cwd": cwd,
        "approvalPolicy": "never",
        "sandbox": "danger-full-access",
        "developerInstructions": instructions,
        "environments": environments(env_id, cwd),
    })
}

/// `thread/resume` 的参数。Codex 不保存开发者说明，恢复时不带就会在下一次压缩后丢掉。
pub fn thread_resume(thread: &str, instructions: &str) -> Value {
    json!({
        "threadId": thread,
        "excludeTurns": true,
        "developerInstructions": instructions,
    })
}

/// `thread/inject_items` 的参数：把改过的开发者说明作为开发者消息加进当前上下文。
pub fn inject_instructions(thread: &str, instructions: &str) -> Value {
    json!({
        "threadId": thread,
        "items": [{
            "type": "message",
            "role": "developer",
            "content": [{
                "type": "input_text",
                "text": format!("{INSTRUCTIONS_CHANGED}\n\n{instructions}"),
            }],
        }],
    })
}

/// 用户输入：一段文本。
pub fn text_input(text: &str) -> Value {
    json!([{"type": "text", "text": text}])
}

/// `turn/start` 的参数。
pub fn turn_start(thread: &str, client_id: &str, text: &str, env_id: &str, cwd: &str) -> Value {
    json!({
        "threadId": thread,
        "clientUserMessageId": client_id,
        "input": text_input(text),
        "environments": environments(env_id, cwd),
    })
}

/// `turn/steer` 的参数。
pub fn turn_steer(thread: &str, client_id: &str, text: &str, expected_turn: &str) -> Value {
    json!({
        "threadId": thread,
        "clientUserMessageId": client_id,
        "input": text_input(text),
        "expectedTurnId": expected_turn,
    })
}

/// 账号身份（`account/read` 的结果）。
pub fn identity(read: &Value) -> Option<Value> {
    let a = read.get("account")?;
    if a.is_null() {
        return None;
    }
    let method = a["type"].as_str().unwrap_or("").to_string();
    Some(json!({
        "method": method,
        "email": a.get("email").cloned().unwrap_or(Value::Null),
        "plan": a.get("planType").cloned().unwrap_or(Value::Null),
        "workspace": a.get("workspaceName").cloned().unwrap_or(Value::Null),
    }))
}

/// 两个身份是否属于同一账号：方式、邮箱、工作区都相同。
pub fn same_identity(a: &Value, b: &Value) -> bool {
    a["method"] == b["method"] && a["email"] == b["email"] && a["workspace"] == b["workspace"]
}

/// `config/read` 里必须关闭的项（`additional` 平铺在 `config` 下）。返回不符的项。
pub fn config_violations(read: &Value) -> Vec<String> {
    let c = &read["config"];
    let mut bad = Vec::new();
    for (path, want) in [
        ("features.memories", false),
        ("features.plugins", false),
        ("features.hooks", false),
        ("memories.generate_memories", false),
        ("memories.use_memories", false),
        ("skills.bundled.enabled", false),
    ] {
        let mut v = c;
        for p in path.split('.') {
            v = &v[p];
        }
        if v.as_bool() != Some(want) {
            bad.push(format!("{path}={v}"));
        }
    }
    bad
}

/// 一个回合的终态与项。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnInfo {
    pub id: String,
    /// `completed`、`interrupted`、`failed`、`inProgress`。
    pub status: String,
    pub items: Vec<Value>,
    pub error: Option<String>,
}

impl TurnInfo {
    pub fn parse(v: &Value) -> Option<Self> {
        Some(Self {
            id: v["id"].as_str()?.to_string(),
            status: v["status"].as_str().unwrap_or("").to_string(),
            items: v["items"].as_array().cloned().unwrap_or_default(),
            error: v["error"]["message"].as_str().map(str::to_string),
        })
    }

    pub fn terminal(&self) -> bool {
        matches!(self.status.as_str(), "completed" | "interrupted" | "failed")
    }

    /// 本地终态名。
    pub fn phase(&self) -> &'static str {
        match self.status.as_str() {
            "completed" => "completed",
            "interrupted" => "interrupted",
            _ => "failed",
        }
    }

    /// 这个回合是否由给定的客户端消息 ID 发起或追加。
    pub fn has_client_message(&self, client_id: &str) -> bool {
        self.items
            .iter()
            .any(|i| i["type"] == "userMessage" && i["clientId"].as_str() == Some(client_id))
    }
}

/// 线程里的回合。
pub fn turns(thread: &Value) -> Vec<TurnInfo> {
    thread["turns"]
        .as_array()
        .map(|a| a.iter().filter_map(TurnInfo::parse).collect())
        .unwrap_or_default()
}

/// 线程选定的环境：（环境 ID，工作目录）。
pub fn thread_environments(thread: &Value) -> Option<Vec<(String, String)>> {
    let list = thread.get("environments")?.as_array()?;
    Some(
        list.iter()
            .map(|e| {
                (
                    e["environmentId"].as_str().unwrap_or("").to_string(),
                    e["cwd"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect(),
    )
}

/// 线程是否有进行中的回合（状态 `active`）。
pub fn thread_active(thread: &Value) -> bool {
    thread["status"]["type"] == "active"
}

/// 线程是否已载入（状态不是 `notLoaded`）。
pub fn thread_loaded(thread: &Value) -> bool {
    thread["status"]["type"] != "notLoaded"
}

/// 按项 ID 合并完整的 `agentMessage`：后到的同 ID 项替换先到的。
#[derive(Debug, Default, Clone)]
pub struct Messages {
    order: Vec<String>,
    items: std::collections::HashMap<String, Value>,
}

impl Messages {
    pub fn add(&mut self, item: &Value) {
        if item["type"] != "agentMessage" {
            return;
        }
        let Some(id) = item["id"].as_str() else {
            return;
        };
        if !self.items.contains_key(id) {
            self.order.push(id.to_string());
        }
        self.items.insert(id.to_string(), item.clone());
    }

    pub fn add_all(&mut self, items: &[Value]) {
        for i in items {
            self.add(i);
        }
    }

    /// `phase` 为 `final_answer` 的正文。
    pub fn final_answers(&self) -> Vec<String> {
        self.order
            .iter()
            .filter_map(|id| self.items.get(id))
            .filter(|i| i["phase"] == "final_answer")
            .filter_map(|i| i["text"].as_str().map(str::to_string))
            .collect()
    }
}

/// 一个完整项在事件日志里的记录：`agentMessage` 记为 `output`，其余记为 `progress`，
/// 只保留类型、命令、退出码和截断的输出。
pub fn item_event(item: &Value) -> (&'static str, Value) {
    const CAP: usize = 4000;
    let cut = |s: &str| -> String {
        if s.len() <= CAP {
            return s.to_string();
        }
        let mut end = CAP;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    };
    let kind = item["type"].as_str().unwrap_or("");
    if kind == "agentMessage" {
        return (
            "output",
            json!({"text": cut(item["text"].as_str().unwrap_or("")), "phase": item["phase"]}),
        );
    }
    let mut v = json!({"type": kind});
    if let Some(c) = item["command"].as_str() {
        v["command"] = json!(cut(c));
    }
    if !item["exitCode"].is_null() {
        v["exit_code"] = item["exitCode"].clone();
    }
    if let Some(o) = item["aggregatedOutput"].as_str() {
        v["output"] = json!(cut(o));
    }
    if let Some(s) = item["status"].as_str() {
        v["status"] = json!(s);
    }
    ("progress", v)
}

/// `error` 通知对应的后端事件：会重试的记 `retry`，否则记 `error`。
pub fn error_event(params: &Value) -> (&'static str, Value) {
    let kind = if params["willRetry"] == true {
        "retry"
    } else {
        "error"
    };
    let e = &params["error"];
    (
        kind,
        serde_json::json!({
            "message": e["message"].as_str().unwrap_or(""),
            "details": e["additionalDetails"],
            "info": e["codexErrorInfo"],
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(
            user_agent_version("codex_cli_rs/0.178.0 (Linux 6.1; x86_64) agent-os/0.1.0")
                .as_deref(),
            Some("0.178.0")
        );
        assert_eq!(
            cli_version("codex-cli 0.178.0\n").as_deref(),
            Some("0.178.0")
        );
        assert_eq!(cli_version("nothing"), None);
    }

    #[test]
    fn final_answers_merge_by_item_id() {
        let mut m = Messages::default();
        m.add(
            &json!({"type": "agentMessage", "id": "a", "text": "thinking", "phase": "commentary"}),
        );
        m.add(
            &json!({"type": "agentMessage", "id": "b", "text": "draft", "phase": "final_answer"}),
        );
        m.add(&json!({"type": "agentMessage", "id": "b", "text": "done", "phase": "final_answer"}));
        m.add(&json!({"type": "agentMessage", "id": "c", "text": "no phase"}));
        m.add(&json!({"type": "commandExecution", "id": "d", "command": "ls"}));
        assert_eq!(m.final_answers(), vec!["done".to_string()]);
    }

    #[test]
    fn config_checks_every_switch() {
        let ok = json!({"config": {
            "features": {"memories": false, "plugins": false, "hooks": false},
            "memories": {"generate_memories": false, "use_memories": false},
            "skills": {"bundled": {"enabled": false}},
        }});
        assert!(config_violations(&ok).is_empty());
        let mut bad = ok.clone();
        bad["config"]["features"]["hooks"] = json!(true);
        bad["config"]["skills"] = json!({});
        assert_eq!(config_violations(&bad).len(), 2);
    }

    #[test]
    fn turn_lookup_by_client_id() {
        let t = TurnInfo::parse(&json!({
            "id": "t1", "status": "completed",
            "items": [{"type": "userMessage", "id": "u", "clientId": "i:r3", "content": []}],
        }))
        .unwrap();
        assert!(t.terminal());
        assert!(t.has_client_message("i:r3"));
        assert!(!t.has_client_message("i:r4"));
    }
}

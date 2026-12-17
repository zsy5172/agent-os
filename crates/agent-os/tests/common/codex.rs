//! Codex 主后端的验收测试共用部分：进程驱动、模拟 app-server、登录好的账号。

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};

use super::*;

/// 进程驱动 + `[codex]`：循环、中继和子会话都真实运行，app-server 是模拟的。
pub async fn harness() -> Harness {
    Harness::with(Opts {
        process: true,
        codex: true,
        ..Opts::default()
    })
    .await
}

/// 新建并用设备码登录一个账号。
pub async fn account(h: &Harness, c: &Client, id: &str, email: &str) {
    let r = c
        .post(
            "/api/codex/accounts",
            json!({"id": id, "method": "chatgpt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let r = c
        .post(
            &format!("/api/codex/accounts/{id}/login"),
            json!({"type": "chatgpt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    h.fake(id).complete_login(email, true);
    eventually(|| async {
        c.get(&format!("/api/codex/accounts/{id}")).await.body["status"] == json!("ready")
    })
    .await;
}

/// 创建并启动一个 Codex 主后端实例。
pub async fn codex_instance(c: &Client, name: &str, account: &str) -> String {
    let v = c
        .create(
            name,
            json!({"start": true, "backend": "codex", "codex_account": account}),
        )
        .await;
    let id = v["id"].as_str().unwrap().to_string();
    let op = v["operation"]["id"].as_str().unwrap().to_string();
    let done = c.wait_op(&op).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    id
}

/// 控制台来信，返回 `mN`。
pub async fn console(c: &Client, id: &str, key: &str, body: &str) -> String {
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": key, "body": body}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    r.body["message_id"].as_str().unwrap().to_string()
}

/// 等待，时限 20 秒。
pub async fn wait<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..800 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("等待超时：{what}");
}

impl Harness {
    /// 实例的出站信：(回复的事件序号, 正文)。
    pub fn outbox(&self, id: &str) -> Vec<(Option<i64>, String)> {
        let conn = self.state.store.conn();
        let st = conn
            .prepare("SELECT reply_to, body FROM outbox WHERE instance_id=?1 ORDER BY id")
            .unwrap();
        st.query_map(agent_os::db::params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// 实例的自动回复（由后端请求写入的出站信）：(回复的事件序号, 正文)。
    pub fn auto_replies(&self, id: &str) -> Vec<(Option<i64>, String)> {
        let conn = self.state.store.conn();
        let st = conn
            .prepare(
                "SELECT reply_to, body FROM outbox WHERE instance_id=?1 AND request_id IS NOT NULL
                 ORDER BY id",
            )
            .unwrap();
        st.query_map(agent_os::db::params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// 实例的后端请求：(种类, 阶段)。
    pub fn requests(&self, id: &str) -> Vec<(String, String)> {
        let conn = self.state.store.conn();
        let st = conn
            .prepare("SELECT kind, phase FROM backend_requests WHERE instance_id=?1 ORDER BY id")
            .unwrap();
        st.query_map(agent_os::db::params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// 实例当前主会话绑定的线程。
    pub fn main_thread(&self, id: &str) -> Option<String> {
        self.state
            .store
            .main_backend_session(id)
            .unwrap()
            .and_then(|s| s.thread_id)
    }

    /// 某线程收到的 `turn/start` 输入文本。
    pub fn turn_inputs(&self, account: &str, thread: &str) -> Vec<String> {
        self.fake(account)
            .calls("turn/start")
            .into_iter()
            .filter(|c| c["threadId"].as_str() == Some(thread))
            .map(|c| text_of(&c))
            .collect()
    }
}

pub fn text_of(call: &Value) -> String {
    call["input"][0]["text"].as_str().unwrap_or("").to_string()
}

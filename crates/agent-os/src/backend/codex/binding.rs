//! 线程绑定（13）：注册、选定、核对、派发四步中与线程有关的部分，L2 与 L3 共用。
//!
//! 环境注册（中继与 `environment/add`）由 [`super::Hub`] 负责，这里只处理一个已注册
//! 环境上的线程：新建、恢复并选回唯一环境、核对。

use serde_json::{Value, json};

use super::account::Conn;
use super::proto;

/// 一个实例代次的执行环境。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Env {
    pub id: String,
    pub cwd: String,
}

/// 线程选定的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selected {
    /// 新建的线程。
    Started(String),
    /// 恢复的已有线程。
    Resumed(String),
}

impl Selected {
    pub fn thread(&self) -> &str {
        match self {
            Selected::Started(t) | Selected::Resumed(t) => t,
        }
    }
}

/// 绑定失败的原因。`Busy` 时线程还有进行中的回合，调用方稍后再试或先对账。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindError {
    Busy,
    Failed(String),
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BindError::Busy => write!(f, "线程还有进行中的回合"),
            BindError::Failed(e) => write!(f, "{e}"),
        }
    }
}

impl From<String> for BindError {
    fn from(e: String) -> Self {
        BindError::Failed(e)
    }
}

/// 新建线程并关闭记忆。
pub async fn start_thread(conn: &Conn, env: &Env, instructions: &str) -> Result<String, String> {
    let r = conn
        .request(
            "thread/start",
            proto::thread_start(&env.cwd, instructions, &env.id),
        )
        .await?;
    let thread = r["thread"]["id"]
        .as_str()
        .ok_or_else(|| "thread/start 没有返回线程 ID".to_string())?
        .to_string();
    conn.request(
        "thread/memoryMode/set",
        json!({"threadId": thread, "mode": "disabled"}),
    )
    .await?;
    Ok(thread)
}

/// 读线程（不带回合）。
pub async fn read_thread(conn: &Conn, thread: &str, turns: bool) -> Result<Value, String> {
    let r = conn
        .request(
            "thread/read",
            json!({"threadId": thread, "includeTurns": turns}),
        )
        .await?;
    Ok(r["thread"].clone())
}

/// 已有线程：未载入时恢复，确认没有进行中的回合后选回本代环境。
///
/// `renew` 表示开发者说明改过：退订后带新说明重新恢复，之后压缩时用的就是新说明；再把
/// 新说明加进当前上下文，下一回合就看得到。线程和它的上下文都保留。
pub async fn reselect(
    conn: &Conn,
    env: &Env,
    thread: &str,
    instructions: &str,
    renew: bool,
) -> Result<(), BindError> {
    let t = read_thread(conn, thread, false).await?;
    if proto::thread_active(&t) {
        return Err(BindError::Busy);
    }
    let loaded = proto::thread_loaded(&t);
    if loaded && renew {
        // 没有订阅者的空闲线程，恢复时才会按新参数重建。
        conn.request("thread/unsubscribe", json!({"threadId": thread}))
            .await?;
    }
    if !loaded || renew {
        conn.request("thread/resume", proto::thread_resume(thread, instructions))
            .await?;
        let t = read_thread(conn, thread, false).await?;
        if proto::thread_active(&t) {
            return Err(BindError::Busy);
        }
    }
    conn.request(
        "thread/settings/update",
        json!({"threadId": thread, "environments": proto::environments(&env.id, &env.cwd)}),
    )
    .await?;
    if renew {
        conn.request(
            "thread/inject_items",
            proto::inject_instructions(thread, instructions),
        )
        .await?;
    }
    Ok(())
}

/// 核对：线程恰好选了本代环境，且环境连接就绪。
pub async fn verify(conn: &Conn, env: &Env, thread: &str) -> Result<(), String> {
    let t = read_thread(conn, thread, false).await?;
    let envs = proto::thread_environments(&t).unwrap_or_default();
    if envs.len() != 1 || envs[0].0 != env.id || envs[0].1 != env.cwd {
        return Err(format!(
            "线程 {thread} 的环境与登记不一致：{}",
            envs.iter()
                .map(|(i, c)| format!("{i}@{c}"))
                .collect::<Vec<_>>()
                .join("，")
        ));
    }
    environment_ready(conn, &env.id).await
}

/// 环境连接状态为 `ready`。
pub async fn environment_ready(conn: &Conn, env: &str) -> Result<(), String> {
    let s = conn
        .request("environment/status", json!({"environmentId": env}))
        .await?;
    match s["status"].as_str() {
        Some("ready") => Ok(()),
        other => Err(format!(
            "执行环境 {env} 未就绪：{}{}",
            other.unwrap_or("未知"),
            s["error"]
                .as_str()
                .map(|e| format!("（{e}）"))
                .unwrap_or_default()
        )),
    }
}

/// 选定线程：有线程 ID 时恢复并选回环境，否则新建。随后核对。`renew` 见 [`reselect`]。
pub async fn bind_thread(
    conn: &Conn,
    env: &Env,
    thread: Option<&str>,
    instructions: &str,
    renew: bool,
) -> Result<Selected, BindError> {
    let sel = match thread {
        Some(t) => {
            reselect(conn, env, t, instructions, renew).await?;
            Selected::Resumed(t.to_string())
        }
        None => Selected::Started(start_thread(conn, env, instructions).await?),
    };
    verify(conn, env, sel.thread()).await?;
    Ok(sel)
}

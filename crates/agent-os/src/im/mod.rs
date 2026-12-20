//! 即时消息入口（22）。实现记录见 docs/implementation/im-entry.md。
//!
//! 入口和凭据存数据库，管理页增删改；每个外部会话经 `instance_routes` 绑定一个实例，
//! 路由名为 `<入口名>:<会话键>`。

pub mod secret;

/// 支持的适配器类型。
pub const ADAPTERS: &[&str] = &["feishu", "wecom-bot"];

/// 单个附件的默认上限：两个平台的下载上限都是 100 MB（22 的“附件”）。
pub const DEFAULT_MAX_ATTACHMENT: i64 = 100 * 1024 * 1024;

/// 入口名：小写字母开头，1–32 个小写字母、数字或连字符；不能占用内置入口名。
pub fn valid_entry_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && !matches!(name, "console" | "agent" | "system")
}

/// 适配器给出的会话键：1–200 个可见 ASCII 字符。
pub fn valid_chat_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 200 && key.bytes().all(|b| b.is_ascii_graphic())
}

/// 平台用户 ID：1–200 个可见 ASCII 字符。
pub fn valid_user_id(id: &str) -> bool {
    valid_chat_key(id)
}

pub fn route(entry: &str, chat_key: &str) -> String {
    format!("{entry}:{chat_key}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_names() {
        assert!(valid_entry_name("feishu"));
        assert!(valid_entry_name("wecom-2"));
        assert!(!valid_entry_name("console"));
        assert!(!valid_entry_name("Feishu"));
        assert!(!valid_entry_name("2feishu"));
        assert!(!valid_entry_name(""));
        assert!(!valid_entry_name("a:b"));
    }
}

/// 各入口的连接状态，网关写、管理页读。
#[derive(Debug, Clone, serde::Serialize)]
pub struct EntryStatus {
    /// `stopped`、`connecting`、`connected`、`needs_secret`、`replaced`、`error`。
    pub state: String,
    pub last_error: Option<String>,
    pub since: String,
    /// 最近一次断线到恢复的区间。
    pub last_outage: Option<(String, String)>,
}

/// 管理模块和网关共用的状态：入口状态和“入口设置已变”的通知。
#[derive(Default)]
pub struct Shared {
    board: std::sync::Mutex<std::collections::HashMap<String, EntryStatus>>,
    pub changed: tokio::sync::Notify,
}

impl Shared {
    pub fn status(&self, entry: &str) -> Option<EntryStatus> {
        self.board
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(entry)
            .cloned()
    }

    pub fn set_state(&self, entry: &str, state: &str, error: Option<String>) {
        let mut b = self.board.lock().unwrap_or_else(|e| e.into_inner());
        let t = crate::util::now();
        let prev = b.get(entry).cloned();
        let mut last_outage = prev.as_ref().and_then(|p| p.last_outage.clone());
        if state == "connected"
            && let Some(p) = &prev
            && p.state != "connected"
            && p.state != "stopped"
        {
            last_outage = Some((p.since.clone(), t.clone()));
        }
        if prev.as_ref().is_some_and(|p| p.state == state) && error.is_none() {
            return;
        }
        b.insert(
            entry.to_string(),
            EntryStatus {
                state: state.to_string(),
                last_error: error,
                since: t,
                last_outage,
            },
        );
    }

    pub fn remove(&self, entry: &str) {
        self.board
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(entry);
    }
}

//! 第三方 Agent 后端（13）。目前只有 Codex：决策进程在宿主，命令在实例内执行。

pub mod codex;
pub mod jsonrpc;

/// 后端声明的能力。不支持的操作返回 `unsupported`，不模拟。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Capabilities {
    pub stream_events: bool,
    pub follow_up: bool,
    pub steer: bool,
    pub interrupt: bool,
    pub resume: bool,
}

impl Capabilities {
    /// Codex 0.178.0 全部支持。
    pub const CODEX: Capabilities = Capabilities {
        stream_events: true,
        follow_up: true,
        steer: true,
        interrupt: true,
        resume: true,
    };
}

/// 请求终态。
pub const TERMINAL: &[&str] = &["completed", "interrupted", "failed", "unknown"];

/// 请求阶段是否为终态。
pub fn is_terminal(phase: &str) -> bool {
    TERMINAL.contains(&phase)
}

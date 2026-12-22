//! 节点接入（19）：身份、邀请、注册、会话和两种入口。见 docs/implementation/nodes.md 第 2 批。

pub mod agent;
pub mod endpoint;
pub mod hub;
pub mod identity;
pub mod invite;
pub mod mux;
pub mod netcheck;
pub mod procstream;
pub mod relay;
pub mod remote;
pub mod rpc;
mod seen;
pub mod serve;
pub mod tls;
pub mod wire;
pub mod ws;

/// 节点连接的 ALPN（自定）。
pub const ALPN: &[u8] = b"agent-os-node/1";
/// 支持的节点协议版本。
pub const PROTOCOL: u32 = 1;

/// 发行包使用发布标签，开发构建使用 Cargo 版本。
pub fn version() -> &'static str {
    option_env!("AGENT_OS_RELEASE_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// 当前程序的架构，按 09 的写法。
pub fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    }
}

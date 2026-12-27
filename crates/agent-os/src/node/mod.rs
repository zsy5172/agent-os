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
/// 支持的节点协议版本，从低到高（nodes.md 的“协议版本”）。修改消息或请求时增加一个版本。
pub const PROTOCOLS: &[u32] = &[1, 2];
/// 从这一版起 `report` 带 `daemon_protocol`。
pub const WITH_DAEMON_PROTOCOL: u32 = 2;

/// 双方都支持的最高版本。没有时返回写给两边看的说明。
pub fn negotiate(node: &[u32]) -> Result<u32, String> {
    let ours = PROTOCOLS;
    if let Some(v) = ours.iter().rev().find(|v| node.contains(v)) {
        return Ok(*v);
    }
    let older = if node.iter().max() < ours.iter().max() {
        "节点"
    } else {
        " Main "
    };
    Err(format!(
        "节点支持节点协议 {}，Main 支持 {}，请更新{older}的程序",
        list(node),
        list(ours)
    ))
}

fn list(v: &[u32]) -> String {
    let v: Vec<String> = v.iter().map(u32::to_string).collect();
    if v.is_empty() {
        "（未说明）".into()
    } else {
        v.join("、")
    }
}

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

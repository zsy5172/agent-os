//! 实例配置的校验。接口只接受已定义的设置（05、16）。

use serde::{Deserialize, Serialize};

use super::ApiError;
use crate::config::Config;
use crate::store::{CONSOLE, Isolation, Network, RuntimeSettings};

pub const MAX_PROMPT: usize = 64 * 1024;
pub const MAX_ROUTES: usize = 16;
pub const BACKENDS: &[&str] = &["native", "codex"];
/// 管理员为 Codex 写的补充要求的长度上限（字符，自定）。
pub const MAX_CODEX_PROMPT: usize = 20_000;

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeInput {
    pub base_system: Option<String>,
    pub cpu: Option<f64>,
    pub memory_mb: Option<u64>,
    pub pids: Option<u64>,
    pub network: Option<Network>,
    pub isolation: Option<Isolation>,
}

pub fn default_runtime(cfg: &Config) -> RuntimeSettings {
    RuntimeSettings {
        base_system: cfg
            .runtime
            .base_systems
            .first()
            .cloned()
            .unwrap_or_else(|| "debian-13".into()),
        cpu: 2.0,
        memory_mb: 4096,
        pids: 4096,
        network: Network::Lan,
        isolation: Isolation::default(),
    }
}

fn invalid(field: &str, msg: impl Into<String>) -> ApiError {
    ApiError::bad_request("invalid_field", msg).with(serde_json::json!({ "field": field }))
}

/// 基础系统须在所属节点公布的列表中（18）。改了运行方式时，新值须在节点可用的
/// 方式中（25），否则返回 422 `isolation_unavailable`。
pub fn merge_runtime_on(
    base_systems: &[String],
    choices: &crate::supervisor::isolation::Choices,
    base: RuntimeSettings,
    input: RuntimeInput,
) -> Result<RuntimeSettings, ApiError> {
    if let Some(i) = input.isolation
        && i != base.isolation
        && !choices.available.contains(&i)
    {
        return Err(ApiError::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "isolation_unavailable",
            format!(
                "所属节点不能用{}运行实例：{}",
                crate::supervisor::multi::label(i),
                choices.reason(i)
            ),
        )
        .with(serde_json::json!({"field": "runtime.isolation", "isolation": i, "reason": choices.reason(i)})));
    }
    let r = RuntimeSettings {
        base_system: input.base_system.unwrap_or(base.base_system),
        cpu: input.cpu.unwrap_or(base.cpu),
        memory_mb: input.memory_mb.unwrap_or(base.memory_mb),
        pids: input.pids.unwrap_or(base.pids),
        network: input.network.unwrap_or(base.network),
        isolation: input.isolation.unwrap_or(base.isolation),
    };
    if !base_systems.contains(&r.base_system) {
        return Err(invalid(
            "runtime.base_system",
            "基础系统版本不在所属节点的列表中",
        ));
    }
    if !(r.cpu > 0.0 && r.cpu <= 256.0) || !r.cpu.is_finite() {
        return Err(invalid("runtime.cpu", "CPU 须大于 0 且不超过 256"));
    }
    if !(64..=1_048_576).contains(&r.memory_mb) {
        return Err(invalid("runtime.memory_mb", "内存须在 64 MB 到 1 TB 之间"));
    }
    if !(16..=65_536).contains(&r.pids) {
        return Err(invalid("runtime.pids", "进程上限须在 16 到 65536 之间"));
    }
    Ok(r)
}

pub fn name(s: &str) -> Result<String, ApiError> {
    let t = s.trim();
    if t.is_empty() || t.chars().count() > 64 || t.chars().any(char::is_control) {
        return Err(invalid("name", "显示名须为 1 到 64 个字符，不含控制字符"));
    }
    Ok(t.to_string())
}

/// 实例简介：0 到 500 个字符，不含换行以外的控制字符（17，长度为自定）。
pub fn description(s: &str) -> Result<String, ApiError> {
    let t = s.trim();
    if t.chars().count() > 500 || t.chars().any(|c| c.is_control() && c != '\n') {
        return Err(invalid(
            "description",
            "简介不超过 500 个字符，不含控制字符",
        ));
    }
    Ok(t.to_string())
}

pub fn backend(s: &str) -> Result<String, ApiError> {
    if !BACKENDS.contains(&s) {
        return Err(invalid("backend", "主后端只能是 native 或 codex"));
    }
    Ok(s.to_string())
}

/// Codex 补充要求：0 到 20000 个字符，不含换行和制表符以外的控制字符。
pub fn codex_prompt(s: &str) -> Result<String, ApiError> {
    if s.chars().count() > MAX_CODEX_PROMPT
        || s.chars().any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(invalid(
            "codex_prompt",
            "Codex 补充要求不超过 20000 个字符，不含控制字符",
        ));
    }
    Ok(s.to_string())
}

/// Codex 账号 ID：1 到 32 个小写字母、数字或连字符，以字母或数字开头（自定）。
pub fn account_id(s: &str) -> Result<String, ApiError> {
    let ok = !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-');
    if !ok {
        return Err(invalid(
            "id",
            "账号 ID 须为 1 到 32 个小写字母、数字或连字符，不以连字符开头",
        ));
    }
    Ok(s.to_string())
}

pub fn model(cfg: &Config, connection: &str, model: &str) -> Result<(), ApiError> {
    let Some(c) = cfg.model_connections.iter().find(|c| c.name == connection) else {
        return Err(invalid("model_connection", "模型连接不在配置中"));
    };
    if model.is_empty()
        || model.len() > 128
        || model.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(invalid("model", "模型名须为 1 到 128 个可见字符"));
    }
    if !c.models.is_empty() && !c.models.iter().any(|m| m == model) {
        return Err(invalid("model", "模型名不在该连接登记的列表中"));
    }
    Ok(())
}

pub fn prompt(s: &str) -> Result<(), ApiError> {
    if s.trim().is_empty() || s.len() > MAX_PROMPT {
        return Err(invalid("prompt", "系统提示词不能为空，且不超过 64 KB"));
    }
    Ok(())
}

pub fn routes(v: &[String]) -> Result<Vec<String>, ApiError> {
    if v.len() > MAX_ROUTES {
        return Err(invalid("routes", "消息入口过多"));
    }
    let mut out: Vec<String> = Vec::new();
    for r in v {
        let ok = !r.is_empty()
            && r.len() <= 64
            && r.bytes()
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && r.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'.' | b'_' | b':' | b'-')
            });
        if !ok {
            return Err(invalid("routes", format!("消息入口名称无效: {r}")));
        }
        if r == CONSOLE {
            return Err(invalid("routes", "console 是保留入口"));
        }
        if out.contains(r) {
            return Err(invalid("routes", format!("消息入口重复: {r}")));
        }
        out.push(r.clone());
    }
    out.sort();
    Ok(out)
}

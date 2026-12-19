//! 邀请文本：`agent-os://join/` 加 JSON 的 base64url（19）。编码不保密。

use base64::Engine;
use serde::{Deserialize, Serialize};

pub const PREFIX: &str = "agent-os://join/";
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Invite {
    pub v: u32,
    pub main_key: String,
    pub endpoints: Vec<String>,
    pub invite_id: String,
    pub token: String,
    pub expires_at: String,
}

impl Invite {
    pub fn encode(&self) -> String {
        let json = serde_json::to_vec(self).expect("invite json");
        format!("{PREFIX}{}", B64.encode(json))
    }

    pub fn decode(s: &str) -> Result<Self, String> {
        let body = s
            .trim()
            .strip_prefix(PREFIX)
            .ok_or("邀请应以 agent-os://join/ 开头")?;
        let json = B64.decode(body.as_bytes()).map_err(|_| "邀请编码无效")?;
        let inv: Invite = serde_json::from_slice(&json).map_err(|_| "邀请内容无效")?;
        if inv.v != 1 {
            return Err(format!("不支持的邀请版本 {}", inv.v));
        }
        if super::identity::decode_key(&inv.main_key).is_none() {
            return Err("邀请里的 Main 公钥无效".into());
        }
        super::endpoint::validate(&inv.endpoints)?;
        Ok(inv)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let id = crate::node::identity::Identity::generate("t").unwrap();
        let i = Invite {
            v: 1,
            main_key: id.public_text(),
            endpoints: vec!["127.0.0.1:7700".into()],
            invite_id: "inv-x".into(),
            token: "t".into(),
            expires_at: "2026-01-01T00:00:00.000Z".into(),
        };
        assert_eq!(Invite::decode(&i.encode()).unwrap(), i);
        assert!(Invite::decode("agent-os://join/!!").is_err());
        assert!(Invite::decode("https://x").is_err());
    }
}

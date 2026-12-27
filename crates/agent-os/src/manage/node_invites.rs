//! 节点邀请、Main 地址列表和节点撤销（19）。见 docs/implementation/nodes.md 第 2 批。
//! 令牌和邀请文本只出现在答复里，不写日志、审计或操作记录。

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{Actor, Control, forbidden};
use crate::admin::{ApiError, ApiResult};
use crate::db::{OptionalExtension, params};
use crate::node::endpoint;
use crate::node::hub::{ENDPOINTS_KEY, NodeHub};
use crate::node::invite::Invite;
use crate::supervisor::nodes::LOCAL;
use crate::util::{fmt_time, now, random_id, random_token, sha256_hex};

/// 令牌有效期和待领取期限（自定）。
pub const TOKEN_TTL: chrono::Duration = chrono::Duration::minutes(10);
pub const CLAIM_TTL: chrono::Duration = chrono::Duration::hours(24);

struct InviteRow {
    id: String,
    status: String,
    created_by: String,
    claim_deadline: Option<String>,
    expires_at: Option<String>,
    node_id: Option<String>,
    created_at: String,
    updated_at: String,
}

/// 显示用的状态：过期由时间推出，不单独存。
fn shown_status(r: &InviteRow, t: &str) -> &'static str {
    match r.status.as_str() {
        "pending_claim" if r.claim_deadline.as_deref().is_some_and(|d| t < d) => "pending_claim",
        "ready" if r.expires_at.as_deref().is_some_and(|d| t < d) => "ready",
        "used" => "used",
        "revoked" => "revoked",
        _ => "expired",
    }
}

fn admin_only(actor: &Actor) -> ApiResult<()> {
    if actor.is_agent() {
        return Err(forbidden("admin_only", "只有网页管理员可以执行这个操作"));
    }
    Ok(())
}

impl Control {
    fn hub_or_err(&self) -> ApiResult<&std::sync::Arc<NodeHub>> {
        self.node_hub()
            .ok_or_else(|| ApiError::internal("节点入口没有启动"))
    }

    fn invite_rows(&self) -> ApiResult<Vec<InviteRow>> {
        let conn = self.store.conn();
        let rows = conn
            .prepare(
                "SELECT id, status, created_by, claim_deadline, expires_at, node_id, created_at,
                   updated_at FROM node_invites ORDER BY created_at DESC, id",
            )?
            .query_map((), |r| {
                Ok(InviteRow {
                    id: r.get(0)?,
                    status: r.get(1)?,
                    created_by: r.get(2)?,
                    claim_deadline: r.get(3)?,
                    expires_at: r.get(4)?,
                    node_id: r.get(5)?,
                    created_at: r.get(6)?,
                    updated_at: r.get(7)?,
                })
            })?
            .collect::<crate::db::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn invite_view(r: &InviteRow, t: &str) -> Value {
        json!({
            "id": r.id,
            "status": shown_status(r, t),
            "created_by": r.created_by,
            "claim_deadline": r.claim_deadline,
            "expires_at": r.expires_at,
            "node_id": r.node_id,
            "created_at": r.created_at,
            "updated_at": r.updated_at,
        })
    }

    /// `GET /api/node-invites`。
    pub fn node_invites(&self, actor: &Actor) -> ApiResult<Value> {
        admin_only(actor)?;
        let t = now();
        let items: Vec<Value> = self
            .invite_rows()?
            .iter()
            .map(|r| Self::invite_view(r, &t))
            .collect();
        Ok(json!({ "items": items }))
    }

    fn require_endpoints(&self) -> ApiResult<Vec<String>> {
        let (list, _) = self.hub_or_err()?.endpoints().map_err(ApiError::internal)?;
        if list.is_empty() {
            return Err(ApiError::conflict(
                "no_endpoints",
                "还没有设置 Main 地址，节点无法连接",
            ));
        }
        Ok(list)
    }

    fn invite_text(&self, id: &str, token: String, expires_at: &str) -> ApiResult<String> {
        let hub = self.hub_or_err()?;
        Ok(Invite {
            v: 1,
            main_key: hub.main_key(),
            endpoints: self.require_endpoints()?,
            invite_id: id.to_string(),
            token,
            expires_at: expires_at.to_string(),
        }
        .encode())
    }

    /// 网页直接创建（`ready`），或管理 Agent 发起（`pending_claim`，按幂等键重试返回原回执）。
    pub async fn create_node_invite(&self, actor: &Actor, key: Option<&str>) -> ApiResult<Value> {
        self.authorize(actor)?;
        self.require_endpoints()?;
        if actor.is_agent() {
            return self
                .once(actor, key, None, "node_invite", json!({}), || async {
                    let id = random_id("inv-");
                    let t = now();
                    let deadline = fmt_time(chrono::Utc::now() + CLAIM_TTL);
                    {
                        let mut conn = self.store.conn();
                        let tx = conn.transaction()?;
                        tx.execute(
                            "INSERT INTO node_invites (id, status, created_by, claim_deadline,
                               created_at, updated_at)
                             VALUES (?1, 'pending_claim', ?2, ?3, ?4, ?4)",
                            params![id, actor.label(), deadline, t],
                        )?;
                        crate::admin::push::queue_event(
                            &tx,
                            &format!("node-invite:{id}"),
                            None,
                            "node_invite",
                        )?;
                        tx.commit()?;
                    }
                    self.audit(
                        actor,
                        "node_invite_create",
                        None,
                        "ok",
                        json!({"invite": id}),
                    );
                    Ok(json!({"id": id, "status": "pending_claim", "claim_deadline": deadline}))
                })
                .await;
        }
        let id = random_id("inv-");
        let token = random_token(32);
        let t = now();
        let expires = fmt_time(chrono::Utc::now() + TOKEN_TTL);
        let text = self.invite_text(&id, token.clone(), &expires)?;
        self.store.conn().execute(
            "INSERT INTO node_invites (id, status, token_hash, created_by, expires_at,
               created_at, updated_at)
             VALUES (?1, 'ready', ?2, ?3, ?4, ?5, ?5)",
            params![id, sha256_hex(token.as_bytes()), actor.label(), expires, t],
        )?;
        self.audit(
            actor,
            "node_invite_create",
            None,
            "ok",
            json!({"invite": id}),
        );
        Ok(json!({"id": id, "status": "ready", "expires_at": expires, "invite": text}))
    }

    /// 领取管理 Agent 发起的邀请。
    pub fn claim_node_invite(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        admin_only(actor)?;
        self.require_endpoints()?;
        let token = random_token(32);
        let t = now();
        let expires = fmt_time(chrono::Utc::now() + TOKEN_TTL);
        let text = self.invite_text(id, token.clone(), &expires)?;
        let n = self.store.conn().execute(
            "UPDATE node_invites SET status='ready', token_hash=?2, expires_at=?3, updated_at=?4
             WHERE id=?1 AND status='pending_claim' AND claim_deadline > ?4",
            params![id, sha256_hex(token.as_bytes()), expires, t],
        )?;
        if n != 1 {
            self.audit(
                actor,
                "node_invite_claim",
                None,
                "rejected",
                json!({"invite": id}),
            );
            return Err(ApiError::conflict(
                "invite_not_claimable",
                "邀请不存在、已领取、已撤销或已过期",
            ));
        }
        self.audit(
            actor,
            "node_invite_claim",
            None,
            "ok",
            json!({"invite": id}),
        );
        Ok(json!({"id": id, "status": "ready", "expires_at": expires, "invite": text}))
    }

    pub fn revoke_node_invite(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        admin_only(actor)?;
        let n = self.store.conn().execute(
            "UPDATE node_invites SET status='revoked', updated_at=?2
             WHERE id=?1 AND status IN ('pending_claim', 'ready')",
            params![id, now()],
        )?;
        if n != 1 {
            return Err(ApiError::conflict(
                "invite_not_revocable",
                "只能撤销待领取或待用的邀请",
            ));
        }
        self.audit(
            actor,
            "node_invite_revoke",
            None,
            "ok",
            json!({"invite": id}),
        );
        Ok(json!({"id": id, "status": "revoked"}))
    }

    pub fn node_endpoints(&self, actor: &Actor) -> ApiResult<Value> {
        admin_only(actor)?;
        let (list, digest) = self.hub_or_err()?.endpoints().map_err(ApiError::internal)?;
        Ok(json!({"endpoints": list, "digest": digest}))
    }

    pub fn set_node_endpoints(&self, actor: &Actor, list: Vec<String>) -> ApiResult<Value> {
        admin_only(actor)?;
        let hub = self.hub_or_err()?.clone();
        if !list.is_empty() {
            endpoint::validate(&list).map_err(|m| ApiError::bad_request("invalid_endpoints", m))?;
        }
        let value = serde_json::to_string(&list).expect("json");
        self.store.set_setting(ENDPOINTS_KEY, &value)?;
        let digest = endpoint::digest(&list);
        self.audit(
            actor,
            "node_endpoints",
            None,
            "ok",
            json!({"endpoints": list, "digest": digest}),
        );
        hub.push_endpoints();
        Ok(json!({"endpoints": list, "digest": digest}))
    }

    /// 只改变 Main 保存的显示名，节点身份、配置和实例归属仍使用节点 ID。
    pub fn rename_node(&self, actor: &Actor, id: &str, name: &str) -> ApiResult<Value> {
        admin_only(actor)?;
        let name = crate::admin::validate::name(name)?;
        let changed = self.store.conn().execute(
            "UPDATE nodes SET name=?2, updated_at=?3 WHERE id=?1",
            params![id, name, now()],
        )?;
        if changed == 0 {
            return Err(ApiError::not_found());
        }
        self.audit(
            actor,
            "node_rename",
            None,
            "ok",
            json!({"node": id, "name": name}),
        );
        self.node(actor, id)
    }

    pub fn revoke_node(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        admin_only(actor)?;
        if id == LOCAL {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "local_node",
                "本机节点不能撤销",
            ));
        }
        let t = now();
        let status: Option<String> = self
            .store
            .conn()
            .query_row("SELECT status FROM nodes WHERE id=?1", [id], |r| r.get(0))
            .optional()?;
        let Some(status) = status else {
            return Err(ApiError::not_found());
        };
        if status == "active" {
            self.store.conn().execute(
                "UPDATE nodes SET status='revoked', revoked_at=?2, updated_at=?2
                 WHERE id=?1 AND status='active'",
                params![id, t],
            )?;
        }
        if let Some(h) = self.node_hub() {
            h.close_node(id, "revoked");
        }
        self.audit(actor, "node_revoke", None, "ok", json!({"node": id}));
        let instances = self.store.node_instances()?;
        let n = self.store.get_node(id)?;
        Ok(self.node_view_pub(&n, &instances))
    }
}

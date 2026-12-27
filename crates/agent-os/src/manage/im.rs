//! 即时消息入口的管理操作（22）：入口与凭据、会话绑定、管理实例的指定人员、称呼。
//! 只对网页管理员开放，`agent admin` 没有对应命令。见 docs/implementation/im-entry.md。

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Actor, Control, forbidden};
use crate::admin::{ApiError, ApiResult};
use crate::db::{Conn, OptionalExtension, params};
use crate::im::{self, secret};
use crate::util::now;

fn admin_only(actor: &Actor) -> ApiResult<()> {
    if actor.is_agent() {
        return Err(forbidden("admin_only", "只有网页管理员可以执行这个操作"));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewEntry {
    pub name: String,
    pub adapter: String,
    pub public_id: String,
    pub secret: String,
    #[serde(default)]
    pub max_attachment_bytes: Option<i64>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct EntryPatch {
    #[serde(default)]
    pub public_id: Option<String>,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub max_attachment_bytes: Option<i64>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub instance_id: String,
    #[serde(default)]
    pub label: Option<String>,
}

/// 数据库里的一个入口。
#[derive(Debug, Clone)]
pub struct EntryRow {
    pub name: String,
    pub adapter: String,
    pub public_id: String,
    pub secret: Option<String>,
    pub max_attachment_bytes: i64,
    pub enabled: bool,
    pub updated_at: String,
    pub updated_by: String,
}

// 检查和写入共用 Store 的连接锁。允许预先保存停用的备用入口。
fn check_active_bot(db: &Conn, name: &str, adapter: &str, public_id: &str) -> ApiResult<()> {
    let count: i64 = db.query_row(
        "SELECT COUNT(*) FROM im_entries WHERE name<>?1 AND adapter=?2 AND public_id=?3 AND enabled=1",
        params![name, adapter, public_id], |r| r.get(0),
    )?;
    if count != 0 {
        return Err(ApiError::conflict(
            "bot_already_enabled",
            "同一机器人已有启用的入口，请先停用原入口",
        ));
    }
    Ok(())
}

fn check_public_id(v: &str) -> ApiResult<()> {
    if v.is_empty() || v.len() > 200 || !v.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ApiError::bad_request(
            "invalid_public_id",
            "App ID 或 Bot ID 须为 1 到 200 个可见 ASCII 字符",
        ));
    }
    Ok(())
}

fn check_secret(v: &str) -> ApiResult<()> {
    if v.is_empty() || v.len() > 1024 || v.chars().any(char::is_control) {
        return Err(ApiError::bad_request(
            "invalid_secret",
            "密钥须为 1 到 1024 字节，不含控制字符",
        ));
    }
    Ok(())
}

fn check_max(v: i64) -> ApiResult<()> {
    if !(1..=im::DEFAULT_MAX_ATTACHMENT).contains(&v) {
        return Err(ApiError::bad_request(
            "invalid_max_attachment_bytes",
            "单个附件上限须在 1 字节到 100 MB 之间",
        ));
    }
    Ok(())
}

fn check_label(v: &Option<String>) -> ApiResult<()> {
    if let Some(l) = v
        && (l.chars().count() > 64 || l.chars().any(char::is_control))
    {
        return Err(ApiError::bad_request(
            "invalid_label",
            "名称最多 64 个字符，不含控制字符",
        ));
    }
    Ok(())
}

impl Control {
    pub fn im_entry_rows(&self) -> ApiResult<Vec<EntryRow>> {
        Self::entry_rows(&self.store.conn())
    }

    fn entry_rows(conn: &Conn) -> ApiResult<Vec<EntryRow>> {
        let rows = conn
            .prepare(
                "SELECT name, adapter, public_id, secret, max_attachment_bytes, enabled,
                   updated_at, updated_by FROM im_entries ORDER BY name",
            )?
            .query_map((), |r| {
                Ok(EntryRow {
                    name: r.get(0)?,
                    adapter: r.get(1)?,
                    public_id: r.get(2)?,
                    secret: r.get(3)?,
                    max_attachment_bytes: r.get(4)?,
                    enabled: r.get::<i64>(5)? != 0,
                    updated_at: r.get(6)?,
                    updated_by: r.get(7)?,
                })
            })?
            .collect::<crate::db::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn im_entry_row(&self, name: &str) -> ApiResult<EntryRow> {
        self.im_entry_rows()?
            .into_iter()
            .find(|e| e.name == name)
            .ok_or_else(ApiError::not_found)
    }

    /// 解开入口密钥。缺少本机密钥文件或解不开时返回 `None`。
    pub fn im_secret(&self, e: &EntryRow) -> Option<String> {
        let stored = e.secret.as_deref()?;
        secret::decrypt(self.store.data_dir(), &e.name, stored).ok()
    }

    fn im_entry_view(&self, e: &EntryRow) -> Value {
        let plain = self.im_secret(e);
        let status = self.im.status(&e.name);
        let state = match (&plain, e.enabled, &status) {
            (None, _, _) => "needs_secret".to_string(),
            (Some(_), false, _) => "stopped".to_string(),
            (Some(_), true, Some(s)) => s.state.clone(),
            (Some(_), true, None) => "stopped".to_string(),
        };
        json!({
            "name": e.name,
            "adapter": e.adapter,
            "public_id": e.public_id,
            "secret_set": e.secret.is_some(),
            "secret_hint": plain.as_deref().map(secret::hint),
            "max_attachment_bytes": e.max_attachment_bytes,
            "enabled": e.enabled,
            "state": state,
            "last_error": status.as_ref().and_then(|s| s.last_error.clone()),
            "state_since": status.as_ref().map(|s| s.since.clone()),
            "last_outage": status.as_ref().and_then(|s| s.last_outage.clone()),
            "updated_at": e.updated_at,
            "updated_by": e.updated_by,
        })
    }

    /// `GET /api/im/entries`。
    pub fn im_entries(&self, actor: &Actor) -> ApiResult<Value> {
        admin_only(actor)?;
        let items: Vec<Value> = self
            .im_entry_rows()?
            .iter()
            .map(|e| self.im_entry_view(e))
            .collect();
        Ok(json!({ "items": items }))
    }

    fn encrypt_secret(&self, entry: &str, plain: &str) -> ApiResult<String> {
        secret::encrypt(self.store.data_dir(), entry, plain).map_err(ApiError::internal)
    }

    /// `POST /api/im/entries`。
    pub fn create_im_entry(&self, actor: &Actor, n: NewEntry) -> ApiResult<Value> {
        admin_only(actor)?;
        if !im::valid_entry_name(&n.name) {
            return Err(ApiError::bad_request(
                "invalid_name",
                "入口名须以小写字母开头，由 1 到 32 个小写字母、数字或连字符组成，不能是 console、agent 或 system",
            ));
        }
        if !self.im.adapter_known(&n.adapter) {
            return Err(ApiError::bad_request(
                "invalid_adapter",
                "适配器只能是 feishu 或 wecom-bot",
            ));
        }
        check_public_id(&n.public_id)?;
        check_secret(&n.secret)?;
        let max = n.max_attachment_bytes.unwrap_or(im::DEFAULT_MAX_ATTACHMENT);
        check_max(max)?;
        let enc = self.encrypt_secret(&n.name, &n.secret)?;
        let conn = self.store.conn();
        if n.enabled.unwrap_or(true) {
            check_active_bot(&conn, &n.name, &n.adapter, &n.public_id)?;
        }
        let res = conn.execute(
            "INSERT INTO im_entries (name, adapter, public_id, secret, max_attachment_bytes,
               enabled, updated_at, updated_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                n.name,
                n.adapter,
                n.public_id,
                enc,
                max,
                n.enabled.unwrap_or(true) as i64,
                now(),
                actor.label()
            ],
        );
        drop(conn);
        match res {
            Ok(_) => {}
            Err(e) if e.is_unique_violation() => {
                return Err(ApiError::conflict("entry_exists", "这个入口名已经存在"));
            }
            Err(e) => return Err(e.into()),
        }
        self.audit(
            actor,
            "im.entry.create",
            None,
            "success",
            json!({"entry": n.name, "adapter": n.adapter}),
        );
        self.im.changed.notify_one();
        Ok(self.im_entry_view(&self.im_entry_row(&n.name)?))
    }

    /// `PUT /api/im/entries/{name}`。密钥整体替换，接口从不返回密钥。
    pub fn update_im_entry(&self, actor: &Actor, name: &str, p: EntryPatch) -> ApiResult<Value> {
        admin_only(actor)?;
        if let Some(v) = &p.public_id {
            check_public_id(v)?;
        }
        if let Some(v) = &p.secret {
            check_secret(v)?;
        }
        if let Some(v) = p.max_attachment_bytes {
            check_max(v)?;
        }
        let replacement = p
            .secret
            .as_deref()
            .map(|v| self.encrypt_secret(name, v))
            .transpose()?;
        let conn = self.store.conn();
        let cur = Self::entry_rows(&conn)?
            .into_iter()
            .find(|e| e.name == name)
            .ok_or_else(ApiError::not_found)?;
        let secret = replacement.or(cur.secret);
        let enabled = p.enabled.unwrap_or(cur.enabled);
        let public_id = p.public_id.as_deref().unwrap_or(&cur.public_id);
        // 不改变旧部署的启用状态，只检查新启用或更换机器人。
        if enabled && (!cur.enabled || public_id != cur.public_id) {
            check_active_bot(&conn, name, &cur.adapter, public_id)?;
        }
        conn.execute(
            "UPDATE im_entries SET public_id=?2, secret=?3, max_attachment_bytes=?4, enabled=?5,
               updated_at=?6, updated_by=?7 WHERE name=?1",
            params![
                name,
                public_id,
                secret,
                p.max_attachment_bytes.unwrap_or(cur.max_attachment_bytes),
                enabled as i64,
                now(),
                actor.label()
            ],
        )?;
        drop(conn);
        let mut detail = json!({"entry": name});
        if p.secret.is_some() {
            detail["secret"] = json!("已更换");
        }
        if let Some(v) = &p.public_id {
            detail["public_id"] = json!(v);
        }
        if let Some(v) = p.enabled {
            detail["enabled"] = json!(v);
        }
        if let Some(v) = p.max_attachment_bytes {
            detail["max_attachment_bytes"] = json!(v);
        }
        self.audit(actor, "im.entry.update", None, "success", detail);
        self.im.changed.notify_one();
        Ok(self.im_entry_view(&self.im_entry_row(name)?))
    }

    /// `DELETE /api/im/entries/{name}`。须先解除全部绑定。
    pub fn delete_im_entry(&self, actor: &Actor, name: &str) -> ApiResult<Value> {
        admin_only(actor)?;
        self.im_entry_row(name)?;
        {
            let mut conn = self.store.conn();
            let tx = conn.transaction()?;
            let bound: i64 = tx.query_row(
                "SELECT COUNT(*) FROM im_chats WHERE entry=?1 AND state<>'unbound'",
                [name],
                |r| r.get(0),
            )?;
            if bound > 0 {
                return Err(ApiError::conflict(
                    "entry_bound",
                    "这个入口还有绑定的会话，请先解除绑定",
                ));
            }
            tx.execute("DELETE FROM im_chats WHERE entry=?1", [name])?;
            tx.execute("DELETE FROM im_names WHERE entry=?1", [name])?;
            tx.execute("DELETE FROM im_entries WHERE name=?1", [name])?;
            tx.commit()?;
        }
        self.im.remove(name);
        self.audit(
            actor,
            "im.entry.delete",
            None,
            "success",
            json!({"entry": name}),
        );
        self.im.changed.notify_one();
        Ok(json!({"deleted": name}))
    }

    /// `GET /api/im/chats?entry=`。
    pub fn im_chats(&self, actor: &Actor, entry: Option<&str>) -> ApiResult<Value> {
        admin_only(actor)?;
        let conn = self.store.conn();
        // 不按入口筛选时用空串匹配全部，避免 PostgreSQL 推断不出 `?1 IS NULL` 的参数类型。
        let items: Vec<Value> = conn
            .prepare(
                "SELECT c.entry, c.chat_key, c.kind, c.label, c.first_seen, c.state, r.instance_id
                 FROM im_chats c
                 LEFT JOIN instance_routes r ON r.route = c.entry || ':' || c.chat_key
                 WHERE ?1 = '' OR c.entry = ?1
                 ORDER BY c.entry, c.first_seen, c.chat_key",
            )?
            .query_map([entry.unwrap_or("")], |r| {
                Ok(json!({
                    "entry": r.get::<String>(0)?,
                    "chat_key": r.get::<String>(1)?,
                    "kind": r.get::<String>(2)?,
                    "label": r.get::<Option<String>>(3)?,
                    "first_seen": r.get::<String>(4)?,
                    "state": r.get::<String>(5)?,
                    "instance_id": r.get::<Option<String>>(6)?,
                }))
            })?
            .collect::<crate::db::Result<Vec<_>>>()?;
        Ok(json!({ "items": items }))
    }

    fn chat_kind(&self, entry: &str, key: &str) -> ApiResult<String> {
        self.store
            .conn()
            .query_row(
                "SELECT kind FROM im_chats WHERE entry=?1 AND chat_key=?2",
                params![entry, key],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(ApiError::not_found)
    }

    /// `PUT /api/im/chats/{entry}/{key}/binding`。只能绑定已发现的会话。
    /// 管理实例只能绑定私聊。
    pub fn bind_im_chat(
        &self,
        actor: &Actor,
        entry: &str,
        key: &str,
        b: Binding,
    ) -> ApiResult<Value> {
        admin_only(actor)?;
        check_label(&b.label)?;
        let kind = self.chat_kind(entry, key)?;
        let inst = self.live_instance(&b.instance_id)?;
        if inst.can_manage && kind != "p2p" {
            return Err(ApiError::conflict(
                "manager_requires_p2p",
                "管理实例只能绑定私聊",
            ));
        }
        let route = im::route(entry, key);
        {
            let mut conn = self.store.conn();
            let tx = conn.transaction()?;
            let current: Option<String> = tx
                .query_row(
                    "SELECT instance_id FROM instance_routes WHERE route=?1",
                    [&route],
                    |r| r.get(0),
                )
                .optional()?;
            match current {
                Some(i) if i == b.instance_id => {}
                Some(_) => {
                    return Err(ApiError::conflict(
                        "chat_bound",
                        "这个会话已经绑定了另一个实例，请先解除绑定",
                    ));
                }
                None => {
                    tx.execute(
                        "INSERT INTO instance_routes (route, instance_id) VALUES (?1, ?2)",
                        params![route, b.instance_id],
                    )?;
                }
            }
            tx.execute(
                "UPDATE im_chats SET state='bound', label=?3 WHERE entry=?1 AND chat_key=?2",
                params![entry, key, b.label],
            )?;
            tx.commit()?;
        }
        self.audit(
            actor,
            "im.chat.bind",
            Some(&b.instance_id),
            "success",
            json!({"entry": entry, "chat_key": key, "label": b.label}),
        );
        Ok(json!({"route": route, "instance_id": b.instance_id, "label": b.label}))
    }

    /// `DELETE /api/im/chats/{entry}/{key}/binding`。已入队的来信及回复保持原归属。
    pub fn unbind_im_chat(&self, actor: &Actor, entry: &str, key: &str) -> ApiResult<Value> {
        admin_only(actor)?;
        self.chat_kind(entry, key)?;
        let route = im::route(entry, key);
        let instance: Option<String> = {
            let mut conn = self.store.conn();
            let tx = conn.transaction()?;
            let instance: Option<String> = tx
                .query_row(
                    "SELECT instance_id FROM instance_routes WHERE route=?1",
                    [&route],
                    |r| r.get(0),
                )
                .optional()?;
            tx.execute("DELETE FROM instance_routes WHERE route=?1", [&route])?;
            tx.execute("DELETE FROM im_operators WHERE route=?1", [&route])?;
            tx.execute(
                "UPDATE im_chats SET state='unbound' WHERE entry=?1 AND chat_key=?2",
                params![entry, key],
            )?;
            tx.commit()?;
            instance
        };
        self.audit(
            actor,
            "im.chat.unbind",
            instance.as_deref(),
            "success",
            json!({"entry": entry, "chat_key": key}),
        );
        Ok(json!({"route": route, "instance_id": instance}))
    }

    /// `GET /api/im/chats/{entry}/{key}/operators`。
    pub fn im_operators(&self, actor: &Actor, entry: &str, key: &str) -> ApiResult<Value> {
        admin_only(actor)?;
        self.chat_kind(entry, key)?;
        let route = im::route(entry, key);
        let conn = self.store.conn();
        let items: Vec<Value> = conn
            .prepare(
                "SELECT user_id, added_at, added_by FROM im_operators WHERE route=?1
                 ORDER BY user_id",
            )?
            .query_map([&route], |r| {
                Ok(json!({
                    "user_id": r.get::<String>(0)?,
                    "added_at": r.get::<String>(1)?,
                    "added_by": r.get::<String>(2)?,
                }))
            })?
            .collect::<crate::db::Result<Vec<_>>>()?;
        Ok(json!({ "items": items }))
    }

    /// `PUT /api/im/chats/{entry}/{key}/operators`：整体替换指定人员。
    pub fn set_im_operators(
        &self,
        actor: &Actor,
        entry: &str,
        key: &str,
        users: Vec<String>,
    ) -> ApiResult<Value> {
        admin_only(actor)?;
        self.chat_kind(entry, key)?;
        if users.len() > 100 || !users.iter().all(|u| im::valid_user_id(u)) {
            return Err(ApiError::bad_request(
                "invalid_user_id",
                "最多 100 个用户 ID，每个为 1 到 200 个可见 ASCII 字符",
            ));
        }
        let route = im::route(entry, key);
        {
            let mut conn = self.store.conn();
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM im_operators WHERE route=?1", [&route])?;
            let t = now();
            let mut seen = std::collections::BTreeSet::new();
            for u in &users {
                if seen.insert(u.clone()) {
                    tx.execute(
                        "INSERT INTO im_operators (route, user_id, added_at, added_by)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![route, u, t, actor.label()],
                    )?;
                    tx.execute(
                        "DELETE FROM im_rejections WHERE route=?1 AND user_id=?2",
                        params![route, u],
                    )?;
                }
            }
            tx.commit()?;
        }
        self.audit(
            actor,
            "im.operators.set",
            None,
            "success",
            json!({"entry": entry, "chat_key": key, "count": users.len()}),
        );
        self.im_operators(actor, entry, key)
    }

    /// `GET /api/im/rejections?entry=`。
    pub fn im_rejections(&self, actor: &Actor, entry: Option<&str>) -> ApiResult<Value> {
        admin_only(actor)?;
        let prefix = entry.map_or_else(|| "%".to_string(), |e| format!("{e}:%"));
        let conn = self.store.conn();
        let items: Vec<Value> = conn
            .prepare(
                "SELECT route, user_id, last_at, count FROM im_rejections
                 WHERE route LIKE ?1 ORDER BY last_at DESC LIMIT 200",
            )?
            .query_map([prefix], |r| {
                Ok(json!({
                    "route": r.get::<String>(0)?,
                    "user_id": r.get::<String>(1)?,
                    "last_at": r.get::<String>(2)?,
                    "count": r.get::<i64>(3)?,
                }))
            })?
            .collect::<crate::db::Result<Vec<_>>>()?;
        Ok(json!({ "items": items }))
    }

    /// `GET /api/im/names/{entry}`。
    pub fn im_names(&self, actor: &Actor, entry: &str) -> ApiResult<Value> {
        admin_only(actor)?;
        self.im_entry_row(entry)?;
        let conn = self.store.conn();
        let items: Vec<Value> = conn
            .prepare("SELECT user_id, name FROM im_names WHERE entry=?1 ORDER BY user_id")?
            .query_map([entry], |r| {
                Ok(json!({"user_id": r.get::<String>(0)?, "name": r.get::<String>(1)?}))
            })?
            .collect::<crate::db::Result<Vec<_>>>()?;
        Ok(json!({ "items": items }))
    }

    /// `PUT /api/im/names/{entry}`：整体替换称呼。称呼只用于显示，不代表授权。
    pub fn set_im_names(
        &self,
        actor: &Actor,
        entry: &str,
        names: Vec<(String, String)>,
    ) -> ApiResult<Value> {
        admin_only(actor)?;
        self.im_entry_row(entry)?;
        if names.len() > 1000
            || !names.iter().all(|(u, n)| {
                im::valid_user_id(u)
                    && !n.is_empty()
                    && n.chars().count() <= 64
                    && !n.chars().any(|c| c.is_control() || c == '@')
            })
        {
            return Err(ApiError::bad_request(
                "invalid_name",
                "称呼须为 1 到 64 个字符，不含控制字符和 @",
            ));
        }
        {
            let mut conn = self.store.conn();
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM im_names WHERE entry=?1", [entry])?;
            for (u, n) in &names {
                tx.execute(
                    "INSERT INTO im_names (entry, user_id, name) VALUES (?1, ?2, ?3)
                     ON CONFLICT (entry, user_id) DO UPDATE SET name = excluded.name",
                    params![entry, u, n],
                )?;
            }
            tx.commit()?;
        }
        self.audit(
            actor,
            "im.names.set",
            None,
            "success",
            json!({"entry": entry, "count": names.len()}),
        );
        self.im_names(actor, entry)
    }

    /// 附件属于这个实例时返回 `(格式, 文件名)`。
    pub fn im_attachment(
        &self,
        actor: &Actor,
        instance: &str,
        digest: &str,
    ) -> ApiResult<(String, String)> {
        admin_only(actor)?;
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ApiError::not_found());
        }
        self.store
            .conn()
            .query_row(
                "SELECT a.mime, e.file_name FROM event_attachments e
                 JOIN events ev ON ev.seq = e.event_seq
                 JOIN attachments a ON a.digest = e.digest
                 WHERE ev.instance_id=?1 AND e.digest=?2 LIMIT 1",
                params![instance, digest],
                |r| Ok((r.get::<String>(0)?, r.get::<Option<String>>(1)?)),
            )
            .optional()?
            .map(|(m, n)| (m, n.unwrap_or_else(|| "attachment".into())))
            .ok_or_else(ApiError::not_found)
    }
}

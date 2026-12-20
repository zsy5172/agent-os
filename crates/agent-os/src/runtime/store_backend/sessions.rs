//! Codex 后端会话相关的持久化操作。

use super::*;

impl Store {
    /// 新建本地会话。角色为 `main` 时同一事务设为实例的主会话；实例已有主会话时返回
    /// `Conflict("main_session")`。
    pub fn create_backend_session(&self, s: &NewSession<'_>) -> Result<BackendSession> {
        let id = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if s.role == "main" {
                let cur: Option<Option<i64>> = tx
                    .query_row(
                        "SELECT main_session FROM instances WHERE id=?1",
                        [s.instance],
                        |r| r.get(0),
                    )
                    .optional()?;
                match cur {
                    None => return Err(StoreError::NotFound),
                    Some(Some(_)) => return Err(StoreError::Conflict("main_session".into())),
                    Some(None) => {}
                }
            }
            let ts = now();
            let id: i64 = tx.query_row(
                "INSERT INTO backend_sessions (instance_id, role, parent_session, backend,
                   backend_version, account, account_identity, cwd, status, epoch,
                   instructions_sha, handoff_summary, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'idle', ?9, ?10, ?11, ?12, ?12)
                 RETURNING id",
                params![
                    s.instance,
                    s.role,
                    s.parent,
                    s.backend,
                    s.version,
                    s.account,
                    s.identity.map(Value::to_string),
                    s.cwd,
                    s.epoch,
                    s.instructions_sha,
                    s.handoff_summary,
                    ts
                ],
                |r| r.get(0),
            )?;
            if s.role == "main" {
                tx.execute(
                    "UPDATE instances SET main_session=?2 WHERE id=?1",
                    params![s.instance, id],
                )?;
            }
            tx.commit()?;
            id
        };
        self.backend_session(id)
    }

    pub fn backend_session(&self, id: i64) -> Result<BackendSession> {
        load_session(&self.conn(), id)
    }

    pub fn backend_sessions(&self, instance: &str) -> Result<Vec<BackendSession>> {
        Ok(self
            .conn()
            .prepare(&format!(
                "SELECT {SESSION_COLS} FROM backend_sessions WHERE instance_id=?1 ORDER BY id"
            ))?
            .query_map([instance], row_to_session)?
            .collect::<db::Result<_>>()?)
    }

    /// 实例当前的主会话。
    pub fn main_backend_session(&self, instance: &str) -> Result<Option<BackendSession>> {
        let conn = self.conn();
        let id: Option<i64> = conn
            .query_row(
                "SELECT main_session FROM instances WHERE id=?1",
                [instance],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        match id {
            Some(id) => Ok(Some(load_session(&conn, id)?)),
            None => Ok(None),
        }
    }

    /// 绑定完成：记下线程、代次、账号身份和开发者说明摘要。
    pub fn bind_backend_session(
        &self,
        id: i64,
        thread_id: &str,
        epoch: i64,
        identity: Option<&Value>,
        instructions_sha: Option<&str>,
    ) -> Result<()> {
        let n = self.conn().execute(
            "UPDATE backend_sessions SET thread_id=?2, epoch=?3,
               account_identity=COALESCE(?4, account_identity),
               instructions_sha=COALESCE(?5, instructions_sha), updated_at=?6
             WHERE id=?1",
            params![
                id,
                thread_id,
                epoch,
                identity.map(Value::to_string),
                instructions_sha,
                now()
            ],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// 修改会话状态。已 `closed` 或 `handed_off` 的会话不再改变，返回是否修改。
    pub fn set_backend_session_status(&self, id: i64, status: &str) -> Result<bool> {
        if status == "blocked" {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let changed = mark_backend_session_blocked(&tx, id)?;
            tx.commit()?;
            return Ok(changed);
        }
        Ok(self.conn().execute(
            "UPDATE backend_sessions SET status=?2, updated_at=?3
             WHERE id=?1 AND status NOT IN ('closed','handed_off')",
            params![id, status, now()],
        )? == 1)
    }

    /// 实例的 L2 子会话改为 `detached`（换代、停机）。返回改动的会话。
    pub fn detach_sub_sessions(&self, instance: &str) -> Result<Vec<i64>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let ids: Vec<i64> = tx
            .prepare(
                "SELECT id FROM backend_sessions WHERE instance_id=?1 AND role='sub'
                   AND status IN ('idle','running','blocked')",
            )?
            .query_map([instance], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        for id in &ids {
            tx.execute(
                "UPDATE backend_sessions SET status='detached', updated_at=?2 WHERE id=?1",
                params![id, now()],
            )?;
        }
        tx.commit()?;
        Ok(ids)
    }

    /// 原子核对退出的代次是否仍运行，只脱离已结束代次的子会话。
    /// 返回 true 表示该代次的共享执行环境可回收。
    pub(crate) fn detach_retired_sub_sessions(&self, instance: &str, epoch: i64) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let live: i64 = tx.query_row(
            "SELECT COUNT(*) FROM instances WHERE id=?1 AND epoch=?2
             AND state IN ('starting','waiting','thinking','executing','paused')",
            params![instance, epoch],
            |r| r.get(0),
        )?;
        if live != 0 {
            return Ok(false);
        }
        tx.execute(
            "UPDATE backend_sessions SET status='detached', updated_at=?3
             WHERE instance_id=?1 AND epoch=?2 AND role='sub'
               AND status IN ('idle','running','blocked')",
            params![instance, epoch, now()],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// 账号的 app-server 退出或登录失效：使用该账号、尚未结束的会话改为 `blocked`。
    /// 返回改动的会话。
    pub fn block_account_sessions(&self, account: &str) -> Result<Vec<i64>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let ids: Vec<i64> = tx
            .prepare(
                "SELECT id FROM backend_sessions WHERE account=?1 AND status IN ('idle','running')",
            )?
            .query_map([account], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        for id in &ids {
            mark_backend_session_blocked(&tx, *id)?;
        }
        tx.commit()?;
        Ok(ids)
    }

    /// 交接（见实现文档“交接”第 3 步），在自己的事务里执行 [`handoff_tx`]。返回交接摘要。
    pub fn handoff_main(
        &self,
        instance: &str,
        from_backend: &str,
        reason: &str,
        close_account: Option<&str>,
    ) -> Result<String> {
        let h = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let h = handoff_tx(&tx, instance, from_backend, reason, close_account)?;
            tx.commit()?;
            h
        };
        self.notify_items(&[(instance.to_string(), h.seq)]);
        Ok(h.summary)
    }

    /// 需要驱动的子会话（服务启动时为它们启动驱动）：未结束的，以及已关闭但还有
    /// 未结算请求的（交接时关闭）。
    pub fn live_sub_sessions(&self) -> Result<Vec<i64>> {
        Ok(self
            .conn()
            .prepare(
                "SELECT id FROM backend_sessions s WHERE role='sub'
                   AND (status IN ('idle','running','closing')
                     OR (status IN ('closed','handed_off') AND EXISTS (
                       SELECT 1 FROM backend_requests r WHERE r.session_id=s.id
                         AND r.kind='turn' AND r.phase IN ('pending','submitted','running'))))
                 ORDER BY id",
            )?
            .query_map((), |r| r.get(0))?
            .collect::<db::Result<_>>()?)
    }

    /// `agent backend resume`：子会话改到当前代次，等驱动重新绑定。
    pub fn rebind_sub_session(&self, id: i64, epoch: i64) -> Result<()> {
        let n = self.conn().execute(
            "UPDATE backend_sessions SET status='idle', epoch=?2, updated_at=?3
             WHERE id=?1 AND role='sub' AND status NOT IN ('closed','closing','handed_off')",
            params![id, epoch, now()],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// 最近一次交接写下的摘要（新主会话保存，供管理端查看）。
    pub fn last_handoff_summary(&self, instance: &str) -> Result<Option<String>> {
        let rows: Vec<String> = self
            .conn()
            .prepare(
                "SELECT payload FROM timeline WHERE instance_id=?1 AND type='system'
                   ORDER BY seq DESC LIMIT 200",
            )?
            .query_map([instance], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        Ok(rows.iter().find_map(|p| {
            let v: Value = serde_json::from_str(p).ok()?;
            (v["kind"] == "handoff")
                .then(|| v["text"].as_str().map(str::to_string))
                .flatten()
        }))
    }
}

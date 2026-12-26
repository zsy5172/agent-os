//! Codex 后端账号相关的持久化操作。

use super::*;

impl Store {
    /// 新建账号。系统用户号取已用的最大号加一，不小于 `uid_base`。`own` 是这个账号原有目录的
    /// 属主（见 `Control::create_codex_account`），没有被别的账号用着就沿用。
    pub fn create_codex_account(
        &self,
        id: &str,
        name: &str,
        method: &str,
        api_key_connection: Option<&str>,
        uid_base: i64,
        own: Option<i64>,
    ) -> Result<CodexAccount> {
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let exists = tx
                .query_row("SELECT 1 FROM codex_accounts WHERE id=?1", [id], |_| Ok(()))
                .optional()?
                .is_some();
            if exists {
                return Err(StoreError::Conflict("account_exists".into()));
            }
            let max: Option<i64> =
                tx.query_row("SELECT MAX(uid) FROM codex_accounts", (), |r| r.get(0))?;
            let next = max.map(|m| m + 1).unwrap_or(uid_base).max(uid_base);
            let uid = match own {
                Some(u)
                    if tx
                        .query_row("SELECT 1 FROM codex_accounts WHERE uid=?1", [u], |_| Ok(()))
                        .optional()?
                        .is_none() =>
                {
                    u
                }
                _ => next,
            };
            let ts = now();
            tx.execute(
                "INSERT INTO codex_accounts (id, uid, name, method, api_key_connection, status,
                   created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'logged_out', ?6, ?6)",
                params![id, uid, name, method, api_key_connection, ts],
            )?;
            tx.commit()?;
        }
        self.codex_account(id)
    }

    pub fn codex_account(&self, id: &str) -> Result<CodexAccount> {
        self.conn()
            .query_row(
                &format!("SELECT {ACCOUNT_COLS} FROM codex_accounts WHERE id=?1"),
                [id],
                row_to_account,
            )
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    pub fn codex_accounts(&self) -> Result<Vec<CodexAccount>> {
        Ok(self
            .conn()
            .prepare(&format!(
                "SELECT {ACCOUNT_COLS} FROM codex_accounts ORDER BY id"
            ))?
            .query_map((), row_to_account)?
            .collect::<db::Result<_>>()?)
    }

    /// 修改状态和诊断。`identity` 为 `Some` 时同时替换身份（`Some(None)` 清除）。
    pub fn set_codex_account_status(
        &self,
        id: &str,
        status: &str,
        identity: Option<Option<&Value>>,
        diagnostic: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn();
        let n = match identity {
            Some(v) => conn.execute(
                "UPDATE codex_accounts SET status=?2, identity=?3, diagnostic=?4, updated_at=?5
                 WHERE id=?1",
                params![id, status, v.map(Value::to_string), diagnostic, now()],
            )?,
            None => conn.execute(
                "UPDATE codex_accounts SET status=?2, diagnostic=?3, updated_at=?4 WHERE id=?1",
                params![id, status, diagnostic, now()],
            )?,
        };
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// 使用该账号的未归档实例。
    pub fn codex_account_users(&self, id: &str) -> Result<Vec<String>> {
        Ok(self
            .conn()
            .prepare("SELECT id FROM instances WHERE codex_account=?1 AND archived=0 ORDER BY id")?
            .query_map([id], |r| r.get(0))?
            .collect::<db::Result<_>>()?)
    }

    /// 删除账号。仍被未归档实例引用时返回 `Conflict("in_use")`；已归档实例上的引用清空
    /// （自定）。
    pub fn delete_codex_account(&self, id: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let used = tx
            .query_row(
                "SELECT 1 FROM instances WHERE codex_account=?1 AND archived=0 LIMIT 1",
                [id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if used {
            return Err(StoreError::Conflict("in_use".into()));
        }
        tx.execute(
            "UPDATE instances SET codex_account=NULL WHERE codex_account=?1",
            [id],
        )?;
        let n = tx.execute("DELETE FROM codex_accounts WHERE id=?1", [id])?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        tx.commit()?;
        Ok(())
    }
}

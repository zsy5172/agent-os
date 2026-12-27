//! 管理模块用到的存储操作（17）：管理权、修订历史、恢复归档、记忆旧版本。

use serde_json::{Value, json};

use crate::db::{self, OptionalExtension, params};
use crate::store::{Instance, Notice, Result, Store, StoreError, insert_routes};
use crate::util::now;

/// 记忆旧版本保留的天数。
pub const MEMORY_VERSION_DAYS: i64 = 30;

impl Store {
    /// 未归档的实例数。
    pub fn count_live_instances(&self) -> Result<i64> {
        Self::live_count(&self.conn())
    }

    pub(super) fn live_count(conn: &db::Conn) -> Result<i64> {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM instances WHERE archived = 0",
            (),
            |r| r.get(0),
        )?)
    }

    /// 当前的管理实例。
    pub fn manager_instance(&self) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id FROM instances WHERE can_manage = 1 AND archived = 0",
                (),
                |r| r.get(0),
            )
            .optional()?)
    }

    /// 授予或收回管理权。授予时在同一事务里收回其他实例的管理权，返回原管理实例。
    /// 目标有在途的停止、重建或归档操作时返回冲突 `operation_in_flight`。
    pub fn set_manager(&self, id: &str, on: bool) -> Result<Option<String>> {
        let prev = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let archived: bool = tx
                .query_row("SELECT archived FROM instances WHERE id=?1", [id], |r| {
                    r.get(0)
                })
                .optional()?
                .ok_or(StoreError::NotFound)?;
            if archived {
                return Err(StoreError::Conflict("archived".into()));
            }
            if on {
                let busy = tx
                    .query_row(
                        "SELECT 1 FROM operations WHERE instance_id=?1
                           AND phase NOT IN ('succeeded','failed')
                           AND kind IN ('stop','reset','archive') LIMIT 1",
                        [id],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some();
                if busy {
                    return Err(StoreError::Conflict("operation_in_flight".into()));
                }
            }
            let prev: Option<String> = tx
                .query_row("SELECT id FROM instances WHERE can_manage = 1", (), |r| {
                    r.get(0)
                })
                .optional()?;
            let ts = now();
            if on {
                tx.execute(
                    "UPDATE instances SET can_manage=0, updated_at=?2 WHERE can_manage=1 AND id<>?1",
                    params![id, ts],
                )?;
            }
            tx.execute(
                "UPDATE instances SET can_manage=?2, updated_at=?3 WHERE id=?1",
                params![id, on, ts],
            )?;
            tx.commit()?;
            prev
        };
        for i in [Some(id.to_string()), prev.clone()].into_iter().flatten() {
            self.notify(Notice::State { instance: i });
        }
        Ok(prev)
    }

    /// 实例的全部配置修订，新的在前。
    pub fn config_revisions(&self, id: &str) -> Result<Vec<Value>> {
        let conn = self.conn();
        let v = conn
            .prepare(
                "SELECT rev, prompt, backend, model_connection, model, auto_memory, created_at,
                   codex_account, codex_prompt
                 FROM instance_configs WHERE instance_id=?1 ORDER BY rev DESC",
            )?
            .query_map([id], |r| {
                Ok(json!({
                    "rev": r.get::<i64>(0)?,
                    "prompt": r.get::<String>(1)?,
                    "backend": r.get::<String>(2)?,
                    "model_connection": r.get::<String>(3)?,
                    "model": r.get::<String>(4)?,
                    "auto_memory": r.get::<bool>(5)?,
                    "created_at": r.get::<String>(6)?,
                    "codex_account": r.get::<Option<String>>(7)?,
                    "codex_prompt": r.get::<String>(8)?,
                }))
            })?
            .collect::<db::Result<_>>()?;
        Ok(v)
    }

    /// 恢复归档：入口从 `archived_routes` 恢复，处于停用状态。入口已被占用时返回
    /// `Conflict("route ...")`。
    pub fn unarchive_instance(&self, id: &str) -> Result<Instance> {
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let (archived, routes): (bool, String) = tx
                .query_row(
                    "SELECT archived, archived_routes FROM instances WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or(StoreError::NotFound)?;
            if !archived {
                return Err(StoreError::Conflict("not_archived".into()));
            }
            let routes: Vec<String> = serde_json::from_str(&routes).unwrap_or_default();
            insert_routes(&tx, id, &routes)?;
            tx.execute(
                "UPDATE instances SET archived=0, archived_at=NULL, enabled=0, state='stopped',
                   archived_routes='[]', updated_at=?2 WHERE id=?1",
                params![id, now()],
            )?;
            tx.commit()?;
        }
        self.notify(Notice::State {
            instance: id.into(),
        });
        self.get_instance(id)
    }

    /// 保存记忆文件的旧内容，同时删除超过保留期的版本。
    pub fn save_memory_version(
        &self,
        instance: &str,
        file: &str,
        content: &str,
        sha256: &str,
        actor: &str,
    ) -> Result<()> {
        let ts = now();
        let cutoff =
            crate::util::fmt_time(chrono::Utc::now() - chrono::Duration::days(MEMORY_VERSION_DAYS));
        let conn = self.conn();
        conn.execute(
            "INSERT INTO memory_versions (instance_id, file, content, sha256, actor, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![instance, file, content, sha256, actor, ts],
        )?;
        conn.execute(
            "DELETE FROM memory_versions WHERE created_at < ?1",
            [cutoff],
        )?;
        Ok(())
    }

    pub fn memory_versions(&self, instance: &str, file: Option<&str>) -> Result<Vec<Value>> {
        let conn = self.conn();
        let map = |r: &db::Row| {
            Ok(json!({
                "id": r.get::<i64>(0)?,
                "file": r.get::<String>(1)?,
                "content": r.get::<String>(2)?,
                "sha256": r.get::<String>(3)?,
                "actor": r.get::<String>(4)?,
                "created_at": r.get::<String>(5)?,
            }))
        };
        const COLS: &str =
            "SELECT id, file, content, sha256, actor, created_at FROM memory_versions";
        let v = match file {
            Some(f) => conn
                .prepare(&format!(
                    "{COLS} WHERE instance_id=?1 AND file=?2 ORDER BY id DESC LIMIT 200"
                ))?
                .query_map(params![instance, f], map)?
                .collect::<db::Result<_>>()?,
            None => conn
                .prepare(&format!(
                    "{COLS} WHERE instance_id=?1 ORDER BY id DESC LIMIT 200"
                ))?
                .query_map([instance], map)?
                .collect::<db::Result<_>>()?,
        };
        Ok(v)
    }
}

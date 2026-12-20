//! 操作的宿主存储读写；事务边界由 Store 保持。

use super::*;

impl Store {
    /// 新建生命周期操作。同一操作者同一幂等键：请求摘要相同返回原操作，不同返回
    /// `KeyReused`；同一实例已有在途的生命周期操作时返回 `InFlight`（17）。
    pub fn create_operation(
        &self,
        actor: &str,
        instance: &str,
        kind: &str,
        key: &str,
        params_json: &Value,
    ) -> std::result::Result<(Operation, bool), OpConflict> {
        let digest =
            request_digest(&json!({"instance": instance, "kind": kind, "params": params_json}));
        let mut conn = self.conn();
        let tx = conn.transaction().map_err(OpConflict::db)?;
        if let Some((op, d)) = find_op_by_key(&tx, actor, key).map_err(OpConflict::Store)? {
            if d.as_deref() == Some(digest.as_str()) {
                return Ok((op, false));
            }
            return Err(OpConflict::KeyReused(Box::new(op)));
        }
        if let Some(op) = tx
            .query_row(
                &format!(
                    "SELECT {OP_COLS} FROM operations WHERE instance_id=?1
                       AND phase NOT IN ('succeeded','failed') AND {LIFECYCLE_FILTER}
                     ORDER BY started_at DESC LIMIT 1"
                ),
                [instance],
                row_to_op,
            )
            .optional()
            .map_err(OpConflict::db)?
        {
            return Err(OpConflict::InFlight(Box::new(op)));
        }
        let id = insert_operation(
            &tx,
            &NewOp {
                actor,
                instance: Some(instance),
                kind,
                key,
                digest: &digest,
                params: params_json,
                phase: "pending",
                result: None,
            },
        )
        .map_err(OpConflict::Store)?;
        tx.commit().map_err(OpConflict::db)?;
        drop(conn);
        let op = self.get_operation(&id).map_err(OpConflict::Store)?;
        self.notify(Notice::State {
            instance: instance.into(),
        });
        Ok((op, true))
    }

    /// 按操作者与幂等键查找操作，连同请求摘要。
    pub fn operation_by_key(
        &self,
        actor: &str,
        key: &str,
    ) -> Result<Option<(Operation, Option<String>)>> {
        let conn = self.conn();
        find_op_by_key(&conn, actor, key)
    }

    pub fn get_operation(&self, id: &str) -> Result<Operation> {
        self.conn()
            .query_row(
                &format!("SELECT {OP_COLS} FROM operations WHERE id=?1"),
                [id],
                row_to_op,
            )
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    /// 当前在途的生命周期操作。修改配置和记忆的记录不计入。
    pub fn current_operation(&self, instance: &str) -> Result<Option<Operation>> {
        Ok(self
            .conn()
            .query_row(
                &format!(
                    "SELECT {OP_COLS} FROM operations WHERE instance_id=?1
                       AND phase NOT IN ('succeeded','failed') AND {LIFECYCLE_FILTER}
                     ORDER BY started_at DESC LIMIT 1"
                ),
                [instance],
                row_to_op,
            )
            .optional()?)
    }

    pub fn recent_operations(&self, instance: &str, limit: i64) -> Result<Vec<Operation>> {
        let conn = self.conn();
        let v = conn
            .prepare(&format!(
                "SELECT {OP_COLS} FROM operations WHERE instance_id=?1
                     ORDER BY started_at DESC LIMIT ?2"
            ))?
            .query_map(params![instance, limit], row_to_op)?
            .collect::<db::Result<_>>()?;
        Ok(v)
    }

    pub fn set_operation_phase(&self, op: &Operation, phase: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE operations SET phase=?2 WHERE id=?1",
            params![op.id, phase],
        )?;
        self.notify(Notice::State {
            instance: op.instance_id.clone(),
        });
        Ok(())
    }

    pub fn finish_operation(
        &self,
        op: &Operation,
        ok: bool,
        result: Option<&str>,
        error: Option<&str>,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE operations SET phase=?2, result=?3, error=?4, finished_at=?5 WHERE id=?1",
            params![
                op.id,
                if ok { "succeeded" } else { "failed" },
                result,
                error,
                now()
            ],
        )?;
        self.notify(Notice::State {
            instance: op.instance_id.clone(),
        });
        Ok(())
    }

    /// 服务启动时，上一次进程留下的在途操作无法继续，标为失败。
    /// 服务重启时把中断的生命周期操作记为失败。重建（`reset`）不在内：启动核对会继续
    /// 完成它（14）。
    pub fn fail_interrupted_operations(&self) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE operations SET phase='failed', error='服务重启，操作中断', finished_at=?1
             WHERE phase NOT IN ('succeeded','failed') AND kind IN
               ('start','stop','restart','archive','recover')",
            [now()],
        )?)
    }

    /// 服务重启时中断的重建操作，按开始时间排序。
    pub fn interrupted_resets(&self) -> Result<Vec<Operation>> {
        Ok(self
            .conn()
            .prepare(&format!(
                "SELECT {OP_COLS} FROM operations
                 WHERE phase NOT IN ('succeeded','failed') AND kind='reset'
                 ORDER BY started_at"
            ))?
            .query_map((), row_to_op)?
            .collect::<db::Result<_>>()?)
    }
}

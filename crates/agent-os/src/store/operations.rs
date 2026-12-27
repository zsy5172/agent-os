//! 操作的宿主存储读写；事务边界由 Store 保持。

use super::*;

/// 实例自己的 `agent reset`（14，docs/implementation/runtime.md 的“反复重置”）：30 分钟内
/// 第 n 次之后至少隔 2ⁿ⁻¹ 分钟，满 5 次后暂停，等管理员处理。
const RESET_LIMIT: usize = 5;
const RESET_WINDOW_SECS: i64 = 30 * 60;
const RESET_WAIT_SECS: i64 = 60;

/// 现在能不能接受 `agent reset`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResetGate {
    Open,
    /// 还要等多少秒。
    Wait(i64),
    /// 已暂停；带最近一次重置的操作 ID。
    Paused(String),
}

impl Store {
    /// 管理员或管理 Agent 最近一次启动、重启或重建之后，实例自己重置得是否过于频繁。
    pub fn reset_gate(
        &self,
        instance: &str,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<ResetGate> {
        let own = format!("agent:{instance}");
        let rows: Vec<(String, String)> = self
            .conn()
            .prepare(
                "SELECT id, started_at FROM operations o WHERE instance_id=?1 AND actor=?2
                   AND kind='reset' AND idempotency_key NOT LIKE 'reset-paused:%'
                   AND NOT EXISTS (SELECT 1 FROM operations a WHERE a.instance_id=?1
                     AND a.actor<>?2 AND a.kind IN ('start','restart','reset')
                     AND a.phase<>'failed' AND a.started_at>=o.started_at)
                 ORDER BY started_at DESC, id LIMIT ?3",
            )?
            .query_map(params![instance, own, RESET_LIMIT as i64], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<db::Result<_>>()?;
        let times: Vec<_> = rows
            .iter()
            .filter_map(|(_, t)| crate::util::parse_time(t))
            .collect();
        let (Some((last, _)), Some(newest), Some(oldest)) =
            (rows.first(), times.first(), times.last())
        else {
            return Ok(ResetGate::Open);
        };
        if times.len() == RESET_LIMIT && (*newest - *oldest).num_seconds() <= RESET_WINDOW_SECS {
            return Ok(ResetGate::Paused(last.clone()));
        }
        let near = times
            .iter()
            .filter(|t| (at - **t).num_seconds() < RESET_WINDOW_SECS)
            .count();
        if near == 0 {
            return Ok(ResetGate::Open);
        }
        let left = (RESET_WAIT_SECS << (near - 1)) - (at - *newest).num_seconds();
        Ok(if left > 0 {
            ResetGate::Wait(left)
        } else {
            ResetGate::Open
        })
    }

    /// 暂停后第一次拒绝：留一条失败的重建操作。同一次暂停再拒绝时返回 `false`。
    pub fn note_reset_paused(&self, instance: &str, last: &str, why: &str) -> Result<bool> {
        let actor = format!("agent:{instance}");
        let key = format!("reset-paused:{last}");
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if find_op_by_key(&tx, &actor, &key)?.is_some() {
                return Ok(false);
            }
            let params = json!({"reason": "agent_reset"});
            let id = insert_operation(
                &tx,
                &NewOp {
                    actor: &actor,
                    instance: Some(instance),
                    kind: "reset",
                    key: &key,
                    digest: "",
                    params: &params,
                    phase: "failed",
                    result: None,
                },
            )?;
            tx.execute(
                "UPDATE operations SET error=?2 WHERE id=?1",
                params![id, why],
            )?;
            tx.commit()?;
        }
        self.notify(Notice::State {
            instance: instance.into(),
        });
        Ok(true)
    }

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

    /// `op` 之后这个实例没有再提交过别的生命周期操作。
    pub fn is_last_operation(&self, op: &Operation) -> Result<bool> {
        let last: Option<String> = self
            .conn()
            .query_row(
                &format!(
                    "SELECT id FROM operations WHERE instance_id=?1 AND {LIFECYCLE_FILTER}
                     ORDER BY started_at DESC, finished_at DESC, id DESC LIMIT 1"
                ),
                [&op.instance_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(last.as_deref() == Some(op.id.as_str()))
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

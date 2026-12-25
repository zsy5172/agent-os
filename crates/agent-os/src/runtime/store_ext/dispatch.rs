//! 派发与前台作业相关的 Runtime 存储。

use super::*;

impl Store {
    /// 派发条件（04）：代次、决策代号、运行状态与完整 runsc ID 都未变时，在同一
    /// 事务里写入生成记录与脚本、分配作业号、建立作业记录并推进交付位置。事务提交后
    /// 才经 bridge 派发。条件不成立返回 `None`，什么也不写：交付位置不动，来信留给
    /// 下一次生成。任一写入失败时整个事务回滚。
    pub fn prepare_dispatch(&self, id: &str, d: &Dispatch<'_>) -> Result<Option<Prepared>> {
        let ts = now();
        let out = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let n = tx.execute(
                "UPDATE instances SET next_job=next_job+1,
                   rounds=CASE WHEN ?5 THEN 1 ELSE rounds+1 END,
                   delivered_seq=CASE WHEN delivered_seq > ?6 THEN delivered_seq ELSE ?6 END
                 WHERE id=?1 AND epoch=?2 AND decision=?3 AND runtime_id=?4
                   AND enabled=1 AND state IN ('waiting','thinking','executing')",
                params![id, d.epoch, d.decision, d.runtime_id, d.had_wake, d.upto],
            )?;
            if n == 0 {
                return Ok(None);
            }
            let generation_seq = insert_timeline(&tx, id, "generation", &ts, d.generation)?;
            let next: i64 =
                tx.query_row("SELECT next_job FROM instances WHERE id=?1", [id], |r| {
                    r.get(0)
                })?;
            let job_id = format!("j{next}");
            let script_id = random_id("s");
            tx.execute(
                "INSERT INTO scripts (instance_id, id, epoch, decision, body, phase, job_id, at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'dispatching', ?6, ?7)",
                params![
                    id,
                    script_id,
                    d.epoch,
                    d.decision,
                    d.body.as_bytes(),
                    job_id,
                    ts
                ],
            )?;
            tx.execute(
                "INSERT INTO jobs (instance_id, job_id, epoch, command, state, started_at, kind, foreground)
                 VALUES (?1, ?2, ?3, ?4, 'running', ?5, 'script', 1)",
                params![id, job_id, d.epoch, d.command, ts],
            )?;
            let mut payload = json!({
                "script_id": script_id,
                "epoch": d.epoch,
                "decision": d.decision,
                "phase": "dispatching",
                "job_id": job_id,
                "body": d.body,
            });
            if let Some(c) = d.tool_call {
                payload["tool_call"] = json!(c);
            }
            if let Some(p) = d.message_phase {
                payload["message_phase"] = json!(p);
            }
            let seq = insert_timeline(&tx, id, "script", &ts, &payload)?;
            tx.execute(
                "UPDATE instances SET state='executing', updated_at=?2 WHERE id=?1",
                params![id, ts],
            )?;
            tx.commit()?;
            (
                Prepared {
                    script_id,
                    job_id,
                    seq,
                },
                generation_seq,
            )
        };
        let (out, generation_seq) = out;
        self.item(id, generation_seq);
        self.item(id, out.seq);
        self.notify(Notice::State {
            instance: id.into(),
        });
        Ok(Some(out))
    }

    pub fn foreground_script(&self, id: &str, epoch: i64) -> Result<Option<Foreground>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT s.id, s.job_id, s.at,
                   (SELECT t.seq FROM timeline t WHERE t.instance_id=s.instance_id AND t.type='script'
                      AND json_extract(t.payload,'$.script_id')=s.id)
                 FROM scripts s WHERE s.instance_id=?1 AND s.epoch=?2
                   AND s.phase='dispatching' AND s.job_id IS NOT NULL ORDER BY s.at DESC LIMIT 1",
                params![id, epoch],
                |r| {
                    Ok(Foreground {
                        seq: r.get::<Option<i64>>(3)?.unwrap_or(0),
                        script_id: r.get(0)?,
                        job_id: r.get(1)?,
                        at: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// 旧代未结束的前台脚本记为中断（新一代就绪后）。
    pub fn interrupt_old_scripts(&self, id: &str, epoch: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE scripts SET phase='interrupted' WHERE instance_id=?1 AND epoch<?2
               AND phase='dispatching'",
            params![id, epoch],
        )?;
        Ok(())
    }

    pub fn script_result(&self, id: &str, job: &str) -> Result<Option<ScriptResult>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT s.phase, s.wait, j.exit_code, j.signal FROM scripts s
                 LEFT JOIN jobs j ON j.instance_id=s.instance_id AND j.job_id=s.job_id
                 WHERE s.instance_id=?1 AND s.job_id=?2",
                params![id, job],
                |r| {
                    Ok(ScriptResult {
                        phase: r.get(0)?,
                        wait: r.get(1)?,
                        exit: r.get(2)?,
                        signal: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// `agent wait`：登记本脚本的等待意向。
    pub fn set_wait(&self, id: &str, job: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE scripts SET wait=1 WHERE instance_id=?1 AND job_id=?2",
            params![id, job],
        )? > 0)
    }

    /// 派发失败（实例内拒绝或连接中断后确认未收到）：脚本记为取消，作业结算。
    pub fn cancel_dispatch(&self, id: &str, job: &str, reason: &str) -> Result<()> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE scripts SET phase='cancelled' WHERE instance_id=?1 AND job_id=?2",
                params![id, job],
            )?;
            tx.execute(
                "UPDATE jobs SET state='done', ended_at=?3, signal='not_dispatched'
                 WHERE instance_id=?1 AND job_id=?2 AND state='running'",
                params![id, job, ts],
            )?;
            let script_id: String = tx.query_row(
                "SELECT id FROM scripts WHERE instance_id=?1 AND job_id=?2",
                params![id, job],
                |r| r.get(0),
            )?;
            let obs = Observation {
                script_id,
                job_id: Some(job.into()),
                stderr: format!("脚本没有执行：{reason}\n"),
                ..Default::default()
            };
            let seq = insert_timeline(&tx, id, "observation", &ts, &serde_json::to_value(obs)?)?;
            tx.commit()?;
            seq
        };
        self.item(id, seq);
        Ok(())
    }
}

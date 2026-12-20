//! 作业事件相关的 Runtime 存储。

use super::*;

impl Store {
    /// 测试用：直接建立一条运行中的作业记录。
    #[cfg(test)]
    pub fn job_started(&self, id: &str, job: &str, kind: &str, command: &str) -> Result<()> {
        let foreground = false;
        self.conn().execute(
            "INSERT INTO jobs (instance_id, job_id, epoch, command, state, started_at, kind, foreground)
             SELECT id, ?2, epoch, ?3, 'running', ?4, ?5, ?6 FROM instances WHERE id=?1
             ON CONFLICT DO NOTHING",
            params![id, job, command, now(), kind, foreground],
        )?;
        Ok(())
    }

    pub fn job_gap(&self, id: &str, job: &str, from: i64, to: i64) -> Result<()> {
        let conn = self.conn();
        let have: i64 = conn.query_row(
            "SELECT COUNT(*) FROM job_output WHERE instance_id=?1 AND job_id=?2 AND block BETWEEN ?3 AND ?4",
            params![id, job, from, to],
            |r| r.get(0),
        )?;
        let dup: i64 = conn.query_row(
            "SELECT COUNT(*) FROM job_output_gaps WHERE instance_id=?1 AND job_id=?2 AND from_block=?3 AND to_block=?4",
            params![id, job, from, to],
            |r| r.get(0),
        )?;
        if have == 0 && dup == 0 {
            conn.execute(
                "INSERT INTO job_output_gaps (instance_id, job_id, from_block, to_block) VALUES (?1, ?2, ?3, ?4)",
                params![id, job, from, to],
            )?;
        }
        Ok(())
    }

    /// 本代尚未结算的作业，以及能补发时的决策代号与脚本原文（04）。
    pub fn unsettled_jobs(&self, id: &str, epoch: i64) -> Result<Vec<Unsettled>> {
        let conn = self.conn();
        let rows = conn
            .prepare(
                "SELECT j.job_id, s.decision, s.body FROM jobs j
                 LEFT JOIN scripts s ON s.instance_id=j.instance_id AND s.job_id=j.job_id AND s.phase='dispatching'
                 WHERE j.instance_id=?1 AND j.epoch=?2 AND j.state='running'
                 ORDER BY j.started_at, j.job_id",
            )?
            .query_map(params![id, epoch], |r| {
                let decision: Option<i64> = r.get(1)?;
                let body: Option<Vec<u8>> = r.get(2)?;
                Ok(Unsettled {
                    job: r.get(0)?,
                    script: decision.zip(body),
                })
            })?
            .collect::<db::Result<_>>()?;
        Ok(rows)
    }

    /// 无法补发、daemon 也不认识的作业：结果未知。
    pub fn settle_unknown_job(&self, id: &str, job: &str) -> Result<()> {
        let last: i64 = self.conn().query_row(
            "SELECT COALESCE(MAX(block),0) FROM job_output WHERE instance_id=?1 AND job_id=?2",
            params![id, job],
            |r| r.get(0),
        )?;
        self.job_top_exit(id, job, None, Some("unknown"), last, false)
    }

    /// 顶层退出，作业结束。仍在前台的脚本写观察；后台作业写 `[job jN done]`
    /// （唤醒模型）。重复的退出事件不产生第二次完成。`late` 表示仍有进程持有输出，
    /// 之后的输出不保存，观察里注明（01）。
    pub fn job_top_exit(
        &self,
        id: &str,
        job: &str,
        exit: Option<i32>,
        signal: Option<&str>,
        cursor: i64,
        late: bool,
    ) -> Result<()> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let row: Option<(String, bool, String)> = tx
                .query_row(
                    "SELECT state, foreground, kind FROM jobs WHERE instance_id=?1 AND job_id=?2",
                    params![id, job],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((state, foreground, _kind)) = row else {
                return Ok(());
            };
            let script: Option<String> = tx
                .query_row(
                    "SELECT id FROM scripts WHERE instance_id=?1 AND job_id=?2 AND phase='dispatching'",
                    params![id, job],
                    |r| r.get(0),
                )
                .optional()?;
            tx.execute(
                "UPDATE jobs SET state=CASE WHEN state='running' AND ?5='unknown' THEN 'interrupted' WHEN state='running' THEN 'done' ELSE state END,
                   ended_at=COALESCE(ended_at, ?3), exit_code=COALESCE(exit_code, ?4),
                   signal=COALESCE(signal, ?5), cursor=?6, foreground=0
                 WHERE instance_id=?1 AND job_id=?2",
                params![id, job, ts, exit, signal, cursor],
            )?;
            let seq = if let Some(script_id) = script {
                let mut obs = observation(&tx, id, job, &script_id, cursor, exit, signal, None)?;
                if late {
                    obs.notes.push(LATE_NOTE.into());
                }
                tx.execute(
                    "UPDATE scripts SET phase='done' WHERE instance_id=?1 AND id=?2",
                    params![id, script_id],
                )?;
                Some(insert_timeline(
                    &tx,
                    id,
                    "observation",
                    &ts,
                    &serde_json::to_value(obs)?,
                )?)
            } else if state == "running" && !foreground {
                let mut payload =
                    json!({"job_id": job, "event": "done", "exit": exit, "signal": signal});
                if late {
                    payload["late"] = json!(true);
                }
                Some(insert_timeline(&tx, id, "job", &ts, &payload)?)
            } else {
                None
            };
            tx.commit()?;
            seq
        };
        if let Some(seq) = seq {
            self.item(id, seq);
        }
        Ok(())
    }

    /// 前台脚本转后台：以当时已提交的输出写观察，注明作业号和原因。
    /// 脚本已经结束时返回 `false`。
    pub fn move_to_background(&self, id: &str, job: &str, reason: &str) -> Result<bool> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let script: Option<String> = tx
                .query_row(
                    "SELECT s.id FROM scripts s JOIN jobs j ON j.instance_id=s.instance_id AND j.job_id=s.job_id
                     WHERE s.instance_id=?1 AND s.job_id=?2 AND s.phase='dispatching' AND j.state='running'",
                    params![id, job],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(script_id) = script else {
                return Ok(false);
            };
            let cursor: i64 = tx.query_row(
                "SELECT COALESCE(MAX(block), 0) FROM job_output WHERE instance_id=?1 AND job_id=?2",
                params![id, job],
                |r| r.get(0),
            )?;
            let obs = observation(&tx, id, job, &script_id, cursor, None, None, Some(reason))?;
            tx.execute(
                "UPDATE scripts SET phase='background' WHERE instance_id=?1 AND id=?2",
                params![id, script_id],
            )?;
            tx.execute(
                "UPDATE jobs SET foreground=0, cursor=?3 WHERE instance_id=?1 AND job_id=?2",
                params![id, job, cursor],
            )?;
            let seq = insert_timeline(&tx, id, "observation", &ts, &serde_json::to_value(obs)?)?;
            tx.commit()?;
            seq
        };
        self.item(id, seq);
        Ok(true)
    }
}

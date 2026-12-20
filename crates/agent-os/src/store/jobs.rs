//! 作业的宿主存储读写；事务边界由 Store 保持。

use super::*;

impl Store {
    pub fn start_job(&self, instance: &str, job_id: &str, command: &str) -> Result<i64> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let epoch: i64 =
                tx.query_row("SELECT epoch FROM instances WHERE id=?1", [instance], |r| {
                    r.get(0)
                })?;
            tx.execute(
                "INSERT INTO jobs (instance_id, job_id, epoch, command, state, started_at)
                 VALUES (?1, ?2, ?3, ?4, 'running', ?5)",
                params![instance, job_id, epoch, command, ts],
            )?;
            let payload = json!({"job_id": job_id, "event": "started", "command": command});
            let seq = insert_timeline(&tx, instance, "job", &ts, &payload)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(seq)
    }

    pub fn finish_job(
        &self,
        instance: &str,
        job_id: &str,
        exit_code: Option<i32>,
        signal: Option<&str>,
    ) -> Result<i64> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let n = tx.execute(
                "UPDATE jobs SET state='done', ended_at=?3, exit_code=?4, signal=?5
                 WHERE instance_id=?1 AND job_id=?2 AND state != 'done'",
                params![instance, job_id, ts, exit_code, signal],
            )?;
            if n == 0 {
                return Err(StoreError::Conflict("job not running".into()));
            }
            let payload =
                json!({"job_id": job_id, "event": "done", "exit": exit_code, "signal": signal});
            let seq = insert_timeline(&tx, instance, "job", &ts, &payload)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(seq)
    }

    /// 管理员取消作业：记录作业终态，写一条不单独唤醒模型的系统事件（16、A39）。
    pub fn cancel_job_by_admin(&self, instance: &str, job_id: &str) -> Result<i64> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let n = tx.execute(
                "UPDATE jobs SET state='done', ended_at=?3, signal='cancelled', cancelled_by_admin=1
                 WHERE instance_id=?1 AND job_id=?2 AND state != 'done'",
                params![instance, job_id, ts],
            )?;
            if n == 0 {
                return Err(StoreError::Conflict("job not running".into()));
            }
            let payload = json!({"job_id": job_id, "event": "cancelled", "by_admin": true});
            tx.execute(
                "INSERT INTO events (instance_id, source, external_id, body, sender, at, wake)
                 VALUES (?1, 'system.job_cancelled', ?2, ?3, NULL, ?4, 0)",
                params![instance, job_id, serde_json::to_string(&payload)?, ts],
            )?;
            let seq = insert_timeline(&tx, instance, "job", &ts, &payload)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(seq)
    }

    /// 停机后结算：本代仍标为运行中的作业记为中断，返回作业号（14）。
    pub fn settle_jobs(&self, instance: &str) -> Result<Vec<String>> {
        let conn = self.conn();
        let ids: Vec<String> = conn
            .prepare(
                "SELECT job_id FROM jobs WHERE instance_id=?1 AND state='running' ORDER BY job_id",
            )?
            .query_map([instance], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        conn.execute(
            "UPDATE jobs SET state='interrupted', ended_at=?2 WHERE instance_id=?1 AND state='running'",
            params![instance, now()],
        )?;
        Ok(ids)
    }

    pub fn list_jobs(&self, instance: &str) -> Result<Vec<Job>> {
        let conn = self.conn();
        let v = conn
            .prepare(
                "SELECT job_id, epoch, command, state, started_at, ended_at, exit_code, signal,
                   restarts, cancelled_by_admin FROM jobs WHERE instance_id=?1
                 ORDER BY started_at DESC, job_id DESC",
            )?
            .query_map([instance], row_to_job)?
            .collect::<db::Result<_>>()?;
        Ok(v)
    }

    pub fn get_job(&self, instance: &str, job_id: &str) -> Result<Job> {
        self.conn()
            .query_row(
                "SELECT job_id, epoch, command, state, started_at, ended_at, exit_code, signal,
                   restarts, cancelled_by_admin FROM jobs WHERE instance_id=?1 AND job_id=?2",
                params![instance, job_id],
                row_to_job,
            )
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    pub fn append_job_output(
        &self,
        instance: &str,
        job_id: &str,
        block: i64,
        stream: &str,
        data: &[u8],
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO job_output (instance_id, job_id, block, stream, data)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
            params![instance, job_id, block, stream, data],
        )?;
        Ok(())
    }

    pub fn add_job_output_gap(
        &self,
        instance: &str,
        job_id: &str,
        from: i64,
        to: i64,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO job_output_gaps (instance_id, job_id, from_block, to_block) VALUES (?1, ?2, ?3, ?4)",
            params![instance, job_id, from, to],
        )?;
        Ok(())
    }

    pub fn job_output(
        &self,
        instance: &str,
        job_id: &str,
        after: i64,
        limit: i64,
    ) -> Result<(Vec<OutputBlock>, Vec<Gap>)> {
        let conn = self.conn();
        let blocks = conn
            .prepare(
                "SELECT block, stream, data FROM job_output WHERE instance_id=?1 AND job_id=?2
                   AND block>?3 ORDER BY block LIMIT ?4",
            )?
            .query_map(params![instance, job_id, after, limit], |r| {
                let data: Vec<u8> = r.get(2)?;
                Ok(OutputBlock {
                    block: r.get(0)?,
                    stream: r.get(1)?,
                    data: String::from_utf8_lossy(&data).into_owned(),
                })
            })?
            .collect::<db::Result<_>>()?;
        let gaps = conn
            .prepare(
                "SELECT from_block, to_block FROM job_output_gaps WHERE instance_id=?1 AND job_id=?2
                 ORDER BY from_block",
            )?
            .query_map(params![instance, job_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<db::Result<_>>()?;
        Ok((blocks, gaps))
    }
}

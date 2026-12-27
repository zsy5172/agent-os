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
        if block < 0 {
            return Err(StoreError::Invalid("输出块序号无效".into()));
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let added = tx.execute(
            "INSERT INTO job_output (instance_id, job_id, block, stream, data)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
            params![instance, job_id, block, stream, data],
        )?;
        // 正常顺序写入时一次更新即可。若有更晚的块或缺口，则在下面核对整个连续范围。
        if tx.execute(
            "UPDATE jobs SET cursor=?3 WHERE instance_id=?1 AND job_id=?2
             AND COALESCE(cursor,0)=?3-1
             AND NOT EXISTS (SELECT 1 FROM job_output WHERE instance_id=?1 AND job_id=?2 AND block>?3)
             AND NOT EXISTS (SELECT 1 FROM job_output_gaps WHERE instance_id=?1 AND job_id=?2 AND to_block>=?3)",
            params![instance, job_id, block],
        )? == 1 {
            tx.commit()?;
            return Ok(());
        }
        if added > 0 {
            // 重发的块可能落在先前记录的缺口里（包括清理留下的缺口）。
            let gaps = tx
                .prepare(
                    "SELECT from_block, to_block FROM job_output_gaps
                 WHERE instance_id=?1 AND job_id=?2 AND from_block<=?3 AND to_block>=?3",
                )?
                .query_map(params![instance, job_id, block], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
                .collect::<db::Result<Vec<(i64, i64)>>>()?;
            if !gaps.is_empty() {
                tx.execute(
                    "DELETE FROM job_output_gaps WHERE instance_id=?1 AND job_id=?2
                     AND from_block<=?3 AND to_block>=?3",
                    params![instance, job_id, block],
                )?;
                for (start, end) in gaps {
                    if start < block {
                        write_gap(&tx, instance, job_id, start, block - 1)?;
                    }
                    if end > block {
                        write_gap(&tx, instance, job_id, block + 1, end)?;
                    }
                }
            }
        }
        Self::output_cursor(&tx, instance, job_id)?;
        tx.commit()?;
        Ok(())
    }

    /// 04：前缀中的每一块都有数据或明确的缺失区间。旧版本只在转后台和
    /// 退出时写游标，第一次从那个位置补起。通常只需读新收到的一个块号。
    pub(crate) fn output_cursor(tx: &db::Conn, instance: &str, job: &str) -> Result<i64> {
        let saved: i64 = tx.query_row(
            "SELECT COALESCE(cursor,0) FROM jobs WHERE instance_id=?1 AND job_id=?2",
            params![instance, job],
            |r| r.get(0),
        )?;
        let ranges = tx
            .prepare(
                "SELECT block, block FROM job_output WHERE instance_id=?1 AND job_id=?2 AND block>?3
                 UNION ALL SELECT from_block, to_block FROM job_output_gaps
                 WHERE instance_id=?1 AND job_id=?2 AND to_block>?3 ORDER BY 1",
            )?
            .query_map(params![instance, job, saved], |r| {
                Ok((r.get::<i64>(0)?, r.get::<i64>(1)?))
            })?;
        let mut cursor = saved;
        for range in ranges {
            let (a, b) = range?;
            if a > cursor.saturating_add(1) {
                break;
            }
            cursor = cursor.max(b);
        }
        if cursor > saved {
            tx.execute(
                "UPDATE jobs SET cursor=?3 WHERE instance_id=?1 AND job_id=?2",
                params![instance, job, cursor],
            )?;
        }
        Ok(cursor)
    }

    pub fn add_job_output_gap(
        &self,
        instance: &str,
        job_id: &str,
        from: i64,
        to: i64,
    ) -> Result<()> {
        if from < 0 || to < from {
            return Err(StoreError::Invalid("输出缺失区间无效".into()));
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        Self::fill_gap(&tx, instance, job_id, from, to)?;
        tx.commit()?;
        Ok(())
    }

    /// 把 `from..=to` 里没有数据的块记为缺失，并推进连续游标。
    pub(crate) fn fill_gap(
        tx: &db::Conn,
        instance: &str,
        job_id: &str,
        from: i64,
        to: i64,
    ) -> Result<()> {
        // 确认丢失时，daemon 报的区间可能只有一部分确实缺失。将相邻或
        // 重叠的旧区间并入，再扣掉所有已有的块，重发不产生重复记录。
        let (lo, hi) = (from.saturating_sub(1), to.saturating_add(1));
        let (start, end): (Option<i64>, Option<i64>) = tx.query_row(
            "SELECT MIN(from_block), MAX(to_block) FROM job_output_gaps
             WHERE instance_id=?1 AND job_id=?2 AND to_block>=?3 AND from_block<=?4",
            params![instance, job_id, lo, hi],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if start.is_some() {
            tx.execute(
                "DELETE FROM job_output_gaps
                 WHERE instance_id=?1 AND job_id=?2 AND to_block>=?3 AND from_block<=?4",
                params![instance, job_id, lo, hi],
            )?;
        }
        let mut first = from.min(start.unwrap_or(from));
        let last = to.max(end.unwrap_or(to));
        let blocks = tx
            .prepare(
                "SELECT block FROM job_output WHERE instance_id=?1 AND job_id=?2
             AND block BETWEEN ?3 AND ?4 ORDER BY block",
            )?
            .query_map(params![instance, job_id, first, last], |r| r.get::<i64>(0))?;
        let mut tail = true;
        for block in blocks {
            let block = block?;
            if first < block {
                write_gap(tx, instance, job_id, first, block - 1)?;
            }
            if block == last {
                tail = false;
                break;
            }
            first = block + 1;
        }
        if tail {
            write_gap(tx, instance, job_id, first, last)?;
        }
        Self::output_cursor(tx, instance, job_id)?;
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

fn write_gap(tx: &db::Conn, id: &str, job: &str, from: i64, to: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO job_output_gaps (instance_id, job_id, from_block, to_block) VALUES (?1, ?2, ?3, ?4)",
        params![id, job, from, to],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn output_cursor_only_advances_over_durable_data_or_gaps() {
        let fx = crate::testutil::fixture();
        let s = &fx.store;
        let cursor = || fx.count("SELECT COALESCE(cursor, 0) FROM jobs WHERE instance_id=?1");
        let gaps = || s.job_output(&fx.id, "j1", 0, 10).unwrap().1;
        let block = |b| {
            s.append_job_output(&fx.id, "j1", b, "stdout", b"x")
                .unwrap()
        };
        s.job_started(&fx.id, "j1", "script", "echo").unwrap();
        block(1);
        block(4);
        assert_eq!(cursor(), 1);
        assert!(
            s.job_top_exit(&fx.id, "j1", Some(0), None, 0, false)
                .is_err()
        );
        fx.fail_inserts("job_output_gaps");
        // 缺失区间写不进去时，退出也不能提交。
        assert!(
            s.job_top_exit(&fx.id, "j1", Some(0), None, 4, false)
                .is_err()
        );
        assert!(s.job_gap(&fx.id, "j1", 1, 6).is_err());
        assert_eq!(cursor(), 1);
        fx.heal("job_output_gaps");
        for _ in 0..2 {
            s.job_gap(&fx.id, "j1", 1, 6).unwrap();
            assert_eq!(cursor(), 6);
            assert_eq!(gaps(), [(2, 3), (5, 6)]);
        }
        block(3);
        s.job_gap(&fx.id, "j1", 6, 7).unwrap();
        assert_eq!(cursor(), 7);
        assert_eq!(gaps(), [(2, 2), (5, 7)]);
        s.settle_unknown_job(&fx.id, "j1").unwrap();
        assert_eq!(cursor(), 7);
    }

    /// 宿主掉电丢了已确认的块，daemon 不会再发：缺的部分记为缺失，作业照常结束。
    #[test]
    fn top_exit_marks_blocks_the_daemon_no_longer_holds_as_missing() {
        let fx = crate::testutil::fixture();
        let s = &fx.store;
        s.job_started(&fx.id, "j1", "script", "echo").unwrap();
        for b in [1, 4] {
            s.append_job_output(&fx.id, "j1", b, "stdout", b"x")
                .unwrap();
        }
        for _ in 0..2 {
            s.job_top_exit(&fx.id, "j1", Some(3), None, 6, false)
                .unwrap();
            let (blocks, gaps) = s.job_output(&fx.id, "j1", 0, 10).unwrap();
            assert_eq!(blocks.iter().map(|b| b.block).collect::<Vec<_>>(), [1, 4]);
            assert_eq!(gaps, [(2, 3), (5, 6)]);
        }
        let job = s.get_job(&fx.id, "j1").unwrap();
        assert_eq!((job.state.as_str(), job.exit_code), ("done", Some(3)));
    }
}

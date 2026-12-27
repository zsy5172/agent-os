//! 记录的保留与清理（04、14，做法见 `docs/implementation/retention.md`）。
//! 每批在一个小事务里完成，两批之间放开数据库连接。

use std::collections::HashSet;

use super::*;
use crate::config::RetentionConfig;
use crate::util::fmt_time;

/// 每批处理的输出块数和会话记录数。
const BLOCKS: i64 = 1000;
const ROWS: i64 = 500;
/// 超过上限时每个作业留下的末尾，依次收紧。
const TAILS: [i64; 2] = [4 << 20, 64 << 10];
/// 不清理的最近来信和回复条数，与切换后端的交接说明一致。
const RECENT: i64 = 10;

/// 一次清理的结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Purged {
    /// 删除的作业输出字节数。
    pub bytes: i64,
    /// 删除的会话记录条数。
    pub rows: usize,
    /// 删除的附件文件数。
    pub files: usize,
}

/// 有输出的作业。
struct Job {
    id: String,
    running: bool,
    /// 前台脚本：结束时要用全部输出写观察。
    foreground: bool,
    started: String,
    ended: Option<String>,
    bytes: i64,
}

impl Store {
    /// 按 `cfg` 清理全部实例。一个实例出错不影响其他实例。
    pub fn purge(
        &self,
        cfg: &RetentionConfig,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<Purged> {
        let ids: Vec<String> = self
            .conn()
            .prepare("SELECT id FROM instances ORDER BY id")?
            .query_map((), |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        let before = |days: u32| {
            if days == 0 {
                return None;
            }
            at.checked_sub_signed(chrono::Duration::days(days.into()))
                .map(fmt_time)
        };
        let (old_output, old_rows) = (before(cfg.job_output_days), before(cfg.history_days));
        let cap = i64::try_from(cfg.job_output_bytes).unwrap_or(i64::MAX);
        let mut sum = Purged::default();
        for id in &ids {
            let mut one = || -> Result<()> {
                sum.bytes += self.purge_output(id, old_output.as_deref(), cap)?;
                if let Some(cutoff) = &old_rows {
                    self.purge_history(id, cutoff, cfg.history_days, &mut sum)?;
                }
                Ok(())
            };
            if let Err(e) = one() {
                tracing::warn!(instance = %id, "清理旧记录失败：{e}");
            }
        }
        Ok(sum)
    }

    /// 不大于这个序号的会话记录不再构成下一次请求。
    fn purge_boundary(&self, id: &str) -> Result<i64> {
        let conn = self.conn();
        let (backend, window, delivered): (String, i64, i64) = conn.query_row(
            "SELECT backend, window_start, delivered_seq FROM instances WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if backend == "native" {
            return Ok(window);
        }
        let open: Vec<String> = conn
            .prepare(
                "SELECT batch FROM backend_requests WHERE instance_id=?1
                   AND phase IN ('pending','submitted','running')",
            )?
            .query_map([id], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        let first = open
            .iter()
            .filter_map(|b| serde_json::from_str::<Vec<i64>>(b).ok())
            .flatten()
            .min();
        Ok(first.map_or(delivered, |s| delivered.min(s - 1)))
    }

    fn purge_output(&self, id: &str, cutoff: Option<&str>, cap: i64) -> Result<i64> {
        let mut jobs = self.output_jobs(id)?;
        let mut total: i64 = jobs.iter().map(|j| j.bytes).sum();
        let expired = |j: &Job| cutoff.is_some_and(|c| j.ended.as_deref().is_some_and(|e| e < c));
        if total <= cap && !jobs.iter().any(expired) {
            return Ok(0);
        }
        let boundary = self.purge_boundary(id)?;
        let recent = self.jobs_after(id, boundary)?;
        let whole = |j: &Job| {
            boundary > 0
                && !j.running
                && !j.foreground
                && j.ended.is_some()
                && !recent.contains(&j.id)
        };
        let start = total;
        jobs.sort_by(|a, b| (&a.ended, &a.id).cmp(&(&b.ended, &b.id)));
        for j in jobs.iter_mut().filter(|j| whole(j)) {
            if expired(j) || total > cap {
                let n = self.drop_head(id, &j.id, j.bytes, i64::MAX, 0)?;
                j.bytes -= n;
                total -= n;
            }
        }
        jobs.sort_by(|a, b| (&a.started, &a.id).cmp(&(&b.started, &b.id)));
        for keep in TAILS {
            for j in jobs.iter_mut().filter(|j| !j.foreground) {
                if total <= cap {
                    break;
                }
                let n = self.drop_head(id, &j.id, j.bytes, total - cap, keep)?;
                j.bytes -= n;
                total -= n;
            }
        }
        Ok(start - total)
    }

    fn output_jobs(&self, id: &str) -> Result<Vec<Job>> {
        let names: Vec<String> = self
            .conn()
            .prepare("SELECT DISTINCT job_id FROM job_output WHERE instance_id=?1")?
            .query_map([id], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            // 逐个作业统计，不长时间占着连接。
            out.push(self.conn().query_row(
                "SELECT j.state, j.started_at, j.ended_at, j.foreground,
                   (SELECT COUNT(*) FROM scripts s WHERE s.instance_id=j.instance_id
                      AND s.job_id=j.job_id AND s.phase='dispatching'),
                   (SELECT CAST(COALESCE(SUM(LENGTH(data)), 0) AS BIGINT) FROM job_output o
                      WHERE o.instance_id=j.instance_id AND o.job_id=j.job_id)
                 FROM jobs j WHERE j.instance_id=?1 AND j.job_id=?2",
                params![id, name],
                |r| {
                    Ok(Job {
                        id: name.clone(),
                        running: r.get::<String>(0)? == "running",
                        started: r.get(1)?,
                        ended: r.get(2)?,
                        foreground: r.get::<bool>(3)? || r.get::<i64>(4)? > 0,
                        bytes: r.get(5)?,
                    })
                },
            )?);
        }
        Ok(out)
    }

    /// 边界之后的记录提到的作业。
    fn jobs_after(&self, id: &str, boundary: i64) -> Result<HashSet<String>> {
        let v: Vec<Option<String>> = self
            .conn()
            .prepare(
                "SELECT DISTINCT json_extract(payload,'$.job_id') FROM timeline
                 WHERE instance_id=?1 AND seq>?2 AND type IN ('script','job','observation')",
            )?
            .query_map(params![id, boundary], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        Ok(v.into_iter().flatten().collect())
    }

    /// 从头删除一个作业的输出块，删够 `max` 字节或只剩 `keep` 字节时停下，返回删除的
    /// 字节数。删除的块并进缺失区间。
    fn drop_head(&self, id: &str, job: &str, size: i64, max: i64, keep: i64) -> Result<i64> {
        let mut dropped = 0;
        loop {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let blocks: Vec<(i64, i64)> = tx
                .prepare(
                    "SELECT block, CAST(LENGTH(data) AS BIGINT) FROM job_output
                     WHERE instance_id=?1 AND job_id=?2 ORDER BY block LIMIT ?3",
                )?
                .query_map(params![id, job, BLOCKS], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<db::Result<_>>()?;
            let take: Vec<i64> = blocks
                .iter()
                .map_while(|(block, len)| {
                    let go = dropped < max && size - dropped - len >= keep;
                    go.then(|| {
                        dropped += len;
                        *block
                    })
                })
                .collect();
            let (Some(first), Some(last)) = (take.first(), take.last()) else {
                return Ok(dropped);
            };
            tx.execute(
                "DELETE FROM job_output WHERE instance_id=?1 AND job_id=?2 AND block<=?3",
                params![id, job, last],
            )?;
            let mut gaps: Vec<(i64, i64)> = tx
                .prepare(
                    "SELECT from_block, to_block FROM job_output_gaps
                     WHERE instance_id=?1 AND job_id=?2",
                )?
                .query_map(params![id, job], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<db::Result<_>>()?;
            gaps.push((*first, *last));
            tx.execute(
                "DELETE FROM job_output_gaps WHERE instance_id=?1 AND job_id=?2",
                params![id, job],
            )?;
            for (from, to) in crate::runtime::store_ext::merge_gaps(gaps) {
                tx.execute(
                    "INSERT INTO job_output_gaps (instance_id, job_id, from_block, to_block)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![id, job, from, to],
                )?;
            }
            tx.commit()?;
            if take.len() < blocks.len() || (blocks.len() as i64) < BLOCKS {
                return Ok(dropped);
            }
        }
    }

    /// 会话记录清理到哪一条，以及那一条的时间。脚本和它的观察不拆开。
    fn purge_cut(&self, id: &str, cutoff: &str) -> Result<Option<(i64, String)>> {
        let boundary = self.purge_boundary(id)?;
        let conn = self.conn();
        let last = |upto: i64| -> Result<Option<(i64, String)>> {
            Ok(conn
                .query_row(
                    "SELECT seq, at FROM timeline WHERE instance_id=?1 AND seq<=?2 AND at<?3
                     ORDER BY seq DESC LIMIT 1",
                    params![id, upto, cutoff],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?)
        };
        // 系统时钟回拨、异步写入都可能使时间与序号顺序不同。只清理连续到期的前缀。
        let fresh: Option<i64> = conn.query_row(
            "SELECT MIN(seq) FROM timeline WHERE instance_id=?1 AND seq<=?2 AND at>=?3",
            params![id, boundary, cutoff],
            |r| r.get(0),
        )?;
        let Some((cut, at)) = last(fresh.map_or(boundary, |seq| seq - 1))? else {
            return Ok(None);
        };
        let nearest = |sql: &str| -> Result<Option<(i64, Value)>> {
            let row: Option<(i64, String)> = conn
                .query_row(sql, params![id, cut], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            Ok(row.and_then(|(seq, p)| Some((seq, serde_json::from_str(&p).ok()?))))
        };
        let next = nearest(
            "SELECT seq, payload FROM timeline WHERE instance_id=?1 AND seq>?2
               AND type='observation' ORDER BY seq LIMIT 1",
        )?;
        let script = nearest(
            "SELECT seq, payload FROM timeline WHERE instance_id=?1 AND seq<=?2
               AND type='script' ORDER BY seq DESC LIMIT 1",
        )?;
        match (next, script) {
            (Some((_, o)), Some((seq, s))) if o["script_id"] == s["script_id"] => last(seq - 1),
            _ => Ok(Some((cut, at))),
        }
    }

    fn purge_history(&self, id: &str, cutoff: &str, days: u32, sum: &mut Purged) -> Result<()> {
        let Some((cut, cut_at)) = self.purge_cut(id, cutoff)? else {
            return Ok(());
        };
        let keep = self.purge_keep(id, cut)?;
        let marker_body = json!({
            "kind": "purged",
            "text": format!("更早的记录已超过 {days} 天的保留期，已清理"),
        });
        let mut digests = HashSet::new();
        let mut marker: Option<i64> = None;
        let mut cursor = 0;
        loop {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let rows: Vec<(i64, String, String)> = tx
                .prepare(
                    "SELECT seq, type, payload FROM timeline
                     WHERE instance_id=?1 AND seq>?2 AND seq<=?3 ORDER BY seq LIMIT ?4",
                )?
                .query_map(params![id, cursor, cut, ROWS], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<db::Result<_>>()?;
            let Some((end, ..)) = rows.last() else {
                break;
            };
            cursor = *end;
            let mut gone = Vec::new();
            for (seq, kind, payload) in &rows {
                let p: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
                if kind == "system" && p["kind"] == "purged" {
                    // 只留最后一条说明。
                    if let Some(old) = marker.replace(*seq) {
                        tx.execute("DELETE FROM timeline WHERE seq=?1", [old])?;
                    }
                    continue;
                }
                if keep.holds(*seq, kind, &p) {
                    continue;
                }
                match kind.as_str() {
                    "message.in" => {
                        tx.execute(
                            "UPDATE events SET body='' WHERE seq=?1 AND instance_id=?2",
                            params![p["event_seq"].as_i64(), id],
                        )?;
                    }
                    "message.out" => {
                        tx.execute("UPDATE outbox SET body='' WHERE timeline_seq=?1", [seq])?;
                    }
                    "attachment" => {
                        digests.extend(p["digest"].as_str().map(str::to_string));
                    }
                    _ => {}
                }
                gone.push(*seq);
            }
            if let Some(last) = gone.pop() {
                for seq in &gone {
                    tx.execute("DELETE FROM timeline WHERE seq=?1", [seq])?;
                }
                sum.rows += gone.len() + 1;
                // 说明写在删掉的最后一条的位置；后面若还有更早留下的说明，由下一条规则去重。
                match marker {
                    Some(m) if m > last => {
                        tx.execute("DELETE FROM timeline WHERE seq=?1", [last])?;
                    }
                    old => {
                        if let Some(old) = old {
                            tx.execute("DELETE FROM timeline WHERE seq=?1", [old])?;
                        }
                        tx.execute(
                            "UPDATE timeline SET type='system', payload=?2, wake=?3 WHERE seq=?1",
                            params![last, marker_body.to_string(), false],
                        )?;
                        marker = Some(last);
                    }
                }
            }
            tx.commit()?;
        }
        self.purge_attached(id, cut, &cut_at, &keep, sum)?;
        for d in digests {
            sum.files += usize::from(self.drop_media(&d)?);
        }
        Ok(())
    }

    /// 与已清理的会话记录对应的脚本、作业、系统事件、快照和回合正文。
    fn purge_attached(
        &self,
        id: &str,
        cut: i64,
        cut_at: &str,
        keep: &Keep,
        sum: &mut Purged,
    ) -> Result<()> {
        let jobs: Vec<String> = self
            .conn()
            .prepare(
                "SELECT job_id FROM jobs WHERE instance_id=?1 AND state<>'running' AND ended_at<?2",
            )?
            .query_map(params![id, cut_at], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        for job in jobs.into_iter().filter(|j| !keep.jobs.contains(j)) {
            sum.bytes += self.drop_head(id, &job, i64::MAX, i64::MAX, 0)?;
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            for table in ["job_output_gaps", "jobs"] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE instance_id=?1 AND job_id=?2"),
                    params![id, job],
                )?;
            }
            tx.commit()?;
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let scripts: Vec<String> = tx
            .prepare(
                "SELECT id FROM scripts WHERE instance_id=?1 AND at<?2 AND phase<>'dispatching'",
            )?
            .query_map(params![id, cut_at], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        for s in scripts.iter().filter(|s| !keep.scripts.contains(*s)) {
            tx.execute(
                "DELETE FROM scripts WHERE instance_id=?1 AND id=?2",
                params![id, s],
            )?;
        }
        tx.execute(
            "UPDATE events SET body='' WHERE instance_id=?1 AND at<?2 AND body<>''
               AND source LIKE 'system.%'",
            params![id, cut_at],
        )?;
        tx.execute(
            "DELETE FROM memory_snapshots WHERE instance_id=?1 AND created_at<?2
               AND id <> (SELECT COALESCE(window_snapshot, 0) FROM instances WHERE id=?1)
               AND id <> (SELECT MAX(id) FROM memory_snapshots WHERE instance_id=?1)",
            params![id, cut_at],
        )?;
        tx.execute(
            "UPDATE backend_requests SET input=NULL, final_answer=NULL
             WHERE instance_id=?1 AND updated_at<?2
               AND phase NOT IN ('pending','submitted','running')",
            params![id, cut_at],
        )?;
        // Codex 实例的窗口起点不随压缩前进；切回原生后端时从留下的记录开始。
        tx.execute(
            "UPDATE instances SET window_start=?2 WHERE id=?1 AND backend<>'native'
               AND window_start<?2",
            params![id, cut],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 仍被引用的会话记录。
    fn purge_keep(&self, id: &str, cut: i64) -> Result<Keep> {
        let conn = self.conn();
        let epoch = conn.query_row("SELECT epoch FROM instances WHERE id=?1", [id], |r| {
            r.get(0)
        })?;
        let list = |sql: &str, n: i64| -> Result<Vec<i64>> {
            Ok(conn
                .prepare(sql)?
                .query_map(params![id, n], |r| r.get(0))?
                .collect::<db::Result<_>>()?)
        };
        let mut seqs: HashSet<i64> = list(
            "SELECT seq FROM timeline WHERE instance_id=?1
               AND type IN ('message.in','message.out') ORDER BY seq DESC LIMIT ?2",
            RECENT,
        )?
        .into_iter()
        .collect();
        // 新的主会话读取最近一次交接的说明。
        seqs.extend(list(
            "SELECT seq FROM timeline WHERE instance_id=?1 AND type='system'
               AND json_extract(payload,'$.kind')='handoff' ORDER BY seq DESC LIMIT ?2",
            1,
        )?);
        let open: Vec<(Option<i64>, Option<i64>)> = conn
            .prepare(
                "SELECT timeline_seq, reply_to FROM outbox WHERE instance_id=?1
                   AND status NOT IN ('delivered','failed','unknown')",
            )?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<db::Result<_>>()?;
        seqs.extend(open.iter().filter_map(|o| o.0));
        let names = |sql: &str| -> Result<HashSet<String>> {
            Ok(conn
                .prepare(sql)?
                .query_map([id], |r| r.get(0))?
                .collect::<db::Result<_>>()?)
        };
        let mut jobs = names(
            "SELECT j.job_id FROM jobs j LEFT JOIN scripts s
               ON j.instance_id=s.instance_id AND j.job_id=s.job_id
             WHERE j.instance_id=?1 AND (j.state='running' OR s.phase='dispatching')",
        )?;
        let mut scripts = names(
            "SELECT s.id FROM scripts s LEFT JOIN jobs j
               ON j.instance_id=s.instance_id AND j.job_id=s.job_id
             WHERE s.instance_id=?1 AND (s.phase='dispatching' OR j.state='running')",
        )?;
        // 输出入库、观察写入与时间线边界未必同一时刻。早于截止时间的脚本和作业
        // 也可能仍被窗口内的观察引用，不能只按 ended_at 和 at 删掉它们。
        for row in conn.query(
            "SELECT DISTINCT json_extract(payload,'$.job_id'), json_extract(payload,'$.script_id')
             FROM timeline WHERE instance_id=?1 AND seq>?2 AND type IN ('script','job','observation')",
            params![id, cut],
        )? {
            jobs.extend(row.get::<Option<String>>(0)?);
            scripts.extend(row.get::<Option<String>>(1)?);
        }
        Ok(Keep {
            epoch,
            seqs,
            jobs,
            scripts,
            events: open.iter().filter_map(|o| o.1).collect(),
        })
    }

    /// 没有任何会话记录和未过期的来信附件引用时删除附件文件。
    fn drop_media(&self, digest: &str) -> Result<bool> {
        let path = self.native_media_path(digest)?;
        let conn = self.conn();
        let used: i64 = conn.query_row(
            "SELECT (SELECT COUNT(*) FROM timeline WHERE type='attachment'
                       AND json_extract(payload,'$.digest')=?1)
                  + (SELECT COUNT(*) FROM attachments WHERE digest=?1 AND purged_at IS NULL)",
            [digest],
            |r| r.get(0),
        )?;
        if used > 0 {
            return Ok(false);
        }
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

/// 清理会话记录时要留下的部分。
struct Keep {
    epoch: i64,
    seqs: HashSet<i64>,
    events: HashSet<i64>,
    jobs: HashSet<String>,
    scripts: HashSet<String>,
}

impl Keep {
    fn holds(&self, seq: i64, kind: &str, p: &Value) -> bool {
        let has =
            |set: &HashSet<String>, key: &str| p[key].as_str().is_some_and(|v| set.contains(v));
        self.seqs.contains(&seq)
            || match kind {
                "message.in" => p["event_seq"]
                    .as_i64()
                    .is_some_and(|e| self.events.contains(&e)),
                "script" | "observation" | "job" => {
                    has(&self.scripts, "script_id") || has(&self.jobs, "job_id")
                }
                "system" => p["kind"] == "booted" && p["epoch"].as_i64() == Some(self.epoch),
                _ => false,
            }
    }
}

#[cfg(test)]
mod tests;

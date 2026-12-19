//! Runtime 对宿主记录的读写：派发条件、作业事件、观察、转后台、窗口与提醒。
//! 每个写入在一个短事务里完成，提交后广播通知。

use crate::db::{self, Conn, OptionalExtension, params};
use serde_json::{Value, json};

use crate::store::{Notice, Observation, Result, Store, StoreError, insert_timeline};
use crate::util::{now, random_id};

/// 观察里每条流保留的字节数：超过 16 KiB 时保留首尾各 8 KiB。
pub const OBS_KEEP: usize = 8 * 1024;
/// 连续若干轮没有等待、也没有新事件时追加提示（04）。
pub const ROUND_HINT: i64 = 50;
/// 达到上限后不再发起请求，进入等待（04）。
pub const ROUND_LIMIT: i64 = 200;

#[derive(Debug, Clone)]
pub struct LoopState {
    pub epoch: i64,
    pub decision: i64,
    pub state: String,
    pub enabled: bool,
    pub runsc_id: Option<String>,
    pub delivered_seq: i64,
    pub window_start: i64,
    pub window_snapshot: Option<i64>,
    pub window_summary: Option<String>,
    pub rounds: i64,
    pub compact_warn: i64,
}

#[derive(Debug, Clone)]
pub struct Foreground {
    /// 脚本记录在会话中的序号。
    pub seq: i64,
    pub script_id: String,
    pub job_id: String,
    pub at: String,
}

#[derive(Debug, Clone)]
pub struct ScriptResult {
    pub phase: String,
    pub wait: bool,
    pub exit: Option<i32>,
    pub signal: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ScheduleRow {
    pub id: String,
    pub instance_id: String,
    pub kind: String,
    pub spec: String,
    pub tz: Option<String>,
    pub message: String,
    pub next_at: String,
}

/// 一次生成要派发的脚本，见 [`Store::prepare_dispatch`]。
pub struct Dispatch<'a> {
    pub epoch: i64,
    pub decision: i64,
    pub runsc_id: &'a str,
    pub body: &'a str,
    /// 作业列表里显示的命令（脚本第一行）。
    pub command: &'a str,
    /// 生成记录的内容，与脚本在同一事务写入。
    pub generation: &'a Value,
    /// 本次请求包含的最后一条记录，提交后成为交付位置。
    pub upto: i64,
    pub had_wake: bool,
    /// 单一 `bash` 工具的调用 ID（01）：后续请求按工具调用重放。
    pub tool_call: Option<&'a str>,
    /// Responses 消息阶段（01）：后续请求重放时带上同样的阶段。
    pub message_phase: Option<&'a str>,
}

/// 观察的附注：顶层退出后仍有进程持有输出（01）。
pub const LATE_NOTE: &str = "顶层 Bash 已退出，仍有后台进程持有输出，之后的输出不保存";

/// 本代尚未结算的作业。`script` 为能补发时的决策代号与脚本原文。
#[derive(Debug, Clone, PartialEq)]
pub struct Unsettled {
    pub job: String,
    pub script: Option<(i64, Vec<u8>)>,
}

#[derive(Debug, Clone)]
pub struct Prepared {
    pub script_id: String,
    pub job_id: String,
    pub seq: i64,
}

fn truncate_stream(s: &str) -> (String, bool) {
    if s.len() <= 2 * OBS_KEEP {
        return (s.to_string(), false);
    }
    let mut head = OBS_KEEP;
    while !s.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = s.len() - OBS_KEEP;
    while !s.is_char_boundary(tail) {
        tail += 1;
    }
    (format!("{}\n…\n{}", &s[..head], &s[tail..]), true)
}

impl Store {
    fn item(&self, instance: &str, seq: i64) {
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
    }

    pub fn loop_state(&self, id: &str) -> Result<LoopState> {
        self.conn()
            .query_row(
                "SELECT epoch, decision, state, enabled, runsc_id, delivered_seq, window_start,
                   window_snapshot, window_summary, rounds, compact_warn
                 FROM instances WHERE id=?1",
                [id],
                |r| {
                    Ok(LoopState {
                        epoch: r.get(0)?,
                        decision: r.get(1)?,
                        state: r.get(2)?,
                        enabled: r.get(3)?,
                        runsc_id: r.get(4)?,
                        delivered_seq: r.get(5)?,
                        window_start: r.get(6)?,
                        window_snapshot: r.get(7)?,
                        window_summary: r.get(8)?,
                        rounds: r.get(9)?,
                        compact_warn: r.get(10)?,
                    })
                },
            )
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    /// 是否有序号大于 `after` 的唤醒记录。
    pub fn has_wake_after(&self, id: &str, after: i64) -> Result<bool> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM timeline WHERE instance_id=?1 AND wake=1 AND seq>?2 LIMIT 1",
                params![id, after],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// 是否有序号大于 `after` 的用户来信（`console` 和网关入口）。其他实例经
    /// `agent` 入口发来的消息不打断生成和前台脚本（17）。
    pub fn has_message_after(&self, id: &str, after: i64) -> Result<bool> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM timeline WHERE instance_id=?1 AND type='message.in' AND seq>?2
                   AND COALESCE(json_extract(payload,'$.source'),'') <> 'agent' LIMIT 1",
                params![id, after],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// 窗口起点之后、序号不大于 `upto` 的会话记录。
    pub fn window_rows(
        &self,
        id: &str,
        after: i64,
        upto: i64,
    ) -> Result<Vec<crate::store::TimelineRow>> {
        let conn = self.conn();
        let rows = conn
            .prepare(
                "SELECT seq, instance_id, type, at, payload FROM timeline
                 WHERE instance_id=?1 AND seq>?2 AND seq<=?3 ORDER BY seq",
            )?
            .query_map(params![id, after, upto], |r| {
                let payload: String = r.get(4)?;
                Ok(crate::store::TimelineRow {
                    seq: r.get(0)?,
                    instance_id: r.get(1)?,
                    kind: r.get(2)?,
                    at: r.get(3)?,
                    payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
                })
            })?
            .collect::<db::Result<_>>()?;
        Ok(rows)
    }

    /// 一次生成结束且不派发脚本（失败、截断、拒绝、没有正文）：在同一事务里写生成
    /// 记录并把交付位置推进到 `upto`。请求里含新的唤醒记录时，连续轮数复位。
    pub fn finish_generation(
        &self,
        id: &str,
        generation: &Value,
        upto: i64,
        had_wake: bool,
    ) -> Result<i64> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let seq = insert_timeline(&tx, id, "generation", &ts, generation)?;
            tx.execute(
                "UPDATE instances SET delivered_seq=CASE WHEN delivered_seq > ?2 THEN delivered_seq ELSE ?2 END,
                   rounds=CASE WHEN ?3 THEN 0 ELSE rounds END WHERE id=?1",
                params![id, upto, had_wake],
            )?;
            tx.commit()?;
            seq
        };
        self.item(id, seq);
        Ok(seq)
    }

    pub fn set_compact_warn(&self, id: &str, v: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET compact_warn=?2 WHERE id=?1",
            params![id, v],
        )?;
        Ok(())
    }

    /// 开始新窗口：记录起点、记忆快照与压缩摘要，压缩提醒复位。
    pub fn start_window(
        &self,
        id: &str,
        start: i64,
        snapshot: Option<i64>,
        summary: Option<&str>,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET window_start=?2, window_snapshot=?3, window_summary=?4,
               compact_warn=0 WHERE id=?1",
            params![id, start, snapshot, summary],
        )?;
        Ok(())
    }

    /// 上下文压缩：在一个事务里写入压缩记录并推进窗口起点。实例代次或窗口起点已经
    /// 变化（停机、换代、改后端或别处已压缩）时不写，返回 `false`。
    pub fn record_compaction(
        &self,
        id: &str,
        epoch: i64,
        window_start: i64,
        payload: Value,
        start: i64,
        summary: &str,
    ) -> Result<bool> {
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let n = tx.execute(
                "UPDATE instances SET window_start=?4, window_snapshot=NULL, window_summary=?5,
                   compact_warn=0
                 WHERE id=?1 AND epoch=?2 AND window_start=?3 AND enabled=1 AND backend='native'",
                params![id, epoch, window_start, start, summary],
            )?;
            if n != 1 {
                return Ok(false);
            }
            let seq = crate::store::insert_system(&tx, id, &payload, false, false)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: id.into(),
            seq,
        });
        Ok(true)
    }

    pub fn set_window_snapshot(&self, id: &str, snapshot: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET window_snapshot=?2 WHERE id=?1",
            params![id, snapshot],
        )?;
        Ok(())
    }

    /// 保存记忆快照，相同内容只存一份，返回快照 ID。
    pub fn put_memory_snapshot(&self, id: &str, digest: &str, content: &str) -> Result<i64> {
        let conn = self.conn();
        if let Some(sid) = conn
            .query_row(
                "SELECT id FROM memory_snapshots WHERE instance_id=?1 AND digest=?2
                 ORDER BY id DESC LIMIT 1",
                params![id, digest],
                |r| r.get(0),
            )
            .optional()?
        {
            return Ok(sid);
        }
        Ok(conn.query_row(
            "INSERT INTO memory_snapshots (instance_id, digest, content, created_at) VALUES (?1, ?2, ?3, ?4)
             RETURNING id",
            params![id, digest, content, now()],
            |r| r.get(0),
        )?)
    }

    pub fn memory_snapshot_by_id(&self, sid: i64) -> Result<Option<(String, String)>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT digest, content FROM memory_snapshots WHERE id=?1",
                [sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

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
                 WHERE id=?1 AND epoch=?2 AND decision=?3 AND runsc_id=?4
                   AND enabled=1 AND state IN ('waiting','thinking','executing')",
                params![id, d.epoch, d.decision, d.runsc_id, d.had_wake, d.upto],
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

    // ---- 作业事件 ----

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

    /// `agent inbox`：最近的来信。
    pub fn recent_messages(&self, id: &str, limit: i64) -> Result<Vec<crate::store::TimelineRow>> {
        let mut rows = self.timeline_filtered(id, "message.in", limit)?;
        rows.reverse();
        Ok(rows)
    }

    fn timeline_filtered(
        &self,
        id: &str,
        kind: &str,
        limit: i64,
    ) -> Result<Vec<crate::store::TimelineRow>> {
        let conn = self.conn();
        let rows = conn
            .prepare(
                "SELECT seq, instance_id, type, at, payload FROM timeline
                 WHERE instance_id=?1 AND type=?2 ORDER BY seq DESC LIMIT ?3",
            )?
            .query_map(params![id, kind, limit], |r| {
                let payload: String = r.get(4)?;
                Ok(crate::store::TimelineRow {
                    seq: r.get(0)?,
                    instance_id: r.get(1)?,
                    kind: r.get(2)?,
                    at: r.get(3)?,
                    payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
                })
            })?
            .collect::<db::Result<_>>()?;
        Ok(rows)
    }

    /// 出站回执状态：`queued`、`delivered` 或 `unknown`（02）。
    pub fn outbound_status(&self, id: &str, out_id: &str) -> Result<String> {
        let n: i64 = out_id
            .strip_prefix('r')
            .and_then(|s| s.parse().ok())
            .ok_or(StoreError::NotFound)?;
        Ok(self.conn().query_row(
            "SELECT status FROM outbox WHERE id=?1 AND instance_id=?2",
            params![n, id],
            |r| r.get(0),
        )?)
    }

    /// 循环状态只在运行中的三种状态之间切换，并且代次未变。
    pub fn set_loop_state(&self, id: &str, epoch: i64, state: &str) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE instances SET state=?3, updated_at=?4 WHERE id=?1 AND epoch=?2 AND enabled=1
               AND state IN ('waiting','thinking','executing') AND state != ?3",
            params![id, epoch, state, now()],
        )?;
        if n > 0 {
            self.notify(Notice::State {
                instance: id.into(),
            });
        }
        Ok(n > 0)
    }

    /// 序号大于 `after` 的最近一条观察对应的脚本结果：`(是否请求等待, 退出码, 是否转后台)`。
    pub fn latest_observation_after(
        &self,
        id: &str,
        after: i64,
    ) -> Result<Option<(bool, Option<i64>, bool)>> {
        let row: Option<String> = self
            .conn()
            .query_row(
                "SELECT payload FROM timeline WHERE instance_id=?1 AND type='observation' AND seq>?2
                 ORDER BY seq DESC LIMIT 1",
                params![id, after],
                |r| r.get(0),
            )
            .optional()?;
        let Some(p) = row else { return Ok(None) };
        let v: Value = serde_json::from_str(&p).unwrap_or(Value::Null);
        let background = v.get("background").is_some_and(|b| !b.is_null());
        let exit = v.get("exit").and_then(Value::as_i64);
        let script = v.get("script_id").and_then(Value::as_str).unwrap_or("");
        let wait: bool = self
            .conn()
            .query_row(
                "SELECT wait FROM scripts WHERE instance_id=?1 AND id=?2",
                params![id, script],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false);
        Ok(Some((wait, exit, background)))
    }

    pub fn latest_timeline_seq(&self, id: &str) -> Result<i64> {
        Ok(self.conn().query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM timeline WHERE instance_id=?1",
            [id],
            |r| r.get(0),
        )?)
    }

    // ---- 启动与恢复 ----

    pub fn set_boot_id(&self, id: &str, boot_id: Option<&str>) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET boot_id=?2 WHERE id=?1",
            params![id, boot_id],
        )?;
        Ok(())
    }

    pub fn boot_id(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT boot_id FROM instances WHERE id=?1", [id], |r| {
                r.get(0)
            })?)
    }

    /// 记录一次 init 退出，返回窗口内（`window_secs` 秒）的次数。
    pub fn record_crash(&self, id: &str, window_secs: i64) -> Result<usize> {
        let conn = self.conn();
        let raw: String =
            conn.query_row("SELECT crashes FROM instances WHERE id=?1", [id], |r| {
                r.get(0)
            })?;
        let mut v: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
        let cutoff = chrono::Utc::now() - chrono::Duration::seconds(window_secs);
        v.retain(|t| crate::util::parse_time(t).is_some_and(|t| t > cutoff));
        v.push(now());
        conn.execute(
            "UPDATE instances SET crashes=?2 WHERE id=?1",
            params![id, serde_json::to_string(&v)?],
        )?;
        Ok(v.len())
    }

    // ---- 提醒 ----

    pub fn add_schedule(
        &self,
        id: &str,
        kind: &str,
        spec: &str,
        tz: Option<&str>,
        message: &str,
        next_at: &str,
    ) -> Result<String> {
        let sid = random_id("t");
        self.conn().execute(
            "INSERT INTO schedules (id, instance_id, kind, spec, tz, message, next_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![sid, id, kind, spec, tz, message, next_at, now()],
        )?;
        Ok(sid)
    }

    pub fn list_schedules(&self, id: Option<&str>) -> Result<Vec<ScheduleRow>> {
        let conn = self.conn();
        let rows = conn
            .prepare(
                "SELECT id, instance_id, kind, spec, tz, message, next_at FROM schedules
                 WHERE instance_id=?1 OR ?1 IS NULL ORDER BY next_at, id",
            )?
            .query_map([id], |r| {
                Ok(ScheduleRow {
                    id: r.get(0)?,
                    instance_id: r.get(1)?,
                    kind: r.get(2)?,
                    spec: r.get(3)?,
                    tz: r.get(4)?,
                    message: r.get(5)?,
                    next_at: r.get(6)?,
                })
            })?
            .collect::<db::Result<_>>()?;
        Ok(rows)
    }

    pub fn remove_schedule(&self, id: &str, sid: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "DELETE FROM schedules WHERE instance_id=?1 AND id=?2",
            params![id, sid],
        )? > 0)
    }

    /// 提醒到期：写一条 `system.schedule` 事件（外部 ID 为 `计划@原定时刻`，所以不会
    /// 重复触发），并推进或删除计划。
    pub fn fire_schedule(
        &self,
        s: &ScheduleRow,
        due: &str,
        skipped: u64,
        next_at: Option<&str>,
    ) -> Result<()> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let payload = json!({
                "kind": "schedule",
                "schedule_id": s.id,
                "text": s.message,
                "due": due,
                "skipped": skipped,
            });
            let inserted = tx.execute(
                "INSERT INTO events (instance_id, source, external_id, body, sender, at, wake)
                 VALUES (?1, 'system.schedule', ?2, ?3, NULL, ?4, 1) ON CONFLICT DO NOTHING",
                params![
                    s.instance_id,
                    format!("{}@{due}", s.id),
                    payload.to_string(),
                    ts
                ],
            )?;
            let seq = if inserted == 1 {
                Some(insert_timeline(
                    &tx,
                    &s.instance_id,
                    "system",
                    &ts,
                    &payload,
                )?)
            } else {
                None
            };
            match next_at {
                Some(n) => tx.execute(
                    "UPDATE schedules SET next_at=?2 WHERE id=?1",
                    params![s.id, n],
                )?,
                None => tx.execute("DELETE FROM schedules WHERE id=?1", [&s.id])?,
            };
            tx.commit()?;
            seq
        };
        if let Some(seq) = seq {
            self.item(&s.instance_id, seq);
        }
        Ok(())
    }
}

/// 以序号不大于 `cursor` 的已提交输出构造观察。
#[allow(clippy::too_many_arguments)]
fn observation(
    tx: &Conn,
    id: &str,
    job: &str,
    script_id: &str,
    cursor: i64,
    exit: Option<i32>,
    signal: Option<&str>,
    background: Option<&str>,
) -> Result<Observation> {
    let mut out = Vec::new();
    let mut err = Vec::new();
    {
        let stmt = tx.prepare(
            "SELECT stream, data FROM job_output WHERE instance_id=?1 AND job_id=?2 AND block<=?3
             ORDER BY block",
        )?;
        let rows = stmt.query_map(params![id, job, cursor], |r| {
            Ok((r.get::<String>(0)?, r.get::<Vec<u8>>(1)?))
        })?;
        for row in rows {
            let (stream, data) = row?;
            if stream == "stderr" {
                err.extend_from_slice(&data);
            } else {
                out.extend_from_slice(&data);
            }
        }
    }
    let gaps: Vec<(i64, i64)> = tx
        .prepare(
            "SELECT from_block, to_block FROM job_output_gaps WHERE instance_id=?1 AND job_id=?2
               AND from_block<=?3 ORDER BY from_block",
        )?
        .query_map(params![id, job, cursor], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<db::Result<_>>()?;
    let total = (out.len() + err.len()) as u64;
    let (stdout, t1) = truncate_stream(&String::from_utf8_lossy(&out));
    let (stderr, t2) = truncate_stream(&String::from_utf8_lossy(&err));
    let mut notes = Vec::new();
    for (a, b) in merge_gaps(gaps) {
        notes.push(if a == b {
            format!("output block {a} lost")
        } else {
            format!("output blocks {a}-{b} lost")
        });
    }
    let (rounds, warn): (i64, i64) = tx.query_row(
        "SELECT rounds, compact_warn FROM instances WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if rounds >= ROUND_LIMIT {
        notes.push(format!(
            "连续 {rounds} 轮没有 agent wait，也没有新事件，已暂停发起请求；新事件到来时继续"
        ));
    } else if rounds >= ROUND_HINT {
        notes.push(format!(
            "已连续 {rounds} 轮没有 agent wait，也没有新事件。任务完成后用 agent wait 等待"
        ));
    }
    if warn == 1 {
        notes.push("上下文即将压缩，以后仍需要的事实请写入记忆".into());
        tx.execute("UPDATE instances SET compact_warn=2 WHERE id=?1", [id])?;
    }
    Ok(Observation {
        script_id: script_id.into(),
        job_id: Some(job.into()),
        stdout,
        stderr,
        exit,
        signal: signal.map(str::to_string),
        truncated_total: (t1 || t2).then_some(total),
        background: background.map(str::to_string),
        notes,
    })
}

fn merge_gaps(mut v: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    v.sort();
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (a, b) in v {
        match out.last_mut() {
            Some(last) if a <= last.1 + 1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 压缩只在实例仍是本代、窗口起点没变时写入，记录和新窗口一起写。
    #[test]
    fn compaction_is_atomic_and_conditional() {
        let fx = crate::testutil::fixture();
        let st = fx.store.loop_state(&fx.id).unwrap();
        let rows = |fx: &crate::testutil::Fixture| {
            fx.store
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='system'",
                    [&fx.id],
                    |r| r.get::<i64>(0),
                )
                .unwrap()
        };
        let before = rows(&fx);
        let payload = json!({"kind": "compacted", "text": "x"});
        // 代次已变：不写。
        assert!(
            !fx.store
                .record_compaction(
                    &fx.id,
                    st.epoch + 1,
                    st.window_start,
                    payload.clone(),
                    5,
                    "s"
                )
                .unwrap()
        );
        // 窗口起点已被别处推进：不写。
        assert!(
            !fx.store
                .record_compaction(
                    &fx.id,
                    st.epoch,
                    st.window_start + 1,
                    payload.clone(),
                    5,
                    "s"
                )
                .unwrap()
        );
        assert_eq!(rows(&fx), before);
        assert!(
            fx.store
                .record_compaction(&fx.id, st.epoch, st.window_start, payload, 5, "摘要")
                .unwrap()
        );
        assert_eq!(rows(&fx), before + 1);
        let st = fx.store.loop_state(&fx.id).unwrap();
        assert_eq!(st.window_start, 5);
        assert_eq!(st.window_summary.as_deref(), Some("摘要"));
    }

    #[test]
    fn truncation_keeps_head_and_tail() {
        let s = "a".repeat(10_000) + &"b".repeat(10_000);
        let (t, cut) = truncate_stream(&s);
        assert!(cut);
        assert!(t.starts_with(&"a".repeat(OBS_KEEP)));
        assert!(t.ends_with(&"b".repeat(OBS_KEEP)));
        assert_eq!(
            merge_gaps(vec![(3, 3), (1, 2), (6, 7)]),
            vec![(1, 3), (6, 7)]
        );
    }
}

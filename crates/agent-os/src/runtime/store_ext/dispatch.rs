//! 派发与前台作业相关的 Runtime 存储。

use super::*;

impl Store {
    /// 派发条件（04）：代次、决策代号、运行状态与沙箱 ID 都未变时，在同一
    /// 事务里写入生成记录与脚本、分配作业号、建立作业记录并推进交付位置。事务提交后
    /// 才经 bridge 派发。条件不成立返回 `None`，什么也不写：交付位置不动，来信留给
    /// 下一次生成。任一写入失败时整个事务回滚。
    pub fn prepare_dispatch(&self, id: &str, d: &Dispatch<'_>) -> Result<Option<Prepared>> {
        let ts = now();
        let out = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if let Some(seq) = super::context::cancel_if_interrupted(
                &tx,
                id,
                d.epoch,
                d.decision,
                d.upto,
                d.generation,
            )? {
                tx.commit()?;
                self.item(id, seq);
                return Ok(None);
            }
            let n = tx.execute(
                "UPDATE instances SET next_job=next_job+1,
                   rounds=CASE WHEN ?5 THEN 1 ELSE rounds+1 END,
                   delivered_seq=CASE WHEN delivered_seq > ?6 THEN delivered_seq ELSE ?6 END
                 WHERE id=?1 AND epoch=?2 AND decision=?3 AND runtime_id=?4
                   AND enabled=1 AND backend='native' AND state IN ('waiting','thinking','executing')",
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
                "INSERT INTO scripts (instance_id, id, epoch, decision, body, phase, job_id, at, native)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'dispatching', ?6, ?7, ?8)",
                params![
                    id,
                    script_id,
                    d.epoch,
                    d.decision,
                    d.body.as_bytes(),
                    job_id,
                    ts,
                    d.native.map(|r| json!(r).to_string()),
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
            let note = d
                .note
                .map(|text| {
                    let notice = json!({"kind": "notice", "text": text});
                    crate::store::insert_system(&tx, id, &notice, false, false)
                })
                .transpose()?;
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
                note,
            )
        };
        let (out, generation_seq, note) = out;
        self.item(id, generation_seq);
        self.item(id, out.seq);
        if let Some(seq) = note {
            self.item(id, seq);
        }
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

    /// 最近一条交给模型、需要回复的来信还没有任何回复时，返回提醒的文字；同一条只返回
    /// 一次。模型有时把答复打印到终端就去等待，对方看不到脚本的输出。`unexecuted`：答复
    /// 写在了不执行的地方（26）。提醒之后又有脚本试着回复而没有发出时，再提醒一次。
    pub fn remind_unanswered(&self, id: &str, unexecuted: bool) -> Result<Option<String>> {
        let (seq, mid, script, unsent) = {
            let conn = self.conn();
            let st = conn.prepare(
                "SELECT t.seq, t.payload FROM timeline t JOIN instances i ON i.id = t.instance_id
                 WHERE t.instance_id=?1 AND t.type='message.in' AND t.seq <= i.delivered_seq
                 ORDER BY t.seq DESC LIMIT 20",
            )?;
            let rows: Vec<(i64, String)> = st
                .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<_, _>>()?;
            let letter = rows.into_iter().find_map(|(seq, p)| {
                let p: Value = serde_json::from_str(&p).ok()?;
                crate::runtime::context::wants_reply(&p)
                    .then(|| Some((seq, p["message_id"].as_str()?.to_string())))?
            });
            let Some((seq, mid)) = letter else {
                return Ok(None);
            };
            let st = conn.prepare(
                "SELECT payload FROM timeline WHERE instance_id=?1 AND type='message.out' AND seq>?2",
            )?;
            let replies: Vec<String> = st
                .query_map(params![id, seq], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            let answered = replies.iter().any(|p| {
                serde_json::from_str::<Value>(p).is_ok_and(|p| p["reply_to"] == mid.as_str())
            });
            if answered {
                return Ok(None);
            }
            let last: Option<(i64, String)> = conn
                .query_row(
                    "SELECT seq, json_extract(payload,'$.body') FROM timeline
                     WHERE instance_id=?1 AND type='script' ORDER BY seq DESC LIMIT 1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let (script, body) = last.unwrap_or_default();
            // 走到这里说明没有回复记录：脚本里有回复命令，就是没有发出去。
            let unsent = script > seq
                && body.contains(&mid)
                && ["agent reply", "agent progress", "agent ask"]
                    .iter()
                    .any(|c| body.contains(c));
            (seq, mid, script, unsent)
        };
        let mut done = self.reminded.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&(letter, at)) = done.get(id)
            && letter == seq
            && !(unsent && script > at)
        {
            return Ok(None);
        }
        done.insert(id.to_string(), (seq, script));
        let hidden = if unexecuted {
            "。刚才的回答没有可执行的内容，正文和说明文字都不会执行，对方也看不到"
        } else if unsent {
            "，刚才的回复没有发出去"
        } else {
            "，对方看不到脚本的输出"
        };
        Ok(Some(format!(
            "{mid} 还没有回复{hidden}。先用 agent reply --to {mid} <<'EOF' 回复，正文从下一行开始，最后一行只写 EOF，再 agent wait；还没有结果或不用回复，就再执行一次 agent wait"
        )))
    }

    /// 最近派发的几个脚本的原文，新的在前。
    pub fn recent_scripts(&self, id: &str, n: usize) -> Result<Vec<String>> {
        let conn = self.conn();
        let st = conn.prepare(
            "SELECT json_extract(payload,'$.body') FROM timeline
             WHERE instance_id=?1 AND type='script' ORDER BY seq DESC LIMIT ?2",
        )?;
        let v = st
            .query_map(params![id, n as i64], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(v)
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

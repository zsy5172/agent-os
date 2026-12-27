//! Codex 后端结算相关的持久化操作。

use super::*;

impl Store {
    /// 结算一个请求（见实现文档“结算”）。已是终态的请求不再改变，返回 `None`。
    pub fn settle(&self, s: &Settle) -> Result<Option<Settled>> {
        let mut notify: Vec<(String, i64)> = Vec::new();
        let mut reply = AutoReply::default();
        let settled = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let req = load_request(&tx, s.request_id)?;
            if is_terminal(&req.phase) {
                return Ok(None);
            }
            let phase = if s.disconnected && s.phase != "failed" {
                "unknown"
            } else {
                s.phase.as_str()
            };
            if !is_terminal(phase) {
                return Err(StoreError::Invalid(format!("phase {phase}")));
            }
            let answers: Vec<&String> = s.final_answers.iter().collect();
            let answer = match answers.as_slice() {
                [one] if !one.trim().is_empty() => Some((*one).clone()),
                _ => None,
            };
            let mut diagnostic = s.diagnostic.clone();
            if answer.is_none() && phase == "completed" {
                let note = format!("该回合有 {} 条最终回答", answers.len());
                diagnostic = Some(match diagnostic {
                    Some(d) => format!("{d}；{note}"),
                    None => note,
                });
            }
            if s.disconnected {
                let note = "派发后执行环境断开过，结果无法核实".to_string();
                diagnostic = Some(match diagnostic {
                    Some(d) => format!("{d}；{note}"),
                    None => note,
                });
            }
            tx.execute(
                "UPDATE backend_requests SET phase=?2, turn_id=COALESCE(?3, turn_id),
                   final_answer=?4, diagnostic=?5, updated_at=?6
                 WHERE id=?1",
                params![
                    req.id,
                    phase,
                    s.turn_id.as_deref(),
                    answer.as_deref(),
                    diagnostic.as_deref(),
                    now()
                ],
            )?;
            let session = load_session(&tx, req.session_id)?;
            tx.execute(
                "UPDATE backend_sessions SET status='idle', updated_at=?2
                 WHERE id=?1 AND status='running'",
                params![session.id, now()],
            )?;
            let turn_id = s.turn_id.clone().or(req.turn_id.clone());
            let mut out_id = None;
            let mut reason = None;
            if session.role == "main" {
                let auto =
                    self.auto_reply(&tx, &req, &session, phase, answer.as_deref(), s.peer_limit)?;
                out_id = auto.out_id.clone();
                reason = auto.reason.clone();
                reply = auto;
                let ts = now();
                let payload = json!({
                    "request_id": req.id,
                    "session": session.label(),
                    "client_id": req.client_id,
                    "turn_id": turn_id,
                    "phase": phase,
                    "final_answer": answer,
                    "delivered": out_id.is_some(),
                    "out_id": out_id,
                    "reason": reason,
                    "diagnostic": diagnostic,
                    "batch": req.batch,
                });
                let seq = insert_timeline(&tx, &req.instance_id, "backend.turn", &ts, &payload)?;
                notify.push((req.instance_id.clone(), seq));
                if phase == "unknown" {
                    let ids: Vec<String> = self
                        .batch_message_ids(&tx, &req)?
                        .into_iter()
                        .map(|e| format!("m{e}"))
                        .collect();
                    // 模型要自己接着做完：查清已经生效的，补上没做的，再回复来信。
                    let mut text = format!(
                        "backend request r{} was cut off, result unknown: check what already took effect, then finish what is left without repeating it",
                        req.id
                    );
                    if !ids.is_empty() {
                        text.push_str(&format!(", and answer {} with agent reply", ids.join(", ")));
                    }
                    let seq = insert_system(
                        &tx,
                        &req.instance_id,
                        &json!({"kind": "backend", "text": text}),
                        true,
                        true,
                    )?;
                    notify.push((req.instance_id.clone(), seq));
                }
            } else {
                insert_event(
                    &tx,
                    session.id,
                    Some(req.id),
                    phase,
                    turn_id.as_deref(),
                    None,
                    &json!({"final_answer": answer, "diagnostic": diagnostic}),
                )?;
                if !req.notified {
                    let text = match &answer {
                        Some(a) => {
                            format!("backend {} {phase}: {}", session.label(), first_line(a))
                        }
                        None => format!("backend {} {phase}", session.label()),
                    };
                    let seq = insert_system(
                        &tx,
                        &req.instance_id,
                        &json!({"kind": "backend", "text": text, "session": session.label()}),
                        true,
                        true,
                    )?;
                    notify.push((req.instance_id.clone(), seq));
                    tx.execute(
                        "UPDATE backend_requests SET notified=1 WHERE id=?1",
                        [req.id],
                    )?;
                }
            }
            let request = load_request(&tx, req.id)?;
            tx.commit()?;
            Settled {
                request,
                out_id,
                reason,
            }
        };
        reply.notify(self, &settled.request.instance_id, notify);
        Ok(Some(settled))
    }

    /// 本批与已并入的追加里，来信的入站事件序号。
    fn batch_message_ids(&self, tx: &Conn, req: &BackendRequest) -> Result<Vec<i64>> {
        let mut out = Vec::new();
        for seq in &req.batch {
            let p: Option<String> = tx
                .query_row(
                    "SELECT payload FROM timeline WHERE seq=?1 AND instance_id=?2
                       AND type='message.in'",
                    params![seq, req.instance_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(p) = p
                && let Ok(v) = serde_json::from_str::<Value>(&p)
                && let Some(e) = v["event_seq"].as_i64()
            {
                out.push(e);
            }
        }
        Ok(out)
    }

    /// 自动回复（见实现文档“结算”第 4 步）。返回 (出站编号, 不投递的原因)。
    fn auto_reply(
        &self,
        tx: &Conn,
        req: &BackendRequest,
        session: &BackendSession,
        phase: &str,
        answer: Option<&str>,
        peer_limit: i64,
    ) -> Result<AutoReply> {
        let no = |why: &str| Ok(AutoReply::skipped(why));
        if phase != "completed" {
            return no(phase);
        }
        let Some(answer) = answer else {
            return no("no_single_final_answer");
        };
        let Some(target) = req.auto_reply_to else {
            return no("no_target");
        };
        let cur: Option<(i64, i64, Option<i64>)> = tx
            .query_row(
                "SELECT epoch, decision, main_session FROM instances WHERE id=?1",
                [&req.instance_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match cur {
            Some((e, _, _)) if e != req.epoch => return no("epoch_changed"),
            Some((_, d, _)) if d != req.decision => return no("decision_changed"),
            Some((_, _, m)) if m != Some(session.id) => return no("not_main_session"),
            None => return no("instance_missing"),
            _ => {}
        }
        AutoReply::send(
            tx,
            &req.instance_id,
            target,
            req.route.as_deref().and_then(|s| s.strip_prefix("agent:")),
            answer,
            peer_limit,
            Some(req.id),
        )
    }
}

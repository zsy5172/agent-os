//! Codex 后端结算相关的持久化操作。

use super::*;

impl Store {
    /// 结算一个请求（见实现文档“结算”）。已是终态的请求不再改变，返回 `None`。
    pub fn settle(&self, s: &Settle) -> Result<Option<Settled>> {
        let mut notify: Vec<(String, i64)> = Vec::new();
        let mut peer: Option<(String, String, crate::manage::peers::Written)> = None;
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
                let (oid, why) = self.auto_reply(
                    &tx,
                    &req,
                    &session,
                    phase,
                    answer.as_deref(),
                    turn_id.as_deref(),
                    s.peer_limit,
                    &mut notify,
                    &mut peer,
                )?;
                out_id = oid;
                reason = why;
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
                    let text = if ids.is_empty() {
                        format!("backend request r{} result unknown", req.id)
                    } else {
                        format!(
                            "backend request r{} result unknown: messages {} were handed to the backend but the outcome could not be confirmed",
                            req.id,
                            ids.join(", ")
                        )
                    };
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
        self.notify_items(&notify);
        if let Some((from, target, w)) = &peer {
            after_deliver(self, from, target, w);
        }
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
    #[allow(clippy::too_many_arguments)]
    fn auto_reply(
        &self,
        tx: &Conn,
        req: &BackendRequest,
        session: &BackendSession,
        phase: &str,
        answer: Option<&str>,
        turn_id: Option<&str>,
        peer_limit: i64,
        notify: &mut Vec<(String, i64)>,
        peer: &mut Option<(String, String, crate::manage::peers::Written)>,
    ) -> Result<(Option<String>, Option<String>)> {
        let no = |why: &str| Ok((None, Some(why.to_string())));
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
        // 目标与已并入的追加消息。
        let mut targets = vec![target];
        if let Some(t) = turn_id {
            let merged: Vec<Option<i64>> = tx
                .prepare(
                    "SELECT auto_reply_to FROM backend_requests WHERE session_id=?1
                       AND kind='steer' AND phase='completed' AND turn_id=?2",
                )?
                .query_map(params![session.id, t], |r| r.get(0))?
                .collect::<db::Result<_>>()?;
            targets.extend(merged.into_iter().flatten());
        }
        for t in &targets {
            let explicit = tx
                .query_row(
                    "SELECT 1 FROM outbox WHERE instance_id=?1 AND reply_to=?2
                       AND kind IN ('reply','ask') AND request_id IS NULL LIMIT 1",
                    params![req.instance_id, t],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if explicit {
                return no("explicit_reply");
            }
        }
        let key = format!("auto:r{}", req.id);
        let route = req.route.clone().unwrap_or_default();
        if let Some(target_instance) = route.strip_prefix("agent:") {
            let m = Outgoing {
                from: &req.instance_id,
                target: target_instance,
                kind: "reply",
                reply_to: Some(target),
                body: answer,
                key: &key,
            };
            match deliver_tx(tx, &m, peer_limit, Some(req.id)) {
                Ok(w) => {
                    let id = w.delivered.out_id.clone();
                    if w.delivered.duplicate {
                        return Ok((Some(id), None));
                    }
                    *peer = Some((req.instance_id.clone(), target_instance.to_string(), w));
                    Ok((Some(id), None))
                }
                Err(e) if e.status.is_server_error() => Err(StoreError::Invalid(format!(
                    "自动回复写入失败：{}",
                    e.message
                ))),
                Err(e) => {
                    tracing::info!(instance = %req.instance_id, request = req.id, "自动回复未投递：{}", e.message);
                    Ok((None, Some(format!("peer: {}", e.code))))
                }
            }
        } else {
            let prev: Option<i64> = tx
                .query_row(
                    "SELECT id FROM outbox WHERE instance_id=?1 AND idem_key=?2",
                    params![req.instance_id, key],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = prev {
                return Ok((Some(format!("r{id}")), None));
            }
            let ts = now();
            match insert_outbound(
                tx,
                &OutboundRow {
                    instance: &req.instance_id,
                    kind: "reply",
                    event_seq: target,
                    body: answer,
                    key: Some(&key),
                    digest: None,
                    request_id: Some(req.id),
                    at: &ts,
                },
            ) {
                Ok((id, seq)) => {
                    notify.push((req.instance_id.clone(), seq));
                    Ok((Some(format!("r{id}")), None))
                }
                Err(StoreError::NotFound) => no("message_missing"),
                Err(e) => Err(e),
            }
        }
    }
}

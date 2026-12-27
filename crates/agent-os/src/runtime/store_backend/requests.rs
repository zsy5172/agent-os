//! Codex 后端请求相关的持久化操作。

use super::*;

impl Store {
    pub fn backend_request(&self, id: i64) -> Result<BackendRequest> {
        load_request(&self.conn(), id)
    }

    pub fn backend_request_by_client(&self, client_id: &str) -> Result<Option<BackendRequest>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {REQUEST_COLS} FROM backend_requests WHERE client_id=?1"),
                [client_id],
                row_to_request,
            )
            .optional()?)
    }

    /// 会话里尚未结算的请求（`pending`、`submitted`、`running`），按 ID 排列。追加
    /// （`steer`）的请求不在内。
    pub fn open_backend_requests(&self, session: i64) -> Result<Vec<BackendRequest>> {
        Ok(self
            .conn()
            .prepare(&format!(
                "SELECT {REQUEST_COLS} FROM backend_requests
                 WHERE session_id=?1 AND kind='turn' AND phase IN ('pending','submitted','running')
                 ORDER BY id"
            ))?
            .query_map([session], row_to_request)?
            .collect::<db::Result<_>>()?)
    }

    /// 对账时先核对仍等着追加回执的来信，再结算原回合。
    pub(crate) fn pending_steers(&self, session: i64) -> Result<Vec<BackendRequest>> {
        Ok(self
            .conn()
            .prepare(&format!(
                "SELECT {REQUEST_COLS} FROM backend_requests
                 WHERE session_id=?1 AND kind='steer' AND phase='submitted' ORDER BY id"
            ))?
            .query_map([session], row_to_request)?
            .collect::<db::Result<_>>()?)
    }

    /// 会话最近的请求，新的在前。
    pub fn recent_backend_requests(&self, session: i64, limit: i64) -> Result<Vec<BackendRequest>> {
        Ok(self
            .conn()
            .prepare(&format!(
                "SELECT {REQUEST_COLS} FROM backend_requests WHERE session_id=?1
                 ORDER BY id DESC LIMIT ?2"
            ))?
            .query_map(params![session, limit], row_to_request)?
            .collect::<db::Result<_>>()?)
    }

    /// L3：交付位置之后的下一批。没有唤醒记录时返回 `None`。依次选入记录；第一条有资格
    /// 的来信成为自动回复目标，遇到第二条有资格的来信就停在它之前。
    pub fn next_turn_batch(&self, instance: &str, delivered: i64) -> Result<Option<TurnBatch>> {
        if !self.has_wake_after(instance, delivered)? {
            return Ok(None);
        }
        let rows: Vec<TimelineRow> = {
            let conn = self.conn();
            conn.prepare(
                "SELECT seq, instance_id, type, at, payload FROM timeline
                 WHERE instance_id=?1 AND seq>?2 AND type IN ('message.in','system','job')
                 ORDER BY seq LIMIT ?3",
            )?
            .query_map(params![instance, delivered, BATCH_SCAN], |r| {
                let payload: String = r.get(4)?;
                Ok(TimelineRow {
                    seq: r.get(0)?,
                    instance_id: r.get(1)?,
                    kind: r.get(2)?,
                    at: r.get(3)?,
                    payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
                })
            })?
            .collect::<db::Result<_>>()?
        };
        let mut out = TurnBatch {
            rows: Vec::new(),
            from: delivered,
            upto: delivered,
            target: None,
        };
        for r in rows {
            if let Some(t) = eligible(&r) {
                if out.target.is_some() {
                    break;
                }
                out.target = Some(t);
            }
            out.upto = r.seq;
            debug_assert!(deliverable(&r.kind));
            out.rows.push(r);
        }
        if out.rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(out))
    }

    /// 写入 L3 请求（阶段 `pending`）并推进交付位置。实例代次、决策代号、主会话或交付
    /// 位置已变化时不写，返回 `None`。
    pub fn queue_turn(&self, q: &QueueTurn<'_>) -> Result<Option<BackendRequest>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let ok = tx
            .query_row(
                "SELECT 1 FROM instances WHERE id=?1 AND epoch=?2 AND decision=?3
                   AND main_session=?4 AND delivered_seq=?5 AND enabled=1
                   AND state IN ('waiting','thinking','executing')",
                params![q.instance, q.epoch, q.decision, q.session, q.batch.from],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !ok {
            return Ok(None);
        }
        let target = q.batch.target.as_ref().map(|(s, r)| (*s, r.as_str()));
        let id = insert_request(
            &tx,
            q.session,
            q.instance,
            q.epoch,
            q.decision,
            "turn",
            &q.batch.seqs(),
            Some(q.batch.upto),
            Some(q.input),
            target,
            "pending",
        )?;
        tx.execute(
            "UPDATE instances SET delivered_seq=?2 WHERE id=?1",
            params![q.instance, q.batch.upto],
        )?;
        tx.execute(
            "UPDATE backend_sessions SET status='running', updated_at=?2
             WHERE id=?1 AND status IN ('idle','running')",
            params![q.session, now()],
        )?;
        let req = load_request(&tx, id)?;
        tx.commit()?;
        Ok(Some(req))
    }

    /// L2：写入一条请求（阶段 `pending`）。
    pub fn queue_sub_request(
        &self,
        session: i64,
        epoch: i64,
        input: &str,
    ) -> Result<BackendRequest> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let s = load_session(&tx, session)?;
        if s.role != "sub" || !matches!(s.status.as_str(), "running" | "idle") || s.epoch != epoch {
            return Err(StoreError::Conflict("子会话状态已变化".into()));
        }
        let decision: i64 = tx.query_row(
            "SELECT decision FROM instances WHERE id=?1",
            [&s.instance_id],
            |r| r.get(0),
        )?;
        let id = insert_request(
            &tx,
            session,
            &s.instance_id,
            epoch,
            decision,
            "turn",
            &[],
            None,
            Some(input),
            None,
            "pending",
        )?;
        let req = load_request(&tx, id)?;
        tx.commit()?;
        Ok(req)
    }

    /// 派发结果：回执到达（`running` 并记下回合 ID），或回执丢失（`submitted`）。
    /// 只改尚未结算的请求，返回是否修改。
    pub fn mark_backend_request(
        &self,
        id: i64,
        phase: &str,
        turn_id: Option<&str>,
    ) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE backend_requests SET phase=?2, turn_id=COALESCE(?3, turn_id), updated_at=?4
             WHERE id=?1 AND phase IN ('pending','submitted','running')",
            params![id, phase, turn_id, now()],
        )? == 1)
    }

    /// 发送前先写下可能已经提交及当前连接标记。回执落库前服务退出，也不能
    /// 把已发出的请求当成仍在排队的输入重发。
    pub fn mark_dispatched(&self, id: i64, conn_tag: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let n = tx.execute(
            "UPDATE backend_requests SET phase='submitted', conn_tag=?2, updated_at=?3
             WHERE id=?1 AND kind='turn' AND phase='pending'
             AND EXISTS (SELECT 1 FROM backend_sessions s JOIN instances i ON i.id=s.instance_id
                 WHERE s.id=backend_requests.session_id AND s.epoch=i.epoch AND i.enabled=1
                   AND i.state IN ('waiting','thinking','executing','paused')
                   AND s.status IN ('idle','running')
                   AND (s.role='sub' OR (i.main_session=s.id AND i.decision=backend_requests.decision
                     AND i.epoch=backend_requests.epoch)))",
            params![id, conn_tag, now()],
        )?;
        if n != 1 {
            return Err(StoreError::Conflict("请求已派发或会话状态已变化".into()));
        }
        tx.execute(
            "UPDATE backend_sessions SET status='running', updated_at=?2
             WHERE id=(SELECT session_id FROM backend_requests WHERE id=?1) AND status='idle'",
            params![id, now()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 发 `turn/interrupt` 前记下“发过中断”。
    pub fn mark_interrupt_sent(&self, id: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE backend_requests SET interrupt_sent=1, updated_at=?2 WHERE id=?1",
            params![id, now()],
        )?;
        Ok(())
    }

    /// 追加：写一条 `steer` 请求（阶段 `submitted`）。交付位置之后、这条来信之前还有要交
    /// 给后端的记录，或代次、决策代号、主会话、交付位置已变化时不写，返回 `None`
    /// （来信留在队列）。
    pub fn record_steer(&self, q: &QueueSteer<'_>) -> Result<Option<BackendRequest>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let ok = tx
            .query_row(
                "SELECT 1 FROM instances WHERE id=?1 AND epoch=?2 AND decision=?3
                   AND main_session=?4 AND delivered_seq=?5 AND enabled=1
                   AND state IN ('waiting','thinking','executing')",
                params![q.instance, q.epoch, q.decision, q.session, q.from],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !ok {
            return Ok(None);
        }
        let between: i64 = tx.query_row(
            "SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND seq>?2 AND seq<?3
               AND type IN ('message.in','system','job')",
            params![q.instance, q.from, q.row.seq],
            |r| r.get(0),
        )?;
        if between > 0 {
            return Ok(None);
        }
        let id = insert_request(
            &tx,
            q.session,
            q.instance,
            q.epoch,
            q.decision,
            "steer",
            &[q.row.seq],
            Some(q.row.seq),
            Some(q.input),
            Some((q.event_seq, q.route)),
            "submitted",
        )?;
        let req = load_request(&tx, id)?;
        tx.commit()?;
        Ok(Some(req))
    }

    /// 追加被接受：回执的回合与原请求一致。这条来信并入原请求的本批消息，交付位置推进
    /// 到它。返回是否并入（原请求已结算或交付位置已变化时为假，追加记为 `failed`）。
    pub fn merge_steer(&self, steer: i64, into: i64, turn_id: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let s = load_request(&tx, steer)?;
        let orig = load_request(&tx, into)?;
        let upto = s.upto.unwrap_or(0);
        let ok = !is_terminal(&orig.phase)
            && s.kind == "steer"
            && orig.kind == "turn"
            && s.phase == "submitted"
            && s.session_id == orig.session_id
            && s.instance_id == orig.instance_id
            && s.epoch == orig.epoch
            && s.decision == orig.decision
            && orig.turn_id.as_deref().is_none_or(|id| id == turn_id)
            && tx.execute(
                "UPDATE instances SET delivered_seq=?2 WHERE id=?1 AND delivered_seq=?3
                 AND delivered_seq<?2 AND epoch=?4 AND decision=?5 AND main_session=?6",
                params![
                    s.instance_id,
                    upto,
                    orig.upto,
                    s.epoch,
                    s.decision,
                    s.session_id
                ],
            )? == 1;
        if ok {
            let mut batch = orig.batch.clone();
            batch.extend(&s.batch);
            tx.execute(
                "UPDATE backend_requests SET batch=?2, updated_at=?3, upto=?4 WHERE id=?1",
                params![into, serde_json::to_string(&batch)?, now(), upto],
            )?;
            tx.execute(
                "UPDATE backend_requests SET phase='completed', turn_id=?2, updated_at=?3
                 WHERE id=?1",
                params![steer, turn_id, now()],
            )?;
        } else {
            tx.execute(
                "UPDATE backend_requests SET phase='failed', diagnostic=?2, updated_at=?3
                 WHERE id=?1 AND kind='steer' AND phase='submitted'",
                params![steer, "原回合已结束或交付位置已变化", now()],
            )?;
        }
        tx.commit()?;
        Ok(ok)
    }

    /// 追加被拒或结果未知：这条请求终止，来信留在队列。
    pub fn fail_steer(&self, steer: i64, diagnostic: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE backend_requests SET phase='failed', diagnostic=?2, updated_at=?3
             WHERE id=?1 AND phase='submitted'",
            params![steer, diagnostic, now()],
        )?;
        Ok(())
    }
}

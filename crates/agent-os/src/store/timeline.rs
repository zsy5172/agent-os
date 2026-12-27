//! 会话记录的宿主存储读写；事务边界由 Store 保持。

use super::*;

impl Store {
    /// 系统事件。`to_model` 为真时同时写入 `events`，模型会在终端里看到；
    /// `wake` 为假时不单独唤醒模型，随下一批事件交付。
    pub fn record_system(
        &self,
        instance: &str,
        payload: Value,
        to_model: bool,
        wake: bool,
    ) -> Result<i64> {
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let seq = insert_system(&tx, instance, &payload, to_model, wake)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(seq)
    }

    /// 还没有交给模型的 `agent notify` 条数。
    pub fn pending_notifies(&self, instance: &str) -> Result<i64> {
        Ok(self.conn().query_row(
            "SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='system'
               AND seq > (SELECT delivered_seq FROM instances WHERE id=?1)
               AND payload LIKE '%\"kind\":\"notify\"%'",
            [instance],
            |r| r.get(0),
        )?)
    }

    /// Commit only a reference to an already durable shared content-addressed file.
    pub fn record_media(
        &self,
        instance: &str,
        epoch: i64,
        digest: &str,
        bytes: Option<&[u8]>,
        payload: Value,
    ) -> Result<TimelineRow> {
        let at = now();
        let check = |owner: &Instance| {
            if owner.epoch != epoch || owner.backend != "native" || owner.archived {
                return Err(StoreError::Conflict("实例已变更".into()));
            }
            Ok(())
        };
        // 文件按内容取名，重复写也没有影响：先落盘，再开事务，几次 fsync 不占着数据库连接。
        check(&self.get_instance(instance)?)?;
        let path = self.native_media_path(digest)?;
        {
            if let Some(bytes) = bytes {
                use std::io::Write as _;
                use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
                let parent = path.parent().expect("attachment directory");
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
                let temporary = parent.join(random_id(".upload-"));
                let write = (|| -> std::io::Result<()> {
                    let mut file = std::fs::OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .mode(0o600)
                        .open(&temporary)?;
                    file.write_all(bytes)?;
                    file.sync_all()?;
                    std::fs::rename(&temporary, &path)?;
                    // Cover newly created digest bucket and attachment store directories.
                    std::fs::File::open(parent)?.sync_all()?;
                    std::fs::File::open(parent.parent().expect("attachment store"))?.sync_all()?;
                    std::fs::File::open(&self.data_dir)?.sync_all()?;
                    Ok(())
                })();
                if write.is_err() {
                    let _ = std::fs::remove_file(&temporary);
                    write?;
                }
            } else if !path.is_file() {
                return Err(StoreError::NotFound);
            }
        }
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            check(&load_instance(&tx, instance)?.ok_or(StoreError::NotFound)?)?;
            // 过期清理在持有连接时删除无人引用的文件：写好之后、引用之前可能刚被删掉。
            if !path.is_file() {
                return Err(StoreError::Conflict("附件刚被清理，请重试".into()));
            }
            let seq = insert_timeline(&tx, instance, "attachment", &at, &payload)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(TimelineRow {
            seq,
            instance_id: instance.into(),
            kind: "attachment".into(),
            at,
            payload,
        })
    }

    pub(super) fn native_media_path(&self, digest: &str) -> Result<PathBuf> {
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StoreError::Invalid("invalid media digest".into()));
        }
        Ok(crate::im::attach::stored_path(&self.data_dir, digest))
    }

    pub fn native_media(&self, digest: &str) -> Result<Option<Vec<u8>>> {
        use std::io::Read as _;
        let path = self.native_media_path(digest)?;
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut data = Vec::new();
        file.take((crate::media::MEDIA_MAX + 1) as u64)
            .read_to_end(&mut data)?;
        if data.len() > crate::media::MEDIA_MAX || crate::util::sha256_hex(&data) != digest {
            return Err(StoreError::Invalid("media integrity".into()));
        }
        Ok(Some(data))
    }

    /// 这个实例附带过的附件：类型和最近一次附带的路径。
    pub fn native_media_info(
        &self,
        instance: &str,
        digest: &str,
    ) -> Result<Option<(String, String)>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT json_extract(payload,'$.mime'), COALESCE(json_extract(payload,'$.path'),'')
                 FROM timeline WHERE instance_id=?1 AND type='attachment'
                   AND json_extract(payload,'$.digest')=?2 ORDER BY seq DESC LIMIT 1",
                params![instance, digest],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// IM expiration must never delete content retained by a native timeline reference.
    pub(crate) fn purge_im_media(&self, digest: &str, cutoff: &str) -> Result<()> {
        let conn = self.conn();
        let eligible: i64 = conn.query_row(
            "SELECT COUNT(*) FROM attachments WHERE digest=?1 AND purged_at IS NULL AND created_at < ?2
             AND NOT EXISTS (SELECT 1 FROM im_pending)
             AND NOT EXISTS (SELECT 1 FROM timeline WHERE type='attachment'
                            AND json_extract(payload,'$.digest')=?1)",
            params![digest, cutoff], |r| r.get(0),
        )?;
        if eligible > 0 {
            match std::fs::remove_file(self.native_media_path(digest)?) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            conn.execute(
                "UPDATE attachments SET purged_at=?2 WHERE digest=?1",
                params![digest, now()],
            )?;
        }
        Ok(())
    }

    pub fn record_media_attempt(&self, instance: &str, payload: Value) -> Result<i64> {
        self.record_plain(instance, "media.attempt", payload)
    }

    /// 本窗口里被这个连接和型号拒绝过的附件和原因。
    pub fn rejected_media(
        &self,
        instance: &str,
        start: i64,
        connection: &str,
        model: &str,
    ) -> Result<std::collections::HashMap<i64, String>> {
        let conn = self.conn();
        let rows = conn.prepare(
            "SELECT payload FROM timeline WHERE instance_id=?1 AND seq>?2 AND type='media.attempt'
             AND json_extract(payload,'$.connection')=?3 AND json_extract(payload,'$.model')=?4"
        )?
        .query_map(params![instance, start, connection, model], |r| r.get::<String>(0))?
        .collect::<db::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|r| serde_json::from_str::<Value>(&r).ok())
            .flat_map(|v| {
                let why = v["reason"].as_str().unwrap_or("").to_string();
                let ids = v["rejected"].as_array().cloned().unwrap_or_default();
                ids.into_iter()
                    .filter_map(move |id| Some((id.as_i64()?, why.clone())))
            })
            .collect())
    }

    /// 本窗口里这个连接和型号成功带过的附件：它们所在的请求得到了回答。
    pub fn delivered_media(
        &self,
        instance: &str,
        start: i64,
        connection: &str,
        model: &str,
    ) -> Result<std::collections::HashSet<i64>> {
        let mut done = std::collections::HashSet::new();
        let mut sent: Vec<i64> = Vec::new();
        for r in self.window_rows(instance, start, i64::MAX)? {
            let p = &r.payload;
            if p["connection"] != connection || p["model"] != model {
                continue;
            }
            match r.kind.as_str() {
                "media.attempt" if p["media"].is_array() => {
                    let all = p["media"].as_array().into_iter().flatten();
                    sent = all
                        .filter(|m| m["disposition"] == "included")
                        .filter_map(|m| m["seq"].as_i64())
                        .collect();
                }
                "generation" if matches!(p["status"].as_str(), Some("ok" | "not_executed")) => {
                    done.extend(sent.drain(..));
                }
                _ => {}
            }
        }
        Ok(done)
    }

    pub fn record_generation(&self, instance: &str, payload: Value) -> Result<i64> {
        self.record_plain(instance, "generation", payload)
    }

    pub fn record_script(
        &self,
        instance: &str,
        script_id: &str,
        body: &str,
        job_id: Option<&str>,
    ) -> Result<i64> {
        let ts = now();
        let seq =
            {
                let mut conn = self.conn();
                let tx = conn.transaction()?;
                let (epoch, decision): (i64, i64) = tx.query_row(
                    "SELECT epoch, decision FROM instances WHERE id=?1",
                    [instance],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                tx.execute(
                "INSERT INTO scripts (instance_id, id, epoch, decision, body, phase, job_id, at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'dispatching', ?6, ?7)",
                params![instance, script_id, epoch, decision, body.as_bytes(), job_id, ts],
            )?;
                let payload = json!({
                    "script_id": script_id,
                    "epoch": epoch,
                    "decision": decision,
                    "phase": "dispatching",
                    "job_id": job_id,
                    "body": body,
                });
                let seq = insert_timeline(&tx, instance, "script", &ts, &payload)?;
                tx.commit()?;
                seq
            };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(seq)
    }

    pub fn record_observation(&self, instance: &str, obs: &Observation) -> Result<i64> {
        self.record_plain(instance, "observation", serde_json::to_value(obs)?)
    }

    fn record_plain(&self, instance: &str, kind: &str, payload: Value) -> Result<i64> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let seq = insert_timeline(&tx, instance, kind, &ts, &payload)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(seq)
    }

    pub fn timeline_page(
        &self,
        instance: &str,
        before: Option<i64>,
        after: Option<i64>,
        limit: i64,
    ) -> Result<Vec<TimelineRow>> {
        let conn = self.conn();
        let mut rows: Vec<TimelineRow> = if let Some(after) = after {
            conn.prepare(
                "SELECT seq, instance_id, type, at, payload FROM timeline
                 WHERE instance_id=?1 AND seq>?2 ORDER BY seq ASC LIMIT ?3",
            )?
            .query_map(params![instance, after, limit], row_to_timeline)?
            .collect::<db::Result<_>>()?
        } else {
            let mut v: Vec<TimelineRow> = conn
                .prepare(
                    "SELECT seq, instance_id, type, at, payload FROM timeline
                     WHERE instance_id=?1 AND seq<?2 ORDER BY seq DESC LIMIT ?3",
                )?
                .query_map(
                    params![instance, before.unwrap_or(i64::MAX), limit],
                    row_to_timeline,
                )?
                .collect::<db::Result<_>>()?;
            v.reverse();
            v
        };
        for row in rows.iter_mut().filter(|r| r.kind == "message.out") {
            let status: Option<String> = conn
                .query_row(
                    "SELECT status FROM outbox WHERE timeline_seq=?1",
                    [row.seq],
                    |r| r.get(0),
                )
                .optional()?;
            if status.as_deref() == Some("failed")
                && let Some(code) = Self::delivery_failure(&conn, row.seq)?
            {
                row.payload["error_code"] = json!(code);
            }
            row.payload["status"] = json!(status);
        }
        Ok(rows)
    }

    /// 页面和 SSE 只给出已知的原因或数字错误码，不透传适配器的原始错误文字。
    pub(crate) fn delivery_failure(conn: &Conn, seq: i64) -> Result<Option<String>> {
        let code: Option<String> = conn
            .query_row(
                "SELECT d.error_code FROM outbox o JOIN im_deliveries d ON d.outbox_id=o.id
             WHERE o.timeline_seq=?1 AND o.status='failed'",
                [seq],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(code.filter(|code| {
            matches!(
                code.as_str(),
                "chat_unavailable" | "update_exhausted" | "no_target" | "bad_chat_key"
            ) || code.parse::<i64>().is_ok()
                || code
                    .strip_prefix("http_")
                    .is_some_and(|s| s.parse::<u16>().is_ok())
        }))
    }

    pub fn latest_seq(&self, instance: &str) -> Result<i64> {
        Ok(self.conn().query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM timeline WHERE instance_id=?1",
            [instance],
            |r| r.get(0),
        )?)
    }

    /// 尚未交付给模型的来信数，用于提示“实例已停止，启动后送达”。
    pub fn has_message(&self, instance: &str, event_seq: i64) -> Result<bool> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM events WHERE instance_id=?1 AND seq=?2",
                params![instance, event_seq],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }
}

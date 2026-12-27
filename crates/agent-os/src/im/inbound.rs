//! 收信流程（im-entry.md 的“收信流程”）：绑定核对、管理实例限制、写 `events` 并确认、
//! 附件流水线、发布会话记录。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::adapter::{
    Adapter, AdapterError, AttachKind, AttachmentRef, ChatKind, InboundEvent, InboundMessage,
    InboundSink, Quote, SinkError,
};
use super::attach;
use super::outbound::{Letter, Outbox};
use crate::db::{OptionalExtension, params};
use crate::manage::Control;
use crate::util::now;

/// 写入工作区时每块的字节数（自定）。
const CHUNK: usize = 4 * 1024 * 1024;
/// 节点离线时重试的间隔。
const RETRY: Duration = Duration::from_secs(30);

/// `im_pending.payload`：附件就绪前的来信内容。不含临时下载地址和密钥。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    pub instance: String,
    pub route: String,
    pub route_label: String,
    pub chat_key: String,
    pub chat_kind: ChatKind,
    pub sender_id: String,
    pub display: String,
    pub text: String,
    pub quote: Option<Quote>,
    pub attachments: Vec<AttachmentRef>,
    pub platform_msg_id: String,
    pub reply_token: Option<String>,
    pub received_at: String,
}

/// 一个入口的收信端。
pub struct Inbox {
    pub ctl: Arc<Control>,
    pub entry: String,
    platform: String,
    public_id: String,
    pub adapter: Arc<dyn Adapter>,
    pub outbox: Arc<Outbox>,
}

#[async_trait]
impl InboundSink for Inbox {
    async fn deliver(&self, ev: InboundEvent) -> Result<(), SinkError> {
        let res = match ev {
            InboundEvent::ChatSeen { chat_key, kind } => self.seen(&chat_key, kind).map(|_| ()),
            InboundEvent::ChatLeft { chat_key } => self.left(&chat_key),
            InboundEvent::Message(m) => self.message(m),
        };
        res.map_err(|e| SinkError(e.to_string()))
    }
}

impl Inbox {
    pub fn new(
        ctl: Arc<Control>,
        entry: &crate::manage::im::EntryRow,
        adapter: Arc<dyn Adapter>,
        outbox: Arc<Outbox>,
    ) -> Arc<Self> {
        Arc::new(Self {
            ctl,
            entry: entry.name.clone(),
            platform: entry.adapter.clone(),
            public_id: entry.public_id.clone(),
            adapter,
            outbox,
        })
    }

    /// 会话第一次出现时记为未绑定。返回会话当前的状态。
    fn seen(&self, chat_key: &str, kind: ChatKind) -> anyhow::Result<String> {
        if !super::valid_chat_key(chat_key) {
            anyhow::bail!("会话键不合法");
        }
        let conn = self.ctl.store.conn();
        conn.execute(
            "INSERT INTO im_chats (entry, chat_key, kind, label, first_seen, state)
             VALUES (?1, ?2, ?3, NULL, ?4, 'unbound') ON CONFLICT DO NOTHING",
            params![self.entry, chat_key, kind.as_str(), now()],
        )?;
        let state: String = conn.query_row(
            "SELECT state FROM im_chats WHERE entry=?1 AND chat_key=?2",
            params![self.entry, chat_key],
            |r| r.get(0),
        )?;
        if state == "unavailable" {
            // 机器人又被拉回群：恢复绑定。
            conn.execute(
                "UPDATE im_chats SET state='bound' WHERE entry=?1 AND chat_key=?2",
                params![self.entry, chat_key],
            )?;
            return Ok("bound".into());
        }
        Ok(state)
    }

    fn left(&self, chat_key: &str) -> anyhow::Result<()> {
        self.ctl.store.conn().execute(
            "UPDATE im_chats SET state='unavailable' WHERE entry=?1 AND chat_key=?2
               AND state='bound'",
            params![self.entry, chat_key],
        )?;
        Ok(())
    }

    fn message(&self, m: InboundMessage) -> anyhow::Result<()> {
        let state = self.seen(&m.chat_key, m.chat_kind)?;
        if state != "bound" || m.sender_is_bot || !super::valid_user_id(&m.sender_id) {
            return Ok(());
        }
        if m.chat_kind == ChatKind::Group && !m.mentions_bot {
            return Ok(());
        }
        let route = super::route(&self.entry, &m.chat_key);
        let (seq, pending, claim) = {
            let mut conn = self.ctl.store.conn();
            let tx = conn.transaction()?;
            let admitted: i64 = tx.query_row(
                "SELECT COUNT(*) FROM im_inbound_receipts
                 WHERE entry=?1 AND adapter=?2 AND public_id=?3 AND platform_msg_id=?4",
                params![self.entry, self.platform, self.public_id, m.platform_msg_id],
                |r| r.get(0),
            )?;
            if admitted != 0 {
                // 平台重推之前已受理的来信，不能重新选目标或重新拉取附件。
                return Ok(());
            }
            let binding = tx.query_row(
                "SELECT ir.instance_id, c.label, i.can_manage, i.archived,
                        (SELECT COUNT(*) FROM im_operators o WHERE o.route=ir.route AND o.user_id=?4),
                        (SELECT n.name FROM im_names n WHERE n.entry=c.entry AND n.user_id=?4)
                 FROM instance_routes ir JOIN instances i ON i.id=ir.instance_id
                 JOIN im_chats c ON c.entry=?1 AND c.chat_key=?3 AND c.state='bound'
                 JOIN im_entries e ON e.name=c.entry AND e.adapter=?5 AND e.public_id=?6 AND e.enabled=1
                 WHERE ir.route=?2",
                params![self.entry, route, m.chat_key, m.sender_id, self.platform, self.public_id],
                |r| Ok((
                    r.get::<String>(0)?,
                    r.get::<Option<String>>(1)?,
                    r.get::<bool>(2)?,
                    r.get::<bool>(3)?,
                    r.get::<i64>(4)?,
                    r.get::<Option<String>>(5)?,
                )),
            ).optional()?;
            let Some((instance, label, can_manage, archived, operators, display)) = binding else {
                return Ok(());
            };
            if archived {
                return Ok(());
            }
            if can_manage && (m.chat_kind != ChatKind::P2p || operators == 0) {
                // 管理实例只接受私聊里指定的人（22）。只记次数，不存正文。
                tx.execute(
                    "INSERT INTO im_rejections (route, user_id, last_at, count) VALUES (?1, ?2, ?3, 1)
                     ON CONFLICT (route, user_id) DO UPDATE SET last_at = excluded.last_at,
                        count = im_rejections.count + 1",
                    params![route, m.sender_id, now()],
                )?;
                tx.commit()?;
                return Ok(());
            }
            let pending = Pending {
                instance: instance.clone(),
                route: route.clone(),
                route_label: label.unwrap_or_else(|| m.chat_key.clone()),
                chat_key: m.chat_key.clone(),
                chat_kind: m.chat_kind,
                sender_id: m.sender_id.clone(),
                display: display.unwrap_or_else(|| m.sender_id.clone()),
                text: m.text.clone(),
                quote: m.quote.clone(),
                attachments: m.attachments.clone(),
                platform_msg_id: m.platform_msg_id.clone(),
                reply_token: m.reply_token.clone(),
                received_at: now(),
            };
            let inserted = tx.execute(
                "INSERT INTO events (instance_id, source, external_id, body, sender, at, wake)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1) ON CONFLICT DO NOTHING",
                params![
                    instance,
                    self.entry,
                    m.platform_msg_id,
                    m.text,
                    m.sender_id,
                    pending.received_at
                ],
            )?;
            if inserted == 0 {
                // 旧数据的本实例唯一键仍然有效。
                return Ok(());
            }
            let seq: i64 = tx.query_row(
                "SELECT seq FROM events WHERE instance_id=?1 AND source=?2 AND external_id=?3",
                params![instance, self.entry, m.platform_msg_id],
                |r| r.get(0),
            )?;
            let bound = tx.execute(
                "INSERT INTO im_inbound_receipts (entry, adapter, public_id, platform_msg_id, event_seq)
                 VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
                params![self.entry, self.platform, self.public_id, m.platform_msg_id, seq],
            )?;
            if bound == 0 {
                // 相同平台来信的并发提交先于本事务：回滚未发布的 events 行。
                return Ok(());
            }
            tx.execute(
                "INSERT INTO im_pending (event_seq, entry, payload, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![seq, self.entry, serde_json::to_string(&pending)?, now()],
            )?;
            // 在提交前登记，避免网关正好重启时 resume 抢先用不含临时凭据的记录处理。
            let claim = super::Claim::take(&self.ctl.im.active_inbound, seq)
                .ok_or_else(|| anyhow::anyhow!("来信已在处理"))?;
            tx.commit()?;
            (seq, pending, claim)
        };
        self.ctl.audit_label(
            &format!("{}:{}", self.entry, m.sender_id),
            &self.entry,
            "im.message.receive",
            Some(&pending.instance),
            json!({"message_id": format!("m{seq}"), "bytes": m.text.len(),
                   "attachments": m.attachments.len()}),
        );
        let me = Inbox {
            ctl: self.ctl.clone(),
            entry: self.entry.clone(),
            platform: self.platform.clone(),
            public_id: self.public_id.clone(),
            adapter: self.adapter.clone(),
            outbox: self.outbox.clone(),
        };
        let atts = m.attachments;
        tokio::spawn(async move {
            me.process_claimed(seq, Some(atts), claim).await;
        });
        Ok(())
    }

    /// 处理一封待发布的来信，直到发布或留待重试。`live` 是带临时凭据的附件引用。
    pub async fn process(&self, seq: i64, live: Option<Vec<AttachmentRef>>) {
        if let Some(claim) = super::Claim::take(&self.ctl.im.active_inbound, seq) {
            self.process_claimed(seq, live, claim).await;
        }
    }

    async fn process_claimed(
        &self,
        seq: i64,
        live: Option<Vec<AttachmentRef>>,
        _claim: super::Claim,
    ) {
        let mut live = live;
        loop {
            match self.try_process(seq, live.take()).await {
                Ok(true) => return,
                Ok(false) => tokio::time::sleep(RETRY).await,
                Err(e) => {
                    tracing::warn!(entry = %self.entry, seq, "处理即时消息来信失败：{e:#}");
                    tokio::time::sleep(RETRY).await;
                }
            }
        }
    }

    /// 返回 `true` 表示已发布，`false` 表示要等节点恢复后重试。
    async fn try_process(
        &self,
        seq: i64,
        live: Option<Vec<AttachmentRef>>,
    ) -> anyhow::Result<bool> {
        let row: Option<String> = self
            .ctl
            .store
            .conn()
            .query_row(
                "SELECT payload FROM im_pending WHERE event_seq=?1",
                [seq],
                |r| r.get(0),
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(true);
        };
        let p: Pending = serde_json::from_str(&row)?;
        let max = self.max_bytes();
        for (i, a) in p.attachments.iter().enumerate() {
            let idx = i as i64 + 1;
            if self.att_state(seq, idx)?.is_some() {
                continue;
            }
            let eph = live
                .as_ref()
                .and_then(|l| l.get(i))
                .and_then(|a| a.ephemeral.clone());
            let mut a = a.clone();
            a.ephemeral = eph;
            self.download(seq, idx, &p, &a, max).await?;
        }
        // 写入工作区。
        let message_id = format!("m{seq}");
        let mut wait = false;
        for idx in 1..=p.attachments.len() as i64 {
            let Some((state, digest, name)) = self.att_row(seq, idx)? else {
                continue;
            };
            if state != "stored" {
                continue;
            }
            let (Some(digest), Some(name)) = (digest, name) else {
                continue;
            };
            let path = attach::stored_path(self.ctl.store.data_dir(), &digest);
            let mid = message_id.clone();
            let res = self
                .ctl
                .with_ws(&p.instance, move |ws| {
                    let mut final_name = None;
                    attach::read_chunks(&path, CHUNK, |off, data, last| {
                        let r = ws.inbox_put(&mid, &name, off, data, last)?;
                        if last {
                            final_name = r;
                        }
                        Ok(())
                    })
                    .map_err(crate::manage::memory::mem_err)?;
                    Ok(final_name)
                })
                .await;
            match res {
                Ok(Some(n)) => {
                    self.set_att(
                        seq,
                        idx,
                        "written",
                        Some(&format!("/workspace/inbox/{message_id}/{n}")),
                        None,
                    )?;
                }
                Ok(None) => self.set_att(seq, idx, "write_failed", None, Some("未能写入工作区"))?,
                Err(e) => {
                    let msg = e.message.clone();
                    if e.code == "node_offline" {
                        wait = true;
                    } else {
                        let note = if msg.contains("No space")
                            || msg.contains("ENOSPC")
                            || msg.contains("空间")
                        {
                            "未能写入工作区：空间不足".to_string()
                        } else {
                            format!("未能写入工作区：{msg}")
                        };
                        self.set_att(seq, idx, "write_failed", None, Some(&note))?;
                    }
                }
            }
        }
        if wait {
            return Ok(false);
        }
        // 不能主动发的平台：先按这封新信发出积压的回复（22）。
        let letter = Letter {
            chat_key: p.chat_key.clone(),
            chat_kind: p.chat_kind,
            platform_msg_id: p.platform_msg_id.clone(),
            reply_token: p.reply_token.clone(),
            received_at: p.received_at.clone(),
            text: p.text.clone(),
            route: p.route.clone(),
        };
        self.outbox.flush_waiting(&p.route, &letter).await;
        self.publish(seq, &p)?;
        Ok(true)
    }

    fn max_bytes(&self) -> i64 {
        let cap = self.adapter.capabilities().max_file_bytes;
        let conf: Option<i64> = self
            .ctl
            .store
            .conn()
            .query_row(
                "SELECT max_attachment_bytes FROM im_entries WHERE name=?1",
                [&self.entry],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        conf.unwrap_or(cap).min(cap)
    }

    fn att_state(&self, seq: i64, idx: i64) -> anyhow::Result<Option<String>> {
        Ok(self
            .ctl
            .store
            .conn()
            .query_row(
                "SELECT state FROM event_attachments WHERE event_seq=?1 AND idx=?2",
                params![seq, idx],
                |r| r.get(0),
            )
            .optional()?)
    }

    #[allow(clippy::type_complexity)]
    fn att_row(
        &self,
        seq: i64,
        idx: i64,
    ) -> anyhow::Result<Option<(String, Option<String>, Option<String>)>> {
        Ok(self
            .ctl
            .store
            .conn()
            .query_row(
                "SELECT state, digest, file_name FROM event_attachments WHERE event_seq=?1 AND idx=?2",
                params![seq, idx],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }

    fn set_att(
        &self,
        seq: i64,
        idx: i64,
        state: &str,
        path: Option<&str>,
        note: Option<&str>,
    ) -> anyhow::Result<()> {
        self.ctl.store.conn().execute(
            "UPDATE event_attachments SET state=?3, workspace_path=?4, note=?5
             WHERE event_seq=?1 AND idx=?2",
            params![seq, idx, state, path, note],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_att(
        &self,
        seq: i64,
        idx: i64,
        a: &AttachmentRef,
        name: Option<&str>,
        digest: Option<&str>,
        state: &str,
        note: Option<&str>,
    ) -> anyhow::Result<()> {
        self.ctl.store.conn().execute(
            "INSERT INTO event_attachments (event_seq, idx, platform_kind, file_name, digest,
               workspace_path, state, note) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7)
             ON CONFLICT DO NOTHING",
            params![
                seq,
                idx,
                serde_json::to_value(a.kind)?.as_str().unwrap_or("file"),
                name,
                digest,
                state,
                note
            ],
        )?;
        Ok(())
    }

    async fn download(
        &self,
        seq: i64,
        idx: i64,
        p: &Pending,
        a: &AttachmentRef,
        max: i64,
    ) -> anyhow::Result<()> {
        if let Some(note) = &a.note {
            return self.insert_att(seq, idx, a, None, None, "skipped", Some(note));
        }
        let data_dir = self.ctl.store.data_dir().to_path_buf();
        // 可重复读取的资源最多重试两次。平台的一次性临时地址和密钥不重复使用。
        let mut retries = 0;
        let (dl, res) = loop {
            let mut dl = attach::Download::new(&data_dir, max).await?;
            let res = self
                .adapter
                .fetch(&p.platform_msg_id, a, max, &mut dl)
                .await;
            let delay = match &res {
                Err(AdapterError::Transient(_)) => Duration::from_secs(1 << retries),
                Err(AdapterError::RateLimited { retry_after }) => {
                    retry_after.unwrap_or(Duration::from_secs(1 << retries))
                }
                _ => break (dl, res),
            };
            if a.ephemeral.is_some() || retries >= 2 || delay > RETRY {
                break (dl, res);
            }
            dl.discard().await;
            retries += 1;
            tokio::time::sleep(delay).await;
        };
        match res {
            Ok(given) => {
                let (digest, mime, size) = dl.finish(&data_dir).await?;
                let name = attach::sanitize_name(
                    a.file_name.as_deref().or(given.as_deref()),
                    idx as usize,
                    mime.as_deref(),
                );
                self.ctl.store.conn().execute(
                    "INSERT INTO attachments (digest, mime, size, created_at, purged_at)
                     VALUES (?1, ?2, ?3, ?4, NULL)
                     ON CONFLICT (digest) DO UPDATE SET purged_at = NULL, created_at = excluded.created_at",
                    params![digest, mime.clone().unwrap_or_default(), size, now()],
                )?;
                self.insert_att(seq, idx, a, Some(&name), Some(&digest), "stored", None)
            }
            Err(e) => {
                let too_large =
                    matches!(&e, AdapterError::Permanent { code } if code == "too_large");
                dl.discard().await;
                let note = if too_large {
                    format!("超过单个附件上限 {}", attach::fmt_size(max))
                } else if matches!(&e, AdapterError::Permanent { code } if code == "expired") {
                    "下载地址已过期".to_string()
                } else {
                    "下载失败".to_string()
                };
                self.insert_att(
                    seq,
                    idx,
                    a,
                    a.file_name.as_deref(),
                    None,
                    "failed",
                    Some(&note),
                )
            }
        }
    }

    /// 写会话记录并唤醒实例，删除 `im_pending`。重复调用只发布一次。
    fn publish(&self, seq: i64, p: &Pending) -> anyhow::Result<()> {
        let mut atts = Vec::new();
        {
            let conn = self.ctl.store.conn();
            #[allow(clippy::type_complexity)]
            let rows: Vec<(i64, String, Option<String>, Option<String>, Option<String>, String, Option<String>, Option<String>, Option<i64>)> = conn
                .prepare(
                    "SELECT e.idx, e.platform_kind, e.file_name, e.digest, e.workspace_path, e.state,
                       e.note, a.mime, a.size
                     FROM event_attachments e LEFT JOIN attachments a ON a.digest = e.digest
                     WHERE e.event_seq=?1 ORDER BY e.idx",
                )?
                .query_map([seq], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                })?
                .collect::<crate::db::Result<_>>()?;
            for (idx, kind, name, digest, path, state, note, mime, size) in rows {
                let label = serde_json::from_value::<AttachKind>(json!(kind))
                    .map(|k| k.label())
                    .unwrap_or("文件");
                atts.push(json!({
                    "idx": idx,
                    "kind": label,
                    "name": name,
                    "digest": digest,
                    "path": path,
                    "state": state,
                    "note": note,
                    "mime": mime.filter(|m| !m.is_empty()),
                    "size": size,
                }));
            }
        }
        let quote = match &p.quote {
            Some(Quote::Summary(s)) => Some(s.clone()),
            _ => None,
        };
        let reply_ref = match &p.quote {
            Some(Quote::Platform(id)) => self.reply_ref_for(&p.instance, id)?,
            _ => None,
        };
        let im = json!({
            "entry": self.entry,
            "route": p.route,
            "chat_key": p.chat_key,
            "chat_kind": p.chat_kind,
            "platform_msg_id": p.platform_msg_id,
            "reply_token": p.reply_token,
            "received_at": p.received_at,
            "sender_id": p.sender_id,
        });
        let mut extra = json!({
            "route_label": p.route_label,
            "attachments": atts,
            "im": im,
        });
        if let Some(q) = quote {
            extra["quote"] = json!(q);
        }
        if let Some(r) = reply_ref {
            extra["reply_ref"] = json!(r);
        }
        self.ctl.store.publish_inbound(
            &p.instance,
            seq,
            &self.entry,
            &p.display,
            &p.text,
            extra,
        )?;
        self.ctl
            .store
            .conn()
            .execute("DELETE FROM im_pending WHERE event_seq=?1", [seq])?;
        Ok(())
    }

    /// 引用的平台消息是本实例的哪条出站记录。
    fn reply_ref_for(
        &self,
        instance: &str,
        platform_msg_id: &str,
    ) -> anyhow::Result<Option<String>> {
        let id: Option<i64> = self
            .ctl
            .store
            .conn()
            .query_row(
                "SELECT d.outbox_id FROM im_deliveries d JOIN outbox o ON o.id = d.outbox_id
                 WHERE d.platform_msg_id=?1 AND o.instance_id=?2 AND o.route=?3 ORDER BY d.outbox_id LIMIT 1",
                params![platform_msg_id, instance, self.entry],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id.map(|i| format!("r{i}")))
    }

    /// 网关启动时继续处理这个入口没有发布的来信。
    pub async fn resume(self: Arc<Self>) {
        let seqs: Vec<i64> = match self
            .ctl
            .store
            .conn()
            .prepare("SELECT event_seq FROM im_pending WHERE entry=?1 ORDER BY event_seq")
        {
            Ok(st) => st
                .query_map([&self.entry], |r| r.get(0))
                .and_then(|it| it.collect::<crate::db::Result<Vec<i64>>>())
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        for seq in seqs {
            let me = self.clone();
            tokio::spawn(async move { me.process(seq, None).await });
        }
    }
}

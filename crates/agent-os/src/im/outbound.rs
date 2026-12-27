//! 出站发送（im-entry.md 的“出站发送”）：按能力选择回复原消息、直接发送或更新已发消息，
//! 请求键幂等、限频退避、进度合并，结算 `outbox` 状态。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use serde_json::Value;

use super::adapter::{Adapter, AdapterError, ChatKind, Proactive, SendMode, SendRequest, Update};
use crate::db::{OptionalExtension, params};
use crate::manage::Control;
use crate::store::Notice;
use crate::util::parse_time;

#[derive(Debug, Clone)]
struct Row {
    id: i64,
    instance: String,
    kind: String,
    reply_to: i64,
    body: String,
    at: String,
}

/// 原来信里的即时消息信息（`message.in` 负载的 `im`）。
#[derive(Debug, Clone)]
pub struct Letter {
    pub chat_key: String,
    pub chat_kind: ChatKind,
    pub platform_msg_id: String,
    pub reply_token: Option<String>,
    pub received_at: String,
    pub text: String,
    pub route: String,
}

pub struct Outbox {
    ctl: Arc<Control>,
    entry: String,
    adapter: Arc<dyn Adapter>,
    /// 限流时每个会话暂停到何时，以及连续退避次数。
    backoff: Mutex<HashMap<String, (Instant, u32)>>,
    /// 每条来信上一次发出进度的时刻。
    last_progress: Mutex<HashMap<i64, Instant>>,
    /// 本入口按会话记录发送时刻。
    sent: Mutex<HashMap<String, Vec<Instant>>>,
}

/// 距离倒数第 max 个请求离开窗口还有多久。每个会话串行发送，时间戳按序追加。
fn window_wait(times: &[Instant], now: Instant, seconds: u64, max: u32) -> Option<Duration> {
    let start = *times.get(times.len().checked_sub(max as usize)?)?;
    let wait = Duration::from_secs(seconds).saturating_sub(now.duration_since(start));
    (!wait.is_zero()).then_some(wait)
}

impl Outbox {
    pub fn new(ctl: Arc<Control>, entry: &str, adapter: Arc<dyn Adapter>) -> Arc<Self> {
        Arc::new(Self {
            ctl,
            entry: entry.to_string(),
            adapter,
            backoff: Mutex::default(),
            last_progress: Mutex::default(),
            sent: Mutex::default(),
        })
    }

    pub async fn run(self: Arc<Self>) {
        let mut rx = self.ctl.store.subscribe();
        loop {
            self.pass().await;
            tokio::select! {
                _ = rx.recv() => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    }

    fn queued(&self) -> anyhow::Result<Vec<Row>> {
        let conn = self.ctl.store.conn();
        let rows = conn
            .prepare(
                "SELECT o.id, o.instance_id, o.kind, o.reply_to, o.body, o.at FROM outbox o
                 LEFT JOIN im_deliveries d ON d.outbox_id = o.id
                 WHERE o.route=?1 AND o.status='queued'
                   AND (d.waiting_contact IS NULL OR d.waiting_contact = 0)
                 ORDER BY o.id LIMIT 200",
            )?
            .query_map([&self.entry], |r| {
                Ok(Row {
                    id: r.get(0)?,
                    instance: r.get(1)?,
                    kind: r.get(2)?,
                    reply_to: r.get(3)?,
                    body: r.get(4)?,
                    at: r.get(5)?,
                })
            })?
            .collect::<crate::db::Result<Vec<_>>>()?;
        Ok(rows)
    }

    async fn pass(&self) {
        let rows = match self.queued() {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(entry = %self.entry, "读取出站记录失败：{e:#}");
                return;
            }
        };
        let mut queues: HashMap<String, Vec<(Row, Letter)>> = HashMap::new();
        for row in rows {
            match self.letter(&row.instance, row.reply_to) {
                Ok(Some(letter)) => queues
                    .entry(letter.chat_key.clone())
                    .or_default()
                    .push((row, letter)),
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!(entry = %self.entry, outbox = row.id, "读取原来信失败：{e:#}")
                }
            }
        }
        // 一次最多处理 16 个会话。单个会话按出站序号处理，不让慢接口拖住同批其他会话。
        futures::stream::iter(queues.into_values())
            .for_each_concurrent(16, |queue| async move {
                for (i, (row, letter)) in queue.iter().enumerate() {
                    // 最终回复也取代尚未发出的进度，不能在流式回复收尾后再更新它。
                    let merged = row.kind == "progress"
                        && queue[i + 1..].iter().any(|(r, _)| {
                            r.reply_to == row.reply_to
                                && matches!(r.kind.as_str(), "progress" | "reply")
                        });
                    if let Err(e) = self.deliver(row, letter, false, merged).await {
                        tracing::warn!(entry = %self.entry, outbox = row.id, "发送失败：{e:#}");
                    }
                }
            })
            .await;
    }

    fn letter(&self, instance: &str, event_seq: i64) -> anyhow::Result<Option<Letter>> {
        let payload: Option<String> = self
            .ctl
            .store
            .conn()
            .query_row(
                "SELECT payload FROM timeline WHERE instance_id=?1 AND type='message.in'
                   AND json_extract(payload,'$.event_seq')=?2",
                params![instance, event_seq],
                |r| r.get(0),
            )
            .optional()?;
        let Some(payload) = payload else {
            return Ok(None);
        };
        let p: Value = serde_json::from_str(&payload)?;
        let im = &p["im"];
        let Some(chat_key) = im["chat_key"].as_str() else {
            return Ok(None);
        };
        Ok(Some(Letter {
            chat_key: chat_key.to_string(),
            chat_kind: serde_json::from_value(im["chat_kind"].clone())?,
            platform_msg_id: im["platform_msg_id"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            reply_token: im["reply_token"].as_str().map(str::to_string),
            received_at: im["received_at"].as_str().unwrap_or_default().to_string(),
            text: p["body"].as_str().unwrap_or_default().to_string(),
            route: im["route"].as_str().unwrap_or_default().to_string(),
        }))
    }

    fn in_backoff(&self, chat: &str) -> bool {
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(chat)
            .is_some_and(|(until, _)| Instant::now() < *until)
    }

    fn set_backoff(&self, chat: &str, retry_after: Option<Duration>) {
        let mut b = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        let n = b.get(chat).map_or(0, |(_, n)| *n);
        // 没有给出等待时间时按 1、2、4、8 秒退避，最长 60 秒（自定）。
        let wait = retry_after.unwrap_or_else(|| Duration::from_secs((1u64 << n.min(6)).min(60)));
        b.insert(chat.to_string(), (Instant::now() + wait, n + 1));
    }

    fn clear_backoff(&self, chat: &str) {
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(chat);
    }

    /// 达到本地上限时只让当前会话退避，不阻塞同一入口的其他会话。
    fn local_limit(&self, chat: &str) -> Option<Duration> {
        let caps = self.adapter.capabilities();
        let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        let times = sent.get_mut(chat)?;
        let now = Instant::now();
        let keep = Duration::from_secs(if caps.rate.is_some() { 3600 } else { 1 });
        times.retain(|t| now.duration_since(*t) < keep);
        let mut wait = None;
        if let Some(max) = caps.per_second {
            wait = window_wait(times, now, 1, max);
        }
        if let Some((minute, hour)) = caps.rate {
            wait = wait
                .max(window_wait(times, now, 60, minute))
                .max(window_wait(times, now, 3600, hour));
        }
        wait
    }

    fn note_sent(&self, chat: &str) {
        let caps = self.adapter.capabilities();
        if caps.rate.is_some() || caps.per_second.is_some() {
            self.sent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(chat.to_string())
                .or_default()
                .push(Instant::now());
        }
    }

    /// 这条来信第一条进度消息的平台 ID、它发出的时刻和已更新次数。
    #[allow(clippy::type_complexity)]
    fn progress_state(
        &self,
        reply_to: i64,
    ) -> anyhow::Result<(Option<(String, String)>, i64, bool)> {
        let conn = self.ctl.store.conn();
        let first: Option<(String, String)> = conn
            .query_row(
                "SELECT d.platform_msg_id, o.at FROM im_deliveries d JOIN outbox o ON o.id = d.outbox_id
                 WHERE o.reply_to=?1 AND o.kind='progress' AND d.mode IN ('reply','direct')
                   AND d.platform_msg_id IS NOT NULL
                 ORDER BY o.id LIMIT 1",
                [reply_to],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let updates: i64 = conn.query_row(
            "SELECT COUNT(*) FROM im_deliveries d JOIN outbox o ON o.id = d.outbox_id
             WHERE o.reply_to=?1 AND d.mode='update'",
            [reply_to],
            |r| r.get(0),
        )?;
        let exhausted: i64 = conn.query_row(
            "SELECT COUNT(*) FROM im_deliveries d JOIN outbox o ON o.id = d.outbox_id
             WHERE o.reply_to=?1 AND d.update_exhausted=1",
            [reply_to],
            |r| r.get(0),
        )?;
        Ok((first, updates, exhausted > 0))
    }

    fn update_open(&self, first_at: &str, updates: i64, exhausted: bool) -> bool {
        if exhausted {
            return false;
        }
        match self.adapter.capabilities().update {
            Update::None => false,
            Update::Edit { max } => updates < max as i64,
            Update::Stream { window } => parse_time(first_at)
                .is_some_and(|t| (chrono::Utc::now() - t).to_std().unwrap_or_default() < window),
        }
    }

    /// 去重窗口按出站记录时间保守计算，重启后也不重新开始计时。
    fn can_retry_unknown(&self, row: &Row) -> bool {
        row.kind != "progress"
            && self
                .adapter
                .capabilities()
                .idempotent_send
                .is_some_and(|(window, _)| {
                    parse_time(&row.at).is_some_and(|t| {
                        (chrono::Utc::now() - t).to_std().unwrap_or_default() < window
                    })
                })
    }

    /// 发送一条出站记录。积压后发出时用新来信的回复窗口。
    async fn deliver(
        &self,
        row: &Row,
        letter: &Letter,
        backlog: bool,
        merged: bool,
    ) -> anyhow::Result<()> {
        let _chat = self.ctl.im.chat_lock(&letter.route).lock_owned().await;
        let Some(_guard) = super::Claim::take(&self.ctl.im.active_sends, row.id) else {
            return Ok(());
        };
        let state: Option<(String, Option<String>, Option<String>)> = self
            .ctl
            .store
            .conn()
            .query_row(
                "SELECT o.status, d.attempt_mode, c.state FROM outbox o
             LEFT JOIN im_deliveries d ON d.outbox_id=o.id
             LEFT JOIN im_chats c ON c.entry=o.route AND c.chat_key=?2 WHERE o.id=?1",
                params![row.id, letter.chat_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((status, attempt, chat)) = state else {
            return Ok(());
        };
        if status != "queued" {
            return Ok(());
        }
        if let Some(mode) = &attempt
            && (!self.can_retry_unknown(row) || chat.as_deref() == Some("unavailable"))
        {
            // 可能已发送，且没有有效的去重键，或者机器人已经离开。
            return self.settle(row, "unknown", mode, None, Some("unsettled_send"));
        }
        if chat.as_deref() == Some("unavailable") {
            return self.settle(row, "failed", "reply", None, Some("chat_unavailable"));
        }
        if merged {
            return self.settle(row, "delivered", "merged", None, None);
        }
        if self.in_backoff(&letter.chat_key) {
            return Ok(());
        }
        if let Some(wait) = self.local_limit(&letter.chat_key) {
            self.set_backoff(&letter.chat_key, Some(wait));
            return Ok(());
        }
        let caps = self.adapter.capabilities().clone();
        let progress = row.kind == "progress";
        let (first, updates, exhausted) = self.progress_state(row.reply_to)?;
        if progress {
            if let Some(t) = self
                .last_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&row.reply_to)
                && t.elapsed() < self.ctl.im.progress_every()
            {
                return Ok(());
            }
            if first.is_some() && exhausted {
                return self.settle(row, "failed", "update", None, Some("update_exhausted"));
            }
        }
        let in_window = match caps.reply_window {
            None => true,
            Some(w) => parse_time(&letter.received_at)
                .is_some_and(|t| (chrono::Utc::now() - t).to_std().unwrap_or_default() < w),
        };
        let update_target = first
            .as_ref()
            .and_then(|(id, at)| self.update_open(at, updates, exhausted).then(|| id.clone()));
        let stream = matches!(caps.update, Update::Stream { .. });
        let mode = if progress && update_target.is_some() {
            SendMode::Update
        } else if progress
            && first.is_some()
            && update_target.is_none()
            && !matches!(caps.update, Update::None)
        {
            // 次数或时限用尽：不再发送进度，只等最终回复（22）。
            return self.settle(row, "failed", "update", None, Some("update_exhausted"));
        } else if !progress && stream && update_target.is_some() {
            // 流式消息用最终回复收尾。
            SendMode::Update
        } else if in_window {
            SendMode::Reply
        } else {
            match caps.proactive {
                Proactive::Always | Proactive::AfterContact => SendMode::Direct,
                Proactive::Never => {
                    self.ctl.store.conn().execute(
                        "INSERT INTO im_deliveries (outbox_id, waiting_contact) VALUES (?1, 1)
                         ON CONFLICT (outbox_id) DO UPDATE SET waiting_contact = 1",
                        [row.id],
                    )?;
                    return Ok(());
                }
            }
        };
        let mut text = match row.kind.as_str() {
            "ask" => format!("提问：{}\n\n请引用这条消息回答。", row.body),
            _ => row.body.clone(),
        };
        if mode == SendMode::Direct {
            let head: String = letter.text.chars().take(30).collect();
            text = format!("回复：{head}\n{text}");
        }
        let text = self.truncate(&row.instance, &text, caps.max_text_bytes);
        let idem_key = caps.idempotent_send.map(|(_, max)| {
            let k = format!("ao-{}-{}", self.entry, row.id);
            if k.len() <= max {
                k
            } else {
                crate::util::sha256_hex(k.as_bytes())[..32.min(max)].to_string()
            }
        });
        let req = SendRequest {
            outbox_id: row.id,
            chat_key: letter.chat_key.clone(),
            chat_kind: letter.chat_kind,
            reply_to_msg_id: letter.platform_msg_id.clone(),
            reply_token: letter.reply_token.clone(),
            mode,
            text,
            idem_key,
            update_target: if mode == SendMode::Update {
                update_target.clone()
            } else {
                None
            },
            is_progress: progress,
        };
        let mode_s = match mode {
            SendMode::Reply => "reply",
            SendMode::Direct => "direct",
            SendMode::Update => "update",
        };
        let mode_s = if backlog { "backlog" } else { mode_s };
        if let Some(mode) = &attempt {
            // 幂等键只对原发送方式有效，不能用同一条记录改走另一个接口。
            if mode != mode_s || !self.can_retry_unknown(row) {
                return self.settle(row, "unknown", mode, None, Some("unsettled_send"));
            }
        } else {
            // 有请求键也要记下尝试，否则过期后重启可能再发一次。
            self.ctl.store.conn().execute(
                "INSERT INTO im_deliveries (outbox_id, attempt_mode, waiting_contact)
                 VALUES (?1, ?2, 0)
                 ON CONFLICT (outbox_id) DO UPDATE SET attempt_mode=excluded.attempt_mode,
                    waiting_contact=0",
                params![row.id, mode_s],
            )?;
        }
        let res = self.adapter.send(&req).await;
        self.note_sent(&letter.chat_key);
        match res {
            Ok(o) => {
                self.clear_backoff(&letter.chat_key);
                if progress {
                    let interval = self.ctl.im.progress_every();
                    let mut recent = self.last_progress.lock().unwrap_or_else(|e| e.into_inner());
                    recent.retain(|_, t| t.elapsed() < interval);
                    recent.insert(row.reply_to, Instant::now());
                }
                let pid = o.platform_msg_id.or(if mode == SendMode::Update {
                    update_target.clone()
                } else {
                    None
                });
                self.settle(row, "delivered", mode_s, pid.as_deref(), None)
            }
            Err(AdapterError::RateLimited { retry_after }) => {
                if attempt.is_none() {
                    self.clear_attempt(row)?;
                }
                self.set_backoff(&letter.chat_key, retry_after);
                Ok(())
            }
            Err(AdapterError::Permanent { code }) => {
                self.settle(row, "failed", mode_s, None, Some(&code))
            }
            Err(AdapterError::UpdateExhausted) => {
                self.ctl.store.conn().execute(
                    "INSERT INTO im_deliveries (outbox_id, mode, update_exhausted) VALUES (?1, 'update', 1)
                     ON CONFLICT (outbox_id) DO UPDATE SET update_exhausted = 1, attempt_mode = NULL",
                    [row.id],
                )?;
                if progress {
                    self.settle(row, "failed", "update", None, Some("update_exhausted"))
                } else {
                    // 最终回复改为新消息发出：下一轮按回复或直接发送处理。
                    Ok(())
                }
            }
            Err(AdapterError::Transient(_)) => {
                if attempt.is_none() {
                    self.clear_attempt(row)?;
                }
                self.set_backoff(&letter.chat_key, None);
                Ok(())
            }
            Err(AdapterError::Unknown(_)) => {
                if self.can_retry_unknown(row) {
                    self.set_backoff(&letter.chat_key, None);
                    Ok(())
                } else {
                    self.settle(row, "unknown", mode_s, None, None)
                }
            }
            Err(e @ (AdapterError::Replaced | AdapterError::Auth(_))) => {
                if attempt.is_none() {
                    self.clear_attempt(row)?;
                }
                self.set_backoff(&letter.chat_key, Some(Duration::from_secs(30)));
                tracing::warn!(entry = %self.entry, "发送失败：{e}");
                Ok(())
            }
        }
    }

    fn truncate(&self, instance: &str, text: &str, max: usize) -> String {
        if text.len() <= max {
            return text.to_string();
        }
        let link = self
            .ctl
            .config()
            .admin
            .public_origin
            .first()
            .map(|o| format!(" {}/i/{instance}", o.origin()))
            .unwrap_or_default();
        let mut note = format!("\n\n（全文较长，已截断{link}）");
        if note.len() > max {
            note = "\n\n（全文较长，已截断）".to_string();
            note.truncate(note.floor_char_boundary(max.min(note.len())));
        }
        let budget = max.saturating_sub(note.len());
        let mut cut = budget.min(text.len());
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}{note}", &text[..cut])
    }

    fn clear_attempt(&self, row: &Row) -> anyhow::Result<()> {
        // 只有适配器明确保证平台没有接受这次发送时，才可清掉记录并重试。
        self.ctl.store.conn().execute(
            "UPDATE im_deliveries SET attempt_mode=NULL WHERE outbox_id=?1 AND attempt_mode IS NOT NULL",
            [row.id],
        )?;
        Ok(())
    }

    fn settle(
        &self,
        row: &Row,
        status: &str,
        mode: &str,
        platform_msg_id: Option<&str>,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        let seq = {
            let mut conn = self.ctl.store.conn();
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO im_deliveries (outbox_id, platform_msg_id, mode, error_code, waiting_contact)
                 VALUES (?1, ?2, ?3, ?4, 0)
                 ON CONFLICT (outbox_id) DO UPDATE SET platform_msg_id = excluded.platform_msg_id,
                   mode = excluded.mode, error_code = excluded.error_code, waiting_contact = 0,
                   attempt_mode = NULL",
                params![row.id, platform_msg_id, mode, error],
            )?;
            if error == Some("update_exhausted") {
                tx.execute(
                    "UPDATE im_deliveries SET update_exhausted=1 WHERE outbox_id=?1",
                    [row.id],
                )?;
            }
            tx.execute(
                "UPDATE outbox SET status=?2 WHERE id=?1",
                params![row.id, status],
            )?;
            let seq: i64 = tx.query_row(
                "SELECT timeline_seq FROM outbox WHERE id=?1",
                [row.id],
                |r| r.get(0),
            )?;
            tx.commit()?;
            seq
        };
        self.ctl.store.notify(Notice::Update {
            instance: row.instance.clone(),
            seq,
            status: status.into(),
        });
        Ok(())
    }

    /// 不能主动发的平台：这个会话来了新信时，先按新信发出积压的回复（22）。
    pub async fn flush_waiting(&self, route: &str, new_letter: &Letter) {
        let rows: Vec<Row> = {
            let conn = self.ctl.store.conn();
            let res = conn
                .prepare(
                    "SELECT o.id, o.instance_id, o.kind, o.reply_to, o.body, o.at FROM outbox o
                     JOIN im_deliveries d ON d.outbox_id = o.id
                     WHERE o.route=?1 AND o.status='queued' AND d.waiting_contact=1
                     ORDER BY o.id",
                )
                .and_then(|st| {
                    st.query_map([&self.entry], |r| {
                        Ok(Row {
                            id: r.get(0)?,
                            instance: r.get(1)?,
                            kind: r.get(2)?,
                            reply_to: r.get(3)?,
                            body: r.get(4)?,
                            at: r.get(5)?,
                        })
                    })
                    .and_then(|it| it.collect::<crate::db::Result<Vec<_>>>())
                });
            res.unwrap_or_default()
        };
        for row in rows {
            let same_route = self
                .letter(&row.instance, row.reply_to)
                .ok()
                .flatten()
                .is_some_and(|l| l.route == route);
            if !same_route {
                continue;
            }
            if let Err(e) = self.deliver(&row, new_letter, true, false).await {
                tracing::warn!(entry = %self.entry, outbox = row.id, "积压回复发送失败：{e:#}");
            }
        }
    }
}

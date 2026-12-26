//! 原生模型循环（02、04）：每个运行中的实例一个任务，在等待中、生成中、执行中
//! 之间切换。任务不持有数据库事务或全局锁等待模型。

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::broadcast;

use crate::config::ModelConnection;
use crate::store::{Instance, Notice, Store};
use crate::supervisor::{DriverError, Supervisor};
use crate::util::parse_time;

use super::Settings;
use super::context::{self, Built};
use super::provider::{Client, Kind, Outcome, ProviderError, Usage};
use super::store_ext::{Dispatch, Foreground, ROUND_LIMIT};

const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(600);

/// 一次请求需要退避后重试。`after` 是提供方 `Retry-After` 要求的等待时长。
#[derive(Debug, Clone, Copy)]
struct Retry {
    after: Option<Duration>,
}

impl Retry {
    const BACKOFF: Self = Self { after: None };
}

/// 本次重试前的等待（04）：提供方给了 `Retry-After` 就按它等待，否则按当前指数
/// 退避；都限制在 5 秒到 10 分钟之间。
fn retry_delay(after: Option<Duration>, backoff: Duration) -> Duration {
    after.unwrap_or(backoff).clamp(RETRY_MIN, RETRY_MAX)
}

/// 下一次的指数退避：翻倍，上限 10 分钟。
fn next_backoff(backoff: Duration) -> Duration {
    (backoff * 2).min(RETRY_MAX)
}

pub struct AgentLoop {
    pub id: String,
    pub epoch: i64,
    pub store: Arc<Store>,
    pub sup: Arc<dyn Supervisor>,
    pub client: Arc<Client>,
    pub settings: Arc<Settings>,
}

enum Gen {
    Done(Result<Outcome, ProviderError>),
    Cancelled,
    Stopped,
}

fn first_line(s: &str) -> String {
    let l = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut out: String = l.chars().take(120).collect();
    if l.chars().count() > 120 {
        out.push('…');
    }
    out
}

fn usage_json(u: &Usage) -> serde_json::Value {
    json!({
        "input_tokens": u.input_tokens,
        "cached_tokens": u.cached_tokens,
        "output_tokens": u.output_tokens,
    })
}

impl AgentLoop {
    fn current(&self) -> bool {
        self.store
            .loop_state(&self.id)
            .is_ok_and(|s| s.epoch == self.epoch && s.enabled && is_loop_state(&s.state))
    }

    /// 等待与本实例有关的下一条通知（或超时）。
    async fn next_notice(&self, rx: &mut broadcast::Receiver<Notice>, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Err(_) => return,
                Ok(Ok(n)) => {
                    let inst = match &n {
                        Notice::Item { instance, .. }
                        | Notice::Update { instance, .. }
                        | Notice::State { instance } => instance,
                    };
                    if inst == &self.id {
                        return;
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => return,
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    tokio::time::sleep_until(deadline).await;
                    return;
                }
            }
        }
    }

    pub async fn run(self) {
        let mut rx = self.store.subscribe();
        let mut limit_noted = false;
        let mut backoff = RETRY_MIN;
        tracing::info!(instance = %self.id, epoch = self.epoch, "模型循环开始");
        loop {
            let Ok(st) = self.store.loop_state(&self.id) else {
                return;
            };
            if st.epoch != self.epoch || !st.enabled || !is_loop_state(&st.state) {
                break;
            }
            // 执行中：前台脚本尚未结束。
            if let Ok(Some(fg)) = self.store.foreground_script(&self.id, self.epoch) {
                let _ = self.store.set_loop_state(&self.id, self.epoch, "executing");
                self.execute(&fg, &mut rx).await;
                continue;
            }
            let has_wake = self
                .store
                .has_wake_after(&self.id, st.delivered_seq)
                .unwrap_or(false);
            let cont = match self
                .store
                .latest_observation_after(&self.id, st.delivered_seq)
            {
                Ok(Some((wait, exit, background))) => background || !(wait && exit == Some(0)),
                _ => false,
            };
            if !has_wake && (!cont || st.rounds >= ROUND_LIMIT) {
                if cont && st.rounds >= ROUND_LIMIT && !limit_noted {
                    limit_noted = true;
                    let _ = self.store.record_system(
                        &self.id,
                        json!({"kind": "paused", "text": format!("连续 {} 轮没有 agent wait，也没有新事件，暂停发起请求；新事件到来时继续", st.rounds)}),
                        false,
                        false,
                    );
                }
                let _ = self.store.set_loop_state(&self.id, self.epoch, "waiting");
                self.next_notice(&mut rx, Duration::from_secs(30)).await;
                continue;
            }
            if !self.sup.is_connected(&self.id) {
                self.next_notice(&mut rx, Duration::from_secs(1)).await;
                continue;
            }
            limit_noted = false;
            match self.think(&mut rx).await {
                Some(r) => {
                    tokio::time::sleep(retry_delay(r.after, backoff)).await;
                    backoff = next_backoff(backoff);
                }
                None => backoff = RETRY_MIN,
            }
        }
        tracing::info!(instance = %self.id, epoch = self.epoch, "模型循环结束");
    }

    /// 前台脚本运行期间：来信到达且已运行满宽限期，或运行满前台软超时，就转为后台。
    async fn execute(&self, fg: &Foreground, rx: &mut broadcast::Receiver<Notice>) {
        let started = parse_time(&fg.at)
            .map(|t| {
                let age = (chrono::Utc::now() - t).to_std().unwrap_or_default();
                Instant::now().checked_sub(age).unwrap_or_else(Instant::now)
            })
            .unwrap_or_else(Instant::now);
        let grace = self.settings.message_grace;
        let soft = self.settings.foreground_timeout;
        loop {
            match self.store.foreground_script(&self.id, self.epoch) {
                Ok(Some(f)) if f.job_id == fg.job_id => {}
                _ => return,
            }
            if !self.current() {
                return;
            }
            let elapsed = started.elapsed();
            if elapsed >= soft {
                let reason = format!("运行超过 {} 秒", soft.as_secs());
                let _ = self.store.move_to_background(&self.id, &fg.job_id, &reason);
                return;
            }
            let msg = self
                .store
                .has_message_after(&self.id, fg.seq)
                .unwrap_or(false);
            if msg && elapsed >= grace {
                let _ = self
                    .store
                    .move_to_background(&self.id, &fg.job_id, "有新来信");
                return;
            }
            let next = if msg { grace - elapsed } else { soft - elapsed };
            self.next_notice(rx, next.min(Duration::from_secs(5))).await;
        }
    }

    fn connection(&self, inst: &Instance) -> Option<ModelConnection> {
        self.settings
            .models
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|c| c.name == inst.model_connection)
            .cloned()
    }

    /// 一次生成。返回 `Some` 表示需要退避后重试。
    async fn think(&self, rx: &mut broadcast::Receiver<Notice>) -> Option<Retry> {
        let Ok(inst) = self.store.get_instance(&self.id) else {
            return None;
        };
        let Ok(mut st) = self.store.loop_state(&self.id) else {
            return None;
        };
        if !self
            .store
            .set_loop_state(&self.id, self.epoch, "thinking")
            .unwrap_or(false)
            && st.state != "thinking"
        {
            return None;
        }
        let Some(conn) = self.connection(&inst) else {
            self.fail_generation(
                &inst,
                &st,
                "config",
                &format!("模型连接 {} 不存在", inst.model_connection),
                None,
            );
            return None;
        };
        let decision = st.decision;
        let ctx = conn.context_tokens.max(1000);
        let mut built = match context::build(
            &self.store,
            &inst,
            &st,
            conn.max_output_tokens,
            conn.bash_tool(&inst.model),
        ) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(instance = %self.id, "请求构造失败：{e}");
                return Some(Retry::BACKOFF);
            }
        };
        let mut rejected = self
            .store
            .rejected_media(&self.id, st.window_start, &conn.name, &inst.model)
            .unwrap_or_default();
        let images = built
            .request
            .project_images(&self.store, &conn, &inst.model, &rejected);
        let estimated = built.tokens.saturating_add((images as u64) * 1600);
        if estimated * 10 >= ctx * 8 {
            if !self.compact(&inst, &st, &conn).await {
                return None;
            }
            st = self.store.loop_state(&self.id).ok()?;
            built = context::build(
                &self.store,
                &inst,
                &st,
                conn.max_output_tokens,
                conn.bash_tool(&inst.model),
            )
            .ok()?;
            built
                .request
                .project_images(&self.store, &conn, &inst.model, &rejected);
        } else if estimated * 10 >= ctx * 7 && st.compact_warn == 0 {
            let _ = self.store.set_compact_warn(&self.id, 1);
        }
        let mut compacted_once = false;
        let mut media_retry = false;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let media = built.request.image_dispositions();
            if !media.is_empty() && self.store.record_media_attempt(&self.id, json!({
                "decision":decision, "attempt":attempt, "connection":conn.name,
                "model":inst.model, "config_rev":inst.config_rev, "upto":built.upto, "media":media,
            })).is_err() {
                return Some(Retry::BACKOFF);
            }
            let res = self.generate(&conn, &inst, &built, rx).await;
            match res {
                Gen::Stopped => return None,
                Gen::Cancelled => {
                    let _ = self.store.bump_decision(&self.id);
                    let _ = self.store.record_generation(
                        &self.id,
                        json!({
                            "status": "cancelled",
                            "reason": "new_message",
                            "connection": conn.name,
                            "model": inst.model,
                            "config_rev": inst.config_rev,
                            "decision": decision,
                            "upto": built.upto,
                        }),
                    );
                    return None;
                }
                Gen::Done(Err(ProviderError::ContextTooLong(m))) if !compacted_once => {
                    tracing::info!(instance = %self.id, "{m}，压缩后重试");
                    compacted_once = true;
                    if !self.compact(&inst, &st, &conn).await {
                        return None;
                    }
                    st = self.store.loop_state(&self.id).ok()?;
                    built = context::build(
                        &self.store,
                        &inst,
                        &st,
                        conn.max_output_tokens,
                        conn.bash_tool(&inst.model),
                    )
                    .ok()?;
                    built
                        .request
                        .project_images(&self.store, &conn, &inst.model, &rejected);
                    continue;
                }
                Gen::Done(Err(ProviderError::ImageRejected)) if !media_retry => {
                    let mut ids: Vec<_> = built
                        .request
                        .messages
                        .iter()
                        .flat_map(|m| &m.images)
                        .filter(|i| i.encoded.is_some() && i.seq > st.delivered_seq)
                        .map(|i| i.seq)
                        .collect();
                    if ids.is_empty() {
                        self.fail_generation(
                            &inst,
                            &st,
                            "error",
                            "提供方拒绝图片附件",
                            Some(&built),
                        );
                        return None;
                    }
                    ids.sort_unstable();
                    if self
                        .store
                        .record_media_attempt(
                            &self.id,
                            json!({
                                "decision":decision, "attempt":attempt, "connection":conn.name,
                                "model":inst.model, "rejected":ids,
                            }),
                        )
                        .is_err()
                    {
                        return Some(Retry::BACKOFF);
                    }
                    rejected.extend(ids);
                    media_retry = true;
                    built.request.reject_images(&rejected);
                    continue;
                }
                Gen::Done(Err(ProviderError::Retryable {
                    message,
                    retry_after,
                })) => {
                    tracing::warn!(instance = %self.id, "模型请求失败，稍后重试：{message}");
                    return Some(Retry { after: retry_after });
                }
                Gen::Done(Err(e)) => {
                    self.fail_generation(&inst, &st, "error", &e.to_string(), Some(&built));
                    return None;
                }
                Gen::Done(Ok(outcome)) => {
                    return self.finish(&inst, &conn, decision, &built, outcome).await;
                }
            }
        }
    }

    async fn generate(
        &self,
        conn: &ModelConnection,
        inst: &Instance,
        built: &Built,
        rx: &mut broadcast::Receiver<Notice>,
    ) -> Gen {
        let req = self.client.complete(conn, &inst.model, &built.request);
        tokio::pin!(req);
        loop {
            tokio::select! {
                r = &mut req => return Gen::Done(r),
                _ = self.next_notice(rx, Duration::from_secs(5)) => {
                    if !self.current() {
                        return Gen::Stopped;
                    }
                    if self.store.has_message_after(&self.id, built.upto).unwrap_or(false) {
                        return Gen::Cancelled;
                    }
                }
            }
        }
    }

    fn fail_generation(
        &self,
        inst: &Instance,
        st: &super::store_ext::LoopState,
        status: &str,
        error: &str,
        built: Option<&Built>,
    ) {
        let upto = built.map(|b| b.upto).unwrap_or_else(|| {
            self.store
                .latest_timeline_seq(&self.id)
                .unwrap_or(st.delivered_seq)
        });
        let had_wake = built.is_some_and(|b| b.had_wake);
        let generation = json!({
            "status": status,
            "error": error,
            "connection": inst.model_connection,
            "model": inst.model,
            "config_rev": inst.config_rev,
            "decision": st.decision,
            "upto": upto,
        });
        if let Err(e) = self
            .store
            .finish_generation(&self.id, &generation, upto, had_wake)
        {
            tracing::warn!(instance = %self.id, "生成记录写入失败：{e}");
        }
        let _ = self.store.set_loop_state(&self.id, self.epoch, "waiting");
    }

    /// 生成完成。可执行的脚本经 `prepare_dispatch` 与生成记录、交付位置在同一事务
    /// 写入，提交后才派发；写入失败时什么都不推进，返回退避重试。
    async fn finish(
        &self,
        inst: &Instance,
        conn: &ModelConnection,
        decision: i64,
        built: &Built,
        outcome: Outcome,
    ) -> Option<Retry> {
        let base = json!({
            "connection": conn.name,
            "provider": conn.kind.name(),
            "model": inst.model,
            "config_rev": inst.config_rev,
            "decision": decision,
            "snapshot": built.snapshot_digest,
            "upto": built.upto,
        });
        let with = |status: &str, usage: &Usage| {
            let mut v = base.clone();
            v["status"] = json!(status);
            v["usage"] = usage_json(usage);
            v
        };
        let mut generation = with("ok", &outcome.usage);
        if let Some(c) = &outcome.commentary {
            generation["commentary"] = json!(c);
        }
        if let Some(t) = &outcome.text {
            generation["text"] = json!(t);
        }
        let script = match outcome.kind {
            Kind::Script(s) => s,
            other => {
                generation["status"] = json!("not_executed");
                generation["reason"] = json!(match other {
                    Kind::Truncated => "回答被截断，不执行".to_string(),
                    Kind::Refused => "回答被拒绝，不执行".to_string(),
                    Kind::Empty => "没有脚本，不执行".to_string(),
                    Kind::Conflict(why) => format!("协议冲突，不执行：{why}"),
                    Kind::Script(_) => unreachable!(),
                });
                if let Err(e) =
                    self.store
                        .finish_generation(&self.id, &generation, built.upto, built.had_wake)
                {
                    tracing::warn!(instance = %self.id, "生成记录写入失败：{e}");
                    return Some(Retry::BACKOFF);
                }
                let _ = self.store.set_loop_state(&self.id, self.epoch, "waiting");
                return None;
            }
        };
        let body = script.body;
        let Ok(st) = self.store.loop_state(&self.id) else {
            return Some(Retry::BACKOFF);
        };
        let Some(runtime_id) = st.runtime_id.clone() else {
            tracing::info!(instance = %self.id, "没有运行中的沙箱，脚本不执行");
            return None;
        };
        let command = first_line(&body);
        let prepared = self.store.prepare_dispatch(
            &self.id,
            &Dispatch {
                epoch: self.epoch,
                decision,
                runtime_id: &runtime_id,
                body: &body,
                command: &command,
                generation: &generation,
                upto: built.upto,
                had_wake: built.had_wake,
                tool_call: script.call.as_deref(),
                message_phase: script.phase.as_deref(),
            },
        );
        let job = match prepared {
            Ok(Some(p)) => p.job_id,
            Ok(None) => {
                tracing::info!(instance = %self.id, "派发条件不成立，脚本不执行");
                return None;
            }
            Err(e) => {
                tracing::warn!(instance = %self.id, "派发记录失败，稍后重新生成：{e}");
                return Some(Retry::BACKOFF);
            }
        };
        match self
            .sup
            .dispatch(&self.id, self.epoch, &job, decision, body.as_bytes())
            .await
        {
            Ok(()) => {}
            Err(DriverError::Failed(reason)) => {
                let _ = self.store.cancel_dispatch(&self.id, &job, &reason);
            }
            Err(e) => tracing::warn!(instance = %self.id, job, "派发失败：{e}"),
        }
        None
    }

    /// 压缩（04、15）：单独的摘要请求，失败时退回确定性截断；写一条系统记录作为
    /// 新窗口的起点。压缩范围在发出摘要请求前确定，摘要生成期间新到的记录（来信、
    /// 作业结束等）不在摘要里，留在新窗口中交给模型。上一份摘要一并交给摘要请求。
    async fn compact(
        &self,
        inst: &Instance,
        st: &super::store_ext::LoopState,
        conn: &ModelConnection,
    ) -> bool {
        // Subscribe before checking state to close the race between the check and waiting.
        let mut rx = self.store.subscribe();
        let current = || {
            self.current()
                && self
                    .store
                    .get_instance(&self.id)
                    .is_ok_and(|i| i.backend == "native")
        };
        if !current() {
            return false;
        }
        let upto = self.store.latest_timeline_seq(&self.id).unwrap_or(0);
        let Ok(rows) = self.store.window_rows(&self.id, st.window_start, upto) else {
            return true;
        };
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
            return true;
        };
        let (a, b) = (first.seq, last.seq);
        let open: Vec<String> = self
            .store
            .list_jobs(&self.id)
            .unwrap_or_default()
            .into_iter()
            .filter(|j| j.state == "running")
            .map(|j| j.job_id)
            .collect();
        let previous = st.window_summary.as_deref();
        let req = context::summary_request(inst, previous, &rows, &open, conn.max_output_tokens);
        let completion = self.client.complete(conn, &inst.model, &req);
        tokio::pin!(completion);
        let result = loop {
            tokio::select! {
                r = &mut completion => break r,
                _ = self.next_notice(&mut rx, Duration::from_secs(5)) => {
                    if !current() {
                        return false;
                    }
                    // New messages do not cancel compaction; they belong to the next window.
                }
            }
        };
        if !current() {
            return false;
        }
        let summary = match result {
            Ok(o) => o.into_text(),
            Err(e) => {
                tracing::warn!(instance = %self.id, "摘要请求失败，使用确定性截断：{e}");
                None
            }
        }
        .unwrap_or_else(|| context::fallback_summary(previous, &rows, &open));
        let text = format!("seq {a}–{b} 已压缩，原文: agent history --after {}", a - 1);
        // 压缩记录与新窗口起点在一个事务里写入，并且只在实例仍是本代、窗口起点没变时
        // 写入：摘要请求期间实例可能已停机、换代或改了后端。新窗口从 b 之后开始，摘要
        // 请求期间写入的记录（序号在 b 与压缩记录之间）仍在窗口里。
        match self.store.record_compaction(
            &self.id,
            self.epoch,
            st.window_start,
            json!({"kind": "compacted", "text": text, "from": a, "to": b, "summary": summary}),
            b,
            &summary,
        ) {
            Ok(true) => {}
            Ok(false) => tracing::info!(instance = %self.id, "实例已变化，丢弃这次压缩"),
            Err(e) => tracing::warn!(instance = %self.id, "写入压缩结果失败：{e}"),
        }
        current()
    }
}

pub fn is_loop_state(s: &str) -> bool {
    matches!(s, "waiting" | "thinking" | "executing")
}

#[cfg(test)]
mod tests;

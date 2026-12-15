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
use super::provider::{Client, Outcome, ProviderError, Usage};
use super::store_ext::{Foreground, ROUND_LIMIT};

const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(600);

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
    json!({"input_tokens": u.input_tokens, "output_tokens": u.output_tokens})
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
        let mut redispatched = false;
        let mut limit_noted = false;
        let mut retry = RETRY_MIN;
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
                if !redispatched {
                    // 循环刚开始（例如服务重启后接回）：重发派发，init 按内容去重。
                    redispatched = true;
                    self.redispatch(&fg, st.decision).await;
                }
                let _ = self.store.set_loop_state(&self.id, self.epoch, "executing");
                self.execute(&fg, &mut rx).await;
                continue;
            }
            redispatched = true;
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
            limit_noted = false;
            match self.think(&mut rx).await {
                Some(wait) => {
                    tokio::time::sleep(wait.min(retry)).await;
                    retry = (retry * 2).min(RETRY_MAX);
                }
                None => retry = RETRY_MIN,
            }
        }
        tracing::info!(instance = %self.id, epoch = self.epoch, "模型循环结束");
    }

    async fn redispatch(&self, fg: &Foreground, decision: i64) {
        match self
            .sup
            .dispatch(
                &self.id,
                self.epoch,
                &fg.job_id,
                decision,
                fg.body.as_bytes(),
            )
            .await
        {
            Ok(()) => {}
            Err(DriverError::Failed(reason)) => {
                let _ = self.store.cancel_dispatch(&self.id, &fg.job_id, &reason);
            }
            Err(e) => tracing::debug!(instance = %self.id, "重发派发：{e}"),
        }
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

    /// 一次生成。返回 `Some(等待时长)` 表示需要退避后重试。
    async fn think(&self, rx: &mut broadcast::Receiver<Notice>) -> Option<Duration> {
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
        let mut built = match context::build(&self.store, &inst, &st, conn.max_output_tokens) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(instance = %self.id, "请求构造失败：{e}");
                return Some(RETRY_MIN);
            }
        };
        if built.tokens * 10 >= ctx * 8 {
            self.compact(&inst, &st, &conn).await;
            st = self.store.loop_state(&self.id).ok()?;
            built = context::build(&self.store, &inst, &st, conn.max_output_tokens).ok()?;
        } else if built.tokens * 10 >= ctx * 7 && st.compact_warn == 0 {
            let _ = self.store.set_compact_warn(&self.id, 1);
        }
        let mut compacted_once = false;
        loop {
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
                    self.compact(&inst, &st, &conn).await;
                    st = self.store.loop_state(&self.id).ok()?;
                    built = context::build(&self.store, &inst, &st, conn.max_output_tokens).ok()?;
                    continue;
                }
                Gen::Done(Err(ProviderError::Retryable {
                    message,
                    retry_after,
                })) => {
                    tracing::warn!(instance = %self.id, "模型请求失败，稍后重试：{message}");
                    return Some(retry_after.unwrap_or(RETRY_MIN).max(RETRY_MIN));
                }
                Gen::Done(Err(e)) => {
                    self.fail_generation(&inst, &st, "error", &e.to_string(), Some(&built));
                    return None;
                }
                Gen::Done(Ok(outcome)) => {
                    self.finish(&inst, &conn, decision, &built, outcome).await;
                    return None;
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
        let _ = self.store.record_generation(
            &self.id,
            json!({
                "status": status,
                "error": error,
                "connection": inst.model_connection,
                "model": inst.model,
                "config_rev": inst.config_rev,
                "decision": st.decision,
                "upto": upto,
            }),
        );
        let _ = self.store.mark_delivered(&self.id, upto, had_wake);
        let _ = self.store.set_loop_state(&self.id, self.epoch, "waiting");
    }

    async fn finish(
        &self,
        inst: &Instance,
        conn: &ModelConnection,
        decision: i64,
        built: &Built,
        outcome: Outcome,
    ) {
        let base = json!({
            "connection": conn.name,
            "provider": match conn.kind { crate::config::ProviderKind::Openai => "openai", crate::config::ProviderKind::Anthropic => "anthropic" },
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
        let body = match outcome {
            Outcome::Text(t, u) => {
                let _ = self.store.record_generation(&self.id, with("ok", &u));
                t
            }
            Outcome::Truncated(u) | Outcome::Refused(u) | Outcome::Empty(u) => {
                let status = "not_executed";
                let mut v = with(status, &u);
                v["reason"] = json!("回答被截断、被拒绝或没有正文，不执行");
                let _ = self.store.record_generation(&self.id, v);
                let _ = self
                    .store
                    .mark_delivered(&self.id, built.upto, built.had_wake);
                let _ = self.store.set_loop_state(&self.id, self.epoch, "waiting");
                return;
            }
        };
        let _ = self
            .store
            .mark_delivered(&self.id, built.upto, built.had_wake);
        let Ok(st) = self.store.loop_state(&self.id) else {
            return;
        };
        let Some(runsc_id) = st.runsc_id.clone() else {
            return;
        };
        let prepared = self.store.prepare_dispatch(
            &self.id,
            self.epoch,
            decision,
            &runsc_id,
            &body,
            &first_line(&body),
        );
        let (_, job, _) = match prepared {
            Ok(Some(p)) => p,
            Ok(None) => {
                tracing::info!(instance = %self.id, "派发条件不成立，脚本不执行");
                return;
            }
            Err(e) => {
                tracing::warn!(instance = %self.id, "派发记录失败：{e}");
                return;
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
    }

    /// 压缩（04、15）：单独的摘要请求，失败时退回确定性截断；写一条系统记录作为
    /// 新窗口的起点。
    async fn compact(
        &self,
        inst: &Instance,
        st: &super::store_ext::LoopState,
        conn: &ModelConnection,
    ) {
        let upto = self.store.latest_timeline_seq(&self.id).unwrap_or(0);
        let Ok(rows) = self.store.window_rows(&self.id, st.window_start, upto) else {
            return;
        };
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
            return;
        };
        let (a, b) = (first.seq, last.seq);
        let req = context::summary_request(inst, &rows, conn.max_output_tokens);
        let summary = match self.client.complete(conn, &inst.model, &req).await {
            Ok(Outcome::Text(t, _)) => t,
            other => {
                if let Err(e) = other {
                    tracing::warn!(instance = %self.id, "摘要请求失败，使用确定性截断：{e}");
                }
                let open: Vec<String> = self
                    .store
                    .list_jobs(&self.id)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|j| j.state == "running")
                    .map(|j| j.job_id)
                    .collect();
                context::fallback_summary(&rows, &open)
            }
        };
        let text = format!("seq {a}–{b} 已压缩，原文: agent history --after {}", a - 1);
        if let Ok(seq) = self.store.record_system(
            &self.id,
            json!({"kind": "compacted", "text": text, "from": a, "to": b, "summary": summary}),
            false,
            false,
        ) {
            let _ = self
                .store
                .start_window(&self.id, seq - 1, None, Some(&summary));
        }
    }
}

pub fn is_loop_state(s: &str) -> bool {
    matches!(s, "waiting" | "thinking" | "executing")
}

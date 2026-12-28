//! 原生模型循环（02、04）：每个运行中的实例一个任务，在等待中、生成中、执行中
//! 之间切换。任务不持有数据库事务或全局锁等待模型。

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::broadcast;

use crate::config::ModelConnection;
use crate::store::{Instance, Notice, Store};
use crate::supervisor::{DriverError, Supervisor};
use crate::util::parse_time;

use super::Settings;
use super::context::{self, Built};
use super::provider::{ChatRequest, Client, Kind, Outcome, ProviderError, Usage};
use super::store_ext::{Dispatch, Foreground, LoopState, Native, NativeReply, ROUND_LIMIT, Route};

/// 连续这么多个脚本只打印文字、又没有新事件时，视为等待。
const TALK_LIMIT: usize = 3;
/// 一个窗口里原样重放被拒这么多次，就不再保存附件：提供方多半一直不接受。只被拒一次
/// 可能是中转换了上游账户，之后的回答仍然能重放。
const NATIVE_REJECTIONS: u32 = 2;
/// 文本模式的回答带说明文字时写给模型的提示：实测有的模型把脚本写在这里，以为已经执行（26）。
const COMMENTARY_NOTE: &str =
    "说明文字（commentary）没有执行，执行的只有最后的回答（final_answer）";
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
    /// 当前窗口里原样重放被拒的次数。
    pub native_rejected: AtomicU32,
}

enum CompactMode<'a> {
    /// 正常压缩，先沿用主请求以利用缓存。
    Continued,
    /// 主请求已经超长，只发单独的摘要请求。
    Separate,
    /// 重试仍然超长，直接从原始窗口提取必保项。
    Truncate(&'a LoopState),
}

/// 一次压缩的结果。
enum Compact {
    Done,
    /// 实例已停止、换代或改了后端。
    Stopped,
    /// 限流、断连或 5xx：什么都没写，退避后重来。
    Retry(Retry),
}

// 一次只有一个，用完就丢，不必装箱。
#[allow(clippy::large_enum_variant)]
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

/// 脚本什么也不做：只有注释、`exit 0`、`:`、`true`、`set`、`cd`。模型没事可做又没写
/// `agent wait` 时常这样回答，接着请求只会一直空转。每个脚本都用新的 Bash，单独的
/// `set` 和 `cd` 没有作用。
fn is_noop(body: &str) -> bool {
    let plain = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._- \t".contains(&b))
    };
    body.lines().map(str::trim).all(|l| {
        let l = match l.strip_prefix(": #") {
            Some(_) => ":",
            None => l,
        };
        l.is_empty()
            || l.starts_with('#')
            || matches!(l, "exit" | "exit 0" | ":" | "true")
            || (plain(l) && (l.starts_with("set ") || l.starts_with("cd ")))
    })
}

/// 脚本只打印写死的文字：只有 `echo`、`printf` 和 `cat <<'EOF'`，没有变量、管道、
/// 重定向。模型多半是想对用户说话，但输出只有它自己看得到。
fn is_talk(body: &str) -> bool {
    let mut said = false;
    let mut lines = body.lines();
    // 去掉引号内容后的一条命令。
    let mut cmd = String::new();
    let mut quote = None;
    while let Some(line) = lines.next() {
        if quote.is_none()
            && cmd.is_empty()
            && let Some(end) = line.trim().strip_prefix("cat <<")
        {
            let end = end.trim_start_matches('-').trim();
            let quoted = end.starts_with(['\'', '"']);
            let end = end.trim_matches(['\'', '"']);
            if !quoted || end.is_empty() || !end.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return false;
            }
            said = true;
            if !lines.any(|l| l.trim() == end) {
                return false;
            }
            continue;
        }
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match (quote, c) {
                (Some(q), c) if c == q => quote = None,
                (Some('"'), '$' | '`') => return false,
                (Some('\''), _) => {}
                (_, '\\') => {
                    // 行末的反斜杠把下一行接上来。
                    if chars.next().is_none() {
                        cmd.push(' ');
                    }
                }
                (Some(_), _) => {}
                (None, '\'' | '"') => {
                    quote = Some(c);
                    cmd.push('_');
                }
                (None, '#') if cmd.is_empty() || cmd.ends_with(' ') => break,
                (None, '|' | '<' | '>' | '&' | ';' | '(' | ')' | '`' | '$' | '*' | '{') => {
                    return false;
                }
                (None, c) => cmd.push(c),
            }
        }
        if quote.is_some() || line.ends_with('\\') {
            continue;
        }
        let words: Vec<&str> = cmd.split_whitespace().collect();
        match words.first() {
            Some(&("echo" | "printf")) => said = true,
            None | Some(&("set" | "cd" | ":" | "true")) => {}
            Some(&"exit") if matches!(words[1..], [] | ["0"]) => {}
            _ => return false,
        }
        cmd.clear();
    }
    said && quote.is_none()
}

fn usage_json(u: &Usage) -> serde_json::Value {
    json!({
        "input_tokens": u.input_tokens,
        "cached_tokens": u.cached_tokens,
        "output_tokens": u.output_tokens,
        "reasoning_tokens": u.reasoning_tokens,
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
        // 上一次请求用的配置。上次失败、之后配置改过或服务重启过，就再试一次（04）。
        let mut tried = None;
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
            let now = self.config_mark();
            let again = !has_wake
                && now.is_some()
                && now != tried
                && self.store.last_generation_failed(&self.id).unwrap_or(false);
            if !has_wake && !again && (!cont || st.rounds >= ROUND_LIMIT) {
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
            tried = now;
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

    /// 实例的配置修订和所选连接的设置，用来判断配置有没有改过。连接不存在时为空。
    fn config_mark(&self) -> Option<(i64, String)> {
        let inst = self.store.get_instance(&self.id).ok()?;
        let conn = self.connection(&inst)?;
        Some((inst.config_rev, format!("{conn:?}")))
    }

    /// 一次生成。返回 `Some` 表示需要退避后重试。
    async fn think(&self, rx: &mut broadcast::Receiver<Notice>) -> Option<Retry> {
        let Ok(inst) = self.store.get_instance(&self.id) else {
            return None;
        };
        let Ok(mut st) = self.store.loop_state(&self.id) else {
            return None;
        };
        if inst.backend != "native" || inst.epoch != self.epoch || st.epoch != self.epoch {
            return None;
        }
        if !self
            .store
            .set_loop_state(&self.id, self.epoch, "thinking")
            .unwrap_or(false)
            && st.state != "thinking"
        {
            return None;
        }
        let Some(conn) = self.connection(&inst) else {
            return self.fail_generation(
                &inst,
                &st,
                "config",
                &format!("模型连接 {} 不存在", inst.model_connection),
                None,
            );
        };
        let decision = st.decision;
        let ctx = conn.context_tokens.max(1000);
        let mut built = match context::build(&self.store, &inst, &st, &conn) {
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
        built
            .request
            .project_media(&self.store, &conn, &inst.model, &rejected);
        let estimated = built
            .tokens
            .saturating_add(built.request.media_tokens(&conn));
        if u128::from(estimated) * 10 >= u128::from(ctx) * 8 {
            match self
                .compact(&inst, &st, &conn, &built, CompactMode::Continued)
                .await
            {
                Compact::Done => {}
                Compact::Stopped => return None,
                Compact::Retry(r) => return Some(r),
            }
            let Ok(next) = self.store.loop_state(&self.id) else {
                return Some(Retry::BACKOFF);
            };
            st = next;
            let Ok(next) = context::build(&self.store, &inst, &st, &conn) else {
                return Some(Retry::BACKOFF);
            };
            built = next;
            built
                .request
                .project_media(&self.store, &conn, &inst.model, &rejected);
        } else if u128::from(estimated) * 10 >= u128::from(ctx) * 7 && st.compact_warn == 0 {
            let _ = self.store.set_compact_warn(&self.id, 1);
        }
        let mut before_compression = None;
        // 不能确定是不是附件的问题：去掉后成功了才记为被拒。
        let mut suspects = Vec::new();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let media = built.request.media_dispositions();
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
                    let generation = json!({
                        "status": "cancelled", "connection": conn.name,
                        "model": inst.model, "config_rev": inst.config_rev,
                    });
                    if let Err(e) = self.store.finish_generation(
                        &self.id,
                        self.epoch,
                        decision,
                        &generation,
                        built.upto,
                        built.had_wake,
                    ) {
                        tracing::warn!(instance = %self.id, "取消生成失败：{e}");
                        return Some(Retry::BACKOFF);
                    }
                    return None;
                }
                Gen::Done(Err(ProviderError::ContextTooLong(m))) => {
                    let mode = match &before_compression {
                        None => CompactMode::Separate,
                        Some(previous) => CompactMode::Truncate(previous),
                    };
                    match self.compact(&inst, &st, &conn, &built, mode).await {
                        Compact::Done => {}
                        Compact::Stopped => return None,
                        Compact::Retry(r) => return Some(r),
                    }
                    if before_compression.is_some() {
                        // 只重试一次。保留必保项并等待新的事件，不请求第三次。
                        return self.fail_generation(&inst, &st, "error", &m, Some(&built));
                    }
                    before_compression = Some(st);
                    let Ok(next) = self.store.loop_state(&self.id) else {
                        return Some(Retry::BACKOFF);
                    };
                    st = next;
                    let Ok(next) = context::build(&self.store, &inst, &st, &conn) else {
                        return Some(Retry::BACKOFF);
                    };
                    built = next;
                    built
                        .request
                        .project_media(&self.store, &conn, &inst.model, &rejected);
                    continue;
                }
                Gen::Done(Err(ProviderError::MediaRejected(why))) => {
                    // 先从没有成功带过的里去掉，每次一类；都去掉了仍被拒，再轮到带过的。
                    // 每次至少去掉一个，不会反复重试。
                    let (start, model) = (st.window_start, inst.model.as_str());
                    let Ok(known) = self
                        .store
                        .delivered_media(&self.id, start, &conn.name, model)
                    else {
                        return Some(Retry::BACKOFF);
                    };
                    let all: Vec<_> = built
                        .request
                        .included_media()
                        .map(|i| (i.seq, i.kind))
                        .collect();
                    let mut new = all.clone();
                    new.retain(|(seq, _)| !known.contains(seq));
                    let mut ids = why.pick(&new);
                    if ids.is_empty() && why.sure {
                        ids = why.pick(&all);
                    }
                    let reason = why.reason;
                    if ids.is_empty() {
                        return self.fail_generation(&inst, &st, "error", &reason, Some(&built));
                    }
                    tracing::info!(instance = %self.id, "提供方拒绝附件 {ids:?}：{reason}");
                    let row = json!({
                        "decision": decision, "attempt": attempt, "connection": conn.name,
                        "model": model, "rejected": ids, "reason": reason,
                    });
                    if !why.sure {
                        suspects.push(row);
                    } else if self.store.record_media_attempt(&self.id, row).is_err() {
                        return Some(Retry::BACKOFF);
                    }
                    rejected.extend(ids.into_iter().map(|i| (i, reason.clone())));
                    built.request.reject_media(&rejected);
                    continue;
                }
                Gen::Done(Err(e @ ProviderError::NativeRejected)) => {
                    tracing::warn!(instance = %self.id, connection = conn.name, "{e}，去掉后重试");
                    if self.store.forget_native(&self.id).is_err() {
                        return Some(Retry::BACKOFF);
                    }
                    self.native_rejected.fetch_add(1, Ordering::Relaxed);
                    // 去掉之后不会再报这个错误，不会反复重试。
                    built.request.drop_native();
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
                    return self.fail_generation(&inst, &st, "error", &e.to_string(), Some(&built));
                }
                Gen::Done(Ok(outcome)) => {
                    for row in suspects {
                        if self.store.record_media_attempt(&self.id, row).is_err() {
                            return Some(Retry::BACKOFF);
                        }
                    }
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
    ) -> Option<Retry> {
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
        match self.store.finish_generation(
            &self.id,
            self.epoch,
            st.decision,
            &generation,
            upto,
            had_wake,
        ) {
            Ok(true) => {
                let _ = self.store.set_loop_state(&self.id, self.epoch, "waiting");
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(instance = %self.id, "生成记录写入失败：{e}");
                return Some(Retry::BACKOFF);
            }
        }
        None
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
            // 压缩按估计值触发，与 usage.input_tokens 对照能看出估得准不准。
            "estimated_tokens": built.tokens,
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
        // 工具模式里说明文字和调用是分开的，模型不会弄混。
        let note = outcome
            .commentary
            .as_ref()
            .filter(|c| !built.request.bash_tool && !c.trim().is_empty())
            .map(|_| COMMENTARY_NOTE);
        // 没事可做，等同于 agent wait；连续几次只打印文字也一样。
        let talk = matches!(&outcome.kind, Kind::Script(s) if is_talk(&s.body));
        let repeated = || {
            let last = self.store.recent_scripts(&self.id, TALK_LIMIT - 1);
            last.is_ok_and(|v| v.len() == TALK_LIMIT - 1 && v.iter().all(|b| is_talk(b)))
        };
        let idle = !built.had_wake
            && match &outcome.kind {
                Kind::Script(s) => is_noop(&s.body) || (talk && repeated()),
                _ => false,
            };
        let script = match outcome.kind {
            // 刚收到新事件时照常执行：模型可能把要说的话写成了注释，下一轮能发现没有回复。
            Kind::Script(s) if !idle => s,
            Kind::Reply { text, phase } if built.request.bash_tool => {
                let reply = NativeReply {
                    epoch: self.epoch,
                    decision,
                    upto: built.upto,
                    had_wake: built.had_wake,
                    generation,
                    body: &text,
                    phase: phase.as_deref(),
                    peer_limit: self.settings.peer_limit,
                };
                if let Err(e) = self.store.finish_native_reply(&self.id, reply) {
                    tracing::warn!(instance = %self.id, "最终答复写入失败：{e}");
                    return Some(Retry::BACKOFF);
                }
                return None;
            }
            other => {
                let empty = matches!(other, Kind::Empty);
                generation["status"] = json!("not_executed");
                generation["reason"] = json!(match other {
                    Kind::Script(_) if talk => {
                        "连续几个脚本只打印文字，视为等待新事件".to_string()
                    }
                    Kind::Script(_) => "脚本里没有要执行的命令，视为等待新事件".to_string(),
                    Kind::Truncated => "回答被截断，不执行".to_string(),
                    Kind::Refused => "回答被拒绝，不执行".to_string(),
                    Kind::Empty => "没有脚本，不执行".to_string(),
                    Kind::Reply { .. } => "文本模式不自动投递".to_string(),
                    Kind::Conflict(why) => format!("协议冲突，不执行：{why}"),
                });
                match self.store.finish_generation(
                    &self.id,
                    self.epoch,
                    decision,
                    &generation,
                    built.upto,
                    built.had_wake,
                ) {
                    Ok(true) => {}
                    Ok(false) => return None,
                    Err(e) => {
                        tracing::warn!(instance = %self.id, "生成记录写入失败：{e}");
                        return Some(Retry::BACKOFF);
                    }
                }
                if let Some(text) = note {
                    let notice = json!({"kind": "notice", "text": text});
                    let _ = self.store.record_system(&self.id, notice, false, false);
                }
                if idle || empty {
                    self.remind(true, empty);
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
        let replayable = self.native_rejected.load(Ordering::Relaxed) < NATIVE_REJECTIONS;
        let native = script.native.filter(|_| replayable).map(|output| Native {
            route: Route::new(conn, &inst.model),
            tokens: outcome
                .usage
                .output_tokens
                .filter(|n| *n > 0)
                .unwrap_or_else(|| context::estimate(output.to_string().len())),
            output,
        });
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
                note,
                native: native.as_ref(),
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
        // 提醒与脚本的输出一起交给下一轮。
        if talk {
            self.remind(false, false);
        }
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

    /// 最近一条来信还没有回复时写一条提醒，同一条来信只提醒一次。`unexecuted`：刚才的
    /// 回答没有可执行的内容。
    fn remind(&self, wake: bool, unexecuted: bool) {
        if let Ok(Some(text)) = self.store.remind_unanswered(&self.id, unexecuted) {
            let notice = json!({"kind": "notice", "text": text, "reply_reminder": true});
            let _ = self.store.record_system(&self.id, notice, wake, true);
        }
    }

    /// 等一次摘要请求；实例中途停止、换代或改了后端时返回 `None`。来信不打断它，
    /// 留给新窗口。
    async fn summarize(
        &self,
        conn: &ModelConnection,
        model: &str,
        req: &ChatRequest,
    ) -> Option<Result<Outcome, ProviderError>> {
        // Subscribe before checking state to close the race between the check and waiting.
        let mut rx = self.store.subscribe();
        if !self.compactable() {
            return None;
        }
        let completion = self.client.complete(conn, model, req);
        tokio::pin!(completion);
        let result = loop {
            tokio::select! {
                r = &mut completion => break r,
                _ = self.next_notice(&mut rx, Duration::from_secs(5)) => {
                    if !self.compactable() {
                        return None;
                    }
                }
            }
        };
        self.compactable().then_some(result)
    }

    fn compactable(&self) -> bool {
        self.current()
            && self
                .store
                .get_instance(&self.id)
                .is_ok_and(|i| i.backend == "native")
    }

    /// 压缩（04、15）：让模型写摘要，写一条系统记录作为新窗口的起点。`built` 是刚构造
    /// 好的主请求，`Continued` 时先沿用它要摘要（能命中提示词缓存），没有得到摘要再发
    /// 单独的摘要请求，仍不行就用确定性截断。压缩范围就是 `built` 包含的记录，之后新到
    /// 的（来信、作业结束等）不在摘要里，留在新窗口中交给模型。
    async fn compact(
        &self,
        inst: &Instance,
        st: &super::store_ext::LoopState,
        conn: &ModelConnection,
        built: &Built,
        mode: CompactMode<'_>,
    ) -> Compact {
        if !self.compactable() {
            return Compact::Stopped;
        }
        let source = match mode {
            CompactMode::Truncate(original) => original,
            _ => st,
        };
        let Ok(rows) = self
            .store
            .window_rows(&self.id, source.window_start, built.upto)
        else {
            return Compact::Retry(Retry::BACKOFF);
        };
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
            return Compact::Done;
        };
        let (a, b) = (first.seq, last.seq);
        let Ok(open) = self.store.open_job_cursors(&self.id, self.epoch) else {
            return Compact::Retry(Retry::BACKOFF);
        };
        let Ok(earlier) = self.store.earlier_letters(&self.id, source.window_start) else {
            return Compact::Retry(Retry::BACKOFF);
        };
        let letters = context::unanswered(&earlier, &rows);
        let previous = source.window_summary.as_deref();
        let mut requests = Vec::new();
        if matches!(mode, CompactMode::Continued) {
            let req = context::continued_summary_request(&built.request, &letters, &open);
            requests.push(("continued", req));
        }
        // 提供方已经说过超长：按最坏情况每个 token 一个字节，留出回答的位置。
        if !matches!(mode, CompactMode::Truncate(_)) {
            let budget = matches!(mode, CompactMode::Separate).then(|| {
                let ctx = conn.context_tokens.max(1000);
                let bytes = (ctx.saturating_sub(conn.max_output_tokens)).max(ctx / 4);
                usize::try_from(u128::from(bytes) * 9 / 10).unwrap_or(usize::MAX)
            });
            let max = conn.max_output_tokens;
            let req = context::summary_request(inst, previous, &rows, &letters, &open, max, budget);
            requests.push(("separate", req));
        }
        let mut attempts = Vec::new();
        let mut summary = None;
        for (method, req) in requests {
            let Some(result) = self.summarize(conn, &inst.model, &req).await else {
                return Compact::Stopped;
            };
            match result {
                Ok(o) => {
                    let mut attempt = json!({"method": method, "usage": usage_json(&o.usage)});
                    let kind = format!("{:?}", std::mem::discriminant(&o.kind));
                    let answer = o.into_plain_text();
                    summary = match &answer {
                        Some(t) if method == "continued" => context::continued_summary(t),
                        _ => answer.clone(),
                    };
                    if summary.is_none() {
                        attempt["error"] = json!(match &answer {
                            Some(t) => format!("回答不是摘要：{}", first_line(t)),
                            None => format!("没有得到文本回答：{kind}"),
                        });
                    }
                    attempts.push(attempt);
                    if summary.is_some() {
                        break;
                    }
                }
                // 提供方暂时不可用时主请求也发不出去，不必为此丢掉上下文。
                Err(ProviderError::Retryable {
                    message,
                    retry_after,
                }) => {
                    tracing::warn!(instance = %self.id, "摘要请求失败，稍后重试：{message}");
                    return Compact::Retry(Retry { after: retry_after });
                }
                Err(e) => {
                    tracing::warn!(instance = %self.id, method, "摘要请求失败：{e}");
                    attempts.push(json!({"method": method, "error": e.to_string()}));
                }
            }
        }
        let truncated = summary.is_none();
        let summary = match summary {
            Some(mut s) => {
                if !open.is_empty() {
                    s.push_str(&format!("\n未结束的作业：{}\n", open.join(" ")));
                }
                s + &context::open_letters(&letters, conn.context_tokens)
            }
            None => context::fallback_summary(previous, &rows, &letters, &open),
        };
        let text = format!("seq {a}–{b} 已压缩，原文: agent history --after {}", a - 1);
        // 压缩记录与新窗口起点在一个事务里写入，并且只在实例仍是本代、窗口起点没变时
        // 写入：摘要请求期间实例可能已停机、换代或改了后端。新窗口从 b 之后开始，摘要
        // 请求期间写入的记录（序号在 b 与压缩记录之间）仍在窗口里。
        match self.store.record_compaction(
            &self.id,
            self.epoch,
            st.window_start,
            json!({"kind": "compacted", "text": text, "from": a, "to": b, "summary": summary,
                   "attempts": attempts, "truncated": truncated,
                   "open_letters": context::seqs(&letters)}),
            b,
            &summary,
        ) {
            Ok(true) => self.native_rejected.store(0, Ordering::Relaxed),
            Ok(false) => return Compact::Stopped,
            Err(e) => {
                tracing::warn!(instance = %self.id, "写入压缩结果失败：{e}");
                return Compact::Retry(Retry::BACKOFF);
            }
        }
        if self.compactable() {
            Compact::Done
        } else {
            Compact::Stopped
        }
    }
}

pub fn is_loop_state(s: &str) -> bool {
    matches!(s, "waiting" | "thinking" | "executing")
}

#[cfg(test)]
mod tests;

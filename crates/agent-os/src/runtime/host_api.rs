//! 实例内 CLI 经 bridge 发来的请求（02、14）。`job list`、`job read`、
//! `job cancel` 与本机暂存部分由 daemon 自己处理；这里处理需要宿主数据的命令。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::json;

use crate::lifecycle::Lifecycle;
use crate::manage::Control;
use crate::media::{Accept, Kind, Meta};
use crate::protocol::{fit, json_len};
use crate::render::render;
use crate::store::{ResetGate, Store, StoreError};
use crate::supervisor::{CallReply, HostApi};
use crate::util::{fmt_time, random_id};

use super::backend_cli::Subs;
use super::{admin_cli, schedule};

/// `agent inbox` 的条数与 `agent history` 每次的上限。
pub const INBOX_LIMIT: i64 = 20;
pub const HISTORY_LIMIT: i64 = 200;
/// `agent job read` 每次从宿主取回的块数上限。
const READ_BLOCKS: i64 = 1024;
/// `agent notify` 一条正文的上限，和最多多少条没交给模型（自定）：后台程序写错循环时不会
/// 一直花用量。
const NOTIFY_MAX: usize = 4 * 1024;
const NOTIFY_PENDING: i64 = 20;

/// 全部实例在途的附件上传合计最多多少字节（自定）。
const UPLOADS_MAX: usize = 64 * 1024 * 1024;

struct Upload {
    epoch: i64,
    token: String,
    path: String,
    total: usize,
    meta: Meta,
    accept: Accept,
    data: Vec<u8>,
    touched: Instant,
}

pub struct Api {
    uploads: Mutex<HashMap<String, Upload>>,
    store: Arc<Store>,
    life: OnceLock<Weak<Lifecycle>>,
    control: OnceLock<Weak<Control>>,
    /// `agent backend`（13）。没有 `[codex]` 时为空。
    backends: OnceLock<Weak<Subs>>,
    /// 回放的虚拟时间（A20）。正式运行时为空，用真实时间。
    clock: Mutex<Option<chrono::DateTime<chrono::Utc>>>,
}

impl Api {
    pub fn new(store: Arc<Store>) -> Arc<Self> {
        Arc::new(Self {
            uploads: Mutex::new(HashMap::new()),
            store,
            life: OnceLock::new(),
            control: OnceLock::new(),
            backends: OnceLock::new(),
            clock: Mutex::new(None),
        })
    }

    /// 把计算提醒用的时间固定在 `at`，只给确定性回放用。
    pub fn set_clock(&self, at: chrono::DateTime<chrono::Utc>) {
        *self.clock.lock().unwrap_or_else(|e| e.into_inner()) = Some(at);
    }

    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        let at = *self.clock.lock().unwrap_or_else(|e| e.into_inner());
        at.unwrap_or_else(chrono::Utc::now)
    }

    pub fn set_lifecycle(&self, life: &Arc<Lifecycle>) {
        let _ = self.life.set(Arc::downgrade(life));
    }

    /// 管理命令与实例间消息（17）经 `Control` 处理。
    pub fn set_control(&self, ctl: &Arc<Control>) {
        let _ = self.control.set(Arc::downgrade(ctl));
    }

    /// L2 子会话命令（13）经 `Subs` 处理。
    pub fn set_backends(&self, subs: &Arc<Subs>) {
        let _ = self.backends.set(Arc::downgrade(subs));
    }

    fn control(&self) -> Option<Arc<Control>> {
        self.control.get().and_then(Weak::upgrade)
    }

    fn outbound(&self, instance: &str, kind: &str, to: &str, body: &[u8]) -> CallReply {
        let body = String::from_utf8_lossy(body);
        if body.trim().is_empty() {
            return CallReply::err(2, "agent: 正文为空（从 stdin 读取）\n");
        }
        match self.store.record_outbound(instance, kind, to, &body) {
            Ok((out_id, _)) => {
                let status = self
                    .store
                    .outbound_status(instance, &out_id)
                    .unwrap_or_else(|_| "unknown".into());
                CallReply::ok(format!("{status} {out_id}\n"))
            }
            Err(StoreError::NotFound) | Err(StoreError::Invalid(_)) => {
                CallReply::err(1, format!("agent: 没有来信 {to}\n"))
            }
            Err(e) => CallReply::err(1, format!("agent: {e}\n")),
        }
    }

    fn inbox(&self, instance: &str) -> CallReply {
        match self.store.recent_messages(instance, INBOX_LIMIT) {
            Ok(rows) if rows.is_empty() => CallReply::ok("没有来信\n"),
            Ok(rows) => {
                let mut out = String::new();
                for r in rows {
                    out.push_str(&format!("[seq {}]\n", r.seq));
                    out.push_str(&render(&r));
                }
                CallReply::ok(out)
            }
            Err(e) => CallReply::err(1, format!("agent: {e}\n")),
        }
    }

    fn history(&self, instance: &str, after: i64) -> CallReply {
        let rows = match self
            .store
            .timeline_page(instance, None, Some(after), HISTORY_LIMIT)
        {
            Ok(r) => r,
            Err(e) => return CallReply::err(1, format!("agent: {e}\n")),
        };
        let full = rows.len() as i64 >= HISTORY_LIMIT;
        let rows = rows.iter().map(|r| (r.seq, render(r))).collect();
        let (rows, cut) = fit(rows, |(_, text): &(i64, String)| text.len() + 32);
        let mut out = String::new();
        for (seq, text) in rows.iter().filter(|(_, text)| !text.is_empty()) {
            out.push_str(&format!("[seq {seq}]\n{text}"));
        }
        if full || cut {
            out.push_str(&format!(
                "[已显示 {} 条，继续: agent history --after {}]\n",
                rows.len(),
                rows.last().map_or(after, |r| r.0)
            ));
        }
        CallReply::ok(out)
    }

    /// 实例里的后台程序叫醒模型。正文按程序输出显示，不当作来信。
    fn notify(&self, instance: &str, stdin: &[u8]) -> CallReply {
        let text = String::from_utf8_lossy(stdin);
        let text = text.trim();
        if text.is_empty() || text.len() > NOTIFY_MAX {
            return CallReply::err(
                2,
                format!("agent: 正文不能为空，最多 {} KiB\n", NOTIFY_MAX / 1024),
            );
        }
        match self.store.pending_notifies(instance) {
            Ok(n) if n >= NOTIFY_PENDING => CallReply::err(
                1,
                format!("agent: 还有 {n} 条没有处理，这一条没有发出。请先合并或过滤再发\n"),
            ),
            Ok(_) => {
                let p = json!({"kind": "notify", "text": text});
                match self.store.record_system(instance, p, true, true) {
                    Ok(_) => CallReply::ok(""),
                    Err(e) => CallReply::err(1, format!("agent: {e}\n")),
                }
            }
            Err(e) => CallReply::err(1, format!("agent: {e}\n")),
        }
    }

    fn schedule(&self, instance: &str, args: &[&str]) -> CallReply {
        match args {
            ["list"] => match self.store.list_schedules(Some(instance)) {
                Ok(rows) if rows.is_empty() => CallReply::ok("没有提醒\n"),
                Ok(rows) => {
                    let mut out = String::new();
                    for s in rows {
                        let when = match s.kind.as_str() {
                            "at" => format!("at {}", s.spec),
                            _ => {
                                format!("cron \"{}\" {}", s.spec, s.tz.as_deref().unwrap_or("UTC"))
                            }
                        };
                        out.push_str(&format!(
                            "{}\t{when}\tnext {}\t{}\n",
                            s.id, s.next_at, s.message
                        ));
                    }
                    CallReply::ok(out)
                }
                Err(e) => CallReply::err(1, format!("agent: {e}\n")),
            },
            ["remove", id] => match self.store.remove_schedule(instance, id) {
                Ok(true) => CallReply::ok(format!("已删除 {id}\n")),
                Ok(false) => CallReply::err(1, format!("agent: 没有提醒 {id}\n")),
                Err(e) => CallReply::err(1, format!("agent: {e}\n")),
            },
            ["add", rest @ ..] => {
                let mut at = None;
                let mut cron = None;
                let mut tz = None;
                let mut message = None;
                let mut it = rest.iter();
                while let Some(k) = it.next() {
                    let v = it.next().copied();
                    match (*k, v) {
                        ("--at", Some(v)) => at = Some(v),
                        ("--cron", Some(v)) => cron = Some(v),
                        ("--tz", Some(v)) => tz = Some(v),
                        ("--message", Some(v)) => message = Some(v),
                        _ => return CallReply::err(2, "agent: 用法见 agent help\n"),
                    }
                }
                let Some(message) = message.filter(|m| !m.trim().is_empty()) else {
                    return CallReply::err(2, "agent: 需要 --message\n");
                };
                let res = match (at, cron) {
                    (Some(at), None) => {
                        schedule::parse_at(at).map(|t| ("at", at.to_string(), None, t))
                    }
                    (None, Some(c)) => {
                        let tz = tz.unwrap_or("UTC");
                        schedule::parse_cron(c)
                            .and_then(|_| schedule::parse_tz(tz))
                            .and_then(|_| {
                                schedule::next_cron(c, tz, self.now())
                                    .ok_or_else(|| "cron 表达式没有下一次时刻".to_string())
                            })
                            .map(|t| ("cron", c.to_string(), Some(tz.to_string()), t))
                    }
                    _ => Err("需要 --at 或 --cron 其中之一".into()),
                };
                match res {
                    Err(e) => CallReply::err(2, format!("agent: {e}\n")),
                    Ok((kind, spec, tz, next)) => match self.store.add_schedule(
                        instance,
                        kind,
                        &spec,
                        tz.as_deref(),
                        message,
                        &fmt_time(next),
                    ) {
                        Ok(id) => CallReply::ok(format!("{id} next {}\n", fmt_time(next))),
                        Err(e) => CallReply::err(1, format!("agent: {e}\n")),
                    },
                }
            }
            _ => CallReply::err(2, "agent: 用法见 agent help\n"),
        }
    }

    fn job_read(&self, instance: &str, id: &str, after: i64) -> CallReply {
        let job = match self.store.get_job(instance, id) {
            Ok(j) => j,
            Err(StoreError::NotFound) => {
                return CallReply::err(1, format!("agent: 没有作业 {id}\n"));
            }
            Err(e) => return CallReply::err(1, format!("agent: {e}\n")),
        };
        match self.store.job_output(instance, id, after, READ_BLOCKS) {
            Ok((blocks, gaps)) => {
                let full = blocks.len() as i64 >= READ_BLOCKS;
                let (blocks, cut) = fit(blocks, |b| json_len(&b.data) + 32);
                // 后面还有时，缺失区间也只给到这里，其余的由下一次查询给出。
                let more = full || cut;
                let end = match blocks.last() {
                    Some(b) if more => b.block,
                    _ => i64::MAX,
                };
                let state = match (job.state.as_str(), job.exit_code, &job.signal) {
                    ("running", ..) => "running".to_string(),
                    (_, Some(c), _) => format!("done, exit {c}"),
                    (_, None, Some(s)) => format!("done, killed by {s}"),
                    (s, ..) => s.to_string(),
                };
                let blocks: Vec<_> = blocks
                    .into_iter()
                    .map(|b| json!([b.block, b.stream, b.data]))
                    .collect();
                let gaps: Vec<_> = gaps
                    .into_iter()
                    .filter(|g| g.1 > after && g.0 <= end)
                    .map(|g| json!([g.0, g.1]))
                    .collect();
                CallReply {
                    code: 0,
                    meta: Some(Box::new(
                        json!({"blocks": blocks, "gaps": gaps, "state": state, "more": more}),
                    )),
                    ..Default::default()
                }
            }
            Err(e) => CallReply::err(1, format!("agent: {e}\n")),
        }
    }

    fn attach(&self, instance: &str, epoch: i64, args: &[&str], bytes: &[u8]) -> CallReply {
        let Ok(inst) = self.store.get_instance(instance) else {
            return CallReply::err(1, "agent: 找不到本实例\n");
        };
        if inst.backend != "native" {
            return CallReply::err(3, "agent: 当前后端用自己的工具读取文件\n");
        }
        if inst.archived || inst.epoch != epoch {
            return CallReply::err(76, "agent: 实例代次已改变\n");
        }
        let conn = self.control().and_then(|ctl| {
            let cfg = ctl.config();
            let mut all = cfg.model_connections.iter();
            all.find(|c| c.name == inst.model_connection).cloned()
        });
        let accepts = conn
            .as_ref()
            .map(|c| c.accepted_media(&inst.model))
            .unwrap_or_default();
        let budget = conn.map_or(0, |c| c.attachment_budget());
        let reject = |msg: &str| CallReply::err(1, format!("agent: {msg}\n"));
        if accepts.is_empty() {
            return reject("当前模型不接受附件");
        }
        let accept = |kind: Kind| {
            let a = accepts.get(kind.name()).cloned();
            a.ok_or_else(|| reject(&format!("当前模型不接受 {}", kind.name())))
        };
        match args {
            ["limits"] => return CallReply::ok(json!(accepts).to_string()),
            // 旧版 CLI 只会附带图片。
            ["check"] => {
                return match accept(Kind::Image) {
                    Ok(_) => CallReply::ok(""),
                    Err(e) => e,
                };
            }
            _ => {}
        }
        if let ["id", input] = args {
            let Some(seq) = input
                .strip_prefix('a')
                .and_then(|id| id.parse::<i64>().ok())
                .filter(|n| *n > 0)
            else {
                return reject("需要附件编号 a<N>");
            };
            let Ok(rows) = self.store.timeline_page(instance, None, Some(seq - 1), 1) else {
                return reject("无法读取附件记录");
            };
            let Some(row) = rows
                .into_iter()
                .next()
                .filter(|r| r.seq == seq && r.kind == "attachment")
            else {
                return reject("本实例没有该附件");
            };
            let of = |k: &str| row.payload[k].as_str().unwrap_or_default().to_owned();
            let digest = of("digest");
            let Some(kind) = Kind::of_mime(&of("mime")) else {
                return reject("附件记录无效");
            };
            if let Err(e) = accept(kind) {
                return e;
            }
            return match self
                .store
                .record_media(instance, epoch, &digest, None, row.payload)
            {
                Ok(r) => CallReply::ok(render(&r)),
                Err(e) => reject(&e.to_string()),
            };
        }
        let mut uploads = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
        uploads.retain(|_, u| u.touched.elapsed() < Duration::from_secs(30));
        match args {
            ["begin", token, path, total, rest @ ..] => {
                let meta = match rest {
                    // 旧版 CLI 只会附带图片。
                    [] => Some(Meta {
                        kind: Kind::Image,
                        seconds: None,
                        original: None,
                    }),
                    [m] => serde_json::from_str::<Meta>(m).ok(),
                    _ => None,
                };
                let Some(meta) = meta else {
                    return reject("上传参数无效");
                };
                let accept = match accept(meta.kind) {
                    Ok(a) => a,
                    Err(e) => return e,
                };
                let Some(total) = total
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=accept.max_bytes).contains(n))
                else {
                    return reject("附件大小不在允许范围");
                };
                // 单独一个附件就超过请求上限的，永远不会被发送。
                if total.div_ceil(3) * 4 >= budget {
                    return reject(&format!(
                        "编码后超过每次请求 {} 的上限",
                        crate::im::attach::fmt_size(budget as i64)
                    ));
                }
                if !bytes.is_empty()
                    || token.len() > 64
                    || path.len() > 4096
                    || path.chars().any(char::is_control)
                {
                    return reject("上传参数无效");
                }
                let others: usize = uploads.values().map(|u| u.total).sum();
                if uploads.get(instance).is_some_and(|u| u.epoch == epoch)
                    || others + total > UPLOADS_MAX
                {
                    return reject("正在上传其他附件，请稍后再试");
                }
                uploads.insert(
                    instance.into(),
                    Upload {
                        epoch,
                        token: (*token).into(),
                        path: (*path).into(),
                        total,
                        meta,
                        accept,
                        data: Vec::new(),
                        touched: Instant::now(),
                    },
                );
                CallReply::ok("")
            }
            ["part", token, offset] => {
                let Some(u) = uploads
                    .get_mut(instance)
                    .filter(|u| u.epoch == epoch && &u.token == token)
                else {
                    return reject("没有正在进行的上传");
                };
                if offset.parse::<usize>().ok() != Some(u.data.len())
                    || bytes.is_empty()
                    || bytes.len() > crate::media::CHUNK
                    || u.data.len() + bytes.len() > u.total
                {
                    return reject("上传分块偏移或大小无效");
                }
                u.data.extend_from_slice(bytes);
                u.touched = Instant::now();
                CallReply::ok("")
            }
            ["finish", token] => {
                if !bytes.is_empty()
                    || !uploads
                        .get(instance)
                        .is_some_and(|u| u.epoch == epoch && &u.token == token)
                {
                    return reject("没有正在进行的上传");
                }
                let u = uploads.remove(instance).expect("under uploads lock");
                drop(uploads);
                if u.data.len() != u.total {
                    return reject("上传内容不完整");
                }
                let mut payload = match crate::media::validate(&u.meta, &u.data, &u.accept) {
                    Ok(v) => v,
                    Err(e) => return reject(&e.to_string()),
                };
                let digest = crate::util::sha256_hex(&u.data);
                payload["digest"] = json!(digest);
                payload["path"] = json!(u.path);
                match self
                    .store
                    .record_media(instance, epoch, &digest, Some(&u.data), payload)
                {
                    Ok(r) => CallReply::ok(render(&r)),
                    Err(e) => reject(&e.to_string()),
                }
            }
            _ => CallReply::err(2, "用法：agent attach PATH... | agent attach --id a<N>\n"),
        }
    }

    fn reset(&self, instance: &str) -> CallReply {
        let Some(life) = self.life.get().and_then(Weak::upgrade) else {
            return CallReply::err(75, "agent: 宿主暂时不可用\n");
        };
        match self.store.reset_gate(instance, self.now()) {
            Ok(ResetGate::Open) => {}
            Ok(ResetGate::Wait(secs)) => {
                return CallReply::err(
                    1,
                    format!(
                        "agent: 刚重置过，{} 分钟后才能再次重置。先找出重置没有解决的原因\n",
                        (secs + 59) / 60
                    ),
                );
            }
            Ok(ResetGate::Paused(last)) => {
                let why = "30 分钟内重置了 5 次，已暂停 agent reset";
                match self.store.note_reset_paused(instance, &last, why) {
                    Ok(true) => {
                        let name = self.store.get_instance(instance).map(|i| i.name);
                        self.store.manager_notice(
                            Some(instance),
                            &format!(
                                "instance {} {instance} reset 5 times in 30 minutes: agent reset paused until an admin restarts or resets it",
                                name.unwrap_or_default()
                            ),
                            true,
                        );
                    }
                    Ok(false) => {}
                    Err(e) => tracing::warn!(instance = %instance, "记录重置暂停失败：{e}"),
                }
                return CallReply::err(
                    1,
                    format!("agent: {why}。告诉用户，由管理员在管理页重启或重建后恢复\n"),
                );
            }
            Err(e) => return CallReply::err(1, format!("agent: {e}\n")),
        }
        match life.submit(
            instance,
            "reset",
            &format!("agent:{instance}"),
            &random_id("agent-reset"),
            json!({"reason": "agent_reset"}),
        ) {
            Ok(_) => CallReply::ok("已请求重置，本机程序即将结束\n"),
            Err(_) => CallReply::err(1, "agent: 实例正在执行另一个操作，稍后再试\n"),
        }
    }
}

#[async_trait]
impl HostApi for Api {
    async fn call(
        &self,
        instance: &str,
        epoch: i64,
        job: Option<String>,
        args: Vec<String>,
        stdin: Vec<u8>,
    ) -> CallReply {
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        match a.as_slice() {
            [kind @ ("reply" | "progress" | "ask"), "--to", to] => match self.control() {
                Some(ctl) => admin_cli::outbound(&ctl, instance, kind, &a[1..], &stdin),
                None => self.outbound(instance, kind, to, &stdin),
            },
            [kind @ ("reply" | "progress" | "ask"), rest @ ..] => match self.control() {
                Some(ctl) => admin_cli::outbound(&ctl, instance, kind, rest, &stdin),
                None => CallReply::err(75, "agent: 宿主暂时不可用\n"),
            },
            [] | ["help"] => match self.control() {
                Some(ctl) => admin_cli::help(&ctl, instance),
                None => CallReply::ok(crate::guest::cli::HELP),
            },
            ["admin", rest @ ..] => match self.control() {
                Some(ctl) => admin_cli::admin(&ctl, instance, epoch, rest, &stdin).await,
                None => CallReply::err(75, "agent: 宿主暂时不可用\n"),
            },
            ["send", rest @ ..] => match self.control() {
                Some(ctl) => admin_cli::send(&ctl, instance, rest, &stdin),
                None => CallReply::err(75, "agent: 宿主暂时不可用\n"),
            },
            ["peers", rest @ ..] => match self.control() {
                Some(ctl) => admin_cli::peers(&ctl, instance, rest),
                None => CallReply::err(75, "agent: 宿主暂时不可用\n"),
            },
            ["port", rest @ ..] => match self.control() {
                Some(ctl) => admin_cli::port(&ctl, instance, epoch, rest).await,
                None => CallReply::err(75, "agent: 宿主暂时不可用\n"),
            },
            ["call", "dial", port, token, idle] => {
                let (Ok(port), Ok(idle)) = (port.parse(), idle.parse()) else {
                    return CallReply::err(2, "agent: 用法见 agent call --help\n");
                };
                if !crate::admin::live::IDLE.contains(&idle) {
                    return CallReply::err(2, "agent: --idle 是 5 到 300 秒\n");
                }
                let Some(ctl) = self.control() else {
                    return CallReply::err(75, "agent: 宿主暂时不可用\n");
                };
                let idle = Duration::from_secs(idle);
                match crate::admin::live::dial(&ctl, instance, epoch, port, token, idle).await {
                    Ok(()) => CallReply::ok(""),
                    Err(e) => admin_cli::error_reply(&e),
                }
            }
            ["wait"] => match job {
                Some(_) if let Ok(Some(text)) = self.store.remind_unanswered(instance, false) => {
                    CallReply::err(1, format!("agent: {text}\n"))
                }
                Some(j) => match self.store.set_wait(instance, &j) {
                    Ok(true) => CallReply::ok(""),
                    Ok(false) => CallReply::err(
                        1,
                        "agent: agent wait 只对模型派发的脚本有效（后台作业里调用没有作用）\n",
                    ),
                    Err(e) => CallReply::err(1, format!("agent: {e}\n")),
                },
                // Codex 的命令不是派发的脚本：结束回合就是等待，不算出错。
                None if self
                    .store
                    .get_instance(instance)
                    .is_ok_and(|i| i.backend == "codex") =>
                {
                    CallReply::ok(
                        "结束这一回合就是在等：来信、提醒和 agent notify 会开始新的回合，不用循环查看。\n",
                    )
                }
                None => CallReply::err(1, "agent: agent wait 只能在模型派发的脚本里使用\n"),
            },
            ["notify"] => self.notify(instance, &stdin),
            ["backend", rest @ ..] => match self.backends.get().and_then(Weak::upgrade) {
                Some(subs) => subs.command(instance, rest, &stdin).await,
                None if rest == ["list"] => CallReply::ok(""),
                None => CallReply::err(1, "agent: 宿主没有配置 Codex 后端\n"),
            },
            ["attach", rest @ ..] => self.attach(instance, epoch, rest, &stdin),
            ["inbox"] => self.inbox(instance),
            ["history"] => self.history(instance, 0),
            ["history", "--after", n] => match n.parse() {
                Ok(n) => self.history(instance, n),
                Err(_) => CallReply::err(2, "agent: --after 需要序号\n"),
            },
            ["schedule", rest @ ..] => self.schedule(instance, rest),
            ["job", "read", id, "--after", n] => match n.parse() {
                Ok(n) => self.job_read(instance, id, n),
                Err(_) => CallReply::err(2, "agent: --after 需要块序号\n"),
            },
            ["reset"] => self.reset(instance),
            _ => CallReply::err(
                2,
                format!("agent: 未知命令 {}；见 agent help\n", args.join(" ")),
            ),
        }
    }
}

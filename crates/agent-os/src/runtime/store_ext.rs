//! Runtime 对宿主记录的读写：派发条件、作业事件、观察、转后台、窗口与提醒。
//! 每个写入在一个短事务里完成，提交后广播通知。

use std::collections::HashMap;

use crate::db::{self, Conn, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{ModelConnection, ProviderKind};
use crate::store::{Notice, Observation, Result, Store, StoreError, insert_timeline};
use crate::util::{now, random_id};

mod boot;
mod context;
mod dispatch;
mod jobs;
mod replies;
mod schedules;
mod timeline;

pub(super) use replies::{AutoReply, NativeReply};

/// 观察里每条流保留的字节数：超过 16 KiB 时保留首尾各 8 KiB。
pub const OBS_KEEP: usize = 8 * 1024;
/// 连续若干轮没有等待、也没有新事件时追加提示（04）。
pub const ROUND_HINT: i64 = 50;
/// 达到上限后不再发起请求，进入等待（04）。
pub const ROUND_LIMIT: i64 = 200;

#[derive(Debug, Clone)]
pub struct LoopState {
    pub epoch: i64,
    pub decision: i64,
    pub state: String,
    pub enabled: bool,
    pub runtime_id: Option<String>,
    pub delivered_seq: i64,
    pub window_start: i64,
    pub window_snapshot: Option<i64>,
    pub window_summary: Option<String>,
    pub rounds: i64,
    pub compact_warn: i64,
}

#[derive(Debug, Clone)]
pub struct Foreground {
    /// 脚本记录在会话中的序号。
    pub seq: i64,
    pub script_id: String,
    pub job_id: String,
    pub at: String,
}

#[derive(Debug, Clone)]
pub struct ScriptResult {
    pub phase: String,
    pub wait: bool,
    pub exit: Option<i32>,
    pub signal: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ScheduleRow {
    pub id: String,
    pub instance_id: String,
    pub kind: String,
    pub spec: String,
    pub tz: Option<String>,
    pub message: String,
    pub next_at: String,
}

/// 一次生成要派发的脚本，见 [`Store::prepare_dispatch`]。
pub struct Dispatch<'a> {
    pub epoch: i64,
    pub decision: i64,
    pub runtime_id: &'a str,
    pub body: &'a str,
    /// 作业列表里显示的命令（脚本第一行）。
    pub command: &'a str,
    /// 生成记录的内容，与脚本在同一事务写入。
    pub generation: &'a Value,
    /// 本次请求包含的最后一条记录，提交后成为交付位置。
    pub upto: i64,
    pub had_wake: bool,
    /// 单一 `bash` 工具的调用 ID（01）：后续请求按工具调用重放。
    pub tool_call: Option<&'a str>,
    /// Responses 消息阶段（01）：后续请求重放时带上同样的阶段。
    pub message_phase: Option<&'a str>,
    /// 紧跟在脚本后面的一条说明，不唤醒模型。
    pub note: Option<&'a str>,
    /// 写出这条脚本的那次回答的原样输出。
    pub native: Option<&'a Native>,
}

/// 一次回答的原样输出，作为脚本的附件保存。时间线只记中性内容，换任何型号都能用；
/// 附件只给产生它的路由重放，其他情况一律忽略，不在型号之间互相转换。它只对提供方
/// 有用，所以不进时间线：时间线会发给管理页和实例。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Native {
    pub route: Route,
    /// 重放时占多少输入 token。
    pub tokens: u64,
    pub output: Value,
}

/// 决定附件能不能用的全部条件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Route {
    pub kind: ProviderKind,
    pub connection: String,
    pub model: String,
    /// 工具模式的输出是工具调用，文本模式的是正文，两边不能混用。
    pub bash_tool: bool,
}

impl Route {
    pub fn new(conn: &ModelConnection, model: &str) -> Self {
        Self {
            kind: conn.kind,
            connection: conn.name.clone(),
            model: model.to_string(),
            bash_tool: conn.bash_tool(model),
        }
    }
}

/// 观察的附注：顶层退出后仍有进程持有输出（01）。
pub const LATE_NOTE: &str = "顶层 Bash 已退出，仍有后台进程持有输出，之后的输出不保存";

/// 本代尚未结算的作业。`script` 为能补发时的决策代号与脚本原文。
#[derive(Debug, Clone, PartialEq)]
pub struct Unsettled {
    pub job: String,
    pub script: Option<(i64, Vec<u8>)>,
}

#[derive(Debug, Clone)]
pub struct Prepared {
    pub script_id: String,
    pub job_id: String,
    pub seq: i64,
}

fn truncate_stream(s: &str) -> (String, bool) {
    if s.len() <= 2 * OBS_KEEP {
        return (s.to_string(), false);
    }
    let mut head = OBS_KEEP;
    while !s.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = s.len() - OBS_KEEP;
    while !s.is_char_boundary(tail) {
        tail += 1;
    }
    (format!("{}\n…\n{}", &s[..head], &s[tail..]), true)
}

impl Store {
    fn item(&self, instance: &str, seq: i64) {
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
    }
}

/// 只需观察的首尾，各多存四个字节，保证截取位置附近的 UTF-8 字符始终完整。
/// 同一字符可能横跨两块，留到读取完毕后统一解码。
#[derive(Default)]
struct Excerpt {
    bytes: Vec<u8>,
    total: u64,
}

impl Excerpt {
    fn append(&mut self, data: &[u8]) {
        const KEEP: usize = OBS_KEEP + 4;
        self.total += data.len() as u64;
        self.bytes.extend_from_slice(data);
        if self.bytes.len() > 2 * KEEP {
            self.bytes.drain(KEEP..self.bytes.len() - KEEP);
        }
    }

    fn finish(&self) -> (String, bool) {
        truncate_stream(&String::from_utf8_lossy(&self.bytes))
    }
}

/// 以序号不大于 `cursor` 的已提交输出构造观察。
#[allow(clippy::too_many_arguments)]
fn observation(
    tx: &Conn,
    id: &str,
    job: &str,
    script_id: &str,
    cursor: i64,
    exit: Option<i32>,
    signal: Option<&str>,
    background: Option<&str>,
) -> Result<Observation> {
    let mut out = Excerpt::default();
    let mut err = Excerpt::default();
    // 两种数据库的 query_map 都会先读完整个结果集。单块最多 64 KiB，
    // 每批只取 32 块，避免大输出在退出时占用几份完整的内存副本。
    let stmt = tx.prepare(
        "SELECT block, stream, data FROM job_output WHERE instance_id=?1 AND job_id=?2
         AND block>?3 AND block<=?4 ORDER BY block LIMIT 32",
    )?;
    let mut after = -1i64;
    while after < cursor {
        let rows = stmt.query_map(params![id, job, after, cursor], |r| {
            Ok((r.get::<i64>(0)?, r.get::<String>(1)?, r.get::<Vec<u8>>(2)?))
        })?;
        if rows.len() == 0 {
            break;
        }
        for row in rows {
            let (block, stream, data) = row?;
            after = block;
            if stream == "stderr" {
                err.append(&data);
            } else {
                out.append(&data);
            }
        }
    }
    let gaps: Vec<(i64, i64)> = tx
        .prepare(
            "SELECT from_block, to_block FROM job_output_gaps WHERE instance_id=?1 AND job_id=?2
               AND from_block<=?3 ORDER BY from_block",
        )?
        .query_map(params![id, job, cursor], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<db::Result<_>>()?;
    let total = out.total + err.total;
    let (stdout, t1) = out.finish();
    let (stderr, t2) = err.finish();
    let mut notes = Vec::new();
    for (a, b) in merge_gaps(gaps) {
        notes.push(if a == b {
            format!("output block {a} lost")
        } else {
            format!("output blocks {a}-{b} lost")
        });
    }
    let (rounds, warn): (i64, i64) = tx.query_row(
        "SELECT rounds, compact_warn FROM instances WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if rounds >= ROUND_LIMIT {
        notes.push(format!(
            "连续 {rounds} 轮没有 agent wait，也没有新事件，已暂停发起请求；新事件到来时继续"
        ));
    } else if rounds >= ROUND_HINT {
        notes.push(format!(
            "已连续 {rounds} 轮没有 agent wait，也没有新事件。任务完成后用 agent wait 等待"
        ));
    }
    if warn == 1 {
        notes.push("上下文即将压缩，以后仍需要的事实请写入记忆".into());
        tx.execute("UPDATE instances SET compact_warn=2 WHERE id=?1", [id])?;
    }
    Ok(Observation {
        script_id: script_id.into(),
        job_id: Some(job.into()),
        stdout,
        stderr,
        exit,
        signal: signal.map(str::to_string),
        truncated_total: (t1 || t2).then_some(total),
        background: background.map(str::to_string),
        notes,
    })
}

pub(crate) fn merge_gaps(mut v: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    v.sort();
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (a, b) in v {
        match out.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 压缩只在实例仍是本代、窗口起点没变时写入，记录和新窗口一起写。
    #[test]
    fn compaction_is_atomic_and_conditional() {
        let fx = crate::testutil::fixture();
        let st = fx.store.loop_state(&fx.id).unwrap();
        let rows = |fx: &crate::testutil::Fixture| {
            fx.store
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='system'",
                    [&fx.id],
                    |r| r.get::<i64>(0),
                )
                .unwrap()
        };
        let before = rows(&fx);
        let payload = json!({"kind": "compacted", "text": "x"});
        // 代次已变：不写。
        assert!(
            !fx.store
                .record_compaction(
                    &fx.id,
                    st.epoch + 1,
                    st.window_start,
                    payload.clone(),
                    5,
                    "s"
                )
                .unwrap()
        );
        // 窗口起点已被别处推进：不写。
        assert!(
            !fx.store
                .record_compaction(
                    &fx.id,
                    st.epoch,
                    st.window_start + 1,
                    payload.clone(),
                    5,
                    "s"
                )
                .unwrap()
        );
        assert_eq!(rows(&fx), before);
        assert!(
            fx.store
                .record_compaction(&fx.id, st.epoch, st.window_start, payload, 5, "摘要")
                .unwrap()
        );
        assert_eq!(rows(&fx), before + 1);
        let st = fx.store.loop_state(&fx.id).unwrap();
        assert_eq!(st.window_start, 5);
        assert_eq!(st.window_summary.as_deref(), Some("摘要"));
    }

    #[test]
    fn excerpt_matches_full_output_across_block_boundaries() {
        let s = "示例🙂".repeat(100_000);
        let mut excerpt = Excerpt::default();
        for part in s.as_bytes().chunks(8191) {
            excerpt.append(part);
            assert!(excerpt.bytes.len() <= 2 * OBS_KEEP + 8);
        }
        assert_eq!(excerpt.total, s.len() as u64);
        assert_eq!(excerpt.finish(), truncate_stream(&s));
    }

    #[test]
    fn truncation_keeps_head_and_tail() {
        let s = "a".repeat(10_000) + &"b".repeat(10_000);
        let (t, cut) = truncate_stream(&s);
        assert!(cut);
        assert!(t.starts_with(&"a".repeat(OBS_KEEP)));
        assert!(t.ends_with(&"b".repeat(OBS_KEEP)));
        assert_eq!(
            merge_gaps(vec![(3, 3), (1, 2), (6, 7)]),
            vec![(1, 3), (6, 7)]
        );
    }
}

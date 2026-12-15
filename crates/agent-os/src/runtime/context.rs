//! 请求构造（04、15）。顺序固定：系统提示词（system 消息）、记忆快照、压缩摘要、
//! 窗口内的终端记录。记忆快照与摘要放在第一条 user 消息开头；之后每条脚本是一条
//! assistant 消息（脚本原文），两条脚本之间的记录渲染后拼成一条 user 消息，末尾是
//! 提示符。把各段终端记录依次拼接，与管理端“终端”视图逐字节相同（A40）。

use std::sync::Arc;

use crate::memory::Workspace;
use crate::prompt::system_prompt;
use crate::render::{PROMPT, render};
use crate::store::{Instance, Store, TimelineRow};

use super::provider::{ChatRequest, Role};
use super::store_ext::LoopState;

/// 估计 token 数：字节数除以 3（自定）。
pub fn estimate(bytes: usize) -> u64 {
    (bytes / 3) as u64
}

pub struct Built {
    pub request: ChatRequest,
    /// 本次请求包含的最后一条记录。
    pub upto: i64,
    /// 本次请求是否包含新的唤醒记录。
    pub had_wake: bool,
    pub tokens: u64,
    pub snapshot_digest: Option<String>,
}

/// 本窗口的记忆快照：第一次请求前按磁盘生成并保存，窗口内不变。
fn snapshot(store: &Store, inst: &Instance, st: &LoopState) -> (String, Option<String>) {
    if let Some(sid) = st.window_snapshot
        && let Ok(Some((digest, content))) = store.memory_snapshot_by_id(sid)
    {
        return (content, Some(digest));
    }
    let path = store.workspace_path(&inst.workspace_id);
    match Workspace::open(&path) {
        Ok(ws) => {
            let snap = ws.snapshot(inst.auto_memory);
            if let Ok(sid) = store.put_memory_snapshot(&inst.id, &snap.digest, &snap.text) {
                let _ = store.set_window_snapshot(&inst.id, sid);
            }
            (snap.text, Some(snap.digest))
        }
        Err(e) => {
            tracing::warn!(instance = %inst.id, "记忆快照无法生成：{e}");
            (String::new(), None)
        }
    }
}

/// 把窗口内的记录分成对话消息。
pub fn transcript(head: &str, rows: &[TimelineRow]) -> Vec<(Role, String)> {
    let mut msgs = Vec::new();
    let mut user = head.to_string();
    for r in rows {
        if r.kind == "script" {
            user.push_str(PROMPT);
            msgs.push((Role::User, std::mem::take(&mut user)));
            let body = r.payload["body"].as_str().unwrap_or("").to_string();
            msgs.push((Role::Assistant, body));
        } else {
            user.push_str(&render(r));
        }
    }
    user.push_str(PROMPT);
    msgs.push((Role::User, user));
    msgs
}

pub fn build(
    store: &Arc<Store>,
    inst: &Instance,
    st: &LoopState,
    max_tokens: u64,
) -> crate::store::Result<Built> {
    let upto = store.latest_timeline_seq(&inst.id)?;
    let rows = store.window_rows(&inst.id, st.window_start, upto)?;
    let had_wake = store.has_wake_after(&inst.id, st.delivered_seq)?;
    let (snap, digest) = snapshot(store, inst, st);
    let mut head = String::new();
    if !snap.is_empty() {
        head.push_str(&snap);
        if !snap.ends_with('\n') {
            head.push('\n');
        }
    }
    if let Some(sum) = &st.window_summary {
        head.push_str("[压缩摘要]\n");
        head.push_str(sum);
        if !sum.ends_with('\n') {
            head.push('\n');
        }
    }
    let system = system_prompt(inst);
    let messages = transcript(&head, &rows);
    let bytes = system.len() + messages.iter().map(|m| m.1.len()).sum::<usize>();
    Ok(Built {
        request: ChatRequest {
            system,
            messages,
            max_tokens,
        },
        upto,
        had_wake,
        tokens: estimate(bytes),
        snapshot_digest: digest,
    })
}

/// 压缩用的摘要请求。
pub fn summary_request(inst: &Instance, rows: &[TimelineRow], max_tokens: u64) -> ChatRequest {
    let mut text = String::new();
    for r in rows {
        text.push_str(&render(r));
    }
    ChatRequest {
        system: "你在为一个运行在 Linux 终端里的智能体压缩上下文。阅读下面的终端记录，\
用纯文本写一份摘要，保留：当前用户目标、尚未处理的来信（含消息 ID）、进行中的作业\
（作业号与用途）、尚未完成的外部动作、最近一段脚本和它的结果。不要输出命令，不要\
编造记录里没有的内容。"
            .into(),
        messages: vec![(
            Role::User,
            format!("实例：{}\n\n终端记录：\n{text}", inst.name),
        )],
        max_tokens,
    }
}

/// 摘要请求失败时的确定性截断：最近 10 条来信原文、未结束的作业、最后一段脚本与观察，
/// 较早部分只给序号范围。
pub fn fallback_summary(rows: &[TimelineRow], open_jobs: &[String]) -> String {
    let mut out = String::new();
    let msgs: Vec<&TimelineRow> = rows.iter().filter(|r| r.kind == "message.in").collect();
    let start = msgs.len().saturating_sub(10);
    if !msgs.is_empty() {
        out.push_str("最近的来信：\n");
        for r in &msgs[start..] {
            out.push_str(&render(r));
        }
    }
    if !open_jobs.is_empty() {
        out.push_str(&format!("未结束的作业：{}\n", open_jobs.join(" ")));
    }
    if let Some(pos) = rows.iter().rposition(|r| r.kind == "script") {
        out.push_str("最后一段脚本与结果：\n");
        for r in &rows[pos..] {
            out.push_str(&render(r));
        }
    }
    if let (Some(a), Some(b)) = (rows.first(), rows.last()) {
        out.push_str(&format!("（seq {}–{} 的其余部分未摘要）\n", a.seq, b.seq));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(seq: i64, kind: &str, payload: serde_json::Value) -> TimelineRow {
        TimelineRow {
            seq,
            instance_id: "i".into(),
            kind: kind.into(),
            at: "2026-12-15T09:12:03.000Z".into(),
            payload,
        }
    }

    #[test]
    fn transcript_concatenates_to_terminal_view() {
        let rows = vec![
            row(
                1,
                "message.in",
                json!({"message_id":"m1","source":"console","from":"admin","body":"hi"}),
            ),
            row(2, "script", json!({"script_id":"s1","body":"echo hi"})),
            row(
                3,
                "observation",
                json!({"script_id":"s1","stdout":"hi\n","stderr":"","exit":0}),
            ),
            row(4, "message.out", json!({"body":"x"})),
        ];
        let msgs = transcript("", &rows);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1], (Role::Assistant, "echo hi".to_string()));
        let joined: String = msgs
            .iter()
            .enumerate()
            .map(|(i, m)| {
                if m.0 == Role::Assistant {
                    format!("{}\n", m.1)
                } else if i + 1 == msgs.len() {
                    m.1.trim_end_matches(PROMPT).to_string()
                } else {
                    m.1.clone()
                }
            })
            .collect();
        let view: String = rows.iter().map(render).collect();
        assert_eq!(joined, view);
        assert!(msgs[2].1.ends_with(PROMPT));
    }
}

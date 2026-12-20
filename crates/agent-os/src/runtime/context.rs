//! 请求构造（04、15）。顺序固定：系统提示词（system 消息）、记忆快照、压缩摘要、
//! 窗口内的终端记录。记忆快照与摘要放在第一条 user 消息开头；之后每条脚本是一条
//! assistant 消息（脚本原文），两条脚本之间的记录渲染后拼成一条 user 消息，末尾是
//! 提示符。把各段终端记录依次拼接，与管理端“终端”视图逐字节相同（A40）。

use std::collections::HashSet;
use std::sync::Arc;

use crate::prompt::system_prompt;
use crate::render::{PROMPT, render};
use crate::store::{Instance, Store, TimelineRow};

use super::provider::{ChatRequest, ImageSlot, Message};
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
    match store
        .open_workspace(inst)
        .and_then(|ws| ws.snapshot(inst.auto_memory))
    {
        Ok(snap) => {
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

/// 把窗口内的记录分成对话消息。脚本记录带 `tool_call` 时，assistant 消息带上调用
/// ID，下一段终端记录（到下一个提示符为止）作为这次调用的结果；带 `message_phase`
/// 时 assistant 消息带上同样的阶段（01）。
pub fn transcript(head: &str, rows: &[TimelineRow]) -> Vec<Message> {
    let mut msgs = Vec::new();
    let mut user = Message::user(head);
    for r in rows {
        if r.kind == "script" {
            user.text.push_str(PROMPT);
            msgs.push(std::mem::replace(&mut user, Message::user("")));
            let call = r.payload["tool_call"].as_str().map(str::to_string);
            msgs.push(Message {
                text: r.payload["body"].as_str().unwrap_or("").to_string(),
                call: call.clone(),
                phase: r.payload["message_phase"].as_str().map(str::to_string),
                ..Message::assistant("")
            });
            user.call = call;
        } else {
            user.text.push_str(&render(r));
            if r.kind == "attachment"
                && let (Some(digest), Some(mime), Some(bytes)) = (
                    r.payload["digest"].as_str(),
                    r.payload["mime"].as_str(),
                    r.payload["bytes"]
                        .as_u64()
                        .filter(|n| *n <= crate::media::IMAGE_MAX as u64),
                )
            {
                user.images.push(ImageSlot {
                    seq: r.seq,
                    after: user.text.len(),
                    digest: digest.into(),
                    mime: mime.into(),
                    bytes: bytes as usize,
                    encoded: None,
                    disposition: "unprojected",
                });
            }
        }
    }
    user.text.push_str(PROMPT);
    msgs.push(user);
    msgs
}

pub fn build(
    store: &Arc<Store>,
    inst: &Instance,
    st: &LoopState,
    max_tokens: u64,
    bash_tool: bool,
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
    let bytes = system.len() + messages.iter().map(|m| m.text.len()).sum::<usize>();
    Ok(Built {
        request: ChatRequest {
            system,
            messages,
            max_tokens,
            bash_tool,
        },
        upto,
        had_wake,
        tokens: estimate(bytes),
        snapshot_digest: digest,
    })
}

/// 本段记录里尚未回复的来信：没有 `reply` 以它为回复对象。
fn unanswered(rows: &[TimelineRow]) -> Vec<&TimelineRow> {
    let replied: HashSet<&str> = rows
        .iter()
        .filter(|r| r.kind == "message.out" && r.payload["kind"].as_str() == Some("reply"))
        .filter_map(|r| r.payload["reply_to"].as_str())
        .collect();
    rows.iter()
        .filter(|r| {
            r.kind == "message.in"
                && !replied.contains(r.payload["message_id"].as_str().unwrap_or(""))
        })
        .collect()
}

fn ids(rows: &[&TimelineRow]) -> String {
    let v: Vec<&str> = rows
        .iter()
        .filter_map(|r| r.payload["message_id"].as_str())
        .collect();
    if v.is_empty() {
        "无".into()
    } else {
        v.join(" ")
    }
}

/// 压缩用的摘要请求（04）：上一窗口的摘要、本窗口要压缩的记录、未结束的作业和
/// 本段记录里尚未回复的来信。上一份摘要必须交给摘要模型，否则第二次压缩会丢掉
/// 只存在于第一次摘要里的用户目标。
pub fn summary_request(
    inst: &Instance,
    previous: Option<&str>,
    rows: &[TimelineRow],
    open_jobs: &[String],
    max_tokens: u64,
) -> ChatRequest {
    let mut text = format!("实例：{}\n\n", inst.name);
    if let Some(p) = previous {
        text.push_str("上一份压缩摘要：\n");
        text.push_str(p);
        if !p.ends_with('\n') {
            text.push('\n');
        }
        text.push('\n');
    }
    if let (Some(a), Some(b)) = (rows.first(), rows.last()) {
        text.push_str(&format!("终端记录（seq {}–{}）：\n", a.seq, b.seq));
    }
    for r in rows {
        text.push_str(&render(r));
    }
    let jobs = if open_jobs.is_empty() {
        "无".to_string()
    } else {
        open_jobs.join(" ")
    };
    text.push_str(&format!(
        "\n未结束的作业：{jobs}\n本段记录里尚未回复的来信：{}\n",
        ids(&unanswered(rows))
    ));
    ChatRequest {
        system: "你在为一个运行在 Linux 终端里的智能体压缩上下文。阅读下面的上一份摘要\
（如果有）和终端记录，用纯文本写一份新的摘要，取代上一份。保留：当前用户目标与\
用户的纠正（上一份摘要里仍然有效的部分要并入，不能丢）、尚未处理的来信（含消息 ID）、\
进行中的作业（作业号与用途）、尚未完成的外部动作、最近一段脚本和它的结果。不要输出\
命令，不要编造记录里没有的内容，不要把结果未知的动作写成成功。"
            .into(),
        messages: vec![Message::user(text)],
        max_tokens,
        bash_tool: false,
    }
}

/// 确定性截断里上一份摘要保留的字节数：超过时保留首尾各一半。
const PREVIOUS_KEEP: usize = 16 * 1024;

fn clip(s: &str, keep: usize) -> String {
    if s.len() <= keep {
        return s.to_string();
    }
    let mut head = keep / 2;
    while !s.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = s.len() - keep / 2;
    while !s.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}\n…\n{}", &s[..head], &s[tail..])
}

/// 摘要请求失败时的确定性截断：上一份摘要、最近 10 条来信与尚未回复的来信原文、
/// 未结束的作业、最后一段脚本与观察，较早部分只给序号范围。
pub fn fallback_summary(
    previous: Option<&str>,
    rows: &[TimelineRow],
    open_jobs: &[String],
) -> String {
    let mut out = String::new();
    if let Some(p) = previous {
        out.push_str("上一份摘要：\n");
        let p = clip(p, PREVIOUS_KEEP);
        out.push_str(&p);
        if !p.ends_with('\n') {
            out.push('\n');
        }
    }
    let msgs: Vec<&TimelineRow> = rows.iter().filter(|r| r.kind == "message.in").collect();
    let recent: HashSet<i64> = msgs[msgs.len().saturating_sub(10)..]
        .iter()
        .map(|r| r.seq)
        .collect();
    let open: Vec<&TimelineRow> = unanswered(rows);
    let open_seqs: HashSet<i64> = open[open.len().saturating_sub(20)..]
        .iter()
        .map(|r| r.seq)
        .collect();
    let shown: Vec<&&TimelineRow> = msgs
        .iter()
        .filter(|r| recent.contains(&r.seq) || open_seqs.contains(&r.seq))
        .collect();
    if !shown.is_empty() {
        out.push_str("最近的来信与尚未回复的来信：\n");
        for r in shown {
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
    use crate::runtime::provider::Role;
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
        assert_eq!(msgs[1], Message::assistant("echo hi"));
        let joined: String = msgs
            .iter()
            .enumerate()
            .map(|(i, m)| {
                if m.role == Role::Assistant {
                    format!("{}\n", m.text)
                } else if i + 1 == msgs.len() {
                    m.text.trim_end_matches(PROMPT).to_string()
                } else {
                    m.text.clone()
                }
            })
            .collect();
        let view: String = rows.iter().map(render).collect();
        assert_eq!(joined, view);
        assert!(msgs[2].text.ends_with(PROMPT));
        assert!(msgs.iter().all(|m| m.call.is_none() && m.phase.is_none()));
    }

    /// 带调用 ID 和消息阶段的脚本：下一段终端记录标记为这次调用的结果（01）。
    #[test]
    fn transcript_marks_tool_calls_and_phases() {
        let rows = vec![
            row(
                1,
                "script",
                json!({"script_id":"s1","body":"ls","tool_call":"call_1"}),
            ),
            row(
                2,
                "observation",
                json!({"script_id":"s1","stdout":"a\n","stderr":"","exit":0}),
            ),
            row(
                3,
                "script",
                json!({"script_id":"s2","body":"pwd","message_phase":"final_answer"}),
            ),
            row(
                4,
                "observation",
                json!({"script_id":"s2","stdout":"/\n","stderr":"","exit":0}),
            ),
        ];
        let msgs = transcript("", &rows);
        assert_eq!(msgs.len(), 5);
        assert_eq!(msgs[0].call, None);
        assert_eq!(msgs[1].call.as_deref(), Some("call_1"));
        assert_eq!(msgs[1].phase, None);
        assert_eq!(msgs[2].role, Role::User);
        assert_eq!(msgs[2].call.as_deref(), Some("call_1"));
        assert_eq!(msgs[3].phase.as_deref(), Some("final_answer"));
        assert_eq!(msgs[3].call, None);
        assert_eq!(msgs[4].call, None);
    }
}

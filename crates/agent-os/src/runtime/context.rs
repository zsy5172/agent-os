//! 请求构造（04、15）。顺序固定：系统提示词（system 消息）、记忆快照、压缩摘要、
//! 窗口内的终端记录。记忆快照与摘要放在第一条 user 消息开头；之后每条脚本是一条
//! assistant 消息（脚本原文），两条脚本之间的记录渲染后拼成一条 user 消息，末尾是
//! 提示符。把各段终端记录依次拼接，与管理端“终端”视图逐字节相同（A40）。

use std::collections::HashSet;
use std::sync::Arc;

use crate::config::ModelConnection;
use crate::memory::MemoryError;
use crate::prompt::system_prompt;
use crate::render::{PROMPT, render};
use crate::store::{Instance, Store, StoreError, TimelineRow};

use super::provider::{ChatRequest, ImageSlot, Message, Role};
use super::store_ext::{LoopState, Route};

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

/// 本窗口的记忆快照：第一次请求前按磁盘生成并保存，窗口内不变。工作区暂时读不到（节点刚断开）
/// 时返回错误，由调用方稍后重试：不能当成没有记忆（15）。
fn snapshot(
    store: &Store,
    inst: &Instance,
    st: &LoopState,
) -> crate::store::Result<(String, Option<String>)> {
    if let Some(sid) = st.window_snapshot
        && let Some((digest, content)) = store.memory_snapshot_by_id(sid)?
    {
        return Ok((content, Some(digest)));
    }
    match store
        .open_workspace(inst)
        .and_then(|ws| ws.snapshot(inst.auto_memory))
    {
        Ok(snap) => {
            if let Ok(sid) = store.put_memory_snapshot(&inst.id, &snap.digest, &snap.text) {
                let _ = store.set_window_snapshot(&inst.id, sid);
            }
            Ok((snap.text, Some(snap.digest)))
        }
        Err(MemoryError::Unavailable(m)) => Err(StoreError::Invalid(format!("记忆读不到：{m}"))),
        Err(e) => {
            tracing::warn!(instance = %inst.id, "记忆快照无法生成：{e}");
            Ok((String::new(), None))
        }
    }
}

/// 把生成期间写入的记录移到脚本的观察后面（26）。它们的序号在脚本之前，模型写这条脚本时
/// 却没有看到；留在原处的话，脚本前面的内容就和那次请求不一样了，提供方校验推理的前文时
/// 会拒绝。没有这类记录时顺序不变。
fn as_seen(rows: Vec<TimelineRow>) -> Vec<TimelineRow> {
    let mut out: Vec<TimelineRow> = Vec::with_capacity(rows.len());
    let mut late: Vec<TimelineRow> = Vec::new();
    for r in rows {
        match r.kind.as_str() {
            "script" => {
                // 上一条脚本没有观察（例如换代），移走的记录不能再往后拖。
                out.append(&mut late);
                // 生成记录与脚本在同一事务写入，紧挨着脚本。
                if let Some(upto) = out
                    .last()
                    .filter(|g| g.kind == "generation")
                    .and_then(|g| g.payload["upto"].as_i64())
                {
                    let seen = out.iter().rposition(|x| x.seq <= upto).map_or(0, |i| i + 1);
                    late = out.split_off(seen);
                }
                out.push(r);
            }
            "observation" => {
                out.push(r);
                out.append(&mut late);
            }
            _ => out.push(r),
        }
    }
    out.append(&mut late);
    out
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
    conn: &ModelConnection,
) -> crate::store::Result<Built> {
    let upto = store.latest_timeline_seq(&inst.id)?;
    let rows = as_seen(store.window_rows(&inst.id, st.window_start, upto)?);
    let had_wake = store.has_wake_after(&inst.id, st.delivered_seq)?;
    let (snap, digest) = snapshot(store, inst, st)?;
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
    let system = system_prompt(inst, conn.bash_tool(&inst.model));
    let mut messages = transcript(&head, &rows);
    let mut natives = store.native_outputs(&inst.id, &Route::new(conn, &inst.model))?;
    let scripts = rows.iter().filter(|r| r.kind == "script");
    let answers = messages.iter_mut().filter(|m| m.role == Role::Assistant);
    let mut tokens = 0;
    for (r, m) in scripts.zip(answers) {
        let id = r.payload["script_id"].as_str().unwrap_or("");
        if let Some(n) = natives.remove(id) {
            tokens += n.tokens;
            m.native = Some(n.output);
        }
    }
    let neutral = messages.iter().filter(|m| m.native.is_none());
    tokens += estimate(system.len() + neutral.map(|m| m.text.len()).sum::<usize>());
    Ok(Built {
        request: ChatRequest {
            system,
            messages,
            max_tokens: conn.max_output_tokens,
            bash_tool: conn.bash_tool(&inst.model),
        },
        upto,
        had_wake,
        tokens,
        snapshot_digest: digest,
    })
}

/// 这封来信需要回复：用户来信、其他 Agent 交代的事和提问。其他 Agent 的答复和进度、
/// 系统来信不需要。
pub fn wants_reply(payload: &serde_json::Value) -> bool {
    let of = |k: &str| payload[k].as_str().unwrap_or("");
    crate::manage::peers::auto_reply_allowed(of("source"), of("kind"))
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
                && wants_reply(&r.payload)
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

/// 摘要里要保留的内容，两种摘要请求共用。
const SUMMARY_KEEP: &str = "保留：当前用户目标与用户的要求、纠正（上一份摘要里仍然有效的\
部分要并入，不能丢）、尚未处理的来信（写消息 ID 和处理到哪一步，原文会自动附在\
后面）、已经完成的事和得到的结论、以后还\
要用到的文件路径、端口、实例 ID 和约定、附件编号和从附件里得到的结论、进行中的作业\
（作业号与用途）、尚未完成的外部动作、最近一段脚本和它的结果。不要编造记录里没有的\
内容，不要把结果未知的动作写成成功。";

/// 沿用对话的摘要请求里，回答开头必须有的标记。模型平时的回答都是脚本，没有这个
/// 标记的回答不能当成摘要。
const SUMMARY_MARK: &str = "摘要：";

fn open_items(rows: &[TimelineRow], open_jobs: &[String]) -> String {
    let jobs = if open_jobs.is_empty() {
        "无".to_string()
    } else {
        open_jobs.join(" ")
    };
    format!(
        "未结束的作业：{jobs}\n本段记录里尚未回复的来信：{}\n",
        ids(&unanswered(rows))
    )
}

/// 沿用对话的摘要请求（04）：`main` 是刚构造好的主请求，前面的内容一个字节都不改，
/// 只在末尾加上摘要要求，提供方的提示词缓存因此能命中之前各次请求写入的前缀。
pub fn continued_summary_request(
    main: &ChatRequest,
    rows: &[TimelineRow],
    open_jobs: &[String],
) -> ChatRequest {
    let text = format!(
        "\n[压缩上下文] 上下文快满了，上面的终端记录接下来会清空，你之后只能看到这次写的摘要、\
重新读取的记忆文件和新的终端记录。这次不要写脚本，也不要调用工具，回答不会被执行。\
用纯文本写一份摘要，第一行只写“{SUMMARY_MARK}”，从第二行开始写内容，取代开头的 \
[压缩摘要]（如果有）。记忆文件里已经有的内容不用重复。{SUMMARY_KEEP}\n{}\
现在只输出摘要，以“{SUMMARY_MARK}”开头。\n",
        open_items(rows, open_jobs)
    );
    let mut req = main.clone();
    match req.messages.last_mut() {
        // 工具结果后面另起一条 user 消息，不混进工具的输出里。
        Some(m) if !(main.bash_tool && m.call.is_some()) => m.text.push_str(&text),
        _ => req.messages.push(Message::user(text)),
    }
    req
}

/// 从沿用对话的摘要回答里取出摘要；开头没有标记时返回 `None`。模型习惯写脚本，摘要
/// 可能包在 `cat <<'EOF'` 里，或者每行前面都带 `#`。
pub fn continued_summary(answer: &str) -> Option<String> {
    let mut lines: Vec<&str> = answer.trim().lines().collect();
    while lines
        .first()
        .is_some_and(|l| l.starts_with("#!") || l.starts_with("```") || l.trim().is_empty())
    {
        lines.remove(0);
    }
    if let Some(end) = lines.first().and_then(|l| l.strip_prefix("cat <<")) {
        let end = end.trim_matches(['-', ' ', '\'', '"']);
        let n = lines[1..].iter().position(|l| l.trim() == end)?;
        lines = lines[1..=n].to_vec();
    }
    let blank = |l: &str| l.trim().is_empty();
    if lines.iter().all(|l| blank(l) || l.starts_with('#')) {
        for l in &mut lines {
            *l = l.trim_start_matches('#').trim_start();
        }
    }
    let text = lines.join("\n");
    let rest = text.trim().trim_start_matches(['#', '*', ' ']);
    let rest = rest.strip_prefix("摘要")?.trim_start_matches('*');
    let body = rest
        .strip_prefix(['：', ':'])
        .or_else(|| rest.starts_with('\n').then_some(rest))?
        .trim_start_matches('*')
        .trim_end_matches("```")
        .trim();
    (!body.is_empty()).then(|| body.to_string())
}

/// 单独的摘要请求（04），沿用对话的请求没有得到摘要时使用：上一窗口的摘要、本窗口要
/// 压缩的记录、未结束的作业和本段记录里尚未回复的来信。上一份摘要必须交给摘要模型，
/// 否则第二次压缩会丢掉只存在于第一次摘要里的用户目标。`budget` 是终端记录最多多少字节：
/// 主请求已经超长时，原样再发一遍只会再超长一次。
pub fn summary_request(
    inst: &Instance,
    previous: Option<&str>,
    rows: &[TimelineRow],
    open_jobs: &[String],
    max_tokens: u64,
    budget: Option<usize>,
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
    let shown: Vec<String> = rows.iter().map(render).collect();
    match budget {
        Some(b) => text.push_str(&fit(&shown, b)),
        None => text.push_str(&shown.concat()),
    }
    text.push('\n');
    text.push_str(&open_items(rows, open_jobs));
    ChatRequest {
        system: format!(
            "你在为一个运行在 Linux 终端里的智能体压缩上下文。阅读下面的上一份摘要\
（如果有）和终端记录，用纯文本写一份新的摘要，取代上一份。不要输出命令。{SUMMARY_KEEP}"
        ),
        messages: vec![Message::user(text)],
        max_tokens,
        bash_tool: false,
    }
}

/// 把各条记录缩到 `budget` 字节以内：先把长的截成首尾两段，每条 512 字节还放不下就丢掉最早的。
fn fit(rows: &[String], budget: usize) -> String {
    let total = |cap: usize| rows.iter().map(|r| r.len().min(cap)).sum::<usize>();
    let mut cap = budget;
    while cap > 512 && total(cap) > budget {
        cap /= 2;
    }
    let cut: Vec<String> = rows.iter().map(|r| clip(r, cap)).collect();
    let mut first = 0;
    let mut left: usize = cut.iter().map(String::len).sum();
    while left > budget && first + 1 < cut.len() {
        left -= cut[first].len();
        first += 1;
    }
    let head = match first {
        0 => String::new(),
        n => format!("[最早的 {n} 条记录放不下，没有列出]\n"),
    };
    head + &cut[first..].concat()
}

/// 附在摘要后面的来信原文：最近几条，每条最多多少字节。
const LETTERS: usize = 10;
const LETTER_KEEP: usize = 4 * 1024;

/// 本段记录里还没有用 `agent reply` 回复过的来信原文，附在模型写的摘要后面：正在处理
/// 的要求不能只剩转述。
pub fn open_letters(rows: &[TimelineRow]) -> String {
    let open = unanswered(rows);
    if open.is_empty() {
        return String::new();
    }
    let mut out = "\n[还没有用 agent reply 回复过的来信，原文]\n".to_string();
    for r in &open[open.len().saturating_sub(LETTERS)..] {
        out.push_str(&clip(&render(r), LETTER_KEEP));
    }
    out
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

    #[test]
    fn too_long_records_are_cut_to_fit() {
        let rows = vec!["短\n".to_string(), "长".repeat(4000), "尾\n".to_string()];
        assert_eq!(fit(&rows, 1 << 20), rows.concat());
        let t = fit(&rows, 4096);
        assert!(
            t.len() < 4200 && t.starts_with("短\n") && t.ends_with("尾\n"),
            "{}",
            t.len()
        );
        let many: Vec<String> = (0..100)
            .map(|i| format!("{i} {}\n", "x".repeat(600)))
            .collect();
        let t = fit(&many, 10_000);
        assert!(t.starts_with("[最早的 ") && t.len() < 10_200, "{}", t.len());
        assert!(t.contains("\n99 x") && !t.contains("\n1 x"));
    }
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
    fn continued_summary_keeps_the_prefix_and_needs_the_mark() {
        let rows = vec![
            row(
                1,
                "message.in",
                json!({"message_id":"m1","source":"console","from":"admin","body":"hi"}),
            ),
            row(
                2,
                "script",
                json!({"script_id":"s1","body":"ls","tool_call":"call_1"}),
            ),
            row(
                3,
                "observation",
                json!({"script_id":"s1","stdout":"a\n","stderr":"","exit":0}),
            ),
        ];
        let main = |bash_tool| ChatRequest {
            system: "sys".into(),
            messages: transcript("", &rows),
            max_tokens: 100,
            bash_tool,
        };
        let jobs = ["j3".to_string()];
        // 文本模式接在最后一条 user 消息后面，前面的字节不变。
        let (a, b) = (
            main(false),
            continued_summary_request(&main(false), &rows, &jobs),
        );
        assert_eq!((&a.system, a.messages.len()), (&b.system, b.messages.len()));
        assert_eq!(a.messages[..2], b.messages[..2]);
        let tail = b.messages[2].text.strip_prefix(a.messages[2].text.as_str());
        assert!(tail.is_some_and(|t| t.contains("j3") && t.contains("m1")));
        // 工具模式另起一条，工具结果不变。
        let (a, b) = (
            main(true),
            continued_summary_request(&main(true), &rows, &jobs),
        );
        assert_eq!(a.messages[..], b.messages[..3]);
        assert_eq!((b.messages.len(), &b.messages[3].call), (4, &None));
        assert!(b.bash_tool);

        for s in [
            "摘要：\n目标",
            "**摘要：**\n目标",
            "摘要\n目标",
            " 摘要: 目标",
        ] {
            assert_eq!(continued_summary(s).as_deref(), Some("目标"), "{s}");
        }
        for s in [
            "echo 摘要：目标",
            "agent wait",
            "摘要：",
            "",
            "摘要一：目标",
        ] {
            assert_eq!(continued_summary(s), None, "{s}");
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

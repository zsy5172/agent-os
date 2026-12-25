//! 终端渲染。把一条会话记录转成 02 的终端文字。Runtime 构造模型输入与管理端
//! “终端”视图使用同一个函数，两者逐字节一致（A40）。

use serde_json::Value;

use crate::store::TimelineRow;
use crate::util::parse_time;

pub const PROMPT: &str = "root@device:/workspace# ";

/// 转义终端控制字符。换行和制表符保留，其余 C0 显示为 `^X`，DEL 显示为 `^?`，
/// C1 显示为 `<U+0085>` 形式。ANSI 序列因此以 `^[` 开头原样显示。
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            '\u{0}'..='\u{1f}' => {
                out.push('^');
                out.push((c as u8 + 0x40) as char);
            }
            '\u{7f}' => out.push_str("^?"),
            '\u{80}'..='\u{9f}' => out.push_str(&format!("<U+{:04X}>", c as u32)),
            _ => out.push(c),
        }
    }
    out
}

fn push_block(out: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    out.push_str(&escape(text));
    if !text.ends_with('\n') {
        out.push('\n');
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn hhmm(at: &str) -> String {
    parse_time(at)
        .map(|t| t.format("%H:%M").to_string())
        .unwrap_or_else(|| "--:--".into())
}

/// 渲染一条记录。`message.out` 与 `generation` 不进入终端，返回空串。
pub fn render(row: &TimelineRow) -> String {
    let p = &row.payload;
    let mut out = String::new();
    match row.kind.as_str() {
        "message.in" => {
            let source = str_of(p, "source");
            let from = str_of(p, "from");
            let who = if from.contains('@') {
                escape(from)
            } else {
                format!("{}@{}", escape(from), escape(source))
            };
            // 实例间消息的信头取原发送时间，补投的消息也显示原时间（17）。
            let at = p.get("sent_at").and_then(Value::as_str).unwrap_or(&row.at);
            // 即时消息来信的 `on` 后是绑定名（22）。
            let on = p
                .get("route_label")
                .and_then(Value::as_str)
                .unwrap_or(source);
            out.push_str(&format!(
                "Message from {who} on {} at {} ...\n",
                escape(on),
                hhmm(at)
            ));
            out.push_str(&format!("[id={}]\n", escape(str_of(p, "message_id"))));
            if let Some(r) = p.get("reply_ref").and_then(Value::as_str) {
                let label = match str_of(p, "kind") {
                    "progress" => "progress on",
                    "ask" => "question on",
                    _ => "reply to",
                };
                out.push_str(&format!("[{label} {}]\n", escape(r)));
            }
            for line in im_lines(p) {
                out.push_str(&escape(&line));
                out.push('\n');
            }
            push_block(&mut out, str_of(p, "body"));
            out.push_str("EOF\n");
        }
        "attachment" => {
            out.push_str(&format!(
                "[image a{}: {}, {}, {}, {}x{}]\n",
                row.seq,
                escape(str_of(p, "path")),
                escape(str_of(p, "mime")),
                crate::im::attach::fmt_size(p["bytes"].as_i64().unwrap_or_default()),
                p["width"].as_u64().unwrap_or_default(),
                p["height"].as_u64().unwrap_or_default(),
            ));
        }
        "script" => {
            out.push_str(PROMPT);
            let body = str_of(p, "body");
            out.push_str(&escape(body));
            if !body.ends_with('\n') {
                out.push('\n');
            }
        }
        "observation" => {
            push_block(&mut out, str_of(p, "stdout"));
            push_block(&mut out, str_of(p, "stderr"));
            let job = p.get("job_id").and_then(Value::as_str);
            if let Some(total) = p.get("truncated_total").and_then(Value::as_u64) {
                match job {
                    Some(j) => out.push_str(&format!(
                        "[output truncated, {total} bytes total: agent job read {}]\n",
                        escape(j)
                    )),
                    None => out.push_str(&format!("[output truncated, {total} bytes total]\n")),
                }
            }
            if let Some(reason) = p.get("background").and_then(Value::as_str) {
                out.push_str(&format!(
                    "[moved to background as job {}: {}]\n",
                    escape(job.unwrap_or("?")),
                    escape(reason)
                ));
            } else if let Some(code) = p.get("exit").and_then(Value::as_i64) {
                out.push_str(&format!("[exit {code}]\n"));
            } else if p["signal"] == "unknown" {
                out.push_str("[result unknown: check effects before retrying]\n");
            } else if let Some(sig) = p.get("signal").and_then(Value::as_str) {
                out.push_str(&format!("[killed by {}]\n", escape(sig)));
            }
            for note in p
                .get("notes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                out.push_str(&format!("[{}]\n", escape(note.as_str().unwrap_or(""))));
            }
        }
        "job" => {
            let job = escape(str_of(p, "job_id"));
            match str_of(p, "event") {
                "started" => out.push_str(&format!("[job {job} started]\n")),
                "cancelled" => out.push_str(&format!("[job {job} cancelled by admin]\n")),
                "done" => {
                    let late = if p.get("late").and_then(Value::as_bool) == Some(true) {
                        ", later output not saved"
                    } else {
                        ""
                    };
                    if let Some(code) = p.get("exit").and_then(Value::as_i64) {
                        out.push_str(&format!("[job {job} done, exit {code}{late}]\n"));
                    } else if p["signal"] == "unknown" {
                        out.push_str(&format!("[job {job} result unknown]\n"));
                    } else if let Some(sig) = p.get("signal").and_then(Value::as_str) {
                        out.push_str(&format!(
                            "[job {job} done, killed by {}{late}]\n",
                            escape(sig)
                        ));
                    } else {
                        out.push_str(&format!("[job {job} done{late}]\n"));
                    }
                }
                other => out.push_str(&format!("[job {job} {}]\n", escape(other))),
            }
        }
        "system" => match str_of(p, "kind") {
            "booted" => {
                let epoch = p.get("epoch").and_then(Value::as_i64).unwrap_or(0);
                out.push_str(&format!(
                    "[system booted: epoch {epoch}, reason {}",
                    escape(str_of(p, "reason"))
                ));
                out.push_str("]\n");
            }
            "memory.changed" => {
                let by = p.get("by").and_then(Value::as_str).unwrap_or("admin");
                out.push_str(&format!(
                    "[memory changed by {}: {}]\n",
                    escape(by),
                    escape(str_of(p, "path"))
                ));
            }
            "hardware" => {
                let name = escape(str_of(p, "name"));
                if str_of(p, "action") == "granted" {
                    out.push_str(&format!("[hardware {name} granted: /dev/aos/{name}]\n"));
                } else {
                    out.push_str(&format!("[hardware {name} revoked]\n"));
                }
            }
            "notice" => {
                out.push_str(&format!("[{}]\n", escape(str_of(p, "text"))));
            }
            "compacted" => {
                out.push_str(&format!("[{}]\n", escape(str_of(p, "text"))));
            }
            other => {
                let text = str_of(p, "text");
                if text.is_empty() {
                    out.push_str(&format!("[system {}]\n", escape(other)));
                } else {
                    out.push_str(&format!("[system {}: {}]\n", escape(other), escape(text)));
                }
            }
        },
        _ => {}
    }
    out
}

/// 即时消息来信正文前的引用摘要和附件行（22 的“来信”“附件”）。
fn im_lines(p: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(q) = p.get("quote").and_then(Value::as_str) {
        let short: String = q.chars().filter(|c| !c.is_control()).take(80).collect();
        out.push(format!("[引用：{short}]"));
    }
    for a in p
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let idx = a.get("idx").and_then(Value::as_i64).unwrap_or(0);
        let kind = a.get("kind").and_then(Value::as_str).unwrap_or("文件");
        let mime = a.get("mime").and_then(Value::as_str).unwrap_or("未知类型");
        let size = a
            .get("size")
            .and_then(Value::as_i64)
            .map(crate::im::attach::fmt_size);
        match a.get("path").and_then(Value::as_str) {
            Some(path) => out.push(format!(
                "[附件 {idx}: {path}, {kind}, {mime}, {}]",
                size.unwrap_or_default()
            )),
            None => {
                let note = a.get("note").and_then(Value::as_str).unwrap_or("未能处理");
                match size {
                    Some(sz) => out.push(format!("[附件 {idx}: {note}，{kind}，{mime}，{sz}]")),
                    None => out.push(format!("[附件 {idx}: {note}，{kind}]")),
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(kind: &str, payload: Value) -> TimelineRow {
        TimelineRow {
            seq: 1,
            instance_id: "i".into(),
            kind: kind.into(),
            at: "2026-12-15T09:12:03.000Z".into(),
            payload,
        }
    }

    #[test]
    fn console_message_matches_proposal() {
        let r = row(
            "message.in",
            json!({"message_id":"m42","source":"console","from":"admin","body":"把 /workspace/data 里的 CSV 汇总成日报。"}),
        );
        assert_eq!(
            render(&r),
            "Message from admin@console on console at 09:12 ...\n[id=m42]\n把 /workspace/data 里的 CSV 汇总成日报。\nEOF\n"
        );
    }

    #[test]
    fn agent_message_shows_sender_reference_and_sent_time() {
        let r = row(
            "message.in",
            json!({"message_id":"m208","source":"agent","from":"新闻@inst-n4wd8r2vfc6e",
                   "kind":"reply","reply_ref":"r57","sent_at":"2026-12-15T13:31:00.000Z",
                   "sender_instance":"inst-n4wd8r2vfc6e","body":"今天共 12 条。"}),
        );
        assert_eq!(
            render(&r),
            "Message from 新闻@inst-n4wd8r2vfc6e on agent at 13:31 ...\n[id=m208]\n[reply to r57]\n今天共 12 条。\nEOF\n"
        );
        let mut p = r.payload.clone();
        p["kind"] = json!("ask");
        assert!(render(&row("message.in", p)).contains("[question on r57]\n"));
        let n = row(
            "system",
            json!({"kind":"notice","text":"admin right granted"}),
        );
        assert_eq!(render(&n), "[admin right granted]\n");
    }

    #[test]
    fn control_characters_escaped() {
        assert_eq!(
            escape("a\x1b[31mb\x7f\u{85}\tc\n"),
            "a^[[31mb^?<U+0085>\tc\n"
        );
        assert_eq!(escape("\0"), "^@");
    }

    #[test]
    fn observation_and_jobs() {
        let r = row(
            "observation",
            json!({"script_id":"s1","stdout":"12\n","stderr":"","exit":0}),
        );
        assert_eq!(render(&r), "12\n[exit 0]\n");
        let r = row("job", json!({"job_id":"j4","event":"done","exit":0}));
        assert_eq!(render(&r), "[job j4 done, exit 0]\n");
        let r = row(
            "job",
            json!({"job_id":"j4","event":"cancelled","by_admin":true}),
        );
        assert_eq!(render(&r), "[job j4 cancelled by admin]\n");
        let r = row("message.out", json!({"body":"x"}));
        assert_eq!(render(&r), "");
    }
}

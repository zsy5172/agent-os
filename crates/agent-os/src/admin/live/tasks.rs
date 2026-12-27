//! 一通电话里说过的话、GPT-Live 的委派和接听实例的回复（21）。
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::{ActiveCall, Binding, Heard, upstream_error};
use crate::{db::params, util::sha256_hex, voice::RATE};

/// 还没有交给实例的话最多保留多久、多少字节（自定）。一直闲聊时丢掉最早的。
const KEEP_MS: u64 = 10 * 60 * 1000;
const KEEP_BYTES: usize = 16 * 1024;
/// 语音助手的话只作上下文，每次最多带最后这么多字（自定）。
const ASIDE: usize = 200;
/// 念给用户听的一段最多这么多字节。UTF-8 字节数是分词数量的上界，上游限制 500。
const SPOKEN: usize = 500;
const MORE: &str = "（后面还有，全文在会话页。）";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Live,
}

struct Said {
    at: u64,
    role: Role,
    text: String,
}

pub(super) struct Tasks {
    said: VecDeque<Said>,
    pending: VecDeque<(String, u64, Instant)>,
    seen: HashSet<String>,
    // console 来信的 event seq -> 委派 ID
    sent: HashMap<i64, String>,
    /// 还没有回复也没有提问的来信。
    open: HashSet<i64>,
    cursor: i64,
    last: Option<i64>,
    /// 最近一次有人说话。
    heard: Instant,
    /// 助手的话放到什么时候。上游发得可能比放得快。
    playing: Instant,
    /// 用户最近说的一句，用来听出“再见”。之后助手应答过或停顿过，就从头记下一句。
    line: String,
    line_over: bool,
}

impl Default for Tasks {
    fn default() -> Self {
        Self {
            said: VecDeque::new(),
            pending: VecDeque::new(),
            seen: HashSet::new(),
            sent: HashMap::new(),
            open: HashSet::new(),
            cursor: 0,
            last: None,
            heard: Instant::now(),
            playing: Instant::now(),
            line: String::new(),
            line_over: false,
        }
    }
}

impl Tasks {
    /// 处理上游的一条事件，返回要交给通话人的内容。
    pub fn upstream(&mut self, v: Value) -> Result<Option<Heard>> {
        Ok(match v["type"].as_str().unwrap_or_default() {
            "session.output_audio.delta" => {
                let data = STANDARD.decode(v["delta"].as_str().context("音频缺失")?)?;
                ensure!(
                    !data.is_empty() && data.len().is_multiple_of(2),
                    "音频格式错误"
                );
                self.play(&data);
                Some(Heard::Audio(data))
            }
            t @ ("session.input_transcript.delta" | "session.output_transcript.delta") => {
                let text = v["delta"].as_str().context("转写缺失")?;
                let (role, name) = match t == "session.input_transcript.delta" {
                    true => (Role::User, "user"),
                    false => (Role::Live, "assistant"),
                };
                // Transcript fragments end on the same session timeline as delegations.
                self.say(role, v["end_ms"].as_u64(), text);
                Some(Heard::Note(
                    json!({"type":"caption","role":name,"delta":text}),
                ))
            }
            "session.delegation.created" if v["delegation"]["target"] == "client" => {
                self.delegate(
                    v["delegation"]["id"].as_str().context("委派 ID 缺失")?,
                    v["offset_ms"].as_u64(),
                );
                None
            }
            "session.closed" => bail!(
                "语音服务结束了通话：{}",
                v["reason"].as_str().unwrap_or("没有说明原因")
            ),
            // 会话仍在时只记录；不能继续时上游随后会结束会话。
            "error" => {
                tracing::warn!("语音服务报告错误：{}", upstream_error(&v));
                None
            }
            _ => None,
        })
    }

    fn play(&mut self, pcm: &[u8]) {
        // 静音不算在说话。
        let loud = |b: &[u8]| i16::from_le_bytes([b[0], b[1]]).unsigned_abs() > 300;
        if pcm.chunks_exact(2).any(loud) {
            let length = Duration::from_millis((pcm.len() / 2 * 1000 / RATE) as u64);
            self.playing = self.playing.max(Instant::now()) + length;
        }
    }

    fn latest(&self) -> u64 {
        self.said.back().map_or(0, |w| w.at)
    }

    fn say(&mut self, role: Role, offset: Option<u64>, text: &str) {
        let now = Instant::now();
        match role {
            Role::Live => self.line_over = true,
            Role::User => {
                if self.line_over || now - self.heard > Duration::from_secs(2) {
                    self.line.clear();
                    self.line_over = false;
                }
                self.line.push_str(text);
            }
        }
        self.heard = now;
        let at = offset.unwrap_or_else(|| self.latest());
        let pos = self.said.partition_point(|w| w.at <= at);
        self.said.insert(
            pos,
            Said {
                at,
                role,
                text: text.to_owned(),
            },
        );
        // 停顿不清空：用户可能在回答语音助手的追问，前面的话仍是要求的一部分。
        let newest = self.latest();
        let mut bytes: usize = self.said.iter().map(|w| w.text.len()).sum();
        while let Some(w) = self.said.front()
            && self.said.len() > 1
            && (bytes > KEEP_BYTES || w.at + KEEP_MS < newest)
        {
            bytes -= w.text.len();
            self.said.pop_front();
        }
        if role == Role::User
            && let Some((_, offset, due)) = self.pending.back_mut()
            && at <= offset.saturating_add(1500)
        {
            *due = now + Duration::from_millis(650);
        }
    }

    fn delegate(&mut self, id: &str, offset: Option<u64>) {
        if self.seen.insert(id.to_owned()) {
            let at = offset.unwrap_or_else(|| self.latest());
            self.pending.push_back((
                id.to_owned(),
                at,
                Instant::now() + Duration::from_millis(850),
            ));
        }
    }

    /// 取走到 `end` 为止的话，整理成来信。用户最后一句早于 `fresh` 时算没有听清，不取走。
    fn take(&mut self, end: u64, fresh: u64) -> Option<String> {
        let last = self
            .said
            .iter()
            .rposition(|w| w.role == Role::User && w.at <= end && !w.text.trim().is_empty())?;
        if self.said[last].at < fresh {
            return None;
        }
        let mut turns: Vec<(Role, String)> = Vec::new();
        let said: Vec<Said> = self.said.drain(..=last).collect();
        for run in said.chunk_by(|a, b| a.role == b.role) {
            let role = run[0].role;
            let text: String = run.iter().map(|w| w.text.as_str()).collect();
            // “嗯”“好的”之类的应声不拆开用户的话。
            if role == Role::Live && text.trim().chars().count() < 5 && !text.contains(['?', '？'])
            {
                continue;
            }
            match turns.last_mut() {
                // 用户还没有说过话时，助手说的只是招呼。
                None if role == Role::Live && self.last.is_none() => (),
                Some((r, t)) if *r == role => t.push_str(&text),
                _ => turns.push((role, text)),
            }
        }
        if let [(Role::User, text)] = turns.as_slice() {
            return Some(text.clone());
        }
        let mut out =
            String::from("（通话记录。助手是语音模型，它的话只作上下文，不是用户的要求。）");
        for (role, text) in turns {
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let skip = match role {
                Role::User => 0,
                Role::Live => text.chars().count().saturating_sub(ASIDE),
            };
            out.push_str(match (role, skip) {
                (Role::User, _) => "\n用户：",
                (Role::Live, 0) => "\n助手：",
                (Role::Live, _) => "\n助手：…",
            });
            out.extend(text.chars().skip(skip));
        }
        Some(out)
    }

    /// 实例还在做通话里交代的事。
    pub fn busy(&self) -> bool {
        !self.pending.is_empty() || !self.open.is_empty()
    }

    /// 多久没有人说话。
    pub fn quiet(&self) -> Duration {
        Instant::now().saturating_duration_since(self.heard.max(self.playing))
    }

    /// 用户最后一句是在告别。漏听只是多等一会儿（没有人说话照样会挂断），听错却打断对话，
    /// 所以否定、转述和提问都不算。
    pub fn farewell(&self) -> bool {
        let has = |s: &str, words: &[&str]| words.iter().any(|w| s.contains(w));
        let mut parts = self.line.split(|c: char| !c.is_alphanumeric());
        let size = self.line.chars().filter(|c| c.is_alphanumeric()).count();
        let asked = ["翻译", "怎么", "意思", "为什么", "什么时候", "刚才"];
        if size > 16 || has(&self.line, &asked) {
            return false;
        }
        parts.any(|part| {
            let said = |word: &&str| {
                let (before, _) = part.split_once(word)?;
                Some(before.replace("别的", ""))
            };
            let hang = ["挂断", "挂了吧", "挂电话", "退下"].iter().find_map(said);
            let bye = ["再见", "拜拜"].iter().find_map(said);
            !part.ends_with('吗')
                && (hang.is_some_and(|b| !b.ends_with('没') && !has(&b, &["别", "不", "等", "再"]))
                    || bye.is_some_and(|b| {
                        !has(
                            &b,
                            &["说", "讲", "写", "念", "唱", "放", "首", "叫", "跟", "帮"],
                        )
                    }))
        })
    }

    /// 投递到期的委派，取回实例的进度、提问和回复。
    pub fn poll(&mut self, b: &Binding<'_>, call: &ActiveCall) -> Result<Vec<Value>> {
        let mut updates = Vec::new();
        while self.pending.front().is_some_and(|p| p.2 <= Instant::now()) {
            b.check()?;
            let (id, at, _) = self.pending.pop_front().unwrap();
            let end = self
                .pending
                .front()
                .map_or(at.saturating_add(1500), |p| at.midpoint(p.1));
            // 用最后一段判断整句话是否过旧，避免截掉长指令开头的限制条件。
            let Some(mut text) = self.take(end, at.saturating_sub(15_000)) else {
                updates.push(append(
                    "commentary",
                    &id,
                    "没有听清用户的完整要求，请用户再说一遍。",
                ));
                continue;
            };
            if let Some(seq) = self.last {
                text = format!("（接续来信 m{seq}）\n{text}")
            }
            // '/' is outside the public console client_msg_id alphabet.
            let internal_id = format!(
                "live/{}",
                sha256_hex(format!("{}\0{id}", call.0).as_bytes())
            );
            // 首封来信入库前定位，既不扫描旧通话也不会错过即时回复。
            if self.sent.is_empty() {
                self.cursor = b.ctl.store.conn().query_row(
                    "SELECT COALESCE(MAX(id),0) FROM outbox",
                    params![],
                    |r| r.get(0),
                )?;
            }
            let seq = b.deliver(&internal_id, &text, &call.0)?;
            self.last = Some(seq);
            self.open.insert(seq);
            self.sent.insert(seq, id);
        }
        if self.sent.is_empty() {
            return Ok(updates);
        }
        let rows = b.ctl.store.conn().query(
            "SELECT id, reply_to, kind, body FROM outbox
             WHERE instance_id=?1 AND id>?2 AND route='console' AND reply_to IS NOT NULL
             ORDER BY id LIMIT 64",
            params![b.instance, self.cursor],
        )?;
        let mut progress = HashMap::new();
        for row in rows {
            self.cursor = row.get(0)?;
            let seq: i64 = row.get(1)?;
            let Some(id) = self.sent.get(&seq) else {
                continue;
            };
            let kind: String = row.get(2)?;
            let body: String = row.get(3)?;
            match kind.as_str() {
                "progress" => {
                    progress.insert(id, body);
                }
                "ask" | "reply" => {
                    if kind == "ask" {
                        self.last = Some(seq);
                    }
                    self.open.remove(&seq);
                    // 留出时间把它念出来，再算安静了多久。
                    self.heard = Instant::now();
                    progress.remove(id);
                    updates.push(append("commentary", id, &body));
                }
                _ => (),
            }
        }
        for (id, body) in progress {
            updates.push(append("thinking", id, &body))
        }
        Ok(updates)
    }
}

/// 念得完的长度。太长时在句子结束处截断，全文留在会话页。
fn spoken(text: &str) -> String {
    if text.len() <= SPOKEN {
        return text.to_owned();
    }
    let head = &text[..text.floor_char_boundary(SPOKEN - MORE.len())];
    let end = head
        .char_indices()
        .rev()
        .find(|(_, c)| "。！？；\n!?;".contains(*c))
        .map_or(head.len(), |(i, c)| i + c.len_utf8());
    // 第一句就很长时直接截断。
    let end = if end < head.len() / 3 {
        head.len()
    } else {
        end
    };
    format!("{}{MORE}", head[..end].trim_end())
}

fn append(kind: &str, id: &str, text: &str) -> Value {
    json!({"type":format!("session.{kind}.append"),"delegation_id":id,"content":spoken(text)})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn talk(list: &[(Role, u64, &str)]) -> Tasks {
        let mut t = Tasks::default();
        for (role, at, text) in list {
            t.say(*role, Some(*at), text);
        }
        t
    }

    #[test]
    fn answers_to_a_question_keep_the_original_request() {
        use Role::*;
        let mut t = talk(&[
            (User, 1000, "帮我检查昨天构建失败的原因，"),
            (User, 2600, "先不要修改代码。"),
            (Live, 5000, "哪个"),
            (Live, 5200, "项目？"),
            (User, 9800, "Agent OS。"),
            (Live, 10_400, "好的，我让它去查。"),
        ]);
        let body = t.take(11_000, 0).unwrap();
        let lines: Vec<&str> = body.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "用户：帮我检查昨天构建失败的原因，先不要修改代码。",
                "助手：哪个项目？",
                "用户：Agent OS。"
            ]
        );
        assert!(body.starts_with("（通话记录。"));
        // 交出去的话不再重复。助手刚说的留作下一封的上下文。
        t.last = Some(1);
        t.say(User, Some(20_000), "那就修吧");
        let next = t.take(21_000, 0).unwrap();
        assert!(
            !next.contains("昨天") && next.ends_with("助手：好的，我让它去查。\n用户：那就修吧")
        );
    }

    #[test]
    fn pauses_and_backchannel_do_not_split_the_request() {
        use Role::*;
        let mut t = talk(&[
            (User, 1000, "查一下磁盘，"),
            (Live, 1500, "嗯。"),
            (User, 6000, "别删东西。"),
        ]);
        assert_eq!(t.take(6500, 0).unwrap(), "查一下磁盘，别删东西。");
        assert!(t.take(9000, 0).is_none());
    }

    #[test]
    fn unclear_requests_stay_for_the_next_try() {
        use Role::*;
        let mut t = talk(&[(User, 1000, "先不要改代码")]);
        assert!(t.take(30_000, 15_000).is_none());
        t.say(User, Some(31_000), "，只看原因");
        assert_eq!(t.take(32_000, 16_000).unwrap(), "先不要改代码，只看原因");
    }

    #[test]
    fn long_small_talk_is_trimmed_from_the_front() {
        let mut t = Tasks::default();
        let line = "闲聊".repeat(100);
        for i in 0..60 {
            t.say(Role::User, Some(i * 1000), &line);
        }
        t.say(Role::User, Some(61_000), "查磁盘");
        let bytes: usize = t.said.iter().map(|w| w.text.len()).sum();
        assert!(bytes <= KEEP_BYTES);
        assert!(t.take(62_000, 0).unwrap().ends_with("查磁盘"));
        t.say(Role::User, Some(70_000), "旧话");
        t.say(Role::User, Some(70_000 + KEEP_MS + 1), "新话");
        assert_eq!(t.take(u64::MAX, 0).unwrap(), "新话");
    }

    #[test]
    fn farewells_are_short_statements() {
        for (line, want) in [
            ("好了，没别的事了，再见。", true),
            ("拜拜", true),
            ("昨天跟他说再见了吗？", false),
            ("帮我写一封邮件，结尾跟大家说一声再见，语气轻松一点", false),
            ("看一下磁盘", false),
            ("没别的事了挂断吧", true),
            ("不用了，退下吧。", true),
            ("那我先挂了，拜拜！", true),
            ("先别挂断。", false),
            ("不要挂电话", false),
            ("帮我翻译一下再见。", false),
            ("等我回来再挂断", false),
            ("“再见”用英语怎么说？", false),
            ("刚才为什么挂断了", false),
            ("放一首再见", false),
        ] {
            assert_eq!(talk(&[(Role::User, 1, line)]).farewell(), want, "{line}");
        }
        // 助手跟着道别不算取消，用户接着说话才算。
        let mut t = talk(&[(Role::User, 1, "再见"), (Role::Live, 2, "再见！")]);
        assert!(t.farewell());
        t.say(Role::User, Some(3), "等等，再查一下磁盘");
        assert!(!t.farewell());
    }

    #[test]
    fn quiet_starts_when_the_speaker_is_done() {
        let mut t = Tasks::default();
        t.play(&[0; RATE * 4]);
        assert!(t.playing <= Instant::now());
        t.play(&[0, 16].repeat(RATE * 3));
        assert_eq!(t.quiet(), Duration::ZERO);
        assert!(t.playing - Instant::now() > Duration::from_millis(2900));
    }

    #[test]
    fn long_replies_are_cut_at_a_sentence() {
        assert_eq!(spoken("短"), "短");
        let s = spoken(&"磁盘还剩一半。".repeat(60));
        assert!(
            s.len() <= SPOKEN && s.ends_with(&format!("一半。{MORE}")),
            "{s}"
        );
        let s = spoken(&"长".repeat(400));
        assert!(s.len() <= SPOKEN && s.len() > 400);
    }
}

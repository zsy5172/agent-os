//! 模型循环的故障回归测试：真实 SQLite、假驱动、假模型，故障用临时触发器注入。

use std::sync::{Arc, RwLock};
use std::time::Duration;

use super::*;
use crate::runtime::provider::Usage;
use crate::testutil::{FakeModel, FakeSup, Fixture, fake_model, fixture};

struct Env {
    fx: Fixture,
    model: FakeModel,
    conn: ModelConnection,
    sup: Arc<FakeSup>,
    lp: AgentLoop,
}

async fn env() -> Env {
    let fx = fixture();
    let (model, conn) = fake_model(fx.dir.path()).await;
    let sup = Arc::new(FakeSup::default());
    let lp = AgentLoop {
        id: fx.id.clone(),
        epoch: fx.epoch,
        store: fx.store.clone(),
        sup: sup.clone(),
        client: Arc::new(Client::new().unwrap()),
        settings: Arc::new(Settings {
            models: RwLock::new(vec![conn.clone()]),
            foreground_timeout: Duration::from_secs(120),
            message_grace: Duration::from_secs(10),
            peer_limit: 60,
        }),
        native_rejected: Default::default(),
    };
    Env {
        fx,
        model,
        conn,
        sup,
        lp,
    }
}

#[test]
fn noop_scripts() {
    for s in [
        "exit 0",
        "#!/usr/bin/env bash\nset -euo pipefail\nexit 0\n",
        ": # 没有新的请求。",
        "cd /workspace\n\n# 等待\ntrue",
        "",
    ] {
        assert!(is_noop(s), "{s}");
    }
    for s in [
        "agent wait",
        ": > /workspace/log",
        "cd /tmp && rm -rf x",
        "set -e; make",
        "cd $(mktemp -d)",
        "exit 1",
        "true || reboot",
        "cat <<'EOF'\nexit 0\nEOF",
    ] {
        assert!(!is_noop(s), "{s}");
    }
}

#[test]
fn talk_scripts() {
    for s in [
        "#!/bin/bash\nprintf '%s\\n' '好的。'",
        "echo done # 完成",
        "set -e\ncd /workspace\necho \"第一行\n第二行 | > ;\"\nexit 0",
        "cat <<'EOF'\n$HOME | 摘要\nEOF",
        "printf '%s\\n' \\\n  'a'",
        "echo a\\ b",
    ] {
        assert!(is_talk(s), "{s}");
    }
    for s in [
        "agent wait",
        "exit 0",
        "echo $HOME",
        "echo \"$(date)\"",
        "echo hi > /workspace/a",
        "echo hi | agent reply --to m1",
        "echo hi; reboot",
        "printf ok\nls",
        "cat <<'EOF' > /etc/x\nhi\nEOF",
        "cat <<EOF\n$(id)\nEOF",
        "cat <<'EOF'\nhi\nEOF\nmake",
        "echo 'unterminated",
    ] {
        assert!(!is_talk(s), "{s}");
    }
}

impl Env {
    fn st(&self) -> super::super::store_ext::LoopState {
        self.fx.store.loop_state(&self.fx.id).unwrap()
    }
    fn inst(&self) -> Instance {
        self.fx.store.get_instance(&self.fx.id).unwrap()
    }
    fn built(&self) -> Built {
        context::build(&self.fx.store, &self.inst(), &self.st(), &self.conn).unwrap()
    }
    async fn compact(&self) -> Compact {
        let (inst, st, built) = (self.inst(), self.st(), self.built());
        self.lp
            .compact(&inst, &st, &self.conn, &built, CompactMode::Continued)
            .await
    }
    fn request_text(&self) -> String {
        self.built()
            .request
            .messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// 审查 P1：摘要请求在途时到达的来信既不在摘要里，也必须留在新窗口里。
#[tokio::test]
async fn message_arriving_during_compaction_stays_in_window() {
    let e = env().await;
    e.fx.message("a", "请整理示例日志。");
    e.model
        .summaries
        .lock()
        .unwrap()
        .push(Some("摘要：用户要求整理示例日志。".into()));
    let (store, id) = (e.fx.store.clone(), e.fx.id.clone());
    *e.model.on_summary.lock().unwrap() = Some(Box::new(move || {
        store
            .insert_inbound(&id, "console", "admin", "b", "先停下，改做示例报表。")
            .unwrap();
    }));
    e.compact().await;
    let st = e.st();
    let late = e.fx.store.recent_messages(&e.fx.id, 10).unwrap();
    let late = late
        .iter()
        .find(|r| r.payload["body"] == "先停下，改做示例报表。")
        .expect("in-flight message stored");
    assert!(
        late.seq > st.window_start,
        "in-flight message seq {} must be inside the new window (start {})",
        late.seq,
        st.window_start
    );
    assert!(e.request_text().contains("先停下，改做示例报表。"));
    assert!(
        e.request_text()
            .contains("[压缩摘要]\n用户要求整理示例日志。")
    );
}

/// 审查 P1：第二次压缩的摘要请求要带上第一次的摘要。
#[tokio::test]
async fn second_compaction_sees_previous_summary() {
    let e = env().await;
    e.fx.message("a", "长期目标：每天生成示例日报。");
    e.model.summaries.lock().unwrap().extend([
        Some("摘要：第一份，长期目标是每天生成示例日报。".to_string()),
        Some("摘要：第二份".to_string()),
    ]);
    e.compact().await;
    e.fx.message("b", "顺便把示例表格转成 CSV。");
    e.compact().await;
    let reqs = e.model.summary_requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[1].contains("第一份，长期目标是每天生成示例日报。"),
        "second summary request lost the first summary:\n{}",
        reqs[1]
    );
    assert!(reqs[1].contains("顺便把示例表格转成 CSV。"));
}

/// 还没有回复的来信，隔了几次压缩仍附着原文；回复过就不再带。截断的摘要也一样，且不重复。
#[tokio::test]
async fn unanswered_letters_survive_every_compaction() {
    let e = env().await;
    let task = e.fx.message("a", "每天九点生成日报，表头用“日期、金额”。");
    let done = e.fx.message("b", "几点了？");
    let compact = async |n: &str, summary: Option<&str>| {
        e.fx.message(n, "谢谢。");
        if let Some(s) = summary {
            e.model
                .summaries
                .lock()
                .unwrap()
                .push(Some(format!("摘要：{s}")));
        }
        e.compact().await;
        e.st().window_summary.unwrap()
    };
    let body = "表头用“日期、金额”";
    assert!(compact("c", Some("第一份")).await.contains(body));
    e.fx.store
        .record_outbound(&e.fx.id, "reply", &done.message_id, "九点")
        .unwrap();
    let sum = compact("d", Some("第二份")).await;
    assert!(sum.contains(body) && !sum.contains("几点了"), "{sum}");
    assert!(e.model.summary_requests()[1].contains(&task.message_id));
    // 两种摘要请求都失败，走确定性截断。
    let sum = compact("e", None).await;
    assert!(sum.contains("第二份"));
    assert_eq!(sum.matches(body).count(), 1, "{sum}");
    e.fx.store
        .record_outbound(&e.fx.id, "reply", &task.message_id, "已设好")
        .unwrap();
    let sum = compact("f", Some("第四份")).await;
    assert!(!sum.contains(body), "{sum}");
}

/// 审查 P1：摘要请求失败时，确定性截断也要继承上一份摘要。
#[tokio::test]
async fn fallback_summary_carries_previous_summary() {
    let e = env().await;
    e.fx.message("a", "长期目标：每天生成示例日报。");
    e.model
        .summaries
        .lock()
        .unwrap()
        .push(Some("摘要：第一份，长期目标是每天生成示例日报。".into()));
    e.compact().await;
    e.fx.message("b", "顺便把示例表格转成 CSV。");
    // 队列已空：第二次压缩的两种摘要请求都返回 400，走确定性截断。
    e.compact().await;
    let sum = e.st().window_summary.unwrap_or_default();
    assert!(
        sum.contains("第一份，长期目标是每天生成示例日报。"),
        "fallback summary lost the previous summary:\n{sum}"
    );
    assert!(sum.contains("顺便把示例表格转成 CSV。"));
}

/// 沿用对话的摘要请求前面与主请求完全相同（提示词缓存才能命中）；模型照旧写了脚本
/// 时，改发单独的摘要请求。
#[tokio::test]
async fn summary_continues_the_main_request_then_falls_back() {
    let e = env().await;
    e.fx.message("a", "请整理示例日志。");
    let main = e.built().request;
    e.model.summaries.lock().unwrap().extend([
        Some("agent wait".to_string()),
        Some("用户要整理示例日志。".to_string()),
    ]);
    e.compact().await;
    let sum = e.st().window_summary.unwrap();
    assert!(sum.starts_with("用户要整理示例日志。\n[还没有回复过的来信，原文]\n"));
    assert!(sum.contains("请整理示例日志。"), "来信原文附在后面");
    let reqs = e.model.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    let text =
        |r: &serde_json::Value, i: usize| r["messages"][i]["content"].as_str().unwrap().to_string();
    assert_eq!(text(&reqs[0], 0), main.system);
    assert!(text(&reqs[0], 1).starts_with(&main.messages[0].text));
    assert_ne!(text(&reqs[1], 0), main.system);
}

/// 原样输出只给产生它的路由重放，换了型号用中性内容；计入长度估计，压缩后清掉。
#[tokio::test]
async fn native_output_stays_with_its_route_and_window() {
    let mut e = env().await;
    // 比较附件的 token 开销，两条路由须使用同一种提示词。
    e.conn.bash_text_models.push("another-model".into());
    e.fx.message("a", "请整理示例日志。");
    let output =
        serde_json::json!({"role": "assistant", "content": "ls", "reasoning_content": "想"});
    let mut o = text("ls");
    if let Kind::Script(s) = &mut o.kind {
        s.native = Some(output.clone());
    }
    o.usage.output_tokens = Some(5000);
    let (st, b) = (e.st(), e.built());
    let retry = e.lp.finish(&e.inst(), &e.conn, st.decision, &b, o).await;
    assert!(retry.is_none());
    let sent = || {
        let b = e.built();
        let answer = b.request.messages.into_iter().nth(1).unwrap();
        assert_eq!(answer.text, "ls", "中性内容一直都在");
        (answer.native, b.tokens)
    };
    let (kept, tokens) = sent();
    assert_eq!(kept, Some(output));
    let set_model = |m: &str| {
        let conn = e.fx.store.conn();
        let sql = "UPDATE instances SET model=?1 WHERE id=?2";
        conn.execute(sql, [m, &e.fx.id]).unwrap();
    };
    let model = e.inst().model;
    set_model("another-model");
    let (none, fewer) = sent();
    assert_eq!(none, None);
    assert!(fewer + 4990 < tokens, "{fewer} {tokens}");
    set_model(&model);
    assert_eq!(sent().1, tokens);
    let summary = Some("摘要：整理示例日志。".to_string());
    e.model.summaries.lock().unwrap().push(summary);
    e.compact().await;
    let left =
        e.fx.store
            .native_outputs(&e.fx.id, &Route::new(&e.conn, &model));
    assert!(left.unwrap().is_empty());
}

/// 提供方暂时不可用时不丢上下文：窗口不动，退避后重来。
#[tokio::test]
async fn unavailable_provider_postpones_compaction() {
    let e = env().await;
    e.fx.message("a", "请整理示例日志。");
    *e.model.summary_error.lock().unwrap() = Some(503);
    let before = e.st().window_start;
    assert!(matches!(e.compact().await, Compact::Retry(_)));
    assert_eq!(e.st().window_start, before);
    assert!(e.st().window_summary.is_none());
}

/// 把答复打印在终端里：当场提醒；连续几次都只打印文字时不再请求。
#[tokio::test]
async fn talking_to_the_terminal_is_reminded_then_stopped() {
    let e = env().await;
    let m = e.fx.message("a", "示例端口是多少？");
    for n in 1..=TALK_LIMIT {
        let st = e.st();
        let b = e.built();
        let retry =
            e.lp.finish(&e.inst(), &e.conn, st.decision, &b, text("printf 8080"))
                .await;
        assert!(retry.is_none());
        let note = format!("[{} 还没有回复，对方看不到脚本的输出", m.message_id);
        assert_eq!(e.request_text().matches(&note).count(), 1);
        assert_eq!(
            e.sup.dispatched.lock().unwrap().len(),
            n.min(TALK_LIMIT - 1)
        );
    }
    assert_eq!(e.st().state, "waiting");
}

/// 用户来信没有回复时，第一次等待先提醒；没事可做的脚本也一样，提醒会叫醒模型。
#[tokio::test]
async fn waiting_without_reply_is_reminded_once() {
    let e = env().await;
    let m = e.fx.message("a", "示例端口是多少？");
    let think = async |body: &str| {
        let st = e.st();
        let b = context::build(&e.fx.store, &e.inst(), &st, &e.conn).unwrap();
        e.lp.finish(&e.inst(), &e.conn, st.decision, &b, text(body))
            .await
    };
    // 还没交给模型的来信不提醒。
    assert_eq!(e.fx.store.remind_unanswered(&e.fx.id, false).unwrap(), None);
    assert!(think("ls").await.is_none());
    assert!(e.st().delivered_seq >= m.timeline_seq);
    assert!(think("exit 0").await.is_none());
    let mid = &m.message_id;
    assert!(
        e.request_text()
            .contains(&format!("[{mid} 还没有回复，对方看不到脚本的输出"))
    );
    let has_wake = || {
        e.fx.store
            .has_wake_after(&e.fx.id, e.st().delivered_seq)
            .unwrap()
    };
    assert!(has_wake());
    // 提醒过一次就不再拦。
    assert!(think("exit 0").await.is_none());
    assert_eq!(
        e.sup.dispatched.lock().unwrap().len(),
        2,
        "刚收到提醒时照常执行"
    );
    assert!(think("exit 0").await.is_none());
    assert!(!has_wake());
    assert_eq!(e.st().state, "waiting");

    // 新的来信重新提醒；回复过就不提醒。
    let n = e.fx.message("b", "再说一遍。");
    assert!(think("ls").await.is_none());
    let t =
        e.fx.store
            .remind_unanswered(&e.fx.id, false)
            .unwrap()
            .unwrap();
    assert!(t.contains(&format!("agent reply --to {}", n.message_id)));
    let k = e.fx.message("c", "谢谢。");
    assert!(think("true").await.is_none());
    e.fx.store
        .record_outbound_keyed(&e.fx.id, "reply", &k.message_id, "不客气", None)
        .unwrap();
    assert_eq!(e.fx.store.remind_unanswered(&e.fx.id, false).unwrap(), None);
}

/// 提醒之后写错了回复命令（正文写成参数），同一段脚本里的 `agent wait` 再拦一次；之后
/// 单独等待照常放行。
#[tokio::test]
async fn unsent_reply_is_reminded_again() {
    let e = env().await;
    let m = e.fx.message("a", "示例端口是多少？");
    let mid = &m.message_id;
    let run = async |body: &str| {
        let st = e.st();
        let b = context::build(&e.fx.store, &e.inst(), &st, &e.conn).unwrap();
        assert!(
            e.lp.finish(&e.inst(), &e.conn, st.decision, &b, text(body))
                .await
                .is_none()
        );
        // 脚本里的 `agent wait` 走到这里。
        e.fx.store.remind_unanswered(&e.fx.id, false).unwrap()
    };
    let first = run("ls\nagent wait").await.unwrap();
    assert!(first.contains("对方看不到脚本的输出"), "{first}");
    assert!(
        first.contains(&format!("agent reply --to {mid} <<'EOF'")),
        "{first}"
    );
    let wrong = format!("agent reply --to {mid} \"端口是 8080\"\nagent wait");
    for _ in 0..2 {
        let again = run(&wrong).await.unwrap();
        assert!(again.contains("刚才的回复没有发出去"), "{again}");
        assert_eq!(e.fx.store.remind_unanswered(&e.fx.id, false).unwrap(), None);
    }
    assert_eq!(run("agent wait").await, None);
}

/// 回答里没有可执行的内容（26）：最近的来信没有回复时提醒一次并再请求，之后不再请求。
#[tokio::test]
async fn unexecuted_answer_is_reminded_once() {
    let e = env().await;
    let answer = async |commentary: Option<&str>| {
        let st = e.st();
        let b = context::build(&e.fx.store, &e.inst(), &st, &e.conn).unwrap();
        let mut o = text("");
        o.kind = Kind::Empty;
        o.commentary = commentary.map(str::to_string);
        e.lp.finish(&e.inst(), &e.conn, st.decision, &b, o).await
    };
    let has_wake = || {
        e.fx.store
            .has_wake_after(&e.fx.id, e.st().delivered_seq)
            .unwrap()
    };
    // 没有正文和工具调用。
    let m = e.fx.message("a", "示例端口是多少？");
    assert!(answer(None).await.is_none());
    let t = e.request_text();
    let want = format!(
        "[{} 还没有回复。刚才的回答没有可执行的内容，也没有发出最终回复",
        m.message_id
    );
    assert!(t.contains(&want), "{t}");
    assert!(
        !t.contains("说明文字（commentary）") && !t.contains("8080"),
        "{t}"
    );
    assert!(has_wake());
    assert!(answer(None).await.is_none());
    assert!(!has_wake(), "同一封来信只提醒一次");
    assert_eq!(e.st().state, "waiting");

    // 文本模式只有说明文字：注明没有执行，也提醒。
    e.fx.message("b", "记到文件里。");
    assert!(answer(Some("echo 8080 > port")).await.is_none());
    let t = e.request_text();
    assert_eq!(t.matches(COMMENTARY_NOTE).count(), 1, "{t}");
    assert_eq!(t.matches("没有可执行的内容").count(), 2, "{t}");
    assert!(has_wake());
    assert!(e.sup.dispatched.lock().unwrap().is_empty());
}

/// 文本模式的说明文字没有执行，注明在脚本后面；空白和工具模式不注明（26）。
#[tokio::test]
async fn commentary_is_noted_after_the_script() {
    let e = env().await;
    e.fx.message("a", "示例");
    let run = async |conn: &ModelConnection, commentary: &str| {
        let st = e.st();
        let b = context::build(&e.fx.store, &e.inst(), &st, conn).unwrap();
        let mut o = text("ls");
        o.commentary = Some(commentary.into());
        assert!(
            e.lp.finish(&e.inst(), conn, st.decision, &b, o)
                .await
                .is_none()
        );
        let text = e.built().request.messages.last().unwrap().text.clone();
        let job = e.sup.dispatched.lock().unwrap().last().unwrap().0.clone();
        e.fx.store
            .job_top_exit(&e.fx.id, &job, Some(0), None, 0, false)
            .unwrap();
        text
    };
    let note = format!("[{COMMENTARY_NOTE}]\n");
    assert!(!run(&e.conn, " \n").await.contains(&note));
    let mut tool = e.conn.clone();
    tool.bash_text_models.clear();
    assert!(!run(&tool, "先看看目录").await.contains(&note));
    let last = run(&e.conn, "先看看目录").await;
    assert!(last.starts_with(&note), "{last}");
    assert!(!last.contains("先看看目录"));
}

/// 生成期间写入的记录排到这条脚本的结果后面，前文和生成时逐字节相同（26）。
#[tokio::test]
async fn records_written_while_generating_follow_the_result() {
    let e = env().await;
    let round = async |during: &str| {
        let st = e.st();
        let before = context::build(&e.fx.store, &e.inst(), &st, &e.conn).unwrap();
        if !during.is_empty() {
            let notice = json!({"kind": "notice", "text": during});
            e.fx.store
                .record_system(&e.fx.id, notice, true, true)
                .unwrap();
        }
        assert!(
            e.lp.finish(&e.inst(), &e.conn, st.decision, &before, text("ls"))
                .await
                .is_none()
        );
        before.request.messages
    };
    let finish = |job: &str| {
        e.fx.store
            .append_job_output(&e.fx.id, job, 1, "stdout", b"a.txt\n")
            .unwrap();
        e.fx.store
            .job_top_exit(&e.fx.id, job, Some(0), None, 1, false)
            .unwrap();
    };
    e.fx.message("a", "示例");
    let mut sent = Vec::new();
    for during in ["", "后台任务结束", ""] {
        sent.push(round(during).await);
        let job = e.sup.dispatched.lock().unwrap().last().unwrap().0.clone();
        finish(&job);
    }
    sent.push(e.built().request.messages);
    for w in sent.windows(2) {
        let n = w[0].len();
        assert_eq!(w[0][..], w[1][..n], "前文变了");
        assert_eq!(w[1].len(), n + 2);
    }
    let after = &sent[2].last().unwrap().text;
    let (out, late) = (after.find("a.txt"), after.find("后台任务结束"));
    assert!(out.is_some() && out < late, "{after}");

    // 还没有结果时排在窗口末尾；管理端的顺序不变。
    round("又一个任务结束").await;
    let msgs = e.built().request.messages;
    assert!(msgs.last().unwrap().text.starts_with("[又一个任务结束]"));
    let rows = e.fx.store.window_rows(&e.fx.id, 0, i64::MAX).unwrap();
    assert!(rows.windows(2).all(|w| w[0].seq < w[1].seq));
}

/// 附件被拒时一类一类去掉，留下能用的；看不出原因的 400 去掉附件后成功才算附件的问题。
#[tokio::test]
async fn rejected_media_goes_one_kind_at_a_time() {
    use crate::media::Kind::{Audio, Image, Pdf};
    use serde_json::Value;
    let mut e = env().await;
    let all = vec![Image, Audio, Pdf];
    e.conn.media.insert("fake-model".into(), all);
    *e.lp.settings.models.write().unwrap() = vec![e.conn.clone()];
    e.fx.message("a", "看这三个文件。");
    let attach = |mime: &str, bytes: &[u8]| {
        let digest = crate::util::sha256_hex(bytes);
        let p = json!({"digest": digest, "path": "f", "mime": mime, "bytes": bytes.len(), "seconds": 1});
        let (store, id) = (&e.fx.store, &e.fx.id);
        store
            .record_media(id, e.fx.epoch, &digest, Some(bytes), p)
            .unwrap()
            .seq
    };
    let has = |r: &Value| {
        let r = r.to_string();
        ["image_url", "input_audio", "file"].map(|t| r.contains(&format!("\"type\":\"{t}\"")))
    };
    let step = async || {
        let mut rx = e.fx.store.subscribe();
        let before = e.model.requests.lock().unwrap().len();
        e.lp.think(&mut rx).await;
        let all = e.model.requests.lock().unwrap();
        all[before..].iter().map(has).collect::<Vec<_>>()
    };
    let refuse = |f: fn([bool; 3]) -> Option<(u16, &'static str)>| {
        *e.model.refuse.lock().unwrap() = Some(Box::new(move |r| f(has(r))));
    };
    let rejected = || {
        let start = e.st().window_start;
        let mut ids: Vec<i64> = (e.fx.store)
            .rejected_media(&e.fx.id, start, "fake", "fake-model")
            .unwrap()
            .into_keys()
            .collect();
        ids.sort();
        ids
    };

    // 点名录音：只去掉录音。
    let image = attach("image/png", b"image");
    let audio = attach("audio/wav", b"audio");
    let pdf = attach("application/pdf", b"pdf");
    refuse(|[_, audio, _]| audio.then_some((400, "Audio input is not supported by this model.")));
    assert_eq!(step().await, [[true, true, true], [true, false, true]]);
    assert_eq!(rejected(), [audio]);

    // 说明看不出原因：新的一起去掉，成功后记为被拒，带过的留着。
    let more = attach("audio/wav", b"more");
    e.fx.message("b", "再听一段。");
    refuse(|[_, audio, _]| audio.then_some((400, "Bad request")));
    assert_eq!(step().await, [[true, true, true], [true, false, true]]);
    assert_eq!(rejected(), [audio, more]);

    // 去掉后照样失败：不是附件的问题，不记为被拒。
    attach("audio/wav", b"other");
    e.fx.message("c", "还有一段。");
    refuse(|_| Some((400, "Invalid value for temperature.")));
    assert_eq!(step().await, [[true, true, true], [true, false, true]]);
    assert_eq!(rejected(), [audio, more]);
    let failed =
        e.fx.store
            .timeline_page(&e.fx.id, None, Some(0), 200)
            .unwrap();
    let last = failed.iter().rfind(|r| r.kind == "generation").unwrap();
    assert_eq!(last.payload["status"], "error");
    assert!(last.payload["error"].to_string().contains("temperature"));
    assert!(image < audio && audio < pdf);

    // 图片先前成功带过，只有新录音没带过。这次明确拒绝图片，录音仍须保留。
    e.fx.message("d", "再试一次。");
    refuse(|[image, _, _]| image.then_some((400, "Image input is not supported.")));
    assert_eq!(step().await, [[true, true, true], [false, true, true]]);
    assert_eq!(rejected(), [image, audio, more]);
}

fn text(s: &str) -> Outcome {
    Outcome::plain(s, Usage::default())
}

/// 审查 P1：脚本记录写入失败时，来信不能被标为已交付，也不能留下半个生成。
#[tokio::test]
async fn failed_dispatch_record_does_not_consume_messages() {
    let e = env().await;
    let m = e.fx.message("a", "请列出示例目录。");
    let st = e.st();
    let built = context::build(&e.fx.store, &e.inst(), &st, &e.conn).unwrap();
    assert!(built.upto >= m.timeline_seq);
    e.fx.fail_inserts("scripts");
    let retry =
        e.lp.finish(
            &e.inst(),
            &e.conn,
            st.decision,
            &built,
            text("ls /workspace"),
        )
        .await;
    assert!(retry.is_some(), "store failure should back off and retry");
    let after = e.st();
    assert!(
        after.delivered_seq < m.timeline_seq,
        "message marked delivered (delivered_seq {}) although no script was saved",
        after.delivered_seq
    );
    assert_eq!(
        e.fx.count("SELECT COUNT(*) FROM scripts WHERE instance_id=?1"),
        0
    );
    assert_eq!(
        e.fx.count("SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='generation'"),
        0
    );
    assert!(e.sup.dispatched.lock().unwrap().is_empty());

    // 存储恢复后同一批记录重新生成、派发，交付位置才推进。
    e.fx.heal("scripts");
    let st = e.st();
    let built = context::build(&e.fx.store, &e.inst(), &st, &e.conn).unwrap();
    let retry =
        e.lp.finish(
            &e.inst(),
            &e.conn,
            st.decision,
            &built,
            text("ls /workspace"),
        )
        .await;
    assert!(retry.is_none());
    assert!(e.st().delivered_seq >= m.timeline_seq);
    assert_eq!(e.sup.dispatched.lock().unwrap().len(), 1);
    assert_eq!(
        e.fx.count("SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='generation'"),
        1
    );
}

/// 决策代号已变（例如停机）时不派发，也不推进交付位置。
#[tokio::test]
async fn stale_decision_does_not_consume_messages() {
    let e = env().await;
    let m = e.fx.message("a", "请列出示例目录。");
    let st = e.st();
    let built = context::build(&e.fx.store, &e.inst(), &st, &e.conn).unwrap();
    e.fx.store.bump_decision(&e.fx.id).unwrap();
    let retry =
        e.lp.finish(
            &e.inst(),
            &e.conn,
            st.decision,
            &built,
            text("ls /workspace"),
        )
        .await;
    assert!(retry.is_none());
    assert!(e.st().delivered_seq < m.timeline_seq);
    assert!(e.sup.dispatched.lock().unwrap().is_empty());
    assert_eq!(
        e.fx.count("SELECT COUNT(*) FROM scripts WHERE instance_id=?1"),
        0
    );
}

/// 审查 P2：没有 Retry-After 时按 5 秒起翻倍退避，上限 10 分钟；有 Retry-After 时按它等待。
#[test]
fn retry_backoff_grows_and_honours_retry_after() {
    let mut b = RETRY_MIN;
    let mut seen = Vec::new();
    for _ in 0..9 {
        seen.push(retry_delay(None, b).as_secs());
        b = next_backoff(b);
    }
    assert_eq!(seen, vec![5, 10, 20, 40, 80, 160, 320, 600, 600]);
    assert_eq!(
        retry_delay(Some(Duration::from_secs(60)), RETRY_MIN),
        Duration::from_secs(60)
    );
    assert_eq!(
        retry_delay(Some(Duration::from_secs(1)), RETRY_MIN),
        RETRY_MIN
    );
    assert_eq!(
        retry_delay(Some(Duration::from_secs(3600)), RETRY_MIN),
        RETRY_MAX
    );
}

#[tokio::test]
async fn stopped_instance_cancels_compaction_in_flight() {
    let e = env().await;
    e.fx.message("a", "summary input");
    *e.model.summary_delay.lock().unwrap() = Duration::from_secs(30);
    let (store, id) = (e.fx.store.clone(), e.fx.id.clone());
    *e.model.on_summary.lock().unwrap() = Some(Box::new(move || {
        store.set_enabled(&id, false).unwrap();
        store.set_state(&id, "stopped", None).unwrap();
    }));
    let before = e.st().window_start;
    tokio::time::timeout(Duration::from_secs(3), e.compact())
        .await
        .expect("stopped instance must not wait for provider response");
    assert_eq!(e.st().window_start, before);
    assert_eq!(e.model.summary_requests().len(), 1);
}

/// 响应与来信同时就绪，select 先取到响应时仍须在提交点取消，原来信留给下一次请求。
#[tokio::test]
async fn inbound_wins_race_with_a_ready_response() {
    let e = env().await;
    let first = e.fx.message("a", "列目录");
    let st = e.st();
    let built = e.built();
    e.fx.message("b", "停下");
    e.lp.finish(&e.inst(), &e.conn, st.decision, &built, text("ls"))
        .await;
    assert!(e.sup.dispatched.lock().unwrap().is_empty());
    assert_eq!(e.st().decision, st.decision + 1);
    assert!(e.st().delivered_seq < first.timeline_seq);
    let rows =
        e.fx.store
            .window_rows(&e.fx.id, built.upto, i64::MAX)
            .unwrap();
    let last = rows.last().unwrap();
    assert_eq!(last.kind, "generation");
    assert_eq!(last.payload["status"], "cancelled");

    // 新一轮已经开始，旧请求的截断、拒绝或空回答也不能推进交付位置。
    let mut truncated = text("");
    truncated.kind = Kind::Truncated;
    e.lp.finish(&e.inst(), &e.conn, st.decision, &built, truncated)
        .await;
    assert_eq!(e.st().decision, st.decision + 1);
    assert!(e.st().delivered_seq < first.timeline_seq);
    assert_eq!(e.fx.store.latest_timeline_seq(&e.fx.id).unwrap(), last.seq);
}

#[tokio::test]
async fn snapshot_failure_cannot_send_an_unrecorded_request() {
    let e = env().await;
    e.fx.message("a", "测试记忆");
    e.fx.fail_inserts("memory_snapshots");
    let mut rx = e.fx.store.subscribe();
    assert!(e.lp.think(&mut rx).await.is_some());
    assert!(e.model.requests.lock().unwrap().is_empty());
    assert_eq!(e.st().window_snapshot, None);
    e.fx.heal("memory_snapshots");
    assert!(e.lp.think(&mut rx).await.is_none());
    assert!(e.st().window_snapshot.is_some());
}

#[tokio::test]
async fn failed_compaction_write_does_not_advance_or_dispatch() {
    let e = env().await;
    e.fx.message("a", "测试压缩");
    e.model
        .summaries
        .lock()
        .unwrap()
        .push(Some("摘要：压缩测试".into()));
    e.fx.fail_inserts("timeline");
    assert!(matches!(e.compact().await, Compact::Retry(_)));
    assert_eq!(e.st().window_start, 0);
    assert!(e.st().window_summary.is_none());
    assert!(e.sup.dispatched.lock().unwrap().is_empty());
}

#[tokio::test]
async fn second_overflow_keeps_original_letters_and_job_cursors_without_another_request() {
    let e = env().await;
    e.fx.message("a", "保留原始要求");
    e.fx.store
        .job_started(&e.fx.id, "j1", "script", "echo")
        .unwrap();
    e.fx.store
        .append_job_output(&e.fx.id, "j1", 1, "stdout", b"x")
        .unwrap();
    *e.model.refuse.lock().unwrap() = Some(Box::new(|_| Some((400, "prompt is too long"))));
    e.model
        .summaries
        .lock()
        .unwrap()
        .push(Some("摘要过长".repeat(4000)));
    let mut rx = e.fx.store.subscribe();
    assert!(e.lp.think(&mut rx).await.is_none());
    assert_eq!(e.model.requests.lock().unwrap().len(), 3);
    let requests = e.model.summary_requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("j1(cursor=1)"));
    let summary = e.st().window_summary.unwrap();
    assert!(summary.contains("保留原始要求"));
    assert!(summary.contains("j1(cursor=1)"));
    assert!(!summary.contains("摘要过长"));
    assert_eq!(e.st().state, "waiting");
    assert!(e.sup.dispatched.lock().unwrap().is_empty());
}

async fn tool_env() -> Env {
    let mut e = env().await;
    e.conn.bash_text_models.clear();
    *e.lp.settings.models.write().unwrap() = vec![e.conn.clone()];
    e
}

impl Env {
    async fn reply(&self, b: &Built, decision: i64) -> Option<Retry> {
        let mut o = text("");
        o.kind = Kind::Reply {
            text: "cat result".into(),
            phase: Some("final_answer".into()),
        };
        self.lp
            .finish(&self.inst(), &self.conn, decision, b, o)
            .await
    }

    fn out_count(&self) -> i64 {
        self.fx
            .count("SELECT COUNT(*) FROM outbox WHERE instance_id=?1")
    }

    fn generation(&self) -> serde_json::Value {
        self.fx
            .store
            .window_rows(&self.fx.id, 0, i64::MAX)
            .unwrap()
            .into_iter()
            .rfind(|r| r.kind == "generation")
            .unwrap()
            .payload
    }

    fn receive_from_peer(&self, from: &str, kind: &str) -> crate::manage::peers::Delivered {
        use crate::manage::peers::{Outgoing, deliver_tx};
        let mut conn = self.fx.store.conn();
        let tx = conn.transaction().unwrap();
        let m = Outgoing {
            from,
            target: &self.fx.id,
            kind,
            reply_to: None,
            body: "看看结果。",
            key: kind,
        };
        let w = deliver_tx(&tx, &m, 0, crate::store::OutboundOrigin::Explicit).unwrap();
        tx.commit().unwrap();
        w.delivered
    }
}

/// 假模型的完整回答恰好是一条命令，工具模式下只能原文发送，随后等新事件。
#[tokio::test]
async fn native_reply_is_text_and_waits_after_sending() {
    let e = tool_env().await;
    let m = e.fx.message("a", "写一下等待命令");
    let mut rx = e.fx.store.subscribe();
    assert!(e.lp.think(&mut rx).await.is_none());
    assert!(e.sup.dispatched.lock().unwrap().is_empty());
    let st = e.st();
    assert_eq!(st.state, "waiting");
    assert!(
        !e.fx
            .store
            .has_wake_after(&e.fx.id, st.delivered_seq)
            .unwrap()
    );
    let rows =
        e.fx.store
            .window_rows(&e.fx.id, m.timeline_seq, i64::MAX)
            .unwrap();
    let out = &rows
        .iter()
        .find(|r| r.kind == "message.out")
        .unwrap()
        .payload;
    assert_eq!(out["body"], "agent wait");
    assert_eq!(out["auto"], true);
    assert!(out.get("request_id").is_none());
    assert_eq!(out["reply_to"], m.message_id);
    assert_eq!(out["route"], "console");
    let g = e.generation();
    assert_eq!(g["status"], "ok");
    assert_eq!(g["final_answer"], out["body"]);
    assert_eq!(g["auto_reply_to"], m.message_id);
    assert_eq!(g["out_id"], out["out_id"]);
    assert_eq!(g["delivered"], true);
    assert_eq!(e.out_count(), 1);
}

#[tokio::test]
async fn native_reply_resumes_after_tool_and_preserves_gateway_route() {
    let e = tool_env().await;
    let (s, id) = (&e.fx.store, &e.fx.id);
    let m = s
        .insert_inbound(id, "gateway", "visitor", "abc", "查看文件")
        .unwrap();
    let mut tool = text("ls");
    if let Kind::Script(script) = &mut tool.kind {
        script.call = Some("tool-1".into());
    }
    tool.text = Some("先看看".into());
    e.lp.finish(&e.inst(), &e.conn, e.st().decision, &e.built(), tool)
        .await;
    assert_eq!(e.out_count(), 0);
    s.job_top_exit(id, "j1", Some(0), None, 0, false).unwrap();
    let b = e.built();
    assert!(!b.had_wake);
    assert!(e.reply(&b, e.st().decision).await.is_none());
    assert_eq!(e.generation()["auto_reply_to"], m.message_id);
    assert_eq!(e.fx.count("SELECT COUNT(*) FROM outbox WHERE instance_id=?1 AND route='gateway' AND status='queued'"), 1);
}

#[tokio::test]
async fn native_reply_targets_only_the_latest_letter_and_respects_asks() {
    let e = tool_env().await;
    e.fx.message("old", "前一位用户");
    for kind in ["reply", "ask", "progress"] {
        let m = e.fx.message(kind, "最新来信");
        let b = e.built();
        e.fx.store
            .record_outbound(&e.fx.id, kind, &m.message_id, "显式发送")
            .unwrap();
        assert!(e.reply(&b, e.st().decision).await.is_none());
        let g = e.generation();
        assert_eq!(g["auto_reply_to"], m.message_id);
        assert_eq!(g["delivered"], kind == "progress");
        if kind != "progress" {
            assert_eq!(g["reason"], "explicit_reply");
        }
    }
    assert_eq!(e.out_count(), 4);
}

#[tokio::test]
async fn native_reply_after_empty_reminder_keeps_target_but_other_wakes_clear_it() {
    let e = tool_env().await;
    let (s, id) = (&e.fx.store, &e.fx.id);
    let m = e.fx.message("a", "请回答");
    let mut empty = text("");
    empty.kind = Kind::Empty;
    e.lp.finish(&e.inst(), &e.conn, e.st().decision, &e.built(), empty)
        .await;
    assert!(e.built().had_wake);
    e.reply(&e.built(), e.st().decision).await;
    assert_eq!(e.generation()["auto_reply_to"], m.message_id);
    assert_eq!(e.out_count(), 1);
    e.fx.message("b", "另一封来信");
    for kind in ["schedule", "notice", "booted", "job"] {
        if kind == "job" {
            s.job_started(id, "j1", "script", "ls").unwrap();
            s.job_top_exit(id, "j1", Some(0), None, 0, false).unwrap();
        } else {
            s.record_system(id, json!({"kind":kind,"text":"到时间"}), true, true)
                .unwrap();
        }
        assert!(e.reply(&e.built(), e.st().decision).await.is_none());
        assert_eq!(e.generation()["reason"], "no_target");
        assert_eq!(e.out_count(), 1);
    }
}

/// 回答没有发出去时模型要知道：委派出去的事办完了，它把结果直接写成回答，用户却收不到。
/// 每次唤醒只提醒一次，提醒里写明能回复哪一封。
#[tokio::test]
async fn native_reply_without_a_reader_is_reported_once() {
    let e = tool_env().await;
    let (s, id) = (&e.fx.store, &e.fx.id);
    let has_wake = || s.has_wake_after(id, e.st().delivered_seq).unwrap();
    // 没有任何来信可以回复：不提醒。
    s.record_system(id, json!({"kind":"schedule","text":"到时间"}), true, true)
        .unwrap();
    e.reply(&e.built(), e.st().decision).await;
    assert!(!has_wake());

    let boss = e.fx.manager();
    let m = e.fx.message("a", "查一下两边的磁盘");
    for answered in [false, true] {
        if answered {
            s.record_outbound(id, "reply", &m.message_id, "已经在查")
                .unwrap();
            let due = json!({"kind":"schedule","text":"到时间"});
            s.record_system(id, due, true, true).unwrap();
        } else {
            e.receive_from_peer(&boss, "reply");
        }
        e.reply(&e.built(), e.st().decision).await;
        let g = e.generation();
        assert_eq!(
            (&g["reason"], &g["reminded"]),
            (&json!("no_target"), &json!(true))
        );
        assert!(has_wake());
        let b = e.built();
        let n = b.request.messages.len();
        assert_eq!(b.request.messages[n - 2].text, "cat result");
        assert_eq!(
            b.request.messages[n - 2].phase.as_deref(),
            Some("final_answer")
        );
        let notice = &b.request.messages[n - 1].text;
        let to = format!("agent reply --to {} <<'EOF'", m.message_id);
        assert!(
            notice.contains("没有发给任何人") && notice.contains(&to),
            "{notice}"
        );
        // 提醒之后仍直接写回答，不再提醒，也不列进后面的请求。
        e.reply(&b, e.st().decision).await;
        assert_eq!(e.generation()["reason"], "no_target");
        assert!(e.generation().get("reminded").is_none());
        assert!(!has_wake());
        assert_eq!(e.built().request.messages.len(), n);
    }
}

/// 几个人同时在等回复时不猜收件人。生成期间到的来信在请求里排到脚本结果后面，模型看到的最后
/// 一封和时间线上的最后一封可以不是同一封。
#[tokio::test]
async fn native_reply_never_guesses_between_people() {
    let e = tool_env().await;
    let (s, id) = (&e.fx.store, &e.fx.id);
    let boss = e.fx.manager();
    let user = e.fx.message("a", "先看看目录");
    let run = async |during: &dyn Fn() -> String, after: &dyn Fn(), job: &str| {
        let b = e.built();
        let other = during();
        let mut tool = text("ls");
        if let Kind::Script(script) = &mut tool.kind {
            script.call = Some(format!("tool-{job}"));
        }
        e.lp.finish(&e.inst(), &e.conn, e.st().decision, &b, tool)
            .await;
        after();
        s.job_top_exit(id, job, Some(0), None, 0, false).unwrap();
        other
    };
    let from_boss = || e.receive_from_peer(&boss, "ask").message_id.unwrap();
    let again = || {
        e.fx.message("b", "顺便看看磁盘");
    };
    let task = run(&from_boss, &again, "j1").await;
    let seen = e.request_text();
    assert!(seen.find("看看结果").unwrap() > seen.find("顺便看看磁盘").unwrap());
    e.reply(&e.built(), e.st().decision).await;
    let g = e.generation();
    assert_eq!(
        (&g["reason"], &g["delivered"]),
        (&json!("ambiguous"), &json!(false))
    );
    assert_eq!(e.out_count(), 0);
    let notice = e.request_text();
    assert!(
        notice.contains(&format!("{}、{task}", user.message_id)),
        "{notice}"
    );

    // 先单独回复了后来的那一封，再直接写回答：不能当成重复的答复悄悄丢掉。
    s.record_outbound(id, "ask", &task, "哪个目录？").unwrap();
    let late = e.receive_from_peer(&boss, "send").message_id.unwrap();
    s.record_outbound(id, "reply", &late, "好").unwrap();
    e.reply(&e.built(), e.st().decision).await;
    let g = e.generation();
    assert_eq!(
        (&g["reason"], &g["reminded"]),
        (&json!("explicit_reply"), &json!(true))
    );
    assert!(
        e.request_text()
            .contains(&format!("最近的来信已经回复过，{}、", user.message_id))
    );

    // 停下来之后的新来信只有一个人，照常直接回复；同一个人连着写的几封也一起答复。
    e.fx.message("c", "还有内存");
    let last = e.fx.message("d", "还有温度");
    e.reply(&e.built(), e.st().decision).await;
    let g = e.generation();
    assert_eq!(
        (&g["auto_reply_to"], &g["delivered"]),
        (&json!(last.message_id), &json!(true))
    );
}

#[tokio::test]
async fn native_reply_transaction_retries_and_ignores_stale_results() {
    let e = tool_env().await;
    let (s, id) = (&e.fx.store, &e.fx.id);
    let m = e.fx.message("a", "第一条");
    let (b, d) = (e.built(), e.st().decision);
    e.fx.fail_inserts("outbox");
    assert!(e.reply(&b, d).await.is_some());
    e.fx.heal("outbox");
    assert!(e.st().delivered_seq < m.timeline_seq);
    assert_eq!(s.latest_timeline_seq(id).unwrap(), b.upto);
    e.fx.message("b", "第二条");
    assert!(e.reply(&b, d).await.is_none());
    assert_eq!(e.generation()["status"], "cancelled");
    assert!(e.generation().get("final_answer").is_none());
    assert_eq!(e.st().decision, d + 1);
    let fresh = e.built();
    assert!(e.reply(&fresh, d).await.is_none());
    assert_eq!(e.out_count(), 0);
    assert!(e.st().delivered_seq < m.timeline_seq);
    assert!(e.reply(&fresh, d + 1).await.is_none());
    assert!(e.reply(&fresh, d + 1).await.is_none());
    assert_eq!(e.out_count(), 1);
    assert_eq!(e.st().delivered_seq, fresh.upto);
    e.fx.message("c", "停机");
    assert!(e.reply(&fresh, d + 1).await.is_none());
    assert_eq!(e.st().decision, d + 1, "重到的结果不能取消下一轮");
    let b = e.built();
    s.conn()
        .execute("UPDATE instances SET enabled=0 WHERE id=?1", [id])
        .unwrap();
    e.reply(&b, d + 1).await;
    assert_eq!(e.st().delivered_seq, fresh.upto);
    assert_eq!(e.out_count(), 1);
}

#[tokio::test]
async fn native_reply_peer_during_generation_remains_for_next_turn() {
    let e = tool_env().await;
    let boss = e.fx.manager();
    let user = e.fx.message("a", "先回复用户");
    let b = e.built();
    let task = e.receive_from_peer(&boss, "send");
    let d = e.st().decision;
    assert!(e.reply(&b, d).await.is_none());
    assert_eq!(e.generation()["auto_reply_to"], user.message_id);
    assert!(e.built().had_wake);
    assert!(e.reply(&e.built(), d).await.is_none());
    assert_eq!(e.generation()["auto_reply_to"], task.message_id.unwrap());
    let incoming = e.fx.store.recent_messages(&boss, 5).unwrap();
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].payload["reply_ref"], task.out_id);
    assert_eq!(incoming[0].payload["body"], "cat result");
    e.fx.message("b", "另一条");
    e.receive_from_peer(&boss, "reply");
    e.reply(&e.built(), d).await;
    assert_eq!(e.generation()["reason"], "no_target");
    assert_eq!(e.out_count(), 2);
}

#[tokio::test]
async fn native_reply_obeys_peer_limit() {
    let mut e = tool_env().await;
    Arc::get_mut(&mut e.lp.settings).unwrap().peer_limit = 1;
    let boss = e.fx.manager();
    e.receive_from_peer(&boss, "ask");
    let mut rx = e.fx.store.subscribe();
    assert!(e.reply(&e.built(), e.st().decision).await.is_none());
    let g = e.generation();
    assert_eq!(g["delivered"], true);
    let out = g["out_id"].as_str().unwrap();
    assert_eq!(e.fx.store.outbound_status(&e.fx.id, out).unwrap(), "held");
    assert!(e.fx.store.recent_messages(&boss, 5).unwrap().is_empty());
    let mut seqs = vec![];
    while let Ok(notice) = rx.try_recv() {
        if let Notice::Item { instance, seq } = notice
            && instance == e.fx.id
        {
            seqs.push(seq);
        }
    }
    assert!(seqs.len() >= 3 && seqs.is_sorted(), "{seqs:?}");
}

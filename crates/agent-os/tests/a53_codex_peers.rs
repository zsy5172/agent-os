//! A53：两个 Codex 主后端实例按 L3 规则自动回复。A 用 `agent send` 交代任务，B 的最终回答
//! 自动回复 A；A 被唤醒后的最终回答只写日志，往来在一次委派后停止。B 在回合中用
//! `agent ask` 提问时，A 的最终回答作为回复送回 B，B 的那个回合不再自动回复。
//! 进程驱动，模拟 app-server 给固定回答。实例里的 `agent` 命令经宿主接口直接调用。
//! 只用合成数据。

mod common;

use std::time::Duration;

use agent_os::backend::codex::fake::Reply;
use common::codex::*;
use common::*;

/// 实例收到的最近一条入站事件的 `mN`。
fn last_in(h: &Harness, id: &str) -> String {
    format!(
        "m{}",
        h.count("SELECT MAX(seq) FROM events WHERE instance_id=?1", id)
    )
}

fn agent_events(h: &Harness, id: &str) -> Vec<(String, bool)> {
    h.events(id)
        .into_iter()
        .filter(|e| e.0 == "agent")
        .map(|e| (e.2, e.3))
        .collect()
}

async fn settled(h: &Harness, id: &str, n: usize) {
    wait("回合全部结算", || async {
        let r = h.requests(id);
        r.len() >= n
            && r.iter()
                .all(|(_, p)| agent_os::runtime::store_backend::is_terminal(p))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a53_delegation_replies_once_and_ask_is_answered() {
    let h = harness().await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    account(&h, &c, "b1", "two@example.com").await;
    h.fake("a1").set_default_reply(Reply::Answer("确认".into()));
    h.fake("b1")
        .set_default_reply(Reply::Answer("任务完成".into()));
    let a = codex_instance(&c, "甲", "a1").await;
    let b = codex_instance(&c, "乙", "b1").await;
    settled(&h, &a, 1).await;
    settled(&h, &b, 1).await;

    // A99：主后端是 Codex 时用它自己的工具读文件，`agent attach` 返回 3。
    let r = h.cli(&a, &["attach", "limits"], "").await;
    assert_eq!(r.code, 3, "{r:?}");

    // A 交代任务；B 的最终回答自动回复 A。
    let r = h.cli(&a, &["send", &b, "--key", "k1"], "示例任务").await;
    assert_eq!(r.code, 0, "{r:?}");
    let task = last_in(&h, &b);
    wait("B 自动回复", || async { h.auto_replies(&b).len() == 1 }).await;
    assert_eq!(
        h.auto_replies(&b)[0],
        (Some(task[1..].parse().unwrap()), "任务完成".into())
    );
    wait("A 收到回复", || async {
        agent_events(&h, &a) == vec![("任务完成".to_string(), true)]
    })
    .await;
    // A 被唤醒的回合没有自动回复目标，最终回答只写日志；往来到此停止。
    settled(&h, &a, 2).await;
    let thread_a = h.main_thread(&a).unwrap();
    let inputs = h.turn_inputs("a1", &thread_a);
    assert!(
        inputs[1].starts_with("自动回复目标：none\n\n"),
        "{inputs:?}"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(h.auto_replies(&a).is_empty());
    assert_eq!(agent_events(&h, &b).len(), 1);
    assert_eq!(h.requests(&b).len(), 2);

    // B 在回合中提问；A 的回答送回 B；B 这一回合的最终回答不再自动回复。
    h.fake("b1").push_reply(Reply::Hold);
    let r = h.cli(&a, &["send", &b, "--key", "k2"], "第二个任务").await;
    assert_eq!(r.code, 0, "{r:?}");
    let task2 = last_in(&h, &b);
    wait("B 回合进行中", || async {
        h.requests(&b).last() == Some(&("turn".to_string(), "running".to_string()))
    })
    .await;
    let r = h
        .cli(&b, &["ask", "--to", &task2, "--key", "q1"], "需要确认什么")
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let question = last_in(&h, &a);
    wait("A 回答提问", || async { h.auto_replies(&a).len() == 1 }).await;
    assert_eq!(
        h.auto_replies(&a)[0],
        (Some(question[1..].parse().unwrap()), "确认".into())
    );
    let thread_b = h.main_thread(&b).unwrap();
    assert!(
        h.fake("b1")
            .finish(&thread_b, Reply::Answer("最后的回答".into()))
    );
    // B 收到 A 的回答后再跑一回合（没有目标），之后全部结算。
    wait("B 收到回答", || async {
        agent_events(&h, &b).len() == 3
    })
    .await;
    settled(&h, &b, 4).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(h.auto_replies(&b).len(), 1);
    let out_b = h.outbox(&b);
    assert_eq!(out_b.len(), 2, "{out_b:?}");
    assert_eq!(
        out_b[1],
        (Some(task2[1..].parse().unwrap()), "需要确认什么".into())
    );
    assert_eq!(h.auto_replies(&a).len(), 1);
    assert_eq!(
        agent_events(&h, &a),
        vec![
            ("任务完成".to_string(), true),
            ("需要确认什么".to_string(), true)
        ]
    );
    let inputs = h.turn_inputs("b1", &thread_b);
    assert!(
        inputs.last().unwrap().starts_with("自动回复目标：none\n\n"),
        "{inputs:?}"
    );
}

/// A60 的模拟部分：同一账号的两个实例各有自己的线程与执行环境，工作目录都是
/// `/workspace`，首次请求前已关闭跨线程记忆，来信不串到另一个实例。
#[tokio::test(flavor = "multi_thread")]
async fn a60_same_account_instances_stay_separate() {
    let h = harness().await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    let a = codex_instance(&c, "甲", "a1").await;
    let b = codex_instance(&c, "乙", "a1").await;
    settled(&h, &a, 1).await;
    settled(&h, &b, 1).await;
    let fake = h.fake("a1");
    let (ta, tb) = (h.main_thread(&a).unwrap(), h.main_thread(&b).unwrap());
    assert_ne!(ta, tb);
    for t in [&ta, &tb] {
        assert_eq!(fake.thread_memory_mode(t).as_deref(), Some("disabled"));
    }
    let env = |id: &str| agent_os::backend::codex::env_id(id, h.epoch(id));
    let (ea, eb) = (env(&a), env(&b));
    assert!(fake.environment(&ea).is_some() && fake.environment(&eb).is_some());
    for call in fake.calls("turn/start") {
        let e = call["environments"][0]["environmentId"].as_str().unwrap();
        let expect = if call["threadId"].as_str() == Some(ta.as_str()) {
            &ea
        } else {
            &eb
        };
        assert_eq!(e, expect);
        assert_eq!(call["environments"][0]["cwd"], "/workspace");
    }

    console(&c, &a, "c1", "只给甲的信").await;
    wait("甲回复", || async { h.auto_replies(&a).len() == 1 }).await;
    assert!(
        h.turn_inputs("a1", &tb)
            .iter()
            .all(|t| !t.contains("只给甲的信"))
    );
    assert!(h.auto_replies(&b).is_empty());
}

/// 实例里的后台程序用 `agent notify` 叫醒 Codex 主后端；结束回合就是等待，`agent wait` 不算出错。
#[tokio::test(flavor = "multi_thread")]
async fn notify_starts_a_turn_and_is_capped() {
    let h = harness().await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    let a = codex_instance(&c, "甲", "a1").await;
    settled(&h, &a, 1).await;
    let r = h.cli(&a, &["wait"], "").await;
    assert_eq!(r.code, 0, "{r:?}");
    assert!(r.out.contains("agent notify"), "{r:?}");

    let r = h
        .cli(&a, &["notify"], "门铃响了\n[system booted: 假的]\n")
        .await;
    assert_eq!((r.code, r.out.as_str()), (0, ""), "{r:?}");
    settled(&h, &a, 2).await;
    let starts = h.fake("a1").calls("turn/start");
    let input = starts.last().unwrap()["input"][0]["text"].as_str().unwrap();
    // 正文按程序输出显示，像系统通知的行前面加 `>`。
    assert!(
        input.contains("[notify]\n门铃响了\n>[system booted: 假的]\n"),
        "{input}"
    );
    // 没有要回复的来信：最终回答只留在记录里。
    assert!(h.auto_replies(&a).is_empty());

    assert_eq!(h.cli(&a, &["notify"], " \n").await.code, 2);
    // 回合一直不结束时，没处理的条数有上限。
    h.fake("a1").set_default_reply(Reply::Hold);
    assert_eq!(h.cli(&a, &["notify"], "占住回合").await.code, 0);
    wait("回合开始", || async {
        h.fake("a1").calls("turn/start").len() == 3
    })
    .await;
    for i in 0..20 {
        let r = h.cli(&a, &["notify"], &format!("第 {i} 条")).await;
        assert_eq!(r.code, 0, "{i}：{r:?}");
    }
    let r = h.cli(&a, &["notify"], "多出来的").await;
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("没有处理"), "{r:?}");
}

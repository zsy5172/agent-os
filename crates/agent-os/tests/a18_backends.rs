//! A18：L3 的唯一主会话与回复去重，L2 的进度、取消与恢复。进程驱动（真实的 init、bridge、
//! 中继进程），模拟 app-server。只用合成数据。

mod common;

use agent_os::backend::codex::fake::Reply;
use common::codex::*;
use common::*;
use serde_json::json;

/// 启动事件单独一回合，没有自动回复目标。
async fn boot_turn_done(h: &Harness, id: &str) {
    wait("启动事件回合", || async {
        h.requests(id) == vec![("turn".to_string(), "completed".to_string())]
    })
    .await;
    assert!(h.outbox(id).is_empty());
}

fn seq(m: &str) -> i64 {
    m[1..].parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a18_main_session_is_unique_and_replies_once() {
    let h = harness().await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    let id = codex_instance(&c, "助手", "a1").await;
    boot_turn_done(&h, &id).await;
    let thread = h.main_thread(&id).expect("主线程");
    assert!(h.turn_inputs("a1", &thread)[0].starts_with("自动回复目标：none\n\n"));

    // 控制台来信：一回合，一条自动回复，回到这封信。
    let m1 = console(&c, &id, "c1", "示例问题一").await;
    wait("第一次回复", || async { h.outbox(&id).len() == 1 }).await;
    assert_eq!(h.outbox(&id)[0], (Some(seq(&m1)), "好的".to_string()));
    let inputs = h.turn_inputs("a1", &thread);
    assert!(
        inputs[1].starts_with(&format!("自动回复目标：{m1}\n\n")),
        "{inputs:?}"
    );
    assert!(inputs[1].contains("示例问题一"));

    // 回合中对同一封信显式回复：最终回答不再自动回复。
    let fake = h.fake("a1");
    fake.push_reply(Reply::Hold);
    let m2 = console(&c, &id, "c2", "示例问题二").await;
    wait("回合进行中", || async {
        h.requests(&id).last() == Some(&("turn".to_string(), "running".to_string()))
    })
    .await;
    let r = h
        .cli(&id, &["reply", "--to", &m2, "--key", "k-r"], "手动回复")
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    assert!(fake.finish(&thread, Reply::Answer("自动回答".into())));
    wait("回合结算", || async {
        h.requests(&id).len() == 3 && h.requests(&id)[2].1 == "completed"
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let out = h.outbox(&id);
    assert_eq!(out.len(), 2, "{out:?}");
    assert_eq!(out[1], (Some(seq(&m2)), "手动回复".to_string()));

    // 始终只有一个主会话、一个线程。
    assert_eq!(
        h.count(
            "SELECT COUNT(*) FROM backend_sessions WHERE instance_id=?1 AND role='main'",
            &id
        ),
        1
    );
    assert_eq!(fake.threads().len(), 1);
    assert_eq!(h.main_thread(&id).as_deref(), Some(thread.as_str()));
}

async fn start_held_turn(h: &Harness, id: &str, s: &str, previous: &str, input: &str) -> String {
    // 模拟账号的回复队列由主、子线程共享，等主线程消费上一条通知。
    let main = h.main_thread(id).unwrap();
    let notification = format!("backend {s} {previous}");
    wait("主线程处理通知", || async {
        h.turn_inputs("a1", &main)
            .iter()
            .any(|t| t.contains(&notification))
    })
    .await;
    h.fake("a1").push_reply(Reply::Hold);
    let r = h.cli(id, &["backend", "send", s], input).await;
    assert_eq!(r.code, 0, "{r:?}");
    let req = r.out.split_whitespace().next().unwrap().to_string();
    // 会话在派发前就变为 running，收到 turn/start 回执后请求才可中断。
    wait("子会话收到回合 ID", || async {
        h.cli(id, &["backend", "status", s], "")
            .await
            .out
            .contains(&format!("request {req} running turn "))
    })
    .await;
    req
}

#[tokio::test(flavor = "multi_thread")]
async fn a18_sub_session_progress_cancel_and_resume() {
    let h = harness().await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    let id = codex_instance(&c, "助手", "a1").await;
    boot_turn_done(&h, &id).await;
    let fake = h.fake("a1");

    // 进度：只有说明的回合，事件里可见，父实例收到终态通知。
    fake.push_reply(Reply::Commentary("正在读代码".into()));
    let r = h
        .cli(&id, &["backend", "start", "codex"], "检查示例项目")
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let s = r.out.trim().to_string();
    assert_eq!(s, "s2", "主会话是 s1");
    wait("子会话回合结束", || async {
        h.cli(&id, &["backend", "events", &s], "")
            .await
            .out
            .contains("completed r")
    })
    .await;
    let ev = h.cli(&id, &["backend", "events", &s], "").await.out;
    assert!(
        ev.contains("input r") && ev.contains("检查示例项目"),
        "{ev}"
    );
    assert!(ev.contains("正在读代码"), "{ev}");
    wait("父实例收到通知", || async {
        c.timeline_text(&id)
            .await
            .contains(&format!("backend {s} completed"))
    })
    .await;
    // 子会话的回答不进出站队列。
    assert!(h.outbox(&id).is_empty());

    // 取消：进行中的回合被中断。
    let req = start_held_turn(&h, &id, &s, "completed", "第二步").await;
    let r = h.cli(&id, &["backend", "interrupt", &s], "").await;
    assert_eq!(
        (r.code, r.out.clone()),
        (0, format!("{req} interrupted\n")),
        "{r:?}"
    );

    // 恢复：实例换代后子会话脱离，resume 后对账并继续。
    start_held_turn(&h, &id, &s, "interrupted", "第三步").await;
    let old = h.epoch(&id);
    let r = c
        .operate(&id, "restart-1", json!({"kind": "restart"}))
        .await;
    let op = r.body["id"].as_str().unwrap().to_string();
    assert_eq!(c.wait_op(&op).await["phase"], "succeeded");
    assert!(h.epoch(&id) > old);
    wait("脱离", || async {
        h.cli(&id, &["backend", "status", &s], "")
            .await
            .out
            .contains("status detached")
    })
    .await;
    let r = h.cli(&id, &["backend", "send", &s], "继续").await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("resume"), "{r:?}");
    let r = h.cli(&id, &["backend", "resume", &s], "").await;
    assert_eq!(
        (r.code, r.out.trim()),
        (0, format!("{s} idle").as_str()),
        "{r:?}"
    );
    let r = h.cli(&id, &["backend", "send", &s], "第四步").await;
    assert_eq!(r.code, 0, "{r:?}");
    wait("恢复后的回合完成", || async {
        let ev = h.cli(&id, &["backend", "events", &s], "").await.out;
        ev.lines()
            .last()
            .is_some_and(|l| l.contains("] completed r"))
            && ev.contains("第四步")
    })
    .await;
    let ev = h.cli(&id, &["backend", "events", &s], "").await.out;
    assert!(ev.contains("interrupted"), "{ev}");
    assert!(ev.contains("第四步"), "{ev}");
    // 中断的输入不重发。
    let sub_thread = h
        .state
        .store
        .backend_session(s[1..].parse().unwrap())
        .unwrap()
        .thread_id
        .unwrap();
    let starts = h.turn_inputs("a1", &sub_thread);
    assert_eq!(starts.iter().filter(|t| t.contains("第三步")).count(), 1);
}

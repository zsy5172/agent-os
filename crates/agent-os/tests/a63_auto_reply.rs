//! A63：自动回复目标。同批输入 A 的 `send`、B 的 `progress` 和控制台来信，分两回合按原路
//! 回复；启动事件和单独的 `reply` 不自动发信。进程驱动，模拟 app-server。只用合成数据。
//! A64、A65 的细节（多段增量、缺失或多个最终回答、追加的回执丢失等）见
//! `runtime/codex_loop` 与 `runtime/store_backend` 的单元测试。

mod common;

use std::time::Duration;

use agent_os::backend::codex::fake::Reply;
use common::codex::*;
use common::*;

fn last_in(h: &Harness, id: &str) -> i64 {
    h.count("SELECT MAX(seq) FROM events WHERE instance_id=?1", id)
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
async fn a63_targets_follow_the_original_route() {
    let h = harness().await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    account(&h, &c, "x1", "two@example.com").await;
    // 甲、乙只写说明，从不自动回复。
    h.fake("x1")
        .set_default_reply(Reply::Commentary("看过了".into()));
    let a = codex_instance(&c, "甲", "x1").await;
    let b = codex_instance(&c, "乙", "x1").await;
    let me = codex_instance(&c, "丙", "a1").await;
    for id in [&a, &b, &me] {
        settled(&h, id, 1).await;
    }
    let thread = h.main_thread(&me).unwrap();
    // 启动事件的回合没有目标，也没有回复。
    assert!(h.turn_inputs("a1", &thread)[0].starts_with("自动回复目标：none\n\n"));
    assert!(h.auto_replies(&me).is_empty());

    // 丙先给乙一个任务，乙会对它报进度。
    let r = h.cli(&me, &["send", &b, "--key", "k0"], "请汇报进度").await;
    assert_eq!(r.code, 0, "{r:?}");
    let on_b = format!("m{}", last_in(&h, &b));

    // 乙交来一个任务，丙的回合挂起；其间三条来信进入同一批之后的输入。
    h.fake("a1").push_reply(Reply::Hold);
    let r = h.cli(&b, &["send", &me, "--key", "kb"], "乙的任务").await;
    assert_eq!(r.code, 0, "{r:?}");
    let from_b = last_in(&h, &me);
    wait("丙的回合进行中", || async {
        h.requests(&me).last() == Some(&("turn".to_string(), "running".to_string()))
    })
    .await;
    let r = h.cli(&a, &["send", &me, "--key", "ka"], "甲的任务").await;
    assert_eq!(r.code, 0, "{r:?}");
    let from_a = last_in(&h, &me);
    let r = h
        .cli(
            &b,
            &["progress", "--to", &on_b, "--key", "kp"],
            "进行到一半",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let m = console(&c, &me, "c1", "控制台的问题").await;
    let from_console: i64 = m[1..].parse().unwrap();
    assert!(
        h.fake("a1")
            .finish(&thread, Reply::Answer("给乙的回答".into()))
    );

    wait("三条自动回复", || async {
        h.auto_replies(&me).len() == 3
    })
    .await;
    assert_eq!(
        h.auto_replies(&me),
        vec![
            (Some(from_b), "给乙的回答".to_string()),
            (Some(from_a), "好的".to_string()),
            (Some(from_console), "好的".to_string()),
        ]
    );
    let inputs = h.turn_inputs("a1", &thread);
    let batch = &inputs[2];
    assert!(
        batch.starts_with(&format!("自动回复目标：m{from_a}\n\n")),
        "{batch}"
    );
    assert!(
        batch.contains("甲的任务") && batch.contains("进行到一半"),
        "{batch}"
    );
    assert!(!batch.contains("控制台的问题"), "{batch}");
    assert!(inputs[3].starts_with(&format!("自动回复目标：m{from_console}\n\n")));
    // 回复按原路到达：甲、乙各收到一条回复。
    wait("甲、乙收到回复", || async {
        h.events(&a).iter().any(|e| e.2 == "好的")
            && h.events(&b).iter().any(|e| e.2 == "给乙的回答")
    })
    .await;

    // 单独的 reply 唤醒丙，但没有自动回复目标。
    settled(&h, &me, 4).await;
    let r = h
        .cli(&b, &["reply", "--to", &on_b, "--key", "kr2"], "做完了")
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    settled(&h, &me, 5).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let inputs = h.turn_inputs("a1", &thread);
    assert!(
        inputs[4].starts_with("自动回复目标：none\n\n"),
        "{inputs:?}"
    );
    assert!(inputs[4].contains("做完了"));
    assert_eq!(h.auto_replies(&me).len(), 3);
}

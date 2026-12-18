//! A61、A62：换代后重新注册执行环境、旧回合中断且不回复新来信；中继断开时回合结算为
//! `unknown` 且不重放；app-server 重启后对账并恢复原线程。进程驱动（真实的中继进程），
//! 模拟 app-server。Runtime 重启见 `runtime/codex_loop` 的单元测试。只用合成数据。

mod common;

use std::time::Duration;

use agent_os::backend::codex::env_id;
use agent_os::backend::codex::fake::Reply;
use common::codex::*;
use common::*;
use serde_json::json;

fn seq(m: &str) -> i64 {
    m[1..].parse().unwrap()
}

async fn running(h: &Harness, id: &str) {
    wait("回合进行中", || async {
        h.requests(id).last() == Some(&("turn".to_string(), "running".to_string()))
    })
    .await;
}

async fn settled(h: &Harness, id: &str, n: usize) {
    wait("回合全部结算", || async {
        let r = h.requests(id);
        r.len() >= n && r.iter().all(|(_, p)| p != "pending" && p != "running")
    })
    .await;
}

fn env_of(call: &serde_json::Value) -> String {
    call["environments"][0]["environmentId"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a61_epoch_change_rebinds_and_old_turn_never_replies() {
    let h = harness().await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    let id = codex_instance(&c, "助手", "a1").await;
    settled(&h, &id, 1).await;
    let fake = h.fake("a1");
    let e1 = env_id(&id, h.epoch(&id));
    assert!(fake.environment(&e1).is_some());
    let thread = h.main_thread(&id).unwrap();

    fake.push_reply(Reply::Hold);
    let _old = console(&c, &id, "c1", "换代前的问题").await;
    running(&h, &id).await;
    let r = c
        .operate(&id, "restart-1", json!({"kind": "restart"}))
        .await;
    let op = r.body["id"].as_str().unwrap().to_string();
    assert_eq!(c.wait_op(&op).await["phase"], "succeeded");
    let e2 = env_id(&id, h.epoch(&id));
    assert_ne!(e1, e2);
    // 旧回合被中断，结算为 interrupted，不回复。
    wait("旧回合中断", || async {
        h.requests(&id)[1].1 == "interrupted"
    })
    .await;
    assert!(!fake.calls("turn/interrupt").is_empty());
    assert!(!fake.finish(&thread, Reply::Answer("迟到的回答".into())));

    // 新代：注册新环境，沿用原线程；新来信只得到新回合的回复。
    let m2 = console(&c, &id, "c2", "换代后的问题").await;
    wait("新来信的回复", || async {
        h.auto_replies(&id).len() == 1
    })
    .await;
    assert_eq!(
        h.auto_replies(&id),
        vec![(Some(seq(&m2)), "好的".to_string())]
    );
    assert!(fake.environment(&e2).is_some());
    assert_eq!(h.main_thread(&id).as_deref(), Some(thread.as_str()));
    let last = fake.calls("turn/start").pop().unwrap();
    assert_eq!(env_of(&last), e2);
    assert_eq!(
        h.count(
            "SELECT COUNT(*) FROM backend_sessions WHERE instance_id=?1 AND role='main'",
            &id
        ),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a62_disconnect_is_unknown_and_app_server_restart_resumes() {
    let h = harness().await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    let id = codex_instance(&c, "助手", "a1").await;
    settled(&h, &id, 1).await;
    let fake = h.fake("a1");
    let thread = h.main_thread(&id).unwrap();

    // 回合中中继断开：结果无法核实，记为 unknown，不重放、不回复。
    fake.push_reply(Reply::Hold);
    let _m1 = console(&c, &id, "c1", "跑一个命令").await;
    running(&h, &id).await;
    fake.disconnect_env(&env_id(&id, h.epoch(&id)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(fake.finish(&thread, Reply::Answer("完成".into())));
    wait("结果未知", || async {
        h.requests(&id)[1].1 == "unknown"
    })
    .await;
    // 结果未知写一条唤醒的系统事件，下一回合没有自动回复目标。
    settled(&h, &id, 3).await;
    let inputs = h.turn_inputs("a1", &thread);
    assert_eq!(
        inputs.iter().filter(|t| t.contains("跑一个命令")).count(),
        1
    );
    assert!(
        inputs[2].starts_with("自动回复目标：none\n\n"),
        "{inputs:?}"
    );
    assert!(h.auto_replies(&id).is_empty());

    // app-server 崩溃重启：进行中的回合对账结算，原线程恢复后照常回复。
    fake.push_reply(Reply::Hold);
    let _m2 = console(&c, &id, "c2", "长任务").await;
    running(&h, &id).await;
    fake.crash();
    wait("对账结算", || async {
        h.requests(&id)[3].1 == "interrupted"
    })
    .await;
    let m3 = console(&c, &id, "c3", "还在吗").await;
    wait("恢复后回复", || async {
        h.auto_replies(&id).len() == 1
    })
    .await;
    assert_eq!(
        h.auto_replies(&id),
        vec![(Some(seq(&m3)), "好的".to_string())]
    );
    assert_eq!(h.main_thread(&id).as_deref(), Some(thread.as_str()));
    assert!(!fake.calls("thread/resume").is_empty());
}

/// 实例时间线上的系统记录（正文 JSON），按序号。
fn system_rows(h: &Harness, id: &str) -> Vec<(i64, String)> {
    let conn = h.state.store.conn();
    let st = conn
        .prepare(
            "SELECT seq, payload FROM timeline WHERE instance_id=?1 AND type='system' ORDER BY seq",
        )
        .unwrap();
    st.query_map(agent_os::db::params![id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn last_seq(h: &Harness, id: &str) -> i64 {
    h.count(
        "SELECT COALESCE(MAX(seq), 0) FROM timeline WHERE instance_id=?1",
        id,
    )
}

/// 正常停服务（SIGTERM）时先关账号进程：还在运行的主后端循环不能把它当成核对失败，
/// 实例不暂停，不写系统记录，不唤醒管理 Agent；重启后照常回复。
#[tokio::test(flavor = "multi_thread")]
async fn a62_service_stop_does_not_pause() {
    let h = harness().await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    let a = codex_instance(&c, "甲", "a1").await;
    let b = codex_instance(&c, "乙", "a1").await;
    let m = codex_instance(&c, "管理", "a1").await;
    assert_eq!(
        c.set_manager(&m, true).await.status,
        reqwest::StatusCode::OK
    );
    for id in [&a, &b, &m] {
        settled(&h, id, 1).await;
    }
    let ids = [a.clone(), b.clone(), m.clone()];
    let before: Vec<i64> = ids.iter().map(|id| last_seq(&h, id)).collect();
    let new_system = |h: &Harness| -> Vec<(String, Vec<String>)> {
        ids.iter()
            .zip(&before)
            .map(|(id, n)| {
                let rows = system_rows(h, id)
                    .into_iter()
                    .filter(|(s, _)| s > n)
                    .map(|(_, p)| p)
                    .collect();
                (id.clone(), rows)
            })
            .collect()
    };

    // 服务退出：关账号进程后给还在运行的循环一点时间。
    h.hub.as_ref().unwrap().shutdown().await;
    // 模拟 app-server 没有子进程可杀，这里让连接像真实进程被结束时一样断开。
    h.fake("a1").crash();
    tokio::time::sleep(Duration::from_millis(800)).await;
    for id in &ids {
        let i = h.state.store.get_instance(id).unwrap();
        assert_ne!(i.state, "paused", "{id} 被误标暂停：{:?}", i.last_error);
    }
    for (id, rows) in new_system(&h) {
        assert!(rows.is_empty(), "{id} 多了系统记录：{rows:?}");
    }
    let h = h.restart().await;
    let c = h.admin().await;
    let m1 = console(&c, &a, "c1", "重启后的问题").await;
    wait("重启后回复", || async {
        h.auto_replies(&a).iter().any(|(r, _)| *r == Some(seq(&m1)))
    })
    .await;
    // 进程驱动不能原地接管，重启后实例重新开机（runsc 下原地接管见验证记录）；
    // 除开机记录外不应有暂停或核对失败的记录。
    for id in &ids {
        let i = h.state.store.get_instance(id).unwrap();
        assert_ne!(i.state, "paused", "{id}：{:?}", i.last_error);
    }
    for (id, rows) in new_system(&h) {
        let bad: Vec<_> = rows
            .iter()
            .filter(|p| p.contains("暂停") || p.contains("paused") || p.contains("核对失败"))
            .collect();
        assert!(bad.is_empty(), "{id} 多了暂停记录：{bad:?}");
    }
}

/// 对照：不是停服务时，账号进程起不来照常在时间线上记暂停原因。
#[tokio::test(flavor = "multi_thread")]
async fn a62_real_app_server_failure_still_noted() {
    let h = harness().await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    let id = codex_instance(&c, "甲", "a1").await;
    settled(&h, &id, 1).await;
    let n = last_seq(&h, &id);
    let fake = h.fake("a1");
    fake.fail_spawn(Some("找不到程序"));
    fake.crash();
    wait("暂停原因", || async {
        system_rows(&h, &id)
            .into_iter()
            .any(|(s, p)| s > n && p.contains("Codex 主后端暂停"))
    })
    .await;
}

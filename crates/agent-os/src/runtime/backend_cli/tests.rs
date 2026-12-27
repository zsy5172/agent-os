use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::backend::codex::Backoff;
use crate::backend::codex::fake::{FakeCodex, Reply};
use crate::config::CodexConfig;
use crate::testutil::{FakeSup, Fixture, fixture};

const V: &str = "0.178.0";

struct T {
    fx: Fixture,
    fake: Arc<FakeCodex>,
    subs: Arc<Subs>,
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..400 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("条件没有满足：{what}");
}

async fn setup(account: bool) -> T {
    let fx = fixture();
    fx.store
        .create_codex_account("a1", "A", "chatgpt", None, 64000, None)
        .unwrap();
    if account {
        fx.store
            .conn()
            .execute(
                "UPDATE instances SET codex_account='a1' WHERE id=?1",
                [&fx.id],
            )
            .unwrap();
    }
    let fake = FakeCodex::new(V);
    fake.log_in("eric@example.com");
    let hub = Hub::new(
        fx.store.clone(),
        Arc::new(FakeSup::default()),
        CodexConfig::default(),
        fake.spawner(),
        Backoff {
            first: Duration::from_millis(20),
            max: Duration::from_millis(80),
        },
    );
    hub.start_all();
    let store = fx.store.clone();
    until("账号就绪", || {
        store.codex_account("a1").unwrap().status == "ready"
    })
    .await;
    let subs = Subs::new(fx.store.clone(), hub, 100);
    T { fx, fake, subs }
}

async fn run(t: &T, args: &[&str], stdin: &str) -> (i32, String, String) {
    let r = t.subs.command(&t.fx.id, args, stdin.as_bytes()).await;
    (
        r.code,
        String::from_utf8_lossy(&r.stdout).into_owned(),
        r.stderr,
    )
}

fn phase(t: &T, sid: i64) -> Vec<String> {
    t.fx.store
        .conn()
        .prepare("SELECT phase FROM backend_requests WHERE session_id=?1 ORDER BY id")
        .unwrap()
        .query_map([sid], |r| r.get(0))
        .unwrap()
        .collect::<crate::db::Result<_>>()
        .unwrap()
}

fn status(t: &T, sid: i64) -> String {
    t.fx.store.backend_session(sid).unwrap().status
}

fn system_texts(t: &T) -> Vec<String> {
    t.fx.store
        .conn()
        .prepare("SELECT payload FROM timeline WHERE instance_id=?1 AND type='system' ORDER BY seq")
        .unwrap()
        .query_map([&t.fx.id], |r| r.get::<String>(0))
        .unwrap()
        .map(|p| {
            let v: Value = serde_json::from_str(&p.unwrap()).unwrap();
            v["text"].as_str().unwrap_or("").to_string()
        })
        .collect()
}

#[tokio::test]
async fn list_and_start_need_an_account() {
    let t = setup(false).await;
    let (code, out, _) = run(&t, &["list"], "").await;
    assert!(code == 0 && out.contains("没有设置 Codex 账号"), "{out}");
    let (code, _, err) = run(&t, &["start", "codex"], "做点事").await;
    assert_eq!(code, 1);
    assert!(err.contains("没有设置 Codex 账号"));
    let (code, _, err) = run(&t, &["status", "s99"], "").await;
    assert_eq!((code, err.as_str()), (1, "agent: 没有会话 s99\n"));
}

#[tokio::test]
async fn start_runs_the_task_and_notifies_the_parent() {
    let t = setup(true).await;
    let (_, out, _) = run(&t, &["list"], "").await;
    assert!(out.starts_with("codex 0.178.0 account a1 ready"));
    t.fake.push_reply(Reply::Answer("改好了\n第二行".into()));
    let (code, out, _) = run(
        &t,
        &["start", "codex", "--cwd", "/workspace/app"],
        "修复测试",
    )
    .await;
    assert_eq!(code, 0);
    let sid: i64 = out.trim().strip_prefix('s').unwrap().parse().unwrap();
    until("结算", || phase(&t, sid) == ["completed"]).await;
    until("会话空闲", || status(&t, sid) == "idle").await;
    let s = t.fx.store.backend_session(sid).unwrap();
    assert_eq!(s.role, "sub");
    assert_eq!(s.cwd, "/workspace/app");
    let thread = s.thread_id.unwrap();
    assert!(t.fake.thread_instructions(&thread).is_some());
    assert_eq!(
        t.fake.thread_memory_mode(&thread).as_deref(),
        Some("disabled")
    );
    let start = &t.fake.calls("turn/start")[0];
    assert_eq!(start["input"][0]["text"], "修复测试");
    assert_eq!(start["environments"][0]["cwd"], "/workspace/app");
    // 父实例收到一条终态通知；子会话的回答不进出站队列。
    assert!(
        system_texts(&t)
            .iter()
            .any(|x| x == &format!("backend s{sid} completed: 改好了"))
    );
    assert_eq!(
        t.fx.count("SELECT COUNT(*) FROM outbox WHERE instance_id=?1"),
        0
    );
    let (_, ev, _) = run(&t, &["events", &format!("s{sid}")], "").await;
    assert!(ev.contains("input r1: 修复测试"), "{ev}");
    assert!(ev.contains("started r1"));
    assert!(ev.contains("output r1 final_answer: 改好了"));
    assert!(ev.contains("completed r1: 改好了"));
    let last: i64 = ev
        .lines()
        .filter_map(|l| l.strip_prefix('[')?.split(']').next()?.parse().ok())
        .next_back()
        .unwrap();
    let (_, more, _) = run(
        &t,
        &["events", &format!("s{sid}"), "--after", &last.to_string()],
        "",
    )
    .await;
    assert_eq!(more, "");
    let (code, more, _) = run(
        &t,
        &[
            "events",
            &format!("s{sid}"),
            "--after",
            &i64::MAX.to_string(),
        ],
        "",
    )
    .await;
    assert_eq!((code, more.as_str()), (0, ""));
}

#[tokio::test]
async fn send_queues_or_steers_and_interrupt_waits_for_the_end() {
    let t = setup(true).await;
    t.fake.push_reply(Reply::Hold);
    let (_, out, _) = run(&t, &["start", "codex"], "长任务").await;
    let label = out.trim().to_string();
    let sid: i64 = label[1..].parse().unwrap();
    until("回合进行中", || phase(&t, sid) == ["running"]).await;
    let (_, st, _) = run(&t, &["status", &label], "").await;
    assert!(st.contains("status running"), "{st}");
    assert!(st.contains("request r1 running turn turn-"));

    let (code, out, _) = run(&t, &["send", &label, "--steer"], "也看看日志").await;
    assert_eq!((code, out.as_str()), (0, "r1 steered\n"));
    let (code, out, _) = run(&t, &["send", &label], "然后写总结").await;
    assert_eq!((code, out.as_str()), (0, "r2 queued\n"));

    let (code, out, _) = run(&t, &["interrupt", &label], "").await;
    assert_eq!((code, out.as_str()), (0, "r1 interrupted\n"));
    assert!(!t.fake.calls("thread/backgroundTerminals/clean").is_empty());
    // 排队的消息在中断后作为下一回合派发。
    until("第二回合", || {
        phase(&t, sid) == ["interrupted", "completed"]
    })
    .await;
    assert_eq!(
        t.fake.calls("turn/start")[1]["input"][0]["text"],
        "然后写总结"
    );
    let (code, _, err) = run(&t, &["send", &label, "--steer"], "太晚了").await;
    assert_eq!(code, 1);
    assert!(err.contains("没有进行中的回合"));
}

/// 重试通知：`status` 显示 `retrying <原因>`，回合照常完成。
#[tokio::test]
async fn status_shows_retrying() {
    let t = setup(true).await;
    t.fake.push_reply(Reply::Hold);
    let (_, out, _) = run(&t, &["start", "codex"], "查资料").await;
    let label = out.trim().to_string();
    let sid: i64 = label[1..].parse().unwrap();
    until("回合进行中", || phase(&t, sid) == ["running"]).await;
    let thread = t.fx.store.backend_session(sid).unwrap().thread_id.unwrap();
    assert!(
        t.fake
            .notify_error(&thread, "stream disconnected\n第二行", true)
    );
    for _ in 0..200 {
        let (_, st, _) = run(&t, &["status", &label], "").await;
        if st.contains("retrying") {
            assert!(st.contains("retrying stream disconnected\n"), "{st}");
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (_, st, _) = run(&t, &["status", &label], "").await;
    assert!(st.contains("retrying stream disconnected"), "{st}");
    assert!(t.fake.finish(&thread, Reply::Answer("找到了".into())));
    until("完成", || phase(&t, sid) == ["completed"]).await;
    let (_, st, _) = run(&t, &["status", &label], "").await;
    assert!(!st.contains("retrying"), "{st}");
    assert!(st.contains("request none\nlast r1 completed\n"), "{st}");
}

/// 执行环境断开：立即结算为 `unknown` 并中断回合，父会话只收到一次通知。
#[tokio::test]
async fn disconnect_settles_unknown_and_interrupts_the_turn() {
    let t = setup(true).await;
    t.fake.push_reply(Reply::Hold);
    let (_, out, _) = run(&t, &["start", "codex"], "跑命令").await;
    let label = out.trim().to_string();
    let sid: i64 = label[1..].parse().unwrap();
    until("回合进行中", || phase(&t, sid) == ["running"]).await;
    let env = crate::backend::codex::env_id(&t.fx.id, t.fx.epoch);
    t.fake.disconnect_env(&env);
    until("结果未知", || phase(&t, sid) == ["unknown"]).await;
    until("断开后中断回合", || {
        t.fake.calls("turn/interrupt").len() == 1
    })
    .await;
    let thread = t.fx.store.backend_session(sid).unwrap().thread_id.unwrap();
    assert!(!t.fake.finish(&thread, Reply::Answer("完成".into())));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(phase(&t, sid), ["unknown"]);
    let notes: Vec<String> = system_texts(&t)
        .into_iter()
        .filter(|x| x.starts_with(&format!("backend s{sid} ")))
        .collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("unknown"), "{notes:?}");
}

/// app-server 在子会话回合中崩溃：Codex 推断的 `interrupted` 记为 `unknown`。
#[tokio::test]
async fn app_server_crash_during_turn_is_unknown() {
    let t = setup(true).await;
    t.fake.push_reply(Reply::Hold);
    let (_, out, _) = run(&t, &["start", "codex"], "长任务").await;
    let sid: i64 = out.trim()[1..].parse().unwrap();
    until("回合进行中", || phase(&t, sid) == ["running"]).await;
    t.fake.crash();
    // 账号进程还没起来时重新绑定失败，会话为 `blocked`，`resume` 后对账。
    until("重新绑定", || {
        phase(&t, sid) != ["running"] || status(&t, sid) == "blocked"
    })
    .await;
    if phase(&t, sid) == ["running"] {
        until("账号就绪", || {
            t.fx.store.codex_account("a1").unwrap().status == "ready"
        })
        .await;
        let label = format!("s{sid}");
        let (code, _, err) = run(&t, &["resume", &label], "").await;
        assert_eq!(code, 0, "{err}");
    }
    until("对账结算", || phase(&t, sid) == ["unknown"]).await;
    let req = t.fx.store.open_backend_requests(sid).unwrap();
    assert!(req.is_empty());
    let diag: Option<String> =
        t.fx.store
            .conn()
            .query_row(
                "SELECT diagnostic FROM backend_requests WHERE session_id=?1",
                [sid],
                |r| r.get(0),
            )
            .unwrap();
    assert_eq!(
        diag.as_deref(),
        Some(crate::runtime::store_backend::CONN_CHANGED)
    );
}

/// 服务重启后 app-server 迟迟没有就绪：带着未结请求的子会话等它，不标为 `blocked`，
/// 就绪后自行对账，不用 `resume`。启动失败时账号变为 `error`，会话才是 `blocked`。
#[tokio::test]
async fn slow_app_server_start_keeps_sub_session() {
    for fails in [false, true] {
        let mut t = setup(true).await;
        t.fake.push_reply(Reply::Hold);
        let (_, out, _) = run(&t, &["start", "codex"], "长任务").await;
        let sid: i64 = out.trim()[1..].parse().unwrap();
        until("回合进行中", || phase(&t, sid) == ["running"]).await;

        t.subs.hub.shutdown().await;
        t.fake.crash();
        until("驱动退出", || lock(&t.subs.tasks).is_empty()).await;
        t.fake.hold_spawn(true);
        let hub = Hub::new(
            t.fx.store.clone(),
            Arc::new(FakeSup::default()),
            CodexConfig::default(),
            t.fake.spawner(),
            Backoff::default(),
        );
        hub.start_all();
        t.subs = Subs::new(t.fx.store.clone(), hub, 100);
        t.subs.start_all();
        tokio::time::sleep(CONN_WAIT + Duration::from_millis(500)).await;
        assert_eq!(status(&t, sid), "running");
        assert_eq!(phase(&t, sid), ["running"]);

        if fails {
            t.fake.fail_spawn(Some("找不到程序"));
            t.fake.hold_spawn(false);
            until("阻塞", || status(&t, sid) == "blocked").await;
        } else {
            t.fake.hold_spawn(false);
            until("对账结算", || phase(&t, sid) == ["unknown"]).await;
            assert_ne!(status(&t, sid), "blocked");
        }
    }
}

#[tokio::test]
async fn epoch_change_detaches_until_resume() {
    let t = setup(true).await;
    t.fake.push_reply(Reply::Hold);
    let (_, out, _) = run(&t, &["start", "codex"], "慢任务").await;
    let label = out.trim().to_string();
    let sid: i64 = label[1..].parse().unwrap();
    until("回合进行中", || phase(&t, sid) == ["running"]).await;
    t.fx.store
        .conn()
        .execute("UPDATE instances SET epoch=epoch+1 WHERE id=?1", [&t.fx.id])
        .unwrap();
    until("脱离", || status(&t, sid) == "detached").await;
    assert_eq!(t.fake.calls("turn/interrupt").len(), 1);
    let (code, _, err) = run(&t, &["send", &label], "继续").await;
    assert_eq!(code, 1);
    assert!(err.contains("resume"));

    let (code, out, _) = run(&t, &["resume", &label], "").await;
    assert_eq!((code, out.trim()), (0, format!("{label} idle").as_str()));
    // 恢复后对账：旧代的回合已中断，结算为 interrupted。
    until("对账", || phase(&t, sid) == ["interrupted"]).await;
    let epoch = t.fx.store.get_instance(&t.fx.id).unwrap().epoch;
    assert_eq!(t.fx.store.backend_session(sid).unwrap().epoch, epoch);
    let (code, out, _) = run(&t, &["send", &label], "继续").await;
    assert_eq!((code, out.as_str()), (0, "r2 queued\n"));
    until("新回合", || {
        phase(&t, sid) == ["interrupted", "completed"]
    })
    .await;
}

#[tokio::test]
async fn detached_by_the_main_loop_still_interrupts_and_resume_rebinds() {
    let t = setup(true).await;
    t.fake.push_reply(Reply::Hold);
    let (_, out, _) = run(&t, &["start", "codex"], "慢任务").await;
    let label = out.trim().to_string();
    let sid: i64 = label[1..].parse().unwrap();
    until("回合进行中", || phase(&t, sid) == ["running"]).await;
    // 主循环在换代时先把子会话标为脱离，驱动仍要中断进行中的回合。
    t.fx.store
        .conn()
        .execute("UPDATE instances SET epoch=epoch+1 WHERE id=?1", [&t.fx.id])
        .unwrap();
    t.fx.store.detach_sub_sessions(&t.fx.id).unwrap();
    until("中断", || t.fake.calls("turn/interrupt").len() == 1).await;
    let (code, _, _) = run(&t, &["resume", &label], "").await;
    assert_eq!(code, 0);
    // 换代后重新绑定并对账，旧回合结算，不再等它。
    until("对账", || phase(&t, sid) == ["interrupted"]).await;
    let (code, out, _) = run(&t, &["send", &label], "继续").await;
    assert_eq!((code, out.as_str()), (0, "r2 queued\n"));
    until("新回合", || {
        phase(&t, sid) == ["interrupted", "completed"]
    })
    .await;
}

#[tokio::test]
async fn close_waits_for_the_turn_then_archives() {
    let t = setup(true).await;
    t.fake.push_reply(Reply::Hold);
    let (_, out, _) = run(&t, &["start", "codex"], "任务").await;
    let label = out.trim().to_string();
    let sid: i64 = label[1..].parse().unwrap();
    until("回合进行中", || phase(&t, sid) == ["running"]).await;
    let (_, out, _) = run(&t, &["close", &label], "").await;
    assert_eq!(out, format!("{label} closing\n"));
    let (code, _, err) = run(&t, &["send", &label], "还有").await;
    assert_eq!(code, 1);
    assert!(err.contains("已关闭"));
    let thread = t.fx.store.backend_session(sid).unwrap().thread_id.unwrap();
    assert!(!t.fake.thread_archived(&thread));
    assert!(t.fake.finish(&thread, Reply::Answer("完成".into())));
    until("关闭", || status(&t, sid) == "closed").await;
    assert!(t.fake.thread_archived(&thread));
    assert_eq!(phase(&t, sid), ["completed"]);
}

#[tokio::test]
async fn other_instances_sessions_and_main_session_are_hidden() {
    let t = setup(true).await;
    let main =
        t.fx.store
            .create_backend_session(&NewSession {
                instance: &t.fx.id,
                role: "main",
                parent: None,
                backend: "codex",
                version: V,
                account: Some("a1"),
                identity: None,
                cwd: WORKSPACE,
                epoch: t.fx.epoch,
                instructions_sha: None,
                handoff_summary: None,
            })
            .unwrap();
    let (code, _, err) = run(&t, &["status", &main.label()], "").await;
    assert_eq!(
        (code, err),
        (1, format!("agent: 没有会话 {}\n", main.label()))
    );
    let r = t
        .subs
        .command("other-instance", &["status", &main.label()], b"")
        .await;
    assert_eq!(r.code, 1);
    // 子会话的父会话是当前主会话。
    let (_, out, _) = run(&t, &["start", "codex"], "x").await;
    let sid: i64 = out.trim()[1..].parse().unwrap();
    assert_eq!(
        t.fx.store.backend_session(sid).unwrap().parent_session,
        Some(main.id)
    );
}

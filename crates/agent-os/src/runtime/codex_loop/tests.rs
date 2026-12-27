use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::*;
use crate::backend::codex::fake::{FakeCodex, Reply};
use crate::backend::codex::{Backoff, Hub};
use crate::config::CodexConfig;
use crate::testutil::{FakeSup, Fixture, fixture};

const V: &str = "0.178.0";

struct T {
    fx: Fixture,
    sup: Arc<FakeSup>,
    fake: Arc<FakeCodex>,
    hub: Arc<Hub>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for T {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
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

/// 账号已登录、实例主后端为 `codex`、循环已启动。
async fn setup() -> T {
    setup_with(FakeSup::default()).await
}

async fn setup_with(sup: FakeSup) -> T {
    let sup = Arc::new(sup);
    let fx = fixture();
    fx.store
        .create_codex_account("a1", "A", "chatgpt", None, 64000, None)
        .unwrap();
    fx.store
        .conn()
        .execute(
            "UPDATE instances SET backend='codex', codex_account='a1' WHERE id=?1",
            [&fx.id],
        )
        .unwrap();
    let fake = FakeCodex::new(V);
    fake.log_in("eric@example.com");
    let hub = Hub::new(
        fx.store.clone(),
        sup.clone(),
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
    let mut t = T {
        fx,
        sup,
        fake,
        hub,
        task: None,
    };
    start(&mut t);
    t
}

fn start(t: &mut T) {
    let l = CodexLoop {
        id: t.fx.id.clone(),
        epoch: t.fx.store.get_instance(&t.fx.id).unwrap().epoch,
        store: t.fx.store.clone(),
        hub: t.hub.clone(),
        peer_limit: 100,
    };
    t.task = Some(tokio::spawn(l.run()));
}

fn outbox(t: &T) -> Vec<(i64, String)> {
    t.fx.store
        .conn()
        .prepare("SELECT reply_to, body FROM outbox WHERE instance_id=?1 ORDER BY id")
        .unwrap()
        .query_map([&t.fx.id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<crate::db::Result<_>>()
        .unwrap()
}

fn phases(t: &T) -> Vec<(String, String)> {
    t.fx.store
        .conn()
        .prepare("SELECT kind, phase FROM backend_requests WHERE instance_id=?1 ORDER BY id")
        .unwrap()
        .query_map([&t.fx.id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<crate::db::Result<_>>()
        .unwrap()
}

/// 实例的第一个本地请求。
fn first_request(t: &T) -> BackendRequest {
    let id: i64 =
        t.fx.store
            .conn()
            .query_row(
                "SELECT MIN(id) FROM backend_requests WHERE instance_id=?1",
                [&t.fx.id],
                |r| r.get(0),
            )
            .unwrap();
    t.fx.store.backend_request(id).unwrap()
}

fn starts(t: &T) -> Vec<Value> {
    t.fake.calls("turn/start")
}

fn main_thread(t: &T) -> String {
    t.fx.store
        .main_backend_session(&t.fx.id)
        .unwrap()
        .unwrap()
        .thread_id
        .unwrap()
}

fn input_text(call: &Value) -> String {
    call["input"][0]["text"].as_str().unwrap_or("").to_string()
}

#[test]
fn input_has_target_header_then_rows() {
    let fx = fixture();
    let m = fx.message("e1", "你好");
    let batch = fx.store.next_turn_batch(&fx.id, 0).unwrap().unwrap();
    let text = render_input(&batch);
    let (head, rest) = text.split_once("\n\n").unwrap();
    assert_eq!(head, format!("自动回复目标：m{}", m.event_seq));
    assert!(rest.contains("你好"));
    assert_eq!(
        target_of(&batch),
        Some(("console".to_string(), "admin".to_string()))
    );
}

#[tokio::test]
async fn dispatches_batch_and_replies_once() {
    let t = setup().await;
    let m = t.fx.message("e1", "现在几点");
    until("自动回复", || outbox(&t).len() == 1).await;
    assert_eq!(outbox(&t)[0], (m.event_seq, "好的".to_string()));
    let call = &starts(&t)[0];
    assert!(input_text(call).starts_with(&format!("自动回复目标：m{}\n\n", m.event_seq)));
    assert!(input_text(call).contains("现在几点"));
    let s = t.fx.store.main_backend_session(&t.fx.id).unwrap().unwrap();
    assert_eq!(
        call["clientUserMessageId"].as_str().unwrap(),
        format!("{}:r1", t.fx.id)
    );
    assert_eq!(s.account.as_deref(), Some("a1"));
    assert_eq!(
        t.fake.thread_memory_mode(&main_thread(&t)).as_deref(),
        Some("disabled")
    );
    until("请求结算", || {
        phases(&t) == vec![("turn".into(), "completed".into())]
    })
    .await;
    // 下一条来信新开一个回合，线程不变。
    t.fx.message("e2", "再问一次");
    until("第二次回复", || outbox(&t).len() == 2).await;
    assert_eq!(starts(&t).len(), 2);
    assert_eq!(t.fake.threads().len(), 1);
}

/// Runtime 重启时 app-server 还在跑这个回合：对账恢复进行中的回合和自动回复目标，
/// 同一发送方的新来信照常追加；线程忙时先不核对环境，回合结束后再核对。
#[tokio::test]
async fn runtime_restart_mid_turn_keeps_steering() {
    let mut t = setup().await;
    t.fake.push_reply(Reply::Hold);
    t.fx.message("e1", "第一句");
    until("请求进行中", || {
        phases(&t) == vec![("turn".into(), "running".into())]
    })
    .await;
    // 只重启循环，账号进程照常运行。
    t.task.take().unwrap().abort();
    start(&mut t);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(phases(&t), vec![("turn".into(), "running".into())]);
    t.fx.message("e2", "补充一句");
    until("追加", || t.fake.calls("turn/steer").len() == 1).await;
    until("追加并入", || {
        phases(&t)
            .iter()
            .any(|(k, p)| k == "steer" && p != "submitted")
    })
    .await;
    let thread = main_thread(&t);
    // 重启后线程忙，没有选回环境。
    let selects = t.fake.calls("thread/settings/update").len();
    assert!(t.fake.finish(&thread, Reply::Answer("好".into())));
    until("回复", || outbox(&t).len() == 1).await;
    // 回合结束后重新绑定：选回本代环境并核对，再派发新回合。
    t.fx.message("e3", "再问一句");
    until("新回合回复", || outbox(&t).len() == 2).await;
    assert!(t.fake.calls("thread/settings/update").len() > selects);
}

#[tokio::test]
async fn same_sender_is_steered_into_the_running_turn() {
    let t = setup().await;
    t.fake.push_reply(Reply::Hold);
    t.fx.message("e1", "第一句");
    until("回合开始", || starts(&t).len() == 1).await;
    until("请求进行中", || {
        phases(&t) == vec![("turn".into(), "running".into())]
    })
    .await;
    t.fx.message("e2", "补充一句");
    until("追加", || t.fake.calls("turn/steer").len() == 1).await;
    until("追加并入", || {
        phases(&t)
            .iter()
            .any(|(k, p)| k == "steer" && p != "submitted")
    })
    .await;
    assert!(
        t.fake
            .finish(&main_thread(&t), Reply::Answer("两句都收到".into()))
    );
    until("自动回复", || outbox(&t).len() == 1).await;
    assert_eq!(outbox(&t)[0].1, "两句都收到");
    // 追加并入原请求，不再单独派发。
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(starts(&t).len(), 1);
    assert_eq!(outbox(&t).len(), 1);
}

#[tokio::test]
async fn failed_turn_writes_no_reply() {
    let t = setup().await;
    t.fake.push_reply(Reply::Fail("模型出错".into()));
    t.fake.push_reply(Reply::Commentary("想一想".into()));
    t.fx.message("e1", "一");
    until("失败", || {
        phases(&t) == vec![("turn".into(), "failed".into())]
    })
    .await;
    t.fx.message("e2", "二");
    until("只有说明的回合结束", || {
        phases(&t).len() == 2 && phases(&t)[1].1 == "completed"
    })
    .await;
    assert!(outbox(&t).is_empty());
}

#[tokio::test]
async fn app_server_crash_reconciles_the_open_request() {
    let t = setup().await;
    t.fake.push_reply(Reply::Hold);
    t.fx.message("e1", "长任务");
    until("请求进行中", || {
        phases(&t) == vec![("turn".into(), "running".into())]
    })
    .await;
    let thread = main_thread(&t);
    t.fake.crash();
    // 重启后对账：模拟 app-server 把崩溃时的回合记为中断，但 Runtime 没发过中断、连接换过，
    // 结果无法核实，记 unknown。
    until("对账结算", || {
        phases(&t).first() == Some(&("turn".to_string(), "unknown".to_string()))
    })
    .await;
    let req = first_request(&t);
    assert_eq!(req.diagnostic.as_deref(), Some(CONN_CHANGED));
    assert!(outbox(&t).is_empty());
    // 线程被恢复，新来信照常派发。
    t.fx.message("e2", "还在吗");
    until("恢复后回复", || outbox(&t).len() == 1).await;
    assert_eq!(main_thread(&t), thread);
    assert!(!t.fake.calls("thread/resume").is_empty());
    // Codex 不保存开发者说明：恢复时要重新带上。
    assert!(!t.fake.thread_instructions(&thread).unwrap().is_empty());
}

#[tokio::test]
async fn disconnect_during_turn_settles_unknown() {
    let t = setup().await;
    t.fake.push_reply(Reply::Hold);
    t.fx.message("e1", "跑命令");
    until("请求进行中", || {
        phases(&t) == vec![("turn".into(), "running".into())]
    })
    .await;
    let env = crate::backend::codex::env_id(&t.fx.id, t.fx.epoch);
    t.fake.disconnect_env(&env);
    until("结果未知", || {
        phases(&t).first() == Some(&("turn".to_string(), "unknown".to_string()))
    })
    .await;
    // 断开后立即中断回合，模型不会在同一回合重跑结果未知的命令。
    until("断开后中断回合", || {
        t.fake.calls("turn/interrupt").len() == 1
    })
    .await;
    assert!(
        !t.fake
            .finish(&main_thread(&t), Reply::Answer("完成".into()))
    );
    assert!(first_request(&t).interrupt_sent);
    // 结果未知写一条唤醒的系统事件，模型下一回合会看到；它没有自动回复目标。
    until("系统事件回合结束", || {
        phases(&t).len() == 2 && phases(&t)[1].1 == "completed"
    })
    .await;
    assert!(input_text(&starts(&t)[1]).starts_with("自动回复目标：none"));
    assert!(outbox(&t).is_empty());
}

/// Codex 的重试与错误通知只记后端事件，不改请求；回合照常结算和回复。
#[tokio::test]
async fn retry_notices_are_recorded_without_settling() {
    let t = setup().await;
    t.fake.push_reply(Reply::Hold);
    t.fx.message("e1", "查天气");
    until("请求进行中", || {
        phases(&t) == vec![("turn".into(), "running".into())]
    })
    .await;
    let req = first_request(&t).id;
    let thread = main_thread(&t);
    assert!(t.fake.notify_error(&thread, "stream disconnected", true));
    until("记下重试", || {
        t.fx.store
            .retrying(req)
            .unwrap()
            .is_some_and(|(m, _)| m == "stream disconnected")
    })
    .await;
    assert_eq!(phases(&t), vec![("turn".into(), "running".into())]);
    assert!(t.fake.notify_error(&thread, "rate limited", false));
    until("记下错误", || {
        t.fx.store.retrying(req).unwrap().is_none()
    })
    .await;
    assert!(t.fake.finish(&thread, Reply::Answer("晴".into())));
    until("回复", || outbox(&t).len() == 1).await;
    assert_eq!(phases(&t), vec![("turn".into(), "completed".into())]);
    let session = t.fx.store.main_backend_session(&t.fx.id).unwrap().unwrap();
    let (events, _) = t.fx.store.backend_events(session.id, None, 0, 200).unwrap();
    let kinds: Vec<_> = events
        .iter()
        .filter(|e| e.request_id == Some(req))
        .map(|e| e.kind.as_str())
        .collect();
    assert!(
        kinds.contains(&"retry") && kinds.contains(&"error"),
        "{kinds:?}"
    );
}

#[tokio::test]
async fn epoch_change_interrupts_and_stops() {
    let mut t = setup().await;
    t.fake.push_reply(Reply::Hold);
    t.fx.message("e1", "慢慢来");
    until("请求进行中", || {
        phases(&t) == vec![("turn".into(), "running".into())]
    })
    .await;
    t.fx.store
        .conn()
        .execute("UPDATE instances SET epoch=epoch+1 WHERE id=?1", [&t.fx.id])
        .unwrap();
    t.fx.store
        .record_system(&t.fx.id, serde_json::json!({"kind": "x"}), false, false)
        .unwrap();
    let task = t.task.take().unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("循环结束")
        .unwrap();
    assert_eq!(t.fake.calls("turn/interrupt").len(), 1);
    assert_eq!(phases(&t), vec![("turn".into(), "interrupted".into())]);
    assert!(!t.fake.calls("thread/backgroundTerminals/clean").is_empty());
}

#[tokio::test]
async fn instructions_change_keeps_the_thread() {
    let t = setup().await;
    t.fx.message("e1", "一");
    until("第一次回复", || outbox(&t).len() == 1).await;
    let old = t.fx.store.main_backend_session(&t.fx.id).unwrap().unwrap();
    let thread = old.thread_id.clone().unwrap();
    // 授予管理权改变开发者说明：下一回合前换上新说明，线程和上下文不变。
    t.fx.store
        .conn()
        .execute("UPDATE instances SET can_manage=1 WHERE id=?1", [&t.fx.id])
        .unwrap();
    t.fx.message("e2", "二");
    until("第二次回复", || outbox(&t).len() == 2).await;
    let new = t.fx.store.main_backend_session(&t.fx.id).unwrap().unwrap();
    assert_eq!(new.id, old.id);
    assert_eq!(new.thread_id.as_deref(), Some(thread.as_str()));
    assert_ne!(new.instructions_sha, old.instructions_sha);
    let inst = t.fx.store.get_instance(&t.fx.id).unwrap();
    let text = instructions::developer_instructions(&inst, "main");
    assert_eq!(t.fake.thread_instructions(&thread).unwrap(), text);
    let injected = t.fake.calls("thread/inject_items");
    assert_eq!(injected.len(), 1);
    let item = &injected[0]["items"][0];
    assert_eq!(item["role"], "developer");
    assert!(
        item["content"][0]["text"]
            .as_str()
            .unwrap()
            .ends_with(&text)
    );
    // 之后不再重复。
    t.fx.message("e3", "三");
    until("第三次回复", || outbox(&t).len() == 3).await;
    assert_eq!(t.fake.calls("thread/inject_items").len(), 1);
    assert_eq!(t.fake.calls("thread/unsubscribe").len(), 1);
}

#[tokio::test]
async fn interrupt_main_stops_the_running_turn() {
    let t = setup().await;
    assert!(!interrupt_main(&t.fx.store, &t.hub, &t.fx.id).await.unwrap());
    t.fake.push_reply(Reply::Hold);
    t.fx.message("e1", "停下");
    until("请求进行中", || {
        phases(&t) == vec![("turn".into(), "running".into())]
    })
    .await;
    assert!(interrupt_main(&t.fx.store, &t.hub, &t.fx.id).await.unwrap());
    until("中断结算", || {
        phases(&t) == vec![("turn".into(), "interrupted".into())]
    })
    .await;
    assert!(!t.fake.calls("thread/backgroundTerminals/clean").is_empty());
}

#[tokio::test]
async fn runtime_restart_reconciles_without_replay() {
    let mut t = setup().await;
    t.fake.push_reply(Reply::Hold);
    t.fx.message("e1", "长任务");
    until("请求进行中", || {
        phases(&t) == vec![("turn".into(), "running".into())]
    })
    .await;
    let thread = main_thread(&t);
    let session = t.fx.store.main_backend_session(&t.fx.id).unwrap().unwrap();
    // Runtime 退出：循环停止、账号进程随之退出（真实实例会被接管，代次不变）。
    t.task.take().unwrap().abort();
    t.hub.shutdown().await;
    t.fake.crash();
    t.hub = Hub::new(
        t.fx.store.clone(),
        Arc::new(FakeSup::default()),
        CodexConfig::default(),
        t.fake.spawner(),
        Backoff {
            first: Duration::from_millis(20),
            max: Duration::from_millis(80),
        },
    );
    t.hub.start_all();
    start(&mut t);
    // Codex 推断的 interrupted 不可信：Runtime 没发过中断，连接换过，记 unknown。
    until("对账结算", || {
        phases(&t).first() == Some(&("turn".to_string(), "unknown".to_string()))
    })
    .await;
    // 不重放、不回复；新来信照常派发到原线程、原会话。
    t.fx.message("e2", "还在吗");
    until("回复", || outbox(&t).len() == 1).await;
    assert_eq!(
        starts(&t)
            .iter()
            .filter(|c| input_text(c).contains("长任务"))
            .count(),
        1
    );
    assert_eq!(main_thread(&t), thread);
    assert_eq!(
        t.fx.store
            .main_backend_session(&t.fx.id)
            .unwrap()
            .unwrap()
            .id,
        session.id
    );
}

/// 暂停（runtime.md）：注册执行环境失败时实例进入 `paused` 并唤醒管理 Agent，循环继续
/// 重试；原因消失后改回 `waiting`，再处理积压的来信。
#[tokio::test]
async fn verification_failure_pauses_until_it_succeeds() {
    let sup = FakeSup::default();
    *sup.exec_version.lock().unwrap() = Some("codex-cli 0.170.0".into());
    let t = setup_with(sup).await;
    let mgr = t.fx.manager();
    let store = t.fx.store.clone();
    let id = t.fx.id.clone();
    until("暂停", || {
        store.get_instance(&id).unwrap().state == "paused"
    })
    .await;
    let inst = store.get_instance(&id).unwrap();
    assert!(
        inst.last_error
            .as_deref()
            .unwrap()
            .starts_with(PAUSE_PREFIX),
        "{:?}",
        inst.last_error
    );
    let m = t.fx.message("e1", "在吗");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(starts(&t).is_empty(), "paused instance dispatched");
    assert_eq!(store.get_instance(&id).unwrap().state, "paused");

    *t.sup.exec_version.lock().unwrap() = None;
    t.fx.message("e2", "现在呢");
    until("恢复后回复", || !outbox(&t).is_empty()).await;
    assert_eq!(outbox(&t)[0].0, m.event_seq);
    let inst = store.get_instance(&id).unwrap();
    assert!(inst.is_running(), "{}", inst.state);
    assert_eq!(inst.last_error, None);
    let notes = t.fx.notices(&mgr);
    assert!(
        notes
            .iter()
            .any(|(text, wake)| text.contains(" resumed") && !wake),
        "{notes:?}"
    );
}

/// 服务重启后 app-server 迟迟没有就绪（慢设备）：这不是核对失败，只等待，不暂停、
/// 不唤醒管理 Agent、不阻塞会话；就绪后照常处理积压的来信。
#[tokio::test]
async fn slow_app_server_start_waits_without_pausing() {
    let mut t = setup().await;
    let mgr = t.fx.manager();
    t.fx.message("e1", "第一句");
    until("回复", || outbox(&t).len() == 1).await;
    let thread = main_thread(&t);
    let session = || t.fx.store.main_backend_session(&t.fx.id).unwrap().unwrap();
    let before = session().status;

    t.task.take().unwrap().abort();
    t.hub.shutdown().await;
    t.fake.crash();
    t.fake.hold_spawn(true);
    t.hub = Hub::new(
        t.fx.store.clone(),
        t.sup.clone(),
        CodexConfig::default(),
        t.fake.spawner(),
        Backoff::default(),
    );
    t.hub.start_all();
    start(&mut t);
    t.fx.message("e2", "重启后");
    // 库里的账号状态还是上次的 `ready`。
    assert_eq!(t.fx.store.codex_account("a1").unwrap().status, "ready");
    let deadline = tokio::time::Instant::now() + CONN_WAIT + Duration::from_secs(1);
    while tokio::time::Instant::now() < deadline {
        let i = t.fx.store.get_instance(&t.fx.id).unwrap();
        assert!(i.is_running(), "{}：{:?}", i.state, i.last_error);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let s = t.fx.store.main_backend_session(&t.fx.id).unwrap().unwrap();
    assert_eq!(s.status, before);

    t.fake.hold_spawn(false);
    until("就绪后回复", || outbox(&t).len() == 2).await;
    assert_eq!(main_thread(&t), thread);
    assert_eq!(t.fx.notices(&mgr), vec![]);
}

/// 核对途中 app-server 退出：等它重启，同样不算核对失败。
#[tokio::test]
async fn app_server_exit_while_binding_does_not_pause() {
    let mut t = setup().await;
    let mgr = t.fx.manager();
    t.fx.message("e1", "第一句");
    until("回复", || outbox(&t).len() == 1).await;
    t.task.take().unwrap().abort();
    t.fake.hold_spawn(true);
    t.fake.crash_on("thread/settings/update");
    start(&mut t);
    until("app-server 退出", || {
        t.fx.store.codex_account("a1").unwrap().status == "error"
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    t.fake.hold_spawn(false);
    t.fx.message("e2", "还在吗");
    until("重启后回复", || outbox(&t).len() == 2).await;
    assert_eq!(t.fx.notices(&mgr), vec![]);
}

#[tokio::test]
async fn steer_wait_records_notes_and_merges_before_early_terminal() {
    let t = setup().await;
    t.fake.push_reply(Reply::Hold);
    t.fake.hold_steer_ack();
    t.fx.message("e1", "first");
    until("running", || {
        phases(&t) == vec![("turn".into(), "running".into())]
    })
    .await;
    t.fx.message("e2", "second");
    until("steer submitted", || t.fake.calls("turn/steer").len() == 1).await;
    let req = first_request(&t).id;
    let thread = main_thread(&t);
    assert!(
        t.fake
            .notify_error(&thread, "retry while awaiting steer", true)
    );
    until("notes while awaiting ack", || {
        t.fx.store
            .retrying(req)
            .unwrap()
            .is_some_and(|(m, _)| m == "retry while awaiting steer")
    })
    .await;
    assert!(t.fake.finish(&thread, Reply::Answer("both".into())));
    // The terminal notification precedes acknowledgement on the fake wire.
    t.fake.release_steer_ack();
    until("settled", || outbox(&t).len() == 1).await;
    assert_eq!(
        phases(&t),
        vec![
            ("turn".into(), "completed".into()),
            ("steer".into(), "completed".into())
        ]
    );
    assert_eq!(outbox(&t)[0].1, "both");
    assert_eq!(starts(&t).len(), 1);
}

/// 追加已送到线程，但 Main 在回执入库前退出。恢复后对账必须先并入，再结算。
#[tokio::test]
async fn restart_during_steer_neither_replays_nor_blocks_handoff() {
    let mut t = setup().await;
    t.fake.push_reply(Reply::Hold);
    t.fake.hold_steer_ack();
    t.fx.message("e1", "first");
    until("running", || {
        phases(&t) == vec![("turn".into(), "running".into())]
    })
    .await;
    let added = t.fx.message("e2", "second");
    until("steer submitted", || t.fake.calls("turn/steer").len() == 1).await;
    let task = t.task.take().unwrap();
    task.abort();
    let _ = task.await;
    t.fake.release_steer_ack();
    assert!(
        t.fake
            .finish(&main_thread(&t), Reply::Answer("both".into()))
    );
    start(&mut t);
    until("settled", || !outbox(&t).is_empty()).await;
    assert_eq!(
        phases(&t),
        vec![
            ("turn".into(), "completed".into()),
            ("steer".into(), "completed".into())
        ]
    );
    assert_eq!(first_request(&t).upto, Some(added.timeline_seq));
    assert_eq!(starts(&t).len(), 1);
    assert_eq!(outbox(&t).len(), 1);
}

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
        }),
    };
    Env {
        fx,
        model,
        conn,
        sup,
        lp,
    }
}

impl Env {
    fn st(&self) -> super::super::store_ext::LoopState {
        self.fx.store.loop_state(&self.fx.id).unwrap()
    }
    fn inst(&self) -> Instance {
        self.fx.store.get_instance(&self.fx.id).unwrap()
    }
    async fn compact(&self) {
        self.lp.compact(&self.inst(), &self.st(), &self.conn).await;
    }
    fn request_text(&self) -> String {
        let b = context::build(&self.fx.store, &self.inst(), &self.st(), 1024, false).unwrap();
        b.request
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
    assert!(e.request_text().contains("摘要：用户要求整理示例日志。"));
}

/// 审查 P1：第二次压缩的摘要请求要带上第一次的摘要。
#[tokio::test]
async fn second_compaction_sees_previous_summary() {
    let e = env().await;
    e.fx.message("a", "长期目标：每天生成示例日报。");
    e.model.summaries.lock().unwrap().extend([
        Some("摘要一：长期目标是每天生成示例日报。".to_string()),
        Some("摘要二".to_string()),
    ]);
    e.compact().await;
    e.fx.message("b", "顺便把示例表格转成 CSV。");
    e.compact().await;
    let reqs = e.model.summary_requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[1].contains("摘要一：长期目标是每天生成示例日报。"),
        "second summary request lost the first summary:\n{}",
        reqs[1]
    );
    assert!(reqs[1].contains("顺便把示例表格转成 CSV。"));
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
        .push(Some("摘要一：长期目标是每天生成示例日报。".into()));
    e.compact().await;
    e.fx.message("b", "顺便把示例表格转成 CSV。");
    // 队列已空：第二次摘要请求返回 400，走确定性截断。
    e.compact().await;
    let sum = e.st().window_summary.unwrap_or_default();
    assert!(
        sum.contains("摘要一：长期目标是每天生成示例日报。"),
        "fallback summary lost the previous summary:\n{sum}"
    );
    assert!(sum.contains("顺便把示例表格转成 CSV。"));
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
    let built = context::build(&e.fx.store, &e.inst(), &st, 1024, false).unwrap();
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
    let built = context::build(&e.fx.store, &e.inst(), &st, 1024, false).unwrap();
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
    let built = context::build(&e.fx.store, &e.inst(), &st, 1024, false).unwrap();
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

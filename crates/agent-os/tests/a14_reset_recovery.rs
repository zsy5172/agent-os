//! 14：重建中断后继续完成；本机现场的代次高于数据库记录时暂停，之后分配代次不复用。
//! 进程驱动（真实的 daemon 与 bridge），只用合成数据。

mod common;

use agent_os::supervisor::rootfs::{Marker, write_marker};
use common::*;
use serde_json::json;

fn opts() -> Opts {
    Opts {
        process: true,
        ..Opts::default()
    }
}

async fn booted_reasons(c: &Client, id: &str) -> Vec<String> {
    let tl = c
        .get(&format!("/api/instances/{id}/timeline?limit=200"))
        .await
        .body;
    tl["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "system" && i["kind"] == "booted")
        .map(|i| i["reason"].as_str().unwrap_or("").to_string())
        .collect()
}

fn op_phase(h: &Harness, op: &str) -> String {
    h.state.store.get_operation(op).unwrap().phase
}

/// 停机之后、启动之前服务退出：重启核对继续这次重建，分配新代次并重建系统目录。
#[tokio::test(flavor = "multi_thread")]
async fn interrupted_reset_is_continued_after_restart() {
    let h = Harness::with(opts()).await;
    let c = h.admin().await;
    let id = c.running("x").await;
    let e1 = h.epoch(&id);
    let patch = c.patch(&id, 1, json!({"runtime": {"cpu": 4}})).await;
    assert_eq!(patch.body["pending_runtime"], true, "{}", patch.text);
    let store = h.state.store.clone();
    let (op, created) = store
        .create_operation("admin", &id, "reset", "r1", &json!({}))
        .unwrap();
    assert!(created);
    store.set_operation_phase(&op, "stopping").unwrap();
    store.set_enabled(&id, false).unwrap();
    store.set_state(&id, "resetting", None).unwrap();
    drop(store);

    let h = h.restart().await;
    let c = h.admin().await;
    eventually(|| async { op_phase(&h, &op.id) == "succeeded" }).await;
    let inst = h.state.store.get_instance(&id).unwrap();
    assert!(inst.enabled);
    assert_eq!(inst.runtime_applied.cpu, 4.0);
    assert!(inst.epoch > e1);
    assert_eq!(
        booted_reasons(&c, &id).await.last().map(String::as_str),
        Some("admin_reset")
    );
}

/// 目标代次已分配、目标还没运行时服务退出：沿用这个代次再启动，不再递增。
#[tokio::test(flavor = "multi_thread")]
async fn interrupted_reset_reuses_the_target_epoch() {
    let h = Harness::with(opts()).await;
    let c = h.admin().await;
    let id = c.running("x").await;
    // 目标没有运行：先停掉，再把状态改成“已分配目标代次、正在启动”。
    let r = c.operate(&id, "stop-1", json!({"kind": "stop"})).await;
    let stop = r.body["id"].as_str().unwrap().to_string();
    assert_eq!(c.wait_op(&stop).await["phase"], "succeeded");
    let store = h.state.store.clone();
    store.set_enabled(&id, true).unwrap();
    let (op, _) = store
        .create_operation(
            "admin",
            &id,
            "reset",
            "r1",
            &json!({"reason": "agent_reset"}),
        )
        .unwrap();
    store.set_operation_phase(&op, "starting").unwrap();
    // 已分配目标代次（状态为 starting），沙箱还没启动。
    let (target, _) = store.begin_boot_after(&id, 0).unwrap();
    drop(store);

    let h = h.restart().await;
    let c = h.admin().await;
    eventually(|| async { op_phase(&h, &op.id) == "succeeded" }).await;
    assert_eq!(h.epoch(&id), target);
    assert_eq!(
        booted_reasons(&c, &id).await.last().map(String::as_str),
        Some("agent_reset")
    );
}

/// 数据库比现场旧（例如从备份恢复）：启动核对暂停实例，不接回、不启动；管理员启动后
/// 新代次高于现场，不复用。
#[tokio::test(flavor = "multi_thread")]
async fn newer_local_state_pauses_and_epochs_are_not_reused() {
    let h = Harness::with(opts()).await;
    let c = h.admin().await;
    let id = c.running("x").await;
    let e1 = h.epoch(&id);
    let inst_dir = h.dir.path().join("instances").join(&id);
    std::fs::create_dir_all(&inst_dir).unwrap();
    write_marker(
        &inst_dir,
        &Marker {
            epoch: e1 + 5,
            digest: "0".repeat(64),
            base_system: "debian-13".into(),
        },
    )
    .unwrap();

    let h = h.restart().await;
    let c = h.admin().await;
    let inst = h.state.store.get_instance(&id).unwrap();
    assert_eq!(inst.state, "paused", "{:?}", inst.last_error);
    assert_eq!(inst.epoch, e1);
    assert!(
        inst.last_error
            .as_deref()
            .is_some_and(|e| e.contains(&format!("{}", e1 + 5))),
        "{:?}",
        inst.last_error
    );
    let r = c.operate(&id, "start-1", json!({"kind": "start"})).await;
    let op = r.body["id"].as_str().unwrap().to_string();
    assert_eq!(c.wait_op(&op).await["phase"], "succeeded");
    assert!(h.epoch(&id) > e1 + 5);
}

/// 实例自己反复 `agent reset`：先退避，30 分钟内满 5 次后暂停；管理员重启后恢复。
#[tokio::test(flavor = "multi_thread")]
async fn repeated_agent_resets_back_off_and_pause() {
    let h = Harness::with(Opts::default()).await;
    let c = h.admin().await;
    let boss = c.running("总管").await;
    assert!(c.set_manager(&boss, true).await.status.is_success());
    let id = c.running("x").await;
    let store = h.state.store.clone();
    // 把已有的操作整体往前推，代替等待。
    let pass = |minutes: i64| {
        let conn = store.conn();
        let rows: Vec<(String, String)> = conn
            .prepare("SELECT id, started_at FROM operations WHERE instance_id=?1")
            .unwrap()
            .query_map([&id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        for (op, at) in rows {
            let at = agent_os::util::parse_time(&at).unwrap() - chrono::Duration::minutes(minutes);
            conn.execute(
                "UPDATE operations SET started_at=?2 WHERE id=?1",
                [op, agent_os::util::fmt_time(at)],
            )
            .unwrap();
        }
    };
    let settled = || async {
        eventually(|| async {
            store
                .recent_operations(&id, 20)
                .unwrap()
                .iter()
                .all(|o| matches!(o.phase.as_str(), "succeeded" | "failed"))
        })
        .await;
    };
    let notices = || {
        let conn = store.conn();
        conn.query_row(
            "SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND wake=1
               AND payload LIKE '%agent reset paused%'",
            [&boss],
            |r| r.get::<i64>(0),
        )
        .unwrap()
    };

    pass(1);
    for wait in [1, 2, 4, 8] {
        let r = h.cli(&id, &["reset"], "").await;
        assert_eq!(r.code, 0, "{r:?}");
        settled().await;
        let e = h.epoch(&id);
        let r = h.cli(&id, &["reset"], "").await;
        assert_eq!(r.code, 1);
        assert!(r.err.contains(&format!("{wait} 分钟后")), "{r:?}");
        assert_eq!(h.epoch(&id), e, "没有重置");
        pass(wait);
    }
    assert_eq!(h.cli(&id, &["reset"], "").await.code, 0);
    settled().await;
    let e = h.epoch(&id);
    for _ in 0..2 {
        let r = h.cli(&id, &["reset"], "").await;
        assert_eq!(r.code, 1);
        assert!(r.err.contains("已暂停 agent reset"), "{r:?}");
    }
    assert_eq!(notices(), 1);
    let ops = store.recent_operations(&id, 20).unwrap();
    let failed: Vec<_> = ops.iter().filter(|o| o.phase == "failed").collect();
    assert_eq!(failed.len(), 1);
    assert!(failed[0].error.as_deref().unwrap().contains("5 次"));
    // 时间过去不自动恢复，实例照常运行。
    pass(24 * 60);
    assert_eq!(h.cli(&id, &["reset"], "").await.code, 1);
    assert_eq!(h.epoch(&id), e);
    assert_eq!(store.get_instance(&id).unwrap().state, "waiting");

    let r = c.operate(&id, "again", json!({"kind": "restart"})).await;
    let op = r.body["id"].as_str().unwrap().to_string();
    assert_eq!(c.wait_op(&op).await["phase"], "succeeded");
    assert_eq!(h.cli(&id, &["reset"], "").await.code, 0);
    settled().await;

    // 隔得开的重置不累计。
    for _ in 0..6 {
        pass(31);
        assert_eq!(h.cli(&id, &["reset"], "").await.code, 0);
        settled().await;
    }
}

/// A12：`agent reset` 只能重置自己，同时来的两次只重建一次，旧代次的请求无效。
#[tokio::test(flavor = "multi_thread")]
async fn a12_reset_takes_no_target_and_runs_once() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let a = c.running("甲").await;
    let b = c.running("乙").await;
    for args in [
        vec!["reset", &b],
        vec!["reset", "--instance", &b],
        vec!["reset", &a],
    ] {
        let r = h.cli(&a, &args, "").await;
        assert_eq!(r.code, 2, "{args:?} {r:?}");
    }
    assert_eq!((h.epoch(&a), h.epoch(&b)), (1, 1));

    let (x, y) = tokio::join!(h.cli(&a, &["reset"], ""), h.cli(&a, &["reset"], ""));
    assert_eq!(
        [x.code, y.code].iter().filter(|c| **c == 0).count(),
        1,
        "{x:?} {y:?}"
    );
    eventually(|| async {
        let ops = h.state.store.recent_operations(&a, 10).unwrap();
        h.epoch(&a) == 2 && ops.iter().all(|o| o.phase == "succeeded")
    })
    .await;
    // 上一代留下的请求。
    let r = h.cli_epoch(&a, 1, &["reset"], "").await;
    assert_ne!(r.code, 0, "{r:?}");
    let resets = h.state.store.recent_operations(&a, 10).unwrap();
    assert_eq!(resets.iter().filter(|o| o.kind == "reset").count(), 1);
    assert_eq!((h.epoch(&a), h.epoch(&b)), (2, 1));
}

/// 重建的目标已经在运行。分别模拟写开机事件之前和写操作结果之前崩溃。
#[test]
fn interrupted_reset_adopts_target_and_records_boot_once() {
    for committed in [false, true] {
        let rt = || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap()
        };
        let first = rt();
        let (id, op, epoch, left) = first.block_on(async {
            let h = Harness::with(opts()).await;
            let c = h.admin().await;
            let id = c.running("x").await;
            let store = &h.state.store;
            let epoch = h.epoch(&id);
            let (op, _) = store
                .create_operation("admin", &id, "reset", "r1", &json!({}))
                .unwrap();
            store.set_operation_phase(&op, "starting").unwrap();
            if !committed {
                let conn = store.conn();
                conn.execute(
                    "DELETE FROM timeline WHERE instance_id=?1 AND type='system'",
                    [&id],
                )
                .unwrap();
                conn.execute(
                    "DELETE FROM events WHERE instance_id=?1 AND source='system.booted'",
                    [&id],
                )
                .unwrap();
                conn.execute("UPDATE instances SET state='starting' WHERE id=?1", [&id])
                    .unwrap();
            }
            (id, op.id, epoch, h.survivors())
        });
        first.shutdown_timeout(std::time::Duration::from_secs(5));
        rt().block_on(async {
            let h = Harness::take_over(left).await;
            let c = h.admin().await;
            assert_eq!(op_phase(&h, &op), "succeeded");
            assert_eq!(h.epoch(&id), epoch);
            assert!(h.state.ctl.life.sup.is_connected(&id));
            let reason = if committed {
                "first_start"
            } else {
                "admin_reset"
            };
            assert_eq!(booted_reasons(&c, &id).await, [reason]);
        });
    }
}

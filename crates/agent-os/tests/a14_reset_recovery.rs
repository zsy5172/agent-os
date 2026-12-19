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

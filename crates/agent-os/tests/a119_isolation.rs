//! A119：运行方式的选择。模拟驱动按三种方式都支持，仍受节点所有者限制。

mod common;

use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};

fn json_of(out: &str) -> Value {
    serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("{e}: {out}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a119_defaults_to_the_strongest_and_switching_waits_for_rebuild() {
    let h = Harness::start().await;
    let c = h.admin().await;

    let node = c.get("/api/nodes/local").await.body;
    assert_eq!(
        node["isolation"]["available"],
        json!(["kvm", "container"]),
        "{node}"
    );
    assert_eq!(node["kvm_hint"], false);

    let v = c.create("日报", json!({})).await;
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["isolation"], "kvm", "{v}");

    // 新实例不再能选 gVisor。
    let r = c
        .post(
            "/api/instances",
            json!({"name": "旧式", "runtime": {"isolation": "gvisor"}}),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert_eq!(r.code(), "isolation_unavailable");
    assert_eq!(r.body["field"], "runtime.isolation");

    // 切换运行方式只进入待应用设置。
    let rev = v["config_rev"].as_i64().unwrap();
    let r = c
        .patch(&id, rev, json!({"runtime": {"isolation": "container"}}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let d = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(d["isolation"], "kvm");
    assert_eq!(d["runtime_pending"]["isolation"], "container");
    assert!(
        d["runtime_diff"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["field"] == "isolation"
                && x["applied"] == "kvm"
                && x["pending"] == "container"),
        "{d}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a119_owner_limit_hides_closed_ways() {
    let h = Harness::with(Opts {
        runtime_extra: "isolation = [\"container\"]".into(),
        ..Default::default()
    })
    .await;
    let c = h.admin().await;
    let node = c.get("/api/nodes/local").await.body;
    assert_eq!(
        node["isolation"]["available"],
        json!(["container"]),
        "{node}"
    );
    assert_eq!(node["kvm_hint"], true, "Main 不支持虚拟机时提示");
    let reasons = node["isolation"]["unavailable"].as_array().unwrap();
    assert!(
        reasons
            .iter()
            .any(|u| u["isolation"] == "kvm" && u["reason"] == "节点所有者没有开放"),
        "{node}"
    );
    let v = c.create("浇水", json!({})).await;
    assert_eq!(v["isolation"], "container");
    let r = c
        .post(
            "/api/instances",
            json!({"name": "日报", "runtime": {"isolation": "kvm"}}),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(r.text.contains("节点所有者没有开放"), "{}", r.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn a119_admin_cli_isolation() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let m = c.running("总管").await;
    assert_eq!(c.set_manager(&m, true).await.status, StatusCode::OK);
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "create",
                "--name",
                "浇水",
                "--isolation",
                "container",
                "--key",
                "k-iso",
                "--json",
            ],
            "",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let v = json_of(&r.out);
    assert_eq!(v["isolation"], "container", "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    let r = h.cli(&m, &["admin", "show", &id], "").await;
    assert!(r.out.contains("container"), "{}", r.out);
    let r = h
        .cli(
            &m,
            &["admin", "create", "--name", "旧式", "--isolation", "gvisor"],
            "",
        )
        .await;
    assert_eq!(r.code, 2, "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a119_gvisor_instances_get_a_migration_hint() {
    // 先只开放 gVisor 建一个旧式实例，再去掉限制重启，节点有了虚拟机和容器。
    let mut h = Harness::with(Opts {
        runtime_extra: "isolation = [\"gvisor\"]".into(),
        ..Default::default()
    })
    .await;
    let c = h.admin().await;
    let v = c.create("旧式", json!({})).await;
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["isolation"], "gvisor", "{v}");
    assert_eq!(v["gvisor_hint"], false, "节点只有 gVisor 时不提示");
    drop(c);
    h.opts_text = h.opts_text.replace("isolation = [\"gvisor\"]", "");
    let h = h.restart().await;
    let c = h.admin().await;

    let d = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(d["gvisor_hint"], true, "{d}");
    let list = c.get("/api/instances").await.body;
    let item = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == id.as_str())
        .unwrap()
        .clone();
    assert_eq!(item["gvisor_hint"], true, "{item}");
    assert_eq!(item["isolation"], "gvisor");
    let node = c.get("/api/nodes/local").await.body;
    assert_eq!(node["gvisor_instances"], 1, "{node}");

    // 改为容器后进入待应用，不再提示；节点计数在重建前仍算它。
    let r = c
        .patch(
            &id,
            d["config_rev"].as_i64().unwrap(),
            json!({"runtime": {"isolation": "container"}}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let d = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(d["gvisor_hint"], false, "{d}");
    let node = c.get("/api/nodes/local").await.body;
    assert_eq!(node["gvisor_instances"], 1);
}

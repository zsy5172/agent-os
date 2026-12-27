//! 执行节点的本机基础（18，A69）：节点表、新建时选节点、查看节点、关闭本机执行。
//! 只用合成数据。见 docs/implementation/nodes.md。

mod common;

use common::*;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

fn json_of(out: &str) -> Value {
    serde_json::from_str(out).unwrap_or_else(|e| panic!("{e}: {out}"))
}

async fn create_keyed(c: &Client, key: &str, body: Value) -> Resp {
    c.send(
        c.req(Method::POST, "/api/instances")
            .header("idempotency-key", key)
            .json(&body),
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a69_node_display_name_survives_restart() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let url = "/api/nodes/local";
    for bad in [
        json!({"name": " "}),
        json!({"name": "x".repeat(65)}),
        json!({"name":"甲","id":"乙"}),
    ] {
        let r = c.send(c.req(Method::PATCH, url).json(&bad)).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    }
    let r = c
        .send(
            c.req(Method::PATCH, "/api/nodes/nonexistent")
                .json(&json!({"name":"甲"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let id = c.running("实例").await;
    let actor = agent_os::manage::Actor::Agent {
        id: id.clone(),
        epoch: h.epoch(&id),
    };
    assert_eq!(c.set_manager(&id, true).await.status, StatusCode::OK);
    assert_eq!(
        h.state
            .ctl
            .rename_node(&actor, "local", "新名")
            .unwrap_err()
            .code,
        "admin_only"
    );
    let r = c
        .send(c.req(Method::PATCH, url).json(&json!({"name":" 工作站 "})))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["name"], "工作站");
    assert_eq!(r.body["instance_list"][0]["id"], id);
    assert!(c.get("/api/audit").await.text.contains("node_rename"));
    let h = h.restart().await;
    let c = h.admin().await;
    assert_eq!(c.get(url).await.body["name"], "工作站");
    let detail = c.get("/api/nodes/local?machine=true").await.body;
    assert!(detail["machine"]["cpus"].as_u64().unwrap() > 0);
    assert_eq!(detail["latency_ms"], 0);
    assert!(detail["allocated"]["memory_mb"].is_number());
    assert_eq!(c.get("/api/nodes").await.body["items"][0]["id"], "local");
}

#[tokio::test(flavor = "multi_thread")]
async fn a69_local_node_and_create() {
    let h = Harness::start().await;
    let c = h.admin().await;

    let r = c.get("/api/nodes").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let items = r.body["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{}", r.text);
    let n = &items[0];
    assert_eq!(n["id"], "local");
    assert_eq!(n["kind"], "local");
    assert_eq!(n["status"], "active");
    assert_eq!(n["available"], true);
    assert!(n["problem"].is_null());
    assert!(
        matches!(n["arch"].as_str(), Some("x86_64" | "arm64")),
        "{n}"
    );
    assert_eq!(n["base_systems"], json!(["debian-13", "alpine-3"]));

    // 不指定和指定 local 都能新建；列表和详情带所属节点。
    let a = c.create("甲", json!({})).await;
    assert_eq!(a["node_id"], "local");
    let b = c.create("乙", json!({"node_id": "local"})).await;
    assert_eq!(b["node_id"], "local");
    let list = c.get("/api/instances").await.body;
    assert!(
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["node_id"] == "local"),
        "{list}"
    );

    // 节点不存在、基础系统不在节点列表中。
    let r = c
        .post("/api/instances", json!({"name": "丙", "node_id": "nope"}))
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert_eq!(r.code(), "node_not_found");
    let r = c
        .post(
            "/api/instances",
            json!({"name": "丙", "runtime": {"base_system": "plan9"}}),
        )
        .await;
    assert_eq!(r.code(), "invalid_field", "{}", r.text);
    assert_eq!(r.body["field"], "runtime.base_system");

    // 带幂等键重试返回同一实例和同一节点。
    let body = json!({"name": "丁", "node_id": "local"});
    let r1 = create_keyed(&c, "node-create-1", body.clone()).await;
    assert_eq!(r1.status, StatusCode::CREATED, "{}", r1.text);
    let r2 = create_keyed(&c, "node-create-1", body).await;
    assert_eq!(r2.body["id"], r1.body["id"], "{}", r2.text);
    assert_eq!(r2.body["node_id"], "local");

    // 修改请求不接受所属节点。
    let id = a["id"].as_str().unwrap();
    let rev = a["config_rev"].as_i64().unwrap();
    let r = c.patch(id, rev, json!({"node_id": "local"})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);

    let r = c.get("/api/nodes/local").await;
    assert_eq!(r.body["instances"], 3, "{}", r.text);
    assert_eq!(r.body["instance_list"].as_array().unwrap().len(), 3);
    assert_eq!(c.get("/api/nodes/nope").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn a69_admin_cli_nodes() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let m = c.running("总管").await;
    let other = c.running("新闻").await;
    assert_eq!(c.set_manager(&m, true).await.status, StatusCode::OK);

    let r = h.cli(&m, &["admin", "nodes"], "").await;
    assert_eq!(r.code, 0, "{r:?}");
    assert!(
        r.out.contains("local") && r.out.contains("本机"),
        "{}",
        r.out
    );
    let r = h.cli(&m, &["admin", "nodes", "--json"], "").await;
    let n = &json_of(&r.out)[0];
    assert_eq!(n["id"], "local", "{}", r.out);
    // 总管按这些选机器：资源、延迟和运行中的实例占用的配额。
    assert!(n["machine"]["cpus"].as_u64().unwrap() > 0, "{}", r.out);
    assert!(n["machine"]["memory_free_mb"].as_u64().unwrap() > 0);
    assert_eq!(n["latency_ms"], 0);
    assert_eq!(n["allocated"]["cpu"], 4.0, "{}", r.out);

    let r = h.cli(&m, &["admin", "node", "info", "local"], "").await;
    assert_eq!(r.code, 0, "{r:?}");
    assert!(r.out.contains(&other), "{}", r.out);

    let r = h
        .cli(
            &m,
            &[
                "admin",
                "create",
                "--name",
                "日报",
                "--node",
                "local",
                "--cpu",
                "1",
                "--memory-mb",
                "1024",
                "--key",
                "k-node",
                "--json",
            ],
            "",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let v = json_of(&r.out);
    assert_eq!(v["node_id"], "local");
    assert_eq!(v["runtime_pending"]["memory_mb"], 1024, "{v}");
    // 新建时给的提示词接在默认提示词后面，新实例仍知道怎样执行和回复。
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "create",
                "--name",
                "月报",
                "--prompt-stdin",
                "--key",
                "k-node-3",
                "--json",
            ],
            "只写月报。\n",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let v = json_of(&r.out);
    let p = v["prompt"].as_str().unwrap();
    assert!(p.starts_with(&agent_os::prompt::default_prompt()), "{p}");
    assert!(p.ends_with("只写月报。\n"), "{p}");
    let r = h
        .cli(
            &m,
            &[
                "admin", "create", "--name", "周报", "--node", "nope", "--key", "k-node-2",
            ],
            "",
        )
        .await;
    assert_ne!(r.code, 0, "{r:?}");
    assert!(r.err.contains("nope"), "{r:?}");

    // 普通实例没有管理权。
    assert_eq!(h.cli(&other, &["admin", "nodes"], "").await.code, 77);
    assert_eq!(
        h.cli(&other, &["admin", "node", "info", "local"], "")
            .await
            .code,
        77
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a69_local_execution_off() {
    let h = Harness::with(Opts {
        process: true,
        ..Default::default()
    })
    .await;
    let c = h.admin().await;
    let id = c.running("本机").await;
    let stop = c.operate(&id, "stop-1", json!({"kind": "stop"})).await;
    c.wait_op(stop.body["id"].as_str().unwrap()).await;
    let events = h.count("SELECT COUNT(*) FROM events WHERE instance_id=?1", &id);
    // 构造服务在实例运行时退出的情形：已启用、有沙箱记录，但沙箱进程已不在。
    h.state
        .store
        .conn()
        .execute(
            "UPDATE instances SET enabled=1, state='waiting' WHERE id=?1",
            agent_os::db::params![id],
        )
        .unwrap();

    // 关闭本机执行后重启。
    let mut h = h;
    h.opts_text.push_str("\n[nodes]\nlocal = false\n");
    let h = h.restart().await;
    let c = h.admin().await;

    let n = &c.get("/api/nodes").await.body["items"][0];
    assert_eq!(n["id"], "local");
    assert_eq!(n["available"], false, "{n}");
    assert!(
        n["problem"].as_str().unwrap().starts_with("node_offline"),
        "{n}"
    );

    // 启动核对查不到沙箱状态，保留实例状态，不当作沙箱退出。
    let d = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(d["state"], "waiting", "{d}");
    assert_eq!(d["node_id"], "local");

    let r = c.post("/api/instances", json!({"name": "新"})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert_eq!(r.code(), "node_required");
    let r = c
        .post("/api/instances", json!({"name": "新", "node_id": "local"}))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert_eq!(r.code(), "node_offline");
    let r = c
        .post("/api/instances", json!({"name": "新", "node_id": "nope"}))
        .await;
    assert_eq!(r.code(), "node_not_found");

    // 已有的本机实例启动失败，历史保留。
    let r = c
        .operate(
            &id,
            "restart-off",
            json!({"kind": "restart", "force": true}),
        )
        .await;
    assert!(r.status.is_success(), "{}", r.text);
    let done = c.wait_op(r.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "failed", "{done}");
    assert!(done.to_string().contains("node_offline"), "{done}");
    assert_eq!(
        h.count("SELECT COUNT(*) FROM events WHERE instance_id=?1", &id),
        events
    );
}

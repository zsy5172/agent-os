//! 管理 Agent 的修改可以追溯与恢复，管理实例看到的事件（17）：A51、A52。
//! 模拟驱动，`agent` 命令直接经宿主接口调用。只用合成数据。

mod common;

use common::*;
use reqwest::{Method, StatusCode};
use serde_json::json;

async fn setup(c: &Client) -> (String, String) {
    let m = c.running("总管").await;
    let b = c.running("新闻").await;
    assert_eq!(c.set_manager(&m, true).await.status, StatusCode::OK);
    (m, b)
}

fn notices(h: &Harness, id: &str) -> Vec<(String, bool)> {
    h.events(id)
        .into_iter()
        .filter(|e| e.0 == "system.notice")
        .map(|e| (e.2, e.3))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a51_revisions_versions_and_unarchive() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let (m, b) = setup(&c).await;
    let path = format!("/api/instances/{b}");
    let d0 = c.get(&path).await.body;
    let rev0 = d0["config_rev"].as_i64().unwrap();

    let r = h
        .cli(
            &m,
            &[
                "admin",
                "config",
                "set",
                &b,
                "--rev",
                &rev0.to_string(),
                "--model",
                "demo-model-large",
                "--key",
                "k1",
            ],
            "",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "prompt",
                "set",
                &b,
                "--rev",
                &(rev0 + 1).to_string(),
                "--key",
                "k2",
            ],
            "你是新闻助手",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");

    // 修订历史与恢复。
    let revs = c.get(&format!("{path}/config-revisions")).await.body;
    assert_eq!(revs["config_rev"], rev0 + 2);
    assert!(revs["items"].as_array().unwrap().len() >= 3, "{revs}");
    let restore = |pre: i64| {
        c.send(
            c.req(
                Method::POST,
                &format!("{path}/config-revisions/{rev0}/restore"),
            )
            .header("if-match", pre.to_string()),
        )
    };
    let r = restore(rev0 + 1).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    let r = restore(rev0 + 2).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let d = c.get(&path).await.body;
    assert_eq!(d["config_rev"], rev0 + 3);
    assert_eq!(d["model"], "demo-model");
    assert_eq!(d["prompt"], d0["prompt"]);

    // 管理 Agent 改记忆前的旧内容可在管理页看到。
    let w = h
        .cli(
            &m,
            &[
                "admin", "memory", "write", &b, "agents", "--create", "--key", "m1",
            ],
            "# 旧说明\n",
        )
        .await;
    assert_eq!(w.code, 0, "{w:?}");
    let sha = w.out.split_whitespace().nth(3).unwrap().to_string();
    let w = h
        .cli(
            &m,
            &[
                "admin", "memory", "write", &b, "agents", "--etag", &sha, "--key", "m2",
            ],
            "# 新说明\n",
        )
        .await;
    assert_eq!(w.code, 0, "{w:?}");
    let v = c
        .get(&format!("{path}/memory/versions?file=agents"))
        .await
        .body;
    let items = v["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["content"] == "# 旧说明\n"), "{v}");
    assert!(items.iter().all(|i| i["file"] == "agents"), "{v}");
    // 网页的修改不保存旧版本。
    let n = items.len();
    let cur = c.get(&format!("{path}/memory/agents")).await.body["sha256"]
        .as_str()
        .unwrap()
        .to_string();
    let r = c
        .send(
            c.req(Method::PUT, &format!("{path}/memory/agents"))
                .header("if-match", format!("\"{cur}\""))
                .json(&json!({"content": "# 网页改的\n"})),
        )
        .await;
    assert!(r.status.is_success(), "{}", r.text);
    let v = c
        .get(&format!("{path}/memory/versions?file=agents"))
        .await
        .body;
    assert_eq!(v["items"].as_array().unwrap().len(), n);

    // 管理 Agent 归档的实例可在管理页恢复，工作区和配置不变。
    std::fs::write(h.workspace(&b).join("note.txt"), "合成数据").unwrap();
    let before = c.get(&path).await.body;
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "archive",
                &b,
                "--confirm",
                &b,
                "--wait",
                "--key",
                "ka",
            ],
            "",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let r = c.post(&format!("{path}/unarchive"), json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let after = c.get(&path).await.body;
    assert_eq!(after["archived"], false);
    assert_eq!(after["enabled"], false);
    for k in ["config_rev", "model", "prompt", "description", "runtime"] {
        assert_eq!(after[k], before[k], "{k}");
    }
    assert_eq!(
        std::fs::read_to_string(h.workspace(&b).join("note.txt")).unwrap(),
        "合成数据"
    );
    let r = c.post(&format!("{path}/unarchive"), json!({})).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn a52_what_the_manager_sees() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let (m, b) = setup(&c).await;
    let d = c.running("日报").await;

    // 其他实例进入 error 唤醒管理实例。
    h.state
        .store
        .set_state(&d, "error", Some("合成故障"))
        .unwrap();
    let n = notices(&h, &m);
    let err = n
        .iter()
        .find(|(t, _)| t.contains("error"))
        .expect("error 事件");
    assert!(err.1);
    assert!(
        err.0.contains(&d) && err.0.contains("合成故障"),
        "{}",
        err.0
    );
    // 自动恢复随下一批事件交付，不唤醒；管理员自己启动的不写。
    for (epoch, reason) in [(1, "init_crash"), (2, "host_reboot"), (3, "admin_start")] {
        h.state
            .store
            .finish_boot(&d, epoch + 100, json!({ "reason": reason }))
            .unwrap();
    }
    let n = notices(&h, &m);
    let back: Vec<_> = n.iter().filter(|(t, _)| t.contains("recovered")).collect();
    assert_eq!(back.len(), 2, "{back:?}");
    assert!(back[0].0.contains(&format!("{d} recovered: init_crash")));
    assert!(back[1].0.contains(&format!("{d} recovered: host_reboot")));
    assert!(back.iter().all(|(_, wake)| !wake));

    // 事件只写给管理实例。
    assert!(notices(&h, &d).iter().all(|(t, _)| !t.contains("error")));

    // 网页操作随下一批事件交付，不唤醒。
    let op = c.operate(&b, "stop-b", json!({"kind": "stop"})).await;
    c.wait_op(op.body["id"].as_str().unwrap()).await;
    let n = notices(&h, &m);
    let stop = n
        .iter()
        .find(|(t, _)| t.contains("admin stopped"))
        .expect("网页操作事件");
    assert!(!stop.1);

    // 管理实例的上下文不含其他实例的会话。
    let r = c
        .post(
            &format!("/api/instances/{d}/messages"),
            json!({"client_msg_id": "c-1", "body": "只给日报的来信"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert!(h.events(&m).iter().all(|e| !e.2.contains("只给日报的来信")));

    // 预览能看到管理说明，收回后消失；管理权变化写给获得或失去的实例，不唤醒。
    let preview = |id: String| {
        let c = &c;
        async move {
            c.get(&format!("/api/instances/{id}/prompt-preview"))
                .await
                .body["system_prompt"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };
    assert!(
        preview(m.clone())
            .await
            .contains("你拥有这台 Agent OS 的管理权")
    );
    assert!(!preview(b.clone()).await.contains("管理权"));
    assert_eq!(c.set_manager(&m, false).await.status, StatusCode::OK);
    assert!(!preview(m.clone()).await.contains("管理权"));
    let n = notices(&h, &m);
    let revoked = n
        .iter()
        .find(|(t, _)| t.contains("revoked"))
        .expect("收回事件");
    assert!(!revoked.1);
    assert_eq!(c.set_manager(&b, true).await.status, StatusCode::OK);
    let n = notices(&h, &b);
    let granted = n
        .iter()
        .find(|(t, _)| t.contains("granted"))
        .expect("授予事件");
    assert!(!granted.1);
}

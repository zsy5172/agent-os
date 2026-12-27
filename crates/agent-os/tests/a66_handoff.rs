//! 切换主后端或账号（13 的交接）：A66 中管理端的部分。提示词预览、预检失败保留原会话、
//! 进行中的请求阻止交接、成功后旧主会话为 `handed_off` 并写交接摘要、换账号关闭旧账号
//! 的子会话。模拟驱动、模拟 app-server。只用合成数据。

mod common;

use agent_os::runtime::store_backend::{NewSession, QueueTurn, Settle};
use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};

async fn account(h: &Harness, c: &Client, id: &str, email: &str) {
    let r = c
        .post(
            "/api/codex/accounts",
            json!({"id": id, "method": "chatgpt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let r = c
        .post(
            &format!("/api/codex/accounts/{id}/login"),
            json!({"type": "chatgpt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    h.fake(id).complete_login(email, true);
    eventually(|| async {
        c.get(&format!("/api/codex/accounts/{id}")).await.body["status"] == json!("ready")
    })
    .await;
}

fn session(h: &Harness, inst: &str, role: &str, account: &str) -> i64 {
    h.state
        .store
        .create_backend_session(&NewSession {
            instance: inst,
            role,
            parent: None,
            backend: "codex",
            version: CODEX_VERSION,
            account: Some(account),
            identity: None,
            cwd: "/workspace",
            epoch: h.epoch(inst),
            instructions_sha: None,
            handoff_summary: None,
        })
        .unwrap()
        .id
}

fn handoffs(h: &Harness, id: &str) -> Vec<String> {
    let conn = h.state.store.conn();
    let st = conn
        .prepare("SELECT payload FROM timeline WHERE instance_id=?1 AND type='system' ORDER BY seq")
        .unwrap();
    st.query_map(agent_os::db::params![id], |r| r.get::<String>(0))
        .unwrap()
        .map(|p| serde_json::from_str::<Value>(&p.unwrap()).unwrap())
        .filter(|p| p["kind"] == json!("handoff"))
        .map(|p| p["text"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a66_preview_preflight_and_handoff() {
    let h = Harness::with(Opts {
        codex: true,
        ..Opts::default()
    })
    .await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    let r = c
        .post(
            "/api/codex/accounts",
            json!({"id": "b1", "method": "chatgpt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);

    let inst = c.create("助手", json!({})).await;
    let id = inst["id"].as_str().unwrap().to_string();
    let path = format!("/api/instances/{id}");
    let p = c.get(&format!("{path}/prompt-preview")).await.body;
    assert_eq!(p["backend"], json!("native"));
    assert!(p["codex"].is_null());
    assert!(p["system_prompt"].as_str().is_some());

    // 主后端为 codex 时必须有账号；补充要求有长度上限。
    let rev = c.get(&path).await.body["config_rev"].as_i64().unwrap();
    let r = c.patch(&id, rev, json!({"backend": "codex"})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.code(), "codex_account_required");
    let r = c
        .patch(&id, rev, json!({"codex_prompt": "长".repeat(20_001)}))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // 预检失败：账号未登录。原配置不变。
    let r = c
        .patch(&id, rev, json!({"backend": "codex", "codex_account": "b1"}))
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert_eq!(r.code(), "account_not_ready");
    let d = c.get(&path).await.body;
    assert_eq!(d["backend"], json!("native"));
    assert_eq!(d["config_rev"].as_i64(), Some(rev));
    assert!(handoffs(&h, &id).is_empty());
    let r = c
        .patch(
            &id,
            rev,
            json!({"backend": "codex", "codex_account": "nobody"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.code(), "account_missing");

    // 原生改为 Codex。
    let decision = h.state.store.get_instance(&id).unwrap().decision;
    let r = c
        .patch(
            &id,
            rev,
            json!({"backend": "codex", "codex_account": "a1", "codex_prompt": "回答用中文。"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["backend"], json!("codex"));
    assert_eq!(r.body["codex_account"], json!("a1"));
    let hs = handoffs(&h, &id);
    assert_eq!(hs.len(), 1);
    assert!(
        hs[0].starts_with("handoff (backend native -> codex)"),
        "{}",
        hs[0]
    );
    assert!(h.state.store.get_instance(&id).unwrap().decision > decision);
    let p = c.get(&format!("{path}/prompt-preview")).await.body;
    assert_eq!(p["backend"], json!("codex"));
    let text = p["codex"]["developer_instructions"].as_str().unwrap();
    assert!(
        text.contains("/workspace") && text.ends_with("回答用中文。\n"),
        "{text}"
    );

    // 主会话有进行中的请求：409，原会话不变。
    let start = c.operate(&id, "start", json!({"kind": "start"})).await;
    let done = c.wait_op(start.body["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    let main = session(&h, &id, "main", "a1");
    let sub = session(&h, &id, "sub", "a1");
    let store = &h.state.store;
    assert!(
        store
            .queue_sub_request(main, h.epoch(&id), "子任务")
            .is_err()
    );
    let state = store.loop_state(&id).unwrap();
    let batch = store
        .next_turn_batch(&id, state.delivered_seq)
        .unwrap()
        .unwrap();
    let main_req = store
        .queue_turn(&QueueTurn {
            instance: &id,
            session: main,
            epoch: state.epoch,
            decision: state.decision,
            batch: &batch,
            input: "进行中",
        })
        .unwrap()
        .unwrap();
    let sub_req = h
        .state
        .store
        .queue_sub_request(sub, h.epoch(&id), "子任务")
        .unwrap();
    account(&h, &c, "b1-ready", "two@example.com").await;
    let rev = c.get(&path).await.body["config_rev"].as_i64().unwrap();
    let r = c
        .patch(&id, rev, json!({"codex_account": "b1-ready"}))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert_eq!(r.code(), "handoff_pending");
    let b = c.get(&format!("{path}/backend")).await.body;
    assert_eq!(b["main_session"]["id"].as_i64(), Some(main));
    assert_eq!(b["main_session"]["status"], json!("running"));
    assert_eq!(c.get(&path).await.body["codex_account"], json!("a1"));

    // 请求结算后换账号：旧主会话交接，旧账号的子会话关闭，排队的子任务结算为中断。
    store
        .settle(&Settle {
            request_id: main_req.id,
            phase: "completed".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    let r = c
        .patch(&id, rev, json!({"codex_account": "b1-ready"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let b = c.get(&format!("{path}/backend")).await.body;
    assert!(b["main_session"].is_null());
    assert_eq!(
        b["previous_main_sessions"][0]["status"],
        json!("handed_off")
    );
    assert_eq!(b["sub_sessions"][0]["status"], json!("closed"));
    let hs = handoffs(&h, &id);
    assert_eq!(hs.len(), 2);
    assert!(
        hs[1].starts_with(&format!(
            "handoff (account a1 -> b1-ready): previous backend codex, session s{main}"
        )),
        "{}",
        hs[1]
    );
    eventually(|| async {
        h.state
            .store
            .backend_request(sub_req.id)
            .is_ok_and(|r| r.phase == "interrupted")
    })
    .await;

    // 改回原生。
    let rev = c.get(&path).await.body["config_rev"].as_i64().unwrap();
    let r = c.patch(&id, rev, json!({"backend": "native"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(handoffs(&h, &id).len(), 3);

    // 修订历史保留 Codex 设置，恢复时一起恢复（走同样的交接）。
    let revs = c.get(&format!("{path}/config-revisions")).await.body;
    let codex_rev = revs["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["codex_account"] == json!("b1-ready") && r["backend"] == json!("codex"))
        .unwrap()["rev"]
        .as_i64()
        .unwrap();
    let rev = c.get(&path).await.body["config_rev"].as_i64().unwrap();
    let r = c
        .send(
            c.req(
                reqwest::Method::POST,
                &format!("{path}/config-revisions/{codex_rev}/restore"),
            )
            .header("if-match", rev.to_string()),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["backend"], json!("codex"));
    assert_eq!(r.body["codex_account"], json!("b1-ready"));
    assert_eq!(r.body["codex_prompt"], json!("回答用中文。"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a66_manager_creates_codex_instance() {
    let h = Harness::with(Opts {
        codex: true,
        ..Opts::default()
    })
    .await;
    let c = h.admin().await;
    account(&h, &c, "a1", "one@example.com").await;
    let m = c.running("总管").await;
    assert_eq!(c.set_manager(&m, true).await.status, StatusCode::OK);

    let r = h
        .cli(
            &m,
            &["admin", "create", "--name", "新闻", "--backend", "codex"],
            "",
        )
        .await;
    assert_eq!(r.code, 2, "{r:?}");
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "create",
                "--name",
                "新闻",
                "--backend",
                "codex",
                "--account",
                "nobody",
            ],
            "",
        )
        .await;
    assert_ne!(r.code, 0, "{r:?}");
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "create",
                "--name",
                "新闻",
                "--backend",
                "codex",
                "--account",
                "a1",
                "--prompt-stdin",
                "--json",
            ],
            "只看科技新闻。",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let v: Value = serde_json::from_str(&r.out).unwrap();
    assert_eq!(v["backend"], json!("codex"));
    assert_eq!(v["codex_account"], json!("a1"));
    assert_eq!(v["codex_prompt"], json!("只看科技新闻。"));
    assert_eq!(v["prompt_is_default"], json!(true));
}

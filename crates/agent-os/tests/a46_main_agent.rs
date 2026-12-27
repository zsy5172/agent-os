//! 管理 Agent（17）：A46–A48、A55–A59。模拟驱动，`agent` 命令直接经宿主接口调用。
//! 只用合成数据。

mod common;

use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};

async fn harness(extra: &str) -> Harness {
    Harness::with(Opts {
        extra: extra.to_string(),
        ..Default::default()
    })
    .await
}

/// 新建并启动两个实例，给第一个授予管理权。
async fn setup(c: &Client) -> (String, String) {
    let m = c.running("总管").await;
    let b = c.running("新闻").await;
    let r = c.set_manager(&m, true).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    (m, b)
}

fn json_of(out: &str) -> Value {
    serde_json::from_str(out).unwrap_or_else(|e| panic!("{e}: {out}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a46_admin_right_follows_grant() {
    let h = harness("").await;
    let c = h.admin().await;
    let a = c.running("总管").await;
    let b = c.running("新闻").await;

    let r = h.cli(&a, &["admin", "list"], "").await;
    assert_eq!(r.code, 77, "{r:?}");
    let help = h.cli(&a, &["help"], "").await;
    assert_eq!(help.code, 0);
    assert!(!help.out.contains("agent admin"), "{}", help.out);
    assert_eq!(h.cli(&a, &["admin", "help"], "").await.code, 77);

    assert_eq!(c.set_manager(&a, true).await.status, StatusCode::OK);
    let r = h.cli(&a, &["admin", "list"], "").await;
    assert_eq!(r.code, 0, "{r:?}");
    assert!(r.out.contains(&b) && r.out.contains("新闻"), "{}", r.out);
    let help = h.cli(&a, &["help"], "").await;
    assert!(help.out.contains("agent admin help"), "{}", help.out);
    assert!(
        h.cli(&a, &["admin", "help"], "")
            .await
            .out
            .contains("peers resume")
    );

    // 旧代次的请求没有管理权；帧里只有 bridge 绑定的实例，参数里写别的 ID 也没用。
    let stale = h
        .cli_epoch(&a, h.epoch(&a) - 1, &["admin", "list"], "")
        .await;
    assert_eq!(stale.code, 77, "{stale:?}");
    assert_eq!(h.cli(&b, &["admin", "list", "--as", &a], "").await.code, 77);

    // 已受理的操作在收回管理权后照常完成，下一个请求被拒绝。
    let r = h
        .cli(&a, &["admin", "stop", &b, "--key", "k-stop", "--json"], "")
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let op = json_of(&r.out)["id"].as_str().unwrap().to_string();
    assert_eq!(c.set_manager(&a, false).await.status, StatusCode::OK);
    assert_eq!(c.wait_op(&op).await["phase"], "succeeded");
    assert_eq!(h.cli(&a, &["admin", "list"], "").await.code, 77);

    // 授予另一实例时自动收回，任何时刻最多一个。
    assert_eq!(c.set_manager(&a, true).await.status, StatusCode::OK);
    assert_eq!(c.set_manager(&b, true).await.status, StatusCode::OK);
    assert_eq!(
        h.count(
            "SELECT COUNT(*) FROM instances WHERE can_manage=1 AND id<>?1",
            ""
        ),
        1
    );
    assert_eq!(h.cli(&a, &["admin", "list"], "").await.code, 77);
    let detail = c.get(&format!("/api/instances/{b}")).await.body;
    assert_eq!(detail["can_manage"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn a47_manage_instances_from_cli() {
    let h = harness("[manager]\nmax_instances = 4\n").await;
    let c = h.admin().await;
    let (m, b) = setup(&c).await;

    // 新建、修改、启停、重建、归档。
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "create",
                "--name",
                "日报",
                "--connection",
                "demo",
                "--model",
                "demo-model",
                "--description",
                "每天汇总",
                "--start",
                "--key",
                "k-create",
                "--json",
            ],
            "",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let v = json_of(&r.out);
    let id = v["id"].as_str().unwrap().to_string();
    c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
    let d = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(d["description"], "每天汇总");
    assert_eq!(d["state"], "waiting");

    let rev = d["config_rev"].as_i64().unwrap();
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "config",
                "set",
                &id,
                "--rev",
                &(rev + 5).to_string(),
                "--model",
                "demo-model-large",
                "--key",
                "k-cfg-0",
            ],
            "",
        )
        .await;
    assert_eq!(r.code, 3, "{r:?}");
    assert!(r.err.contains(&format!("当前修订号 {rev}")), "{}", r.err);
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "config",
                "set",
                &id,
                "--rev",
                &rev.to_string(),
                "--model",
                "demo-model-large",
                "--cpu",
                "2",
                "--key",
                "k-cfg-1",
            ],
            "",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let d = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(d["model"], "demo-model-large");
    assert_eq!(d["config_rev"], rev + 1);

    let r = h
        .cli(
            &m,
            &["admin", "prompt", "set", &id, "--rev", "1", "--key", "k-p"],
            "你负责日报",
        )
        .await;
    assert_eq!(r.code, 3, "{r:?}");
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "prompt",
                "set",
                &id,
                "--rev",
                &(rev + 1).to_string(),
                "--key",
                "k-p",
            ],
            "你负责日报",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let r = h.cli(&m, &["admin", "prompt", "get", &id], "").await;
    assert!(r.out.contains("你负责日报"), "{}", r.out);

    for (kind, key) in [("stop", "k-s"), ("start", "k-t"), ("restart", "k-r")] {
        let r = h
            .cli(&m, &["admin", kind, &id, "--wait", "--key", key], "")
            .await;
        assert_eq!(r.code, 0, "{kind}: {r:?}");
        assert!(r.out.contains("succeeded"), "{}", r.out);
    }
    for bad in [
        vec!["admin", "reset", &id, "--key", "k-x"],
        vec!["admin", "reset", &id, "--confirm", &b, "--key", "k-x"],
        vec!["admin", "archive", &id, "--key", "k-x"],
    ] {
        assert_eq!(h.cli(&m, &bad, "").await.code, 2, "{bad:?}");
    }
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "reset",
                &id,
                "--confirm",
                &id,
                "--wait",
                "--key",
                "k-reset",
            ],
            "",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let tl = c.timeline_text(&id).await;
    assert!(tl.contains("reason admin_reset"), "{tl}");
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "archive",
                &id,
                "--confirm",
                &id,
                "--wait",
                "--key",
                "k-arch",
            ],
            "",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    assert_eq!(
        c.get(&format!("/api/instances/{id}")).await.body["archived"],
        true
    );

    // 审计记为 agent:<实例 ID>。
    let audit = c.get(&format!("/api/audit?actor=agent:{m}")).await.body;
    let items = audit["items"].as_array().unwrap();
    assert!(items.len() >= 7, "{audit}");
    assert!(items.iter().all(|i| i["actor"] == format!("agent:{m}")));
    let all_agent = c.get("/api/audit?actor=agent").await.body;
    assert_eq!(all_agent["items"].as_array().unwrap().len(), items.len());

    // 不允许的操作以 77 拒绝。
    for bad in [
        vec!["admin", "stop", &m, "--key", "k-self1"],
        vec!["admin", "reset", &m, "--confirm", &m, "--key", "k-self2"],
        vec!["admin", "archive", &m, "--confirm", &m, "--key", "k-self3"],
        vec![
            "admin", "config", "set", &m, "--rev", "1", "--model", "x", "--key", "k-self4",
        ],
        vec!["admin", "grant", &b],
        vec!["admin", "manage", &b],
        vec!["admin", "secrets"],
        vec!["admin", "console", &b],
        vec!["send", &b, "--from", "console", "--key", "k-f"],
        vec!["send", &b, "--as", "console", "--key", "k-f"],
    ] {
        let r = h.cli(&m, &bad, "伪造").await;
        assert_eq!(r.code, 77, "{bad:?}: {r:?}");
    }
    // 详情不含密钥，模型连接只有名称。
    let show = h.cli(&m, &["admin", "show", &b, "--json"], "").await;
    assert_eq!(show.code, 0);
    assert!(!show.out.contains("api_key") && !show.out.contains("base_url"));
    let models = h.cli(&m, &["admin", "models"], "").await;
    assert!(models.out.contains("demo-model-large"), "{}", models.out);

    // 未归档实例达到上限后命令行新建被拒绝，管理页仍可新建。
    let mk = |name: &'static str, key: &'static str| {
        let h = &h;
        let m = m.clone();
        async move {
            h.cli(
                &m,
                &[
                    "admin",
                    "create",
                    "--name",
                    name,
                    "--connection",
                    "demo",
                    "--model",
                    "demo-model",
                    "--key",
                    key,
                ],
                "",
            )
            .await
        }
    };
    assert_eq!(mk("甲", "k-l1").await.code, 0);
    assert_eq!(mk("乙", "k-l2").await.code, 0);
    let r = mk("丙", "k-l3").await;
    assert_eq!(r.code, 1, "{r:?}");
    c.create("网页新建", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a48_retry_with_printed_key() {
    let h = harness("").await;
    let c = h.admin().await;
    let (m, b) = setup(&c).await;

    // CLI 在发送前生成键并写到 stderr（`agent` 程序本身的部分见 guest::cli 的单元测试）。
    let create = [
        "admin",
        "create",
        "--name",
        "日报",
        "--connection",
        "demo",
        "--model",
        "demo-model",
        "--key",
        "kretrycreate",
        "--json",
    ];
    let first = h.cli(&m, &create, "").await;
    assert_eq!(first.code, 0, "{first:?}");
    let id = json_of(&first.out)["id"].as_str().unwrap().to_string();
    let found = h
        .cli(
            &m,
            &["admin", "operation", "--key", "kretrycreate", "--json"],
            "",
        )
        .await;
    assert_eq!(found.code, 0, "{found:?}");
    let op = json_of(&found.out);
    assert_eq!(op["phase"], "succeeded");
    assert_eq!(op["result"]["id"], id.as_str());
    let again = h.cli(&m, &create, "").await;
    assert_eq!(again.code, 0, "{again:?}");
    assert_eq!(json_of(&again.out)["id"], id.as_str());
    assert_eq!(
        h.count("SELECT COUNT(*) FROM instances WHERE name=?1", "日报"),
        1
    );

    let rev = c.get(&format!("/api/instances/{b}")).await.body["config_rev"]
        .as_i64()
        .unwrap();
    let set = [
        "admin",
        "config",
        "set",
        &b,
        "--rev",
        &rev.to_string(),
        "--description",
        "看新闻",
        "--key",
        "kretryconfig",
    ];
    let set: Vec<&str> = set.to_vec();
    assert_eq!(h.cli(&m, &set, "").await.code, 0);
    let r = h.cli(&m, &set, "").await;
    assert_eq!(r.code, 0, "{r:?}");
    assert!(
        r.out.contains(&format!("config_rev {}", rev + 1)),
        "{}",
        r.out
    );
    assert_eq!(
        c.get(&format!("/api/instances/{b}")).await.body["config_rev"],
        rev + 1
    );
    assert!(
        h.cli(&m, &["admin", "operation", "--key", "kretryconfig"], "")
            .await
            .out
            .contains("succeeded")
    );

    let s1 = h
        .cli(&m, &["send", &b, "--key", "kretrysend"], "示例任务")
        .await;
    let s2 = h
        .cli(&m, &["send", &b, "--key", "kretrysend"], "示例任务")
        .await;
    assert_eq!(s1.code, 0, "{s1:?}");
    assert_eq!(s1.out, s2.out);
    assert!(s1.out.starts_with("delivered r"), "{}", s1.out);
    assert_eq!(h.events(&b).iter().filter(|e| e.2 == "示例任务").count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a55_message_keys_are_per_sender() {
    let h = harness("").await;
    let c = h.admin().await;
    let a = c.running("甲").await;
    let b = c.running("乙").await;
    let t = c.running("丙").await;

    assert_eq!(
        h.cli(&a, &["send", &t, "--key", "same"], "来自甲")
            .await
            .code,
        0
    );
    assert_eq!(
        h.cli(&b, &["send", &t, "--key", "same"], "来自乙")
            .await
            .code,
        0
    );
    let got: Vec<_> = h.events(&t).into_iter().map(|e| e.2).collect();
    assert!(got.contains(&"来自甲".to_string()) && got.contains(&"来自乙".to_string()));

    let r1 = h.cli(&a, &["send", &t, "--key", "dup"], "一次").await;
    let r2 = h.cli(&a, &["send", &t, "--key", "dup"], "一次").await;
    assert_eq!(r1.out, r2.out);
    assert_eq!(h.events(&t).iter().filter(|e| e.2 == "一次").count(), 1);
    assert_eq!(
        h.cli(&a, &["send", &t, "--key", "dup"], "另一句")
            .await
            .code,
        3
    );
    assert_eq!(
        h.cli(&a, &["send", &b, "--key", "dup"], "一次").await.code,
        3
    );

    // reply、progress、ask 同样按键去重。
    let seq = h.count("SELECT MAX(seq) FROM events WHERE instance_id=?1", &t);
    let to = format!("m{seq}");
    for kind in ["reply", "progress", "ask"] {
        let key = format!("k-{kind}");
        let x = h.cli(&t, &[kind, "--to", &to, "--key", &key], kind).await;
        let y = h.cli(&t, &[kind, "--to", &to, "--key", &key], kind).await;
        assert_eq!(x.code, 0, "{x:?}");
        assert_eq!(x.out, y.out);
        let z = h.cli(&t, &[kind, "--to", &to, "--key", &key], "别的").await;
        assert_eq!(z.code, 3, "{kind}: {z:?}");
    }
    assert_eq!(h.events(&a).iter().filter(|e| e.2 == "reply").count(), 1);

    // 回复用户来信同样按键去重。
    let r = c
        .post(
            &format!("/api/instances/{t}/messages"),
            json!({"client_msg_id": "c-1", "body": "你好"}),
        )
        .await;
    let mid = r.body["message_id"].as_str().unwrap().to_string();
    let x = h
        .cli(&t, &["reply", "--to", &mid, "--key", "kc"], "好的")
        .await;
    let y = h
        .cli(&t, &["reply", "--to", &mid, "--key", "kc"], "好的")
        .await;
    assert_eq!(x.code, 0, "{x:?}");
    assert_eq!(x.out, y.out);
    assert_eq!(
        h.cli(&t, &["reply", "--to", &mid, "--key", "kc"], "不好")
            .await
            .code,
        3
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a56_keys_are_scoped_by_actor_and_memory_retry() {
    let h = harness("").await;
    let c = h.admin().await;
    let (m, b) = setup(&c).await;

    // 网页管理员和管理 Agent 用相同的键各自新建。
    let r = c
        .send(
            c.req(reqwest::Method::POST, "/api/instances")
                .header("idempotency-key", "shared")
                .json(&json!({"name": "网页"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let create = |name: &'static str| {
        vec![
            "admin",
            "create",
            "--name",
            name,
            "--connection",
            "demo",
            "--model",
            "demo-model",
            "--key",
            "shared",
            "--json",
        ]
    };
    let r = h.cli(&m, &create("命令行"), "").await;
    assert_eq!(r.code, 0, "{r:?}");
    assert_ne!(json_of(&r.out)["id"], r.out.as_str());
    assert_eq!(
        h.count("SELECT COUNT(*) FROM instances WHERE name=?1", "命令行"),
        1
    );
    // 同一操作者用同一个键提交不同请求。
    let r = h.cli(&m, &create("另一个"), "").await;
    assert_eq!(r.code, 3, "{r:?}");

    // 记忆写入：结果返回前连接中断，带同一个键重试报告成功且只写一次。
    let file = "entries/sample-note";
    let body = "---\nname: sample-note\ndescription: 合成条目\n---\n内容\n";
    let w = [
        "admin", "memory", "write", &b, file, "--create", "--key", "kmem",
    ];
    let r = h.cli(&m, &w, body).await;
    assert_eq!(r.code, 0, "{r:?}");
    let versions = |h: &Harness| {
        h.count(
            "SELECT COUNT(*) FROM memory_versions WHERE instance_id=?1",
            &b,
        )
    };
    let saved = versions(&h);
    // 模拟文件已写完、操作记录尚未结束。
    let reopen = || {
        h.state
            .store
            .conn()
            .execute(
                "UPDATE operations SET phase='running', result=NULL WHERE idempotency_key='kmem'",
                (),
            )
            .unwrap();
    };
    reopen();
    let r = h.cli(&m, &w, body).await;
    assert_eq!(r.code, 0, "{r:?}");
    assert_eq!(versions(&h), saved);
    let idx = h
        .cli(&m, &["admin", "memory", "read", &b, "index"], "")
        .await
        .out;
    assert_eq!(
        idx.lines().filter(|l| l.contains("sample-note")).count(),
        1,
        "{idx}"
    );

    // 期间文件被他人修改时以 3 退出。
    reopen();
    let cur = h
        .cli(&m, &["admin", "memory", "read", &b, file, "--json"], "")
        .await;
    let sha = json_of(&cur.out)["sha256"].as_str().unwrap().to_string();
    let r = h
        .cli(
            &m,
            &[
                "admin", "memory", "write", &b, file, "--etag", &sha, "--key", "kother",
            ],
            "---\nname: sample-note\ndescription: 合成条目\n---\n他人改过\n",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let r = h.cli(&m, &w, body).await;
    assert_eq!(r.code, 3, "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a57_grant_waits_for_operation_on_target() {
    let h = harness("").await;
    let c = h.admin().await;
    let (_m, b) = setup(&c).await;
    // 让 B 上的一个归档操作停在进行中。
    h.state
        .store
        .conn()
        .execute(
            "INSERT INTO operations (id, instance_id, actor, kind, idempotency_key, params, phase,
               started_at) VALUES ('op-held', ?1, 'agent:x', 'archive', 'k-held', '{}', 'running', ?2)",
            agent_os::db::params![b, agent_os::util::now()],
        )
        .unwrap();
    let r = c.set_manager(&b, true).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert_eq!(r.code(), "operation_in_flight");
    h.state
        .store
        .conn()
        .execute(
            "UPDATE operations SET phase='succeeded', finished_at=?1 WHERE id='op-held'",
            agent_os::db::params![agent_os::util::now()],
        )
        .unwrap();
    assert_eq!(c.set_manager(&b, true).await.status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn a58_tidy_from_manager_is_agent_message() {
    let h = harness("").await;
    let c = h.admin().await;
    let (m, b) = setup(&c).await;
    let r = h
        .cli(&m, &["admin", "memory", "tidy", &b, "--key", "kt"], "")
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let last = h.events(&b).pop().unwrap();
    assert_eq!(last.0, "agent");
    assert_eq!(last.1.as_deref(), Some(m.as_str()));

    let r = c
        .send(
            c.req(
                reqwest::Method::POST,
                &format!("/api/instances/{b}/memory/tidy"),
            )
            .header("idempotency-key", "web-tidy"),
        )
        .await;
    assert!(r.status.is_success(), "{}", r.text);
    let last = h.events(&b).pop().unwrap();
    assert_eq!(last.0, "console");
}

#[tokio::test(flavor = "multi_thread")]
async fn a59_history_json_create_and_restore() {
    let h = harness("").await;
    let c = h.admin().await;
    let (m, b) = setup(&c).await;

    // history 显示收到和发出的消息，包括（模拟驱动的）自动回复。
    let r = c
        .post(
            &format!("/api/instances/{b}/messages"),
            json!({"client_msg_id": "c-1", "body": "早上好"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    eventually(|| async { h.count("SELECT COUNT(*) FROM outbox WHERE instance_id=?1", &b) == 1 })
        .await;
    assert_eq!(
        h.cli(&m, &["send", &b, "--key", "kh"], "今天的任务")
            .await
            .code,
        0
    );
    let seq = h.count("SELECT MAX(seq) FROM events WHERE instance_id=?1", &b);
    assert_eq!(
        h.cli(
            &b,
            &["reply", "--to", &format!("m{seq}"), "--key", "kr"],
            "收到任务"
        )
        .await
        .code,
        0
    );
    let hist = h.cli(&m, &["admin", "history", &b], "").await;
    assert_eq!(hist.code, 0, "{hist:?}");
    for want in [
        "早上好",
        "收到：早上好",
        "Reply r",
        "via console",
        "今天的任务",
        &format!("总管@{m}"),
        &format!("via agent {m}"),
        "收到任务",
    ] {
        assert!(hist.out.contains(want), "缺少 {want}:\n{}", hist.out);
    }
    let last = h
        .cli(&m, &["admin", "history", &b, "--last", "1"], "")
        .await;
    assert!(
        last.out.contains("收到任务") && !last.out.contains("早上好"),
        "{}",
        last.out
    );

    // create --json 返回新实例 ID。
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "create",
                "--name",
                "新建",
                "--connection",
                "demo",
                "--model",
                "demo-model",
                "--key",
                "kj",
                "--json",
            ],
            "",
        )
        .await;
    let id = json_of(&r.out)["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("inst-"), "{id}");
    let list = json_of(&h.cli(&m, &["admin", "list", "--json"], "").await.out);
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == id.as_str())
    );

    // memory write --create 遇到已存在的文件以 3 退出。
    let w = [
        "admin", "memory", "write", &b, "agents", "--create", "--key", "ka",
    ];
    assert_eq!(h.cli(&m, &w, "# 说明\n").await.code, 0);
    let w2 = [
        "admin", "memory", "write", &b, "agents", "--create", "--key", "ka2",
    ];
    let r = h.cli(&m, &w2, "# 另一份\n").await;
    assert_eq!(r.code, 3, "{r:?}");

    // 恢复旧修订不改变名称、简介、运行设置和管理权。
    let d0 = c.get(&format!("/api/instances/{b}")).await.body;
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
                "config",
                "set",
                &b,
                "--rev",
                &(rev0 + 1).to_string(),
                "--name",
                "新闻二",
                "--description",
                "改过的简介",
                "--memory-mb",
                "1024",
                "--key",
                "k2",
            ],
            "",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    assert_eq!(c.set_manager(&b, true).await.status, StatusCode::OK);
    let before = c.get(&format!("/api/instances/{b}")).await.body;
    let r = c
        .send(
            c.req(
                reqwest::Method::POST,
                &format!("/api/instances/{b}/config-revisions/{rev0}/restore"),
            )
            .header("if-match", (rev0 + 2).to_string()),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let after = c.get(&format!("/api/instances/{b}")).await.body;
    assert_eq!(after["config_rev"], rev0 + 3);
    assert_eq!(after["model"], "demo-model");
    for k in [
        "name",
        "description",
        "runtime",
        "runtime_pending",
        "can_manage",
    ] {
        assert_eq!(after[k], before[k], "{k}");
    }
    assert_eq!(after["can_manage"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_creates_observe_the_last_slot_and_replay_at_capacity() {
    use agent_os::manage::{Actor, instances::CreateReq};
    let h = harness("[manager]\nmax_instances = 3\n").await;
    let c = h.admin().await;
    let (m, other) = setup(&c).await;
    // 重复撤销普通实例的权限不能影响现任总管。
    assert_eq!(c.set_manager(&other, false).await.status, StatusCode::OK);
    assert_eq!(h.state.store.manager_instance().unwrap(), Some(m.clone()));
    let actor = Actor::Agent {
        id: m.clone(),
        epoch: h.epoch(&m),
    };
    let ctl = &h.state.ctl;
    let create = |n: usize| {
        ctl.create(
            &actor,
            CreateReq {
                name: format!("任务{n}"),
                ..Default::default()
            },
            Some(&format!("k{n}")),
        )
    };
    let barrier = std::sync::Barrier::new(8);
    let results = std::thread::scope(|s| {
        let sync = &barrier;
        let tasks: Vec<_> = (0..8)
            .map(|n| {
                s.spawn(move || {
                    sync.wait();
                    create(n)
                })
            })
            .collect();
        tasks
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(h.state.store.count_live_instances().unwrap(), 3);
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    for (n, r) in results.into_iter().enumerate() {
        match r {
            Ok((v, true)) => {
                let (same, new) = create(n).unwrap();
                assert!(!new);
                assert_eq!(v["id"], same["id"]);
            }
            Err(e) => assert_eq!(e.code, "instance_limit"),
            _ => panic!("独立的键不应重放"),
        }
    }
}

#[tokio::test]
async fn concurrent_retries_wait_for_the_first_result() {
    use agent_os::manage::Actor;
    let h = Harness::start().await;
    let ctl = &h.state.ctl;
    let actor = Actor::Admin {
        session: "s".into(),
        addr: "local".into(),
        username: "admin".into(),
    };
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let submit = || {
        ctl.once(&actor, Some("once"), None, "work", json!({}), || async {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::task::yield_now().await;
            Ok(json!({"n": n}))
        })
    };
    let (first, second) = tokio::join!(submit(), submit());
    assert_eq!(first.unwrap(), json!({"n": 0}));
    assert_eq!(second.unwrap(), json!({"n": 0}));
    assert_eq!(calls.into_inner(), 1);
}

#[tokio::test]
async fn occupied_start_key_rolls_back_instance_creation() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let (m, other) = setup(&c).await;
    let r = h
        .cli(&m, &["admin", "stop", &other, "--key", "taken:start"], "")
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    for _ in 0..2 {
        let r = h
            .cli(
                &m,
                &[
                    "admin", "create", "--name", "计划", "--start", "--key", "taken",
                ],
                "",
            )
            .await;
        assert_eq!(r.code, 3, "{r:?}");
        assert_eq!(h.state.store.count_live_instances().unwrap(), 2);
    }
}

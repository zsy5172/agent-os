//! 原生模型循环端到端（02、04）：真实的 daemon、bridge 和 bash（进程启动器，不隔离），
//! 模型是本机回环地址上的假 OpenAI 兼容服务。只用合成数据。

mod common;

use std::time::Duration;

use common::fake::{fake_key, fake_model};
use common::*;
use reqwest::StatusCode;
use serde_json::json;

async fn harness(base: &str) -> Harness {
    let key = fake_key();
    let extra = format!(
        "[[model_connections]]\nname = \"fake\"\nmodels = [\"fake-model\"]\nkind = \"openai\"\n\
         base_url = \"{base}\"\napi_key_file = \"{}\"\n",
        key.display()
    );
    Harness::with(Opts {
        process: true,
        sim_echo: false,
        extra,
        ..Default::default()
    })
    .await
}

async fn start(c: &Client) -> String {
    let v = c
        .create(
            "loop",
            json!({"start": true, "model_connection": "fake", "model": "fake-model"}),
        )
        .await;
    let id = v["id"].as_str().unwrap().to_string();
    let op = v["operation"]["id"].as_str().unwrap().to_string();
    let done = c.wait_op(&op).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    id
}

#[tokio::test(flavor = "multi_thread")]
async fn console_message_gets_model_reply() {
    let (fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let id = start(&c).await;
    // 详情带协商出的协议版本（A23）。测试启动器不挂工具目录，没有工具版本。
    let st = &c.get(&format!("/api/instances/{id}")).await.body["stats"];
    assert_eq!(st["protocol"], agent_os::protocol::VERSION_MAX, "{st}");
    assert!(st["tools"].is_null(), "{st}");
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": "c-1", "body": "请记下示例任务"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let mid = r.body["message_id"].as_str().unwrap().to_string();

    let path = format!("/api/instances/{id}/timeline");
    // 回信在脚本运行中途送达，脚本的观察（含退出码）稍后才写入，两者都等到。
    eventually_for(Duration::from_secs(30), || async {
        let tl = c.get(&path).await.body;
        let items = tl["items"].as_array().unwrap();
        items
            .iter()
            .any(|i| i["type"] == "message.out" && i["status"] == "delivered")
            && items.iter().any(|i| i["type"] == "observation")
    })
    .await;
    let tl = c.get(&path).await.body;
    let text = terminal(&tl);
    assert!(
        text.contains(&format!("root@device:/workspace# agent reply --to {mid}")),
        "{text}"
    );
    assert!(text.contains("[exit 0]"), "{text}");
    let out = tl["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "message.out")
        .unwrap();
    assert!(out.to_string().contains("收到，示例任务已记下。"), "{out}");

    // 请求里带系统提示词和来信；脚本以 agent wait 结束后不再发起请求。
    let reqs = fake.requests.lock().unwrap().clone();
    let first_with_msg = reqs
        .iter()
        .find(|r| r.to_string().contains(&mid))
        .expect("请求里有来信");
    assert_eq!(first_with_msg["model"], "fake-model");
    assert_eq!(first_with_msg["tools"][0]["function"]["name"], "bash");
    assert_eq!(first_with_msg["messages"][0]["role"], "system");
    let n = reqs.len();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        fake.requests.lock().unwrap().len(),
        n,
        "agent wait 之后不应再请求"
    );

    // 实例状态回到等待中。
    let inst = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(inst["state"], "waiting", "{inst}");
}

#[tokio::test(flavor = "multi_thread")]
async fn new_message_moves_long_script_to_background() {
    let (fake, base) = fake_model().await;
    *fake.before.lock().unwrap() = "sleep 30\n".into();
    let h = harness(&base).await;
    let c = h.admin().await;
    let id = start(&c).await;
    let send = |cid: &'static str, body: &'static str| {
        let c = &c;
        let id = id.clone();
        async move {
            let r = c
                .post(
                    &format!("/api/instances/{id}/messages"),
                    json!({"client_msg_id": cid, "body": body}),
                )
                .await;
            assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
            r.body["message_id"].as_str().unwrap().to_string()
        }
    };
    let _m1 = send("c-1", "第一条").await;
    let path = format!("/api/instances/{id}/timeline");
    // 等脚本开始执行。
    eventually_for(Duration::from_secs(30), || async {
        terminal(&c.get(&path).await.body).contains("sleep 30")
    })
    .await;
    // 不再睡眠，第二条来信在宽限期（测试配置 1 秒）后让第一段脚本转入后台。
    *fake.before.lock().unwrap() = String::new();
    let m2 = send("c-2", "第二条").await;
    eventually_for(Duration::from_secs(30), || async {
        let text = terminal(&c.get(&path).await.body);
        text.contains("[moved to background")
    })
    .await;
    eventually_for(Duration::from_secs(30), || async {
        let tl = c.get(&path).await.body;
        tl["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["type"] == "message.out" && i.to_string().contains(&m2))
    })
    .await;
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

#[tokio::test(flavor = "multi_thread")]
async fn init_exit_is_recovered_as_init_crash() {
    let (fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let id = start(&c).await;
    // 进程启动器以 daemon 代表整个测试实例。真实 systemd 见 a122_container。
    *fake.before.lock().unwrap() = "kill -9 $PPID\nsleep 5\n".into();
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": "c-1", "body": "示例"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    eventually_for(Duration::from_secs(60), || async {
        booted_reasons(&c, &id)
            .await
            .contains(&"init_crash".to_string())
    })
    .await;
    *fake.before.lock().unwrap() = String::new();
    let inst = c.get(&format!("/api/instances/{id}")).await.body;
    assert_eq!(inst["epoch"], 2, "{inst}");
    // 启动通知列出被中断的作业，并唤醒模型：新一代里有派发的脚本。
    let path = format!("/api/instances/{id}/timeline");
    let tl = c.get(&path).await.body;
    let boot = tl["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "booted" && i["reason"] == "init_crash")
        .unwrap()
        .clone();
    // 被中断的是执行 kill 的那段脚本。它是 j1 还是 j2，取决于首次启动的通知
    // 是否先触发了一轮推理，所以只核对恰有一个宿主派发的作业。
    let jobs = boot["interrupted_jobs"]
        .as_array()
        .expect("interrupted_jobs");
    assert_eq!(jobs.len(), 1, "{boot}");
    assert!(
        jobs[0].as_str().is_some_and(|j| j.starts_with('j')),
        "{boot}"
    );
    assert_eq!(boot["system_kept"], true, "{boot}");
    eventually_for(Duration::from_secs(30), || async {
        let tl = c.get(&path).await.body;
        tl["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["type"] == "script" && i["epoch"] == 2)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_reset_rebuilds_with_reason() {
    let (fake, base) = fake_model().await;
    let h = harness(&base).await;
    let c = h.admin().await;
    let id = start(&c).await;
    *fake.before.lock().unwrap() = "agent reset\n".into();
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": "c-1", "body": "请重置"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    eventually_for(Duration::from_secs(60), || async {
        booted_reasons(&c, &id)
            .await
            .contains(&"agent_reset".to_string())
    })
    .await;
    *fake.before.lock().unwrap() = String::new();
}

/// 01：`responses` 适配器与单一 `bash` 工具。发两条来信，第二次请求必须按原样重放
/// 第一条脚本（消息阶段或工具调用），生成记录保存 commentary 和调用旁的文本。
/// 请求被永久拒绝：原话写进会话记录，不重发；改了连接后自动接着处理那封来信。
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_request_continues_after_the_connection_changes() {
    let (fake, base) = fake_model().await;
    let key = fake_key();
    let conn = |name: &str, base: &str| {
        format!(
            "[[model_connections]]\nname = \"{name}\"\nmodels = [\"fake-model\"]\n\
             base_url = \"{base}\"\napi_key_file = \"{}\"\n",
            key.display()
        )
    };
    let h = Harness::with(Opts {
        process: true,
        sim_echo: false,
        // 地址里没有这个接口，每次都回 404。
        extra: conn("fake", &format!("{base}/missing")) + &conn("good", &base),
        ..Default::default()
    })
    .await;
    let c = h.admin().await;
    let id = start(&c).await;
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": "c-1", "body": "请记下示例任务"}),
        )
        .await;
    let mid = r.body["message_id"].as_str().unwrap().to_string();
    let failed = || {
        h.count(
            "SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='generation'
               AND json_extract(payload,'$.status')='error'
               AND seq>(SELECT MAX(seq) FROM timeline WHERE instance_id=?1 AND type='message.in')",
            &id,
        )
    };
    eventually_for(Duration::from_secs(30), || async { failed() == 1 }).await;
    let text = c
        .get(&format!("/api/instances/{id}/timeline"))
        .await
        .body
        .to_string();
    assert!(text.contains("HTTP 404"), "{text}");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(failed(), 1, "同一请求不重发");
    assert!(fake.requests.lock().unwrap().is_empty());

    let rev = c.get(&format!("/api/instances/{id}")).await.body["config_rev"]
        .as_i64()
        .unwrap();
    let r = c.patch(&id, rev, json!({"model_connection": "good"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    eventually_for(Duration::from_secs(40), || async {
        c.timeline_text(&id)
            .await
            .contains(&format!("agent reply --to {mid}"))
    })
    .await;
}

async fn two_messages(
    kind: &str,
    model: &str,
    reject_reasoning: bool,
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let (fake, base) = fake_model().await;
    *fake.reject_reasoning.lock().unwrap() = reject_reasoning;
    let key = fake_key();
    let extra = format!(
        "[[model_connections]]\nname = \"fake\"\nmodels = [\"plain-model\", \"tool-model\"]\n\
         bash_tool_models = [\"tool-model\"]\nbash_text_models = [\"plain-model\"]\nkind = \"{kind}\"\n\
         base_url = \"{base}\"\napi_key_file = \"{}\"\n",
        key.display()
    );
    let h = Harness::with(Opts {
        process: true,
        sim_echo: false,
        extra,
        ..Default::default()
    })
    .await;
    let c = h.admin().await;
    let v = c
        .create(
            "loop",
            json!({"start": true, "model_connection": "fake", "model": model}),
        )
        .await;
    let id = v["id"].as_str().unwrap().to_string();
    let op = v["operation"]["id"].as_str().unwrap().to_string();
    assert_eq!(c.wait_op(&op).await["phase"], "succeeded");
    let path = format!("/api/instances/{id}/timeline");
    for (i, body) in ["请记下示例任务一", "请记下示例任务二"].iter().enumerate() {
        let r = c
            .post(
                &format!("/api/instances/{id}/messages"),
                json!({"client_msg_id": format!("c-{i}"), "body": body}),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        eventually_for(Duration::from_secs(30), || async {
            let tl = c.get(&path).await.body;
            let items = tl["items"].as_array().unwrap();
            items
                .iter()
                .filter(|i| i["type"] == "message.out" && i["status"] == "delivered")
                .count()
                > i
                && items.iter().filter(|i| i["type"] == "observation").count() > i
        })
        .await;
    }
    let rows = h.state.store.window_rows(&id, 0, i64::MAX).unwrap();
    let rows = rows
        .into_iter()
        .filter(|r| r.kind == "script" || r.kind == "generation")
        .map(|r| json!({"kind": r.kind, "payload": r.payload}))
        .collect();
    let reqs = fake.requests.lock().unwrap().clone();
    (rows, reqs)
}

fn of<'a>(rows: &'a [serde_json::Value], kind: &str) -> Vec<&'a serde_json::Value> {
    rows.iter()
        .filter(|r| r["kind"] == kind)
        .map(|r| &r["payload"])
        .collect()
}

/// 旧版 Chat Completions 连接显式选择正文脚本后，后续请求仍按正文重放。
#[tokio::test(flavor = "multi_thread")]
async fn openai_text_script_round_trip() {
    let (rows, reqs) = two_messages("openai", "plain-model", false).await;
    let scripts = of(&rows, "script");
    assert!(scripts.len() >= 2, "{rows:?}");
    assert!(scripts.iter().all(|s| s.get("tool_call").is_none()));
    assert!(reqs.iter().all(|r| r.get("tools").is_none()));
    let history = reqs.last().unwrap()["messages"].as_array().unwrap();
    assert!(history.iter().any(|m| {
        m["role"] == "assistant"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.contains("agent reply --to"))
    }));
    assert!(history.iter().all(|m| m["role"] != "tool"));
}

#[tokio::test(flavor = "multi_thread")]
async fn responses_phases_are_recorded_and_replayed() {
    let (rows, reqs) = two_messages("responses", "plain-model", false).await;
    let scripts = of(&rows, "script");
    assert!(scripts.len() >= 2, "{rows:?}");
    assert!(scripts.iter().all(|s| s["message_phase"] == "final_answer"));
    assert!(scripts.iter().all(|s| s.get("tool_call").is_none()));
    let gens = of(&rows, "generation");
    assert!(
        gens.iter()
            .any(|g| g["provider"] == "responses" && g["commentary"] == "先看看有没有新来信。")
    );
    let last = reqs.last().unwrap();
    assert_eq!(last["store"], false);
    assert!(last.get("tools").is_none());
    let input = last["input"].as_array().unwrap();
    let replayed: Vec<_> = input.iter().filter(|i| i["role"] == "assistant").collect();
    assert!(!replayed.is_empty(), "{last}");
    assert!(
        replayed
            .iter()
            .all(|i| i["phase"].is_string() && i["type"] == "message")
    );
    // 整段回答原样重放：推理、说明文字、脚本，依次放在一起，不带 ID。加密内容不进时间线。
    let first = input.iter().position(|i| i["type"] == "reasoning").unwrap();
    let enc = first_answer(&rows, &reqs);
    assert_eq!(
        input[first],
        json!({"type": "reasoning", "summary": [], "encrypted_content": enc})
    );
    assert_eq!(input[first + 1]["phase"], "commentary");
    assert_eq!(input[first + 2]["phase"], "final_answer");
    assert_eq!(input[first + 3]["role"], "user");
    assert!(!json!(rows).to_string().contains("enc_"));
}

fn reasoning(req: &serde_json::Value) -> Vec<&str> {
    let items = req["input"].as_array().unwrap().iter();
    items
        .filter_map(|i| i["encrypted_content"].as_str())
        .collect()
}

/// 第一条脚本所在回答的推理。来信到得早时会打断启动后的第一次生成，那次回答作废，编号
/// 因此可能不从 1 开始。
fn first_answer(rows: &[serde_json::Value], reqs: &[serde_json::Value]) -> String {
    let enc = reqs.iter().find_map(|r| reasoning(r).first().copied());
    let n: usize = enc.unwrap().strip_prefix("enc_").unwrap().parse().unwrap();
    let gens = of(rows, "generation");
    let dropped = gens.iter().take_while(|g| g["status"] == "cancelled");
    // 被打断的那次可能还没有发到模型服务。
    assert!(n <= dropped.count() + 1, "{gens:?}");
    format!("enc_{n}")
}

/// 带回的推理被拒绝（换过密钥、网关换了组织）：去掉后重试，被拒的以后也不再带。
#[tokio::test(flavor = "multi_thread")]
async fn rejected_reasoning_is_dropped() {
    let (rows, reqs) = two_messages("responses", "plain-model", true).await;
    let i = reqs.iter().position(|r| !reasoning(r).is_empty()).unwrap();
    let enc = first_answer(&rows, &reqs);
    assert_eq!(reasoning(&reqs[i]), [enc.as_str()]);
    assert!(reasoning(&reqs[i + 1]).is_empty());
    assert_eq!(reqs[i]["instructions"], reqs[i + 1]["instructions"]);
    let mut later = reqs[i + 1..].iter();
    assert!(later.all(|r| !reasoning(r).contains(&enc.as_str())));
    // 被拒不算失败：没有出错的生成记录（来信打断的记为取消）。
    let gens = of(&rows, "generation");
    assert!(gens.iter().all(|g| g["error"].is_null()), "{gens:?}");
}

async fn tool_mode(kind: &str) {
    let (rows, reqs) = two_messages(kind, "tool-model", false).await;
    let scripts = of(&rows, "script");
    assert!(scripts.len() >= 2, "{rows:?}");
    assert!(
        scripts.iter().all(|s| s["tool_call"]
            .as_str()
            .is_some_and(|c| c.starts_with("call_"))),
        "{scripts:?}"
    );
    let first = scripts[0]["tool_call"].as_str().unwrap().to_string();
    let last = reqs.last().unwrap();
    assert_eq!(last["parallel_tool_calls"], false);
    let s = last.to_string();
    assert!(s.contains(&first), "第一条脚本应按工具调用重放：{s}");
    match kind {
        "openai" => {
            let msgs = last["messages"].as_array().unwrap();
            let i = msgs
                .iter()
                .position(|m| m["tool_calls"][0]["id"] == first.as_str())
                .unwrap();
            assert_eq!(msgs[i + 1]["role"], "tool");
            assert_eq!(msgs[i + 1]["tool_call_id"], first.as_str());
            let gens = of(&rows, "generation");
            assert!(gens.iter().any(|g| g["text"] == "我来处理。"), "{gens:?}");
        }
        _ => {
            let input = last["input"].as_array().unwrap();
            let i = input
                .iter()
                .position(|m| m["type"] == "function_call" && m["call_id"] == first.as_str())
                .unwrap();
            assert!(input[i].get("id").is_none());
            assert_eq!(input[i + 1]["type"], "function_call_output");
            assert_eq!(input[i + 1]["call_id"], first.as_str());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn openai_bash_tool_round_trip() {
    tool_mode("openai").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn responses_bash_tool_round_trip() {
    tool_mode("responses").await;
}

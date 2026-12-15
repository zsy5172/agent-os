//! 原生模型循环端到端（02、04）：真实的 init、bridge 和 bash（进程启动器，不隔离），
//! 模型是本机回环地址上的假 OpenAI 兼容服务。只用合成数据。

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::routing::post;
use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};

/// 假模型：按请求里最后一条来信的 id 回复；已经回复过或没有来信时执行 `agent wait`。
/// 记录每次请求，供测试检查上下文。
#[derive(Clone, Default)]
struct Fake {
    requests: Arc<Mutex<Vec<Value>>>,
    /// 回复正文前执行的命令，用于测试长时间运行的前台脚本。
    before: Arc<Mutex<String>>,
}

fn last_message_id(text: &str) -> Option<String> {
    let i = text.rfind("[id=m")?;
    let rest = &text[i + 4..];
    let end = rest.find(']')?;
    Some(rest[..end].to_string())
}

async fn chat(State(f): State<Fake>, Json(req): Json<Value>) -> Json<Value> {
    let all: String = req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["content"].as_str().unwrap_or("").to_string())
        .collect::<Vec<_>>()
        .join("\n");
    f.requests.lock().unwrap().push(req);
    let script = match last_message_id(&all) {
        Some(id) if !all.contains(&format!("agent reply --to {id}")) => {
            let before = f.before.lock().unwrap().clone();
            format!(
                "{before}agent reply --to {id} <<'EOF'\n收到，示例任务已记下。\nEOF\nagent wait"
            )
        }
        _ => "agent wait".to_string(),
    };
    Json(json!({
        "id": "chatcmpl-test",
        "object": "chat.completion",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": script}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 20}
    }))
}

async fn fake_model() -> (Fake, String) {
    let f = Fake::default();
    let app = axum::Router::new()
        .route("/v1/chat/completions", post(chat))
        .with_state(f.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (f, format!("http://{addr}/v1"))
}

async fn harness(base: &str) -> Harness {
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("key");
    std::fs::write(&key, "synthetic-test-key\n").unwrap();
    let extra = format!(
        "[[model_connections]]\nname = \"fake\"\nmodels = [\"fake-model\"]\nkind = \"openai\"\n\
         base_url = \"{base}\"\napi_key_file = \"{}\"\n",
        key.display()
    );
    std::mem::forget(tmp);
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
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": "c-1", "body": "请记下示例任务"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let mid = r.body["message_id"].as_str().unwrap().to_string();

    let path = format!("/api/instances/{id}/timeline");
    eventually_for(Duration::from_secs(30), || async {
        let tl = c.get(&path).await.body;
        tl["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["type"] == "message.out" && i["status"] == "delivered")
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
    // 脚本的父进程就是 init：杀掉它，模拟 init 意外退出。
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
    assert_eq!(boot["interrupted_jobs"], json!(["j2"]), "{boot}");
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

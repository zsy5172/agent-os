//! 只供单元测试：临时数据库里的一个已启动实例、记录派发的假驱动、假模型服务。
//! 只用合成数据。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::config::{ModelConnection, ProviderKind};
use crate::store::{Inbound, Network, NewInstance, RuntimeSettings, Store};
use crate::supervisor::{BootInfo, DriverError, StartRequest, Stats, Supervisor};

pub struct Fixture {
    pub store: Arc<Store>,
    pub id: String,
    pub epoch: i64,
    pub runtime_id: String,
    pub dir: tempfile::TempDir,
}

/// 临时目录里的真实 SQLite 数据库和一个处于等待中的实例。设置
/// `AGENT_OS_TEST_PG_URL` 时改用 PostgreSQL 里的一个新 schema。
pub fn fixture() -> Fixture {
    let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
    let dir = tempfile::tempdir().unwrap();
    let conn = match std::env::var("AGENT_OS_TEST_PG_URL") {
        Ok(url) if !url.is_empty() => {
            use std::sync::atomic::{AtomicU64, Ordering};
            static N: AtomicU64 = AtomicU64::new(0);
            let schema = format!(
                "u_{}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .subsec_nanos(),
                N.fetch_add(1, Ordering::Relaxed)
            );
            let ca = std::env::var_os("AGENT_OS_TEST_PG_CA_FILE").map(std::path::PathBuf::from);
            let s = crate::db::PgSettings::new(
                &url,
                &schema,
                None,
                ca.as_deref(),
                Duration::from_secs(10),
            )
            .unwrap();
            crate::db::open(&crate::db::Target::Postgres(Box::new(s))).unwrap()
        }
        _ => crate::db::open_sqlite(&dir.path().join("state.db")).unwrap(),
    };
    let store = Arc::new(Store::new(conn, dir.path()));
    let inst = store
        .create_instance(NewInstance {
            name: "demo".into(),
            description: String::new(),
            backend: "native".into(),
            model_connection: "fake".into(),
            model: "fake-model".into(),
            prompt: String::new(),
            auto_memory: false,
            routes: vec![],
            runtime: RuntimeSettings {
                base_system: "debian-13".into(),
                cpu: 1.0,
                memory_mb: 512,
                pids: 256,
                network: Network::Offline,
                isolation: Default::default(),
            },
            codex_account: None,
            codex_prompt: String::new(),
            node_id: "local".into(),
        })
        .unwrap();
    let (epoch, runtime_id) = store.begin_boot(&inst.id).unwrap();
    store
        .finish_boot(&inst.id, epoch, json!({"reason": "first_start"}))
        .unwrap();
    Fixture {
        store,
        id: inst.id,
        epoch,
        runtime_id,
        dir,
    }
}

impl Fixture {
    pub fn message(&self, ext: &str, body: &str) -> Inbound {
        self.store
            .insert_inbound(&self.id, "console", "admin", ext, body)
            .unwrap()
    }

    /// 建一个触发器，使对 `table` 的插入失败（故障注入）。SQLite 用当前连接上的
    /// 临时触发器，PostgreSQL 用测试 schema 里的触发器。
    pub fn fail_inserts(&self, table: &str) {
        let conn = self.store.conn();
        let sql = match conn.backend() {
            crate::db::Backend::Sqlite => format!(
                "CREATE TEMP TRIGGER fail_{table} BEFORE INSERT ON main.{table}
                 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;"
            ),
            crate::db::Backend::Postgres => format!(
                "CREATE OR REPLACE FUNCTION fail_insert() RETURNS trigger LANGUAGE plpgsql
                   AS $f$BEGIN RAISE EXCEPTION 'injected failure'; END$f$;
                 CREATE TRIGGER fail_{table} BEFORE INSERT ON {table}
                   FOR EACH ROW EXECUTE FUNCTION fail_insert();"
            ),
        };
        conn.execute_batch(&sql).unwrap();
    }

    pub fn heal(&self, table: &str) {
        let conn = self.store.conn();
        let sql = match conn.backend() {
            crate::db::Backend::Sqlite => format!("DROP TRIGGER temp.fail_{table};"),
            crate::db::Backend::Postgres => format!("DROP TRIGGER fail_{table} ON {table};"),
        };
        conn.execute_batch(&sql).unwrap();
    }

    /// 另建一个实例并设为管理实例，返回它的 ID。
    pub fn manager(&self) -> String {
        let inst = self
            .store
            .create_instance(NewInstance {
                name: "boss".into(),
                description: String::new(),
                backend: "native".into(),
                model_connection: "fake".into(),
                model: "fake-model".into(),
                prompt: String::new(),
                auto_memory: false,
                routes: vec![],
                runtime: RuntimeSettings {
                    base_system: "debian-13".into(),
                    cpu: 1.0,
                    memory_mb: 512,
                    pids: 256,
                    network: Network::Offline,
                    isolation: Default::default(),
                },
                codex_account: None,
                codex_prompt: String::new(),
                node_id: "local".into(),
            })
            .unwrap();
        self.store.set_manager(&inst.id, true).unwrap();
        inst.id
    }

    /// 发给 `instance` 的系统通知：`(正文, 是否唤醒)`，按顺序。
    pub fn notices(&self, instance: &str) -> Vec<(String, bool)> {
        let conn = self.store.conn();
        let st = conn
            .prepare(
                "SELECT body, wake FROM events WHERE instance_id=?1 AND source='system.notice'
                 ORDER BY seq",
            )
            .unwrap();
        st.query_map([instance], |r| {
            let body: String = r.get(0)?;
            let v: Value = serde_json::from_str(&body).unwrap_or_default();
            Ok((v["text"].as_str().unwrap_or("").to_string(), r.get(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    }

    pub fn count(&self, sql: &str) -> i64 {
        self.store
            .conn()
            .query_row(sql, [&self.id], |r| r.get(0))
            .unwrap()
    }
}

/// 记录派发的假驱动。
#[derive(Default)]
pub struct FakeSup {
    pub dispatched: Mutex<Vec<(String, String)>>,
    /// 实例内 `codex --version` 的输出（13）。为空时用 `codex-cli 0.178.0`。
    pub exec_version: Mutex<Option<String>>,
    /// 在实例内启动过的命令。
    pub execs: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl Supervisor for FakeSup {
    fn name(&self) -> &'static str {
        "fake"
    }
    async fn start(&self, _req: StartRequest) -> Result<BootInfo, DriverError> {
        Ok(BootInfo::default())
    }
    async fn stop(&self, _i: &str, _f: bool, _t: Duration) -> Result<(), DriverError> {
        Ok(())
    }
    async fn cancel_job(&self, _i: &str, _j: &str) -> Result<(), DriverError> {
        Ok(())
    }
    fn wake(&self, _i: &str, _in: &Inbound, _s: &str, _b: &str) {}
    /// `--version` 打印版本，其他命令（执行服务）把输入原样回显。
    async fn exec(
        &self,
        _instance: &str,
        _epoch: i64,
        argv: &[String],
    ) -> Result<crate::supervisor::launcher::ExecIo, DriverError> {
        self.execs.lock().unwrap().push(argv.to_vec());
        let mut cmd = tokio::process::Command::new("/bin/sh");
        if argv.get(1).map(String::as_str) == Some("--version") {
            let v = self
                .exec_version
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "codex-cli 0.178.0".into());
            cmd.args(["-c", "printf '%s\\n' \"$1\"", "sh", &v]);
        } else {
            cmd.args(["-c", "exec cat"]);
        }
        crate::supervisor::launcher::ExecIo::spawn(cmd)
    }
    fn is_alive(&self, _i: &str) -> bool {
        true
    }
    fn stats(&self, _i: &str) -> Option<Stats> {
        None
    }
    fn supports_dispatch(&self) -> bool {
        true
    }
    async fn dispatch(
        &self,
        _instance: &str,
        _epoch: i64,
        job: &str,
        _decision: i64,
        script: &[u8],
    ) -> Result<(), DriverError> {
        self.dispatched
            .lock()
            .unwrap()
            .push((job.into(), String::from_utf8_lossy(script).into()));
        Ok(())
    }
}

/// 假 OpenAI 兼容模型。摘要请求（第一条或最后一条消息含“压缩上下文”）按 `summaries`
/// 依次回答，用完或为 `None` 时返回 `summary_error`（默认 400）；其他请求回答 `agent wait`。`on_summary`
/// 在回答摘要请求之前调用，用来模拟摘要生成期间到达的事件。
#[derive(Clone, Default)]
pub struct FakeModel {
    pub requests: Arc<Mutex<Vec<Value>>>,
    pub summaries: Arc<Mutex<Vec<Option<String>>>>,
    pub summary_error: Arc<Mutex<Option<u16>>>,
    pub summary_delay: Arc<Mutex<Duration>>,
    #[allow(clippy::type_complexity)]
    pub on_summary: Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>,
    /// 看过主请求后决定要不要拒绝：状态码和 `error.message`。
    #[allow(clippy::type_complexity)]
    pub refuse: Arc<Mutex<Option<Box<dyn FnMut(&Value) -> Option<(u16, &'static str)> + Send>>>>,
}

impl FakeModel {
    pub fn summary_requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| is_summary(r))
            .map(|r| {
                r["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .skip(1)
                    .map(|m| m["content"].as_str().unwrap_or(""))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect()
    }
}

fn is_summary(req: &Value) -> bool {
    let msgs = req["messages"].as_array();
    msgs.is_some_and(|m| {
        [m.first(), m.last()].into_iter().flatten().any(|m| {
            m["content"]
                .as_str()
                .is_some_and(|s| s.contains("压缩上下文"))
        })
    })
}

async fn chat(
    axum::extract::State(f): axum::extract::State<FakeModel>,
    axum::Json(req): axum::Json<Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let summary = is_summary(&req);
    let refused = match f.refuse.lock().unwrap().as_mut() {
        Some(refuse) if !summary => refuse(&req),
        _ => None,
    };
    f.requests.lock().unwrap().push(req);
    if let Some((status, message)) = refused {
        return (
            axum::http::StatusCode::from_u16(status).unwrap(),
            axum::Json(json!({"error": {"type": "invalid_request_error", "message": message}})),
        )
            .into_response();
    }
    let content = if summary {
        if let Some(cb) = f.on_summary.lock().unwrap().as_mut() {
            cb();
        }
        let delay = *f.summary_delay.lock().unwrap();
        tokio::time::sleep(delay).await;
        let next = {
            let mut q = f.summaries.lock().unwrap();
            if q.is_empty() { None } else { q.remove(0) }
        };
        match next {
            Some(t) => t,
            None => {
                let code = f.summary_error.lock().unwrap().unwrap_or(400);
                return (
                    axum::http::StatusCode::from_u16(code).unwrap(),
                    axum::Json(json!({"error": {"message": "synthetic failure"}})),
                )
                    .into_response();
            }
        }
    } else {
        "agent wait".to_string()
    };
    axum::Json(json!({
        "id": "chatcmpl-test",
        "object": "chat.completion",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
    }))
    .into_response()
}

/// 启动假模型，返回它和指向它的模型连接（密钥是写在临时目录里的合成值）。
pub async fn fake_model(dir: &std::path::Path) -> (FakeModel, ModelConnection) {
    let f = FakeModel::default();
    let app = axum::Router::new()
        .route("/v1/chat/completions", axum::routing::post(chat))
        .with_state(f.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let key = dir.join("model.key");
    std::fs::write(&key, "synthetic-test-key").unwrap();
    let mut conn = connection(&format!("http://{addr}/v1"));
    conn.api_key_file = Some(key);
    // 这个假服务始终返回正文脚本。
    conn.bash_text_models = conn.models.clone();
    (f, conn)
}

/// 指向 `base_url` 的模型连接，没有密钥。
pub fn connection(base_url: &str) -> ModelConnection {
    ModelConnection {
        name: "fake".into(),
        models: vec!["fake-model".into()],
        kind: ProviderKind::Openai,
        base_url: Some(base_url.into()),
        api_key_env: None,
        api_key_file: None,
        http_proxy: None,
        context_tokens: 128_000,
        max_output_tokens: 1024,
        bash_tool_models: vec![],
        bash_text_models: vec![],
        media: Default::default(),
        media_limits: Default::default(),
        max_request_attachments: None,
        max_request_attachment_bytes: None,
    }
}

/// 测试用的运行设置。
pub fn runtime() -> RuntimeSettings {
    RuntimeSettings {
        base_system: "debian-13".into(),
        cpu: 1.0,
        memory_mb: 512,
        pids: 256,
        network: Network::Offline,
        isolation: Default::default(),
    }
}

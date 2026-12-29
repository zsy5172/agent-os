//! 集成测试的公共部分：用模拟驱动和临时数据目录启动一个真实的管理端。
//! 测试只用合成数据。

#![allow(dead_code)]

pub mod codex;
pub mod fake;
pub mod im_mock;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use agent_os::admin::{self, AppState};
use agent_os::backend::codex::fake::{FakeAccounts, FakeCodex};
use agent_os::config::Config;
use agent_os::service;
use agent_os::supervisor::SimSupervisor;
use agent_os::supervisor::launcher::ProcessLauncher;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};

pub const USER: &str = "admin";
pub const PASSWORD: &str = "synthetic-test-password";

/// 测试共用的密码哈希，只算一次。
pub fn password_hash() -> &'static str {
    static H: OnceLock<String> = OnceLock::new();
    H.get_or_init(|| admin::hash_password(PASSWORD).expect("hash"))
}

pub fn install_provider() {
    if std::env::var_os("RUST_LOG").is_some() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
    }
    let _ = rustls::crypto::CryptoProvider::install_default((*agent_os::tls::provider()).clone());
}

pub struct Opts {
    pub tls: &'static str,
    pub credentials: bool,
    pub sim_echo: bool,
    pub extra_admin: String,
    /// 用进程启动器（真实的 init、bridge 和 bash，不隔离）代替模拟驱动，并启动模型循环。
    pub process: bool,
    /// 追加到配置末尾的内容，例如模型连接。
    pub extra: String,
    /// 驱动名；`real` 时用 `runtime_extra` 给出工具目录和镜像目录。
    pub driver: &'static str,
    /// 追加到 `[runtime]` 的内容。
    pub runtime_extra: String,
    pub base_systems: &'static str,
    /// 加上 `[codex]`，账号进程用进程内的模拟 app-server（13）。
    pub codex: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            tls: "off",
            credentials: true,
            sim_echo: true,
            extra_admin: String::new(),
            process: false,
            extra: String::new(),
            driver: "sim",
            runtime_extra: String::new(),
            base_systems: r#"["debian-13", "alpine-3"]"#,
            codex: false,
        }
    }
}

/// 设置 `AGENT_OS_TEST_PG_URL` 时，测试改用 PostgreSQL：每次生成配置都用一个新 schema，
/// 重启时沿用同一份配置文本，因此沿用同一个 schema。
pub fn test_database() -> String {
    match pg_url() {
        Some(url) => {
            let ca = pg_ca_file()
                .map(|p| format!("ca_file = \"{}\"\n", p.display()))
                .unwrap_or_default();
            format!(
                "[database]\nurl = \"{url}\"\nschema = \"{}\"\n{ca}\n",
                fresh_schema()
            )
        }
        None => String::new(),
    }
}

pub fn pg_url() -> Option<String> {
    std::env::var("AGENT_OS_TEST_PG_URL")
        .ok()
        .filter(|u| !u.is_empty())
}

/// 可选：服务器用自签名 CA 时，`AGENT_OS_TEST_PG_CA_FILE` 指向该 CA。
pub fn pg_ca_file() -> Option<std::path::PathBuf> {
    std::env::var_os("AGENT_OS_TEST_PG_CA_FILE")
        .filter(|v| !v.is_empty())
        .map(Into::into)
}

pub fn fresh_schema() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!(
        "t_{}_{}_{}",
        std::process::id(),
        nanos,
        N.fetch_add(1, Ordering::Relaxed)
    )
}

pub fn config_text(data_dir: &std::path::Path, o: &Opts) -> String {
    let creds = if o.credentials {
        format!(
            "username = \"{USER}\"\npassword_hash = \"{}\"\n",
            password_hash()
        )
    } else {
        String::new()
    };
    format!(
        r#"{database}[runtime]
data_dir = "{dir}"
driver = "{driver}"
sim_echo = {echo}
stop_timeout_secs = {stop_timeout}
message_grace_secs = 1
base_systems = {bases}
{rt_extra}

[[model_connections]]
name = "demo"
models = ["demo-model", "demo-model-large"]

[[model_connections]]
name = "other"
models = []

{more}
{codex}
[admin]
listen = "127.0.0.1:0"
tls = "{tls}"
{creds}{extra}
"#,
        database = test_database(),
        stop_timeout = if o.driver == "real" { 20 } else { 1 },
        dir = data_dir.display(),
        echo = o.sim_echo,
        tls = o.tls,
        extra = o.extra_admin,
        more = o.extra,
        driver = o.driver,
        bases = o.base_systems,
        rt_extra = o.runtime_extra,
        codex = if o.codex {
            format!(
                "[codex]\nversion = \"{CODEX_VERSION}\"\naccounts_dir = \"{}\"\n{}",
                data_dir.join("codex").display(),
                if o.process {
                    format!("exec_server = \"{}\"\n", exec_stub(data_dir).display())
                } else {
                    String::new()
                }
            )
        } else {
            String::new()
        },
    )
}

/// 进程驱动下代替实例内 `codex` 的脚本：报告版本，作为执行服务时原样回显（模拟 app-server
/// 不经中继执行命令，只需要中继能启动）。
pub fn exec_stub(data_dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = data_dir.join("codex-stub.sh");
    if !p.exists() {
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"codex-cli {CODEX_VERSION}\"; else exec cat; fi\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    p
}

/// 测试用的 Codex 版本。
pub const CODEX_VERSION: &str = "0.178.0";

pub struct Harness {
    pub dir: Arc<tempfile::TempDir>,
    pub opts_text: String,
    pub state: Arc<AppState>,
    pub sim: Option<Arc<SimSupervisor>>,
    pub process: bool,
    pub addr: SocketAddr,
    pub base: String,
    pub origin: String,
    pub handle: axum_server::Handle<SocketAddr>,
    pub cert_pem: Option<String>,
    /// 实例内 CLI 经 bridge 调用的宿主接口（17 的测试直接调用）。
    pub api: Arc<agent_os::runtime::host_api::Api>,
    /// `Opts::codex` 时每个账号的模拟 app-server。重启沿用同一组。
    pub fakes: Option<Arc<FakeAccounts>>,
    /// `[codex]` 时的账号进程与执行环境。
    pub hub: Option<Arc<agent_os::backend::codex::Hub>>,
    /// `process` 时的启动器。
    pub launcher: Option<Arc<ProcessLauncher>>,
}

/// 管理服务退出后留下的东西：数据目录、配置和还在运行的实例。
pub struct Survivors {
    dir: Arc<tempfile::TempDir>,
    text: String,
    launcher: Arc<ProcessLauncher>,
}

impl Harness {
    pub async fn start() -> Self {
        Self::with(Opts::default()).await
    }

    pub async fn with(o: Opts) -> Self {
        let dir = Arc::new(tempfile::tempdir().expect("tempdir"));
        let text = config_text(dir.path(), &o);
        let fakes = o.codex.then(|| FakeAccounts::new(CODEX_VERSION));
        Self::boot(dir, text, o.process, fakes, None).await
    }

    /// 模拟服务重启：停掉当前监听，用同一个数据目录和配置重新启动。
    pub async fn restart(self) -> Self {
        self.handle.shutdown();
        if let Some(p) = self.state.ctl.pages() {
            p.shutdown();
        }
        // 与服务退出时一样关闭节点会话（19）。
        if let Some(nh) = self.state.ctl.node_hub() {
            nh.shutdown();
        }
        // 与服务收到 SIGTERM 时一样关掉账号进程（service::run）。
        if let Some(hub) = &self.hub {
            hub.shutdown().await;
        }
        let Harness {
            dir,
            opts_text,
            process,
            fakes,
            ..
        } = self;
        Self::boot(dir, opts_text, process, fakes, None).await
    }

    /// 同一份数据和同一个进程启动器上再开一个 Main：实例的 daemon 一直在运行，相当于管理
    /// 服务单独重启。前一个 Main 要先随它自己的 Tokio 运行时一起结束。
    pub async fn take_over(before: Survivors) -> Self {
        let Survivors {
            dir,
            text,
            launcher,
        } = before;
        Self::boot(dir, text, true, None, Some(launcher)).await
    }

    pub fn survivors(&self) -> Survivors {
        Survivors {
            dir: self.dir.clone(),
            text: self.opts_text.clone(),
            launcher: self.launcher.clone().expect("process launcher"),
        }
    }

    async fn boot(
        dir: Arc<tempfile::TempDir>,
        text: String,
        process: bool,
        fakes: Option<Arc<FakeAccounts>>,
        keep: Option<Arc<ProcessLauncher>>,
    ) -> Self {
        install_provider();
        let cfg = Config::parse(&text).expect("config");
        assert!(
            cfg.admin.startup_problem.is_none(),
            "{:?}",
            cfg.admin.startup_problem
        );
        let launcher = process.then(|| {
            keep.unwrap_or_else(|| {
                Arc::new(ProcessLauncher::new(
                    std::path::Path::new(env!("CARGO_BIN_EXE_agent")),
                    std::path::Path::new("/bin/bash"),
                    dir.path(),
                ))
            })
        });
        let rt = if let Some(l) = &launcher {
            let rt = service::open_runtime_codex(
                &cfg,
                Some(l.clone()),
                fakes.as_ref().map(|f| f.spawner()),
            )
            .expect("runtime");
            // 与 service::run 一样：循环先启动，实例接回之后各自开始。
            let plan = rt.life.begin_reconcile().expect("reconcile");
            rt.manager.spawn();
            rt.life.finish_reconcile(plan).await.expect("reconcile");
            if let Some(s) = &rt.subs {
                s.start_all();
            }
            rt
        } else {
            // 按配置选驱动：`real` 用真实启动器（a121、a122），否则是模拟驱动。
            let launcher = match cfg.runtime.driver {
                agent_os::config::Driver::Real => Some(Arc::new(
                    agent_os::supervisor::multi::MultiLauncher::for_config(&cfg.runtime),
                )
                    as Arc<dyn agent_os::supervisor::launcher::Launcher>),
                agent_os::config::Driver::Sim => None,
            };
            let rt =
                service::open_runtime_codex(&cfg, launcher, fakes.as_ref().map(|f| f.spawner()))
                    .expect("runtime");
            if rt.sim.is_none() {
                rt.manager.spawn();
            } else if let Some(h) = &rt.hub {
                // 模拟驱动不启动循环，账号进程照常启动。
                h.start_all();
            }
            rt
        };
        let tls = service::tls_config(&cfg).expect("tls");
        let cert_pem = tls.as_ref().map(|_| {
            std::fs::read_to_string(agent_os::tls::SelfSigned::new(dir.path()).cert_path())
                .expect("cert")
        });
        let _ = cfg;
        let hub = rt.hub.clone();
        let state = AppState::new(rt.ctl.clone());
        let listener = service::bind("127.0.0.1:0".parse().unwrap()).expect("bind");
        let addr = listener.local_addr().unwrap();
        let handle = axum_server::Handle::new();
        let app = admin::router(state.clone());
        let rustls = tls.map(axum_server::tls_rustls::RustlsConfig::from_config);
        let nh = state.ctl.node_hub().cloned();
        admin::pages::Pages::start(&state, rustls.clone(), &[addr]);
        tokio::spawn(admin::serve(listener, rustls, app, handle.clone(), nh));
        let scheme = if cert_pem.is_some() { "https" } else { "http" };
        let origin = format!("{scheme}://{addr}");
        Self {
            dir,
            opts_text: text,
            state,
            sim: rt.sim.clone(),
            api: rt.api.clone(),
            process,
            addr,
            base: origin.clone(),
            origin,
            handle,
            cert_pem,
            fakes,
            hub,
            launcher,
        }
    }

    pub fn client(&self) -> Client {
        let b = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .tls_danger_accept_invalid_certs(true)
            .tls_info(true);
        Client {
            http: b.build().expect("client"),
            base: self.base.clone(),
            origin: self.origin.clone(),
            cookie: Mutex::new(None),
            csrf: Mutex::new(None),
        }
    }

    /// 已登录的客户端。
    pub async fn admin(&self) -> Client {
        let c = self.client();
        let r = c.login(USER, PASSWORD).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        c
    }

    /// 账号的模拟 app-server。
    pub fn fake(&self, account: &str) -> Arc<FakeCodex> {
        self.fakes.as_ref().expect("codex").get(account)
    }

    pub fn sim_alive(&self, id: &str) -> bool {
        use agent_os::supervisor::Supervisor;
        self.sim().is_alive(id)
    }

    pub fn sim(&self) -> &Arc<SimSupervisor> {
        self.sim.as_ref().expect("sim")
    }

    pub fn workspace(&self, instance: &str) -> std::path::PathBuf {
        let inst = self.state.store.get_instance(instance).expect("instance");
        self.dir.path().join("workspaces").join(inst.workspace_id)
    }
}

pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
    pub text: String,
    pub peer_cert: Option<Vec<u8>>,
}

impl Resp {
    pub fn code(&self) -> &str {
        self.body["error"].as_str().unwrap_or("")
    }

    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    }
}

pub struct Client {
    pub http: reqwest::Client,
    pub base: String,
    pub origin: String,
    pub cookie: Mutex<Option<String>>,
    pub csrf: Mutex<Option<String>>,
}

impl Client {
    /// 带上 Cookie、Origin 与 CSRF 头的请求。
    pub fn req(&self, method: Method, path: &str) -> RequestBuilder {
        let mut rb = self
            .http
            .request(method.clone(), format!("{}{path}", self.base));
        if let Some(c) = self.cookie.lock().unwrap().clone() {
            rb = rb.header("cookie", c);
        }
        if !matches!(method, Method::GET | Method::HEAD) {
            rb = rb.header("origin", self.origin.clone());
            if let Some(t) = self.csrf.lock().unwrap().clone() {
                rb = rb.header("x-csrf-token", t);
            }
        }
        rb
    }

    /// 不带任何自动附加头的请求。
    pub fn bare(&self, method: Method, path: &str) -> RequestBuilder {
        self.http.request(method, format!("{}{path}", self.base))
    }

    pub async fn send(&self, rb: RequestBuilder) -> Resp {
        let r = rb.send().await.expect("request");
        let status = r.status();
        let headers = r.headers().clone();
        let peer_cert = r
            .extensions()
            .get::<reqwest::tls::TlsInfo>()
            .and_then(|t| t.peer_certificate().map(<[u8]>::to_vec));
        if let Some(sc) = headers.get("set-cookie").and_then(|v| v.to_str().ok()) {
            let pair = sc.split(';').next().unwrap_or("").to_string();
            let mut c = self.cookie.lock().unwrap();
            if pair.ends_with('=') {
                *c = None;
            } else {
                *c = Some(pair);
            }
        }
        let text = r.text().await.unwrap_or_default();
        let body = serde_json::from_str(&text).unwrap_or(Value::Null);
        Resp {
            status,
            headers,
            body,
            text,
            peer_cert,
        }
    }

    pub async fn get(&self, path: &str) -> Resp {
        self.send(self.req(Method::GET, path)).await
    }

    pub async fn post(&self, path: &str, body: Value) -> Resp {
        self.send(self.req(Method::POST, path).json(&body)).await
    }

    pub async fn put(&self, path: &str, body: Value, pre: (&str, &str)) -> Resp {
        self.send(self.req(Method::PUT, path).header(pre.0, pre.1).json(&body))
            .await
    }

    pub async fn delete(&self, path: &str, pre: Option<(&str, &str)>) -> Resp {
        let mut rb = self.req(Method::DELETE, path);
        if let Some((k, v)) = pre {
            rb = rb.header(k, v);
        }
        self.send(rb).await
    }

    /// 按修订号修改实例配置。
    pub async fn patch(&self, id: &str, rev: i64, body: Value) -> Resp {
        self.send(
            self.req(Method::PATCH, &format!("/api/instances/{id}"))
                .header("if-match", rev.to_string())
                .json(&body),
        )
        .await
    }

    pub async fn login(&self, user: &str, password: &str) -> Resp {
        let r = self
            .send(
                self.req(Method::POST, "/api/session")
                    .json(&json!({"username": user, "password": password})),
            )
            .await;
        if let Some(t) = r.body["csrf_token"].as_str() {
            *self.csrf.lock().unwrap() = Some(t.to_string());
        }
        r
    }

    pub async fn create(&self, name: &str, extra: Value) -> Value {
        let mut body = json!({"name": name});
        if let (Value::Object(b), Value::Object(e)) = (&mut body, extra) {
            b.extend(e);
        }
        let r = self.post("/api/instances", body).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        r.body
    }

    pub async fn operate(&self, id: &str, key: &str, body: Value) -> Resp {
        self.send(
            self.req(Method::POST, &format!("/api/instances/{id}/operations"))
                .header("idempotency-key", key)
                .json(&body),
        )
        .await
    }

    /// 等待操作结束，返回最终状态。
    pub async fn wait_op(&self, op: &str) -> Value {
        // 真实沙箱启动可能要几秒，时限放宽到 60 秒。
        for _ in 0..2400 {
            let r = self.get(&format!("/api/operations/{op}")).await;
            let phase = r.body["phase"].as_str().unwrap_or("").to_string();
            if phase == "succeeded" || phase == "failed" {
                return r.body;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("操作 {op} 没有结束");
    }

    /// 创建并启动一个实例，返回实例 id。
    pub async fn running(&self, name: &str) -> String {
        let v = self.create(name, json!({"start": true})).await;
        let id = v["id"].as_str().unwrap().to_string();
        let op = v["operation"]["id"].as_str().unwrap().to_string();
        let done = self.wait_op(&op).await;
        assert_eq!(done["phase"], "succeeded", "{done}");
        id
    }
}

pub fn hv(s: &str) -> HeaderValue {
    HeaderValue::from_str(s).unwrap()
}

/// 轮询直到条件成立。
pub async fn eventually<F, Fut>(f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    eventually_for(Duration::from_secs(5), f).await
}

/// 同 [`eventually`]，时限自定。
pub async fn eventually_for<F, Fut>(limit: Duration, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..(limit.as_millis() / 25).max(1) {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("条件没有在时限内成立");
}

#[derive(Debug, Clone)]
pub struct SseEvent {
    pub event: String,
    pub id: Option<String>,
    pub data: Value,
}

/// 打开事件流，读取直到 `stop` 返回真或超时。
pub async fn read_sse(
    rb: RequestBuilder,
    mut stop: impl FnMut(&[SseEvent]) -> bool,
) -> (StatusCode, Vec<SseEvent>) {
    use futures::StreamExt;
    let resp = rb.send().await.expect("stream");
    let status = resp.status();
    let mut events = Vec::new();
    if !status.is_success() {
        return (status, events);
    }
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !stop(&events) {
        let chunk = match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(c))) => c,
            _ => break,
        };
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(pos) = buf.find("\n\n") {
            let block: String = buf.drain(..pos + 2).collect();
            let mut ev = SseEvent {
                event: "message".into(),
                id: None,
                data: Value::Null,
            };
            let mut data = String::new();
            for line in block.lines() {
                if let Some(v) = line.strip_prefix("event:") {
                    ev.event = v.trim().into();
                } else if let Some(v) = line.strip_prefix("id:") {
                    ev.id = Some(v.trim().into());
                } else if let Some(v) = line.strip_prefix("data:") {
                    data.push_str(v.trim_start());
                }
            }
            if data.is_empty() {
                continue;
            }
            ev.data = serde_json::from_str(&data).unwrap_or(Value::String(data));
            events.push(ev);
        }
    }
    (status, events)
}

pub fn terminal(tl: &Value) -> String {
    tl["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["terminal"].as_str().unwrap_or(""))
        .collect()
}

/// 实例内一条 `agent` 命令的结果（经宿主接口直接调用，参数已含 CLI 会补上的 `--key`）。
#[derive(Debug)]
pub struct Cli {
    pub code: i32,
    pub out: String,
    pub err: String,
}

impl Harness {
    pub fn epoch(&self, id: &str) -> i64 {
        self.state.store.get_instance(id).unwrap().epoch
    }

    /// 以实例 `id` 的当前代次调用宿主接口，相当于在该实例里运行 `agent ARGS < STDIN`。
    pub async fn cli(&self, id: &str, args: &[&str], stdin: &str) -> Cli {
        self.cli_epoch(id, self.epoch(id), args, stdin).await
    }

    pub async fn cli_epoch(&self, id: &str, epoch: i64, args: &[&str], stdin: &str) -> Cli {
        use agent_os::supervisor::HostApi;
        let r = self
            .api
            .call(
                id,
                epoch,
                None,
                args.iter().map(|s| s.to_string()).collect(),
                stdin.as_bytes().to_vec(),
            )
            .await;
        Cli {
            code: r.code,
            out: String::from_utf8_lossy(&r.stdout).into_owned(),
            err: r.stderr,
        }
    }

    /// 查询一个整数（测试直接读数据库）。
    pub fn count(&self, sql: &str, id: &str) -> i64 {
        self.state
            .store
            .conn()
            .query_row(sql, agent_os::db::params![id], |r| r.get(0))
            .unwrap()
    }

    /// 某实例收到的入站事件：(来源, 发送方, 正文, 是否唤醒)。
    pub fn events(&self, id: &str) -> Vec<(String, Option<String>, String, bool)> {
        let conn = self.state.store.conn();
        let st = conn
            .prepare(
                "SELECT source, sender, body, wake FROM events WHERE instance_id=?1 ORDER BY seq",
            )
            .unwrap();
        st.query_map(agent_os::db::params![id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<i64>(3)? != 0))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }
}

impl Client {
    pub async fn set_manager(&self, id: &str, on: bool) -> Resp {
        self.send(
            self.req(Method::PUT, &format!("/api/instances/{id}/manage"))
                .json(&json!({"can_manage": on})),
        )
        .await
    }

    pub async fn timeline_text(&self, id: &str) -> String {
        terminal(
            &self
                .get(&format!("/api/instances/{id}/timeline"))
                .await
                .body,
        )
    }
}

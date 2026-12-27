//! 确定性回放（04、A20），见 `docs/implementation/replay.md`：用合成的用例固定
//! 输入、工作区、模型回答、来信时刻和作业回执，运行真实的原生模型循环，输出可
//! 比较的轨迹。数据库是临时目录里的 SQLite，模型是本机回环地址上的回放服务，
//! 驱动是按回执写入作业结果的回放驱动。

use std::collections::{BTreeMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use async_trait::async_trait;
use axum::Json;
use axum::http::StatusCode;
use axum::routing::post;
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::{ModelConnection, ProviderKind};
use crate::db::params;
use crate::runtime::Settings;
use crate::runtime::agent_loop::AgentLoop;
use crate::runtime::host_api::Api;
use crate::runtime::provider::Client;
use crate::runtime::store_ext::ROUND_LIMIT;
use crate::store::{Inbound, InstancePatch, Network, NewInstance, RuntimeSettings, Store};
use crate::supervisor::{BootInfo, DriverError, HostApi, StartRequest, Stats, Supervisor};

/// 来信时刻的默认值。
pub const DEFAULT_AT: &str = "2026-12-15T09:00:00.000Z";
/// `connection` 的名字。
const MAIN: &str = "replay";
const POLL: Duration = Duration::from_millis(20);
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub connection: CaseConnection,
    /// 中途可以换到的其他连接（26），按名字在 `switch` 事件里引用。
    #[serde(default)]
    pub connections: BTreeMap<String, CaseConnection>,
    /// 实例提示词，不写时用默认提示词（与管理端新建实例相同）。
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub workspace: BTreeMap<String, String>,
    #[serde(default)]
    pub events: Vec<Event>,
    #[serde(default)]
    pub responses: Vec<Response>,
    #[serde(default)]
    pub receipts: Vec<Receipt>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseConnection {
    #[serde(default)]
    pub kind: ProviderKind,
    /// 不写时按接口的默认值（26）。
    #[serde(default)]
    pub bash_tool: Option<bool>,
    /// 型号接受的附件类型（23）。
    #[serde(default)]
    pub media: Vec<crate::media::Kind>,
}

impl CaseConnection {
    /// 用例里的连接对应的配置；型号按名字区分，请求里因此看得出发给了谁。
    fn config(&self, name: &str, base_url: &str, key: &Path) -> ModelConnection {
        let model = model_of(name);
        let listed = |want: bool| {
            (self.bash_tool == Some(want))
                .then(|| model.clone())
                .into_iter()
                .collect()
        };
        ModelConnection {
            name: name.into(),
            models: vec![model.clone()],
            kind: self.kind,
            base_url: Some(base_url.into()),
            api_key_env: None,
            api_key_file: Some(key.into()),
            http_proxy: None,
            context_tokens: 128_000,
            max_output_tokens: 1024,
            bash_tool_models: listed(true),
            bash_text_models: listed(false),
            media: [(model, self.media.clone())].into_iter().collect(),
            media_limits: Default::default(),
            max_request_attachments: None,
            max_request_attachment_bytes: None,
        }
    }
}

fn model_of(connection: &str) -> String {
    format!("{connection}-model")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    /// 实例首次启动，只能是第一个事件；不写时自动加上。
    Boot {},
    /// 一条管理端来信。
    Message {
        body: String,
        #[serde(default)]
        at: Option<String>,
        #[serde(default)]
        from: Option<String>,
    },
    /// 把实例换到 `connections` 里的连接，`replay` 是换回 `connection`（26）。
    Switch { connection: String },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Response {
    /// 按连接类型包装成普通文本回答。
    Text { text: String },
    /// 按连接类型和传送方式包装成一条可执行的脚本，`think` 是只有这家认得的推理。
    Script {
        script: String,
        #[serde(default)]
        think: Option<String>,
    },
    /// 原样作为响应正文。
    Raw { raw: Value },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    #[serde(default)]
    pub calls: Vec<Call>,
    #[serde(default)]
    pub attachments: Vec<ReceiptAttachment>,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub exit: Option<i32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptAttachment {
    pub path: String,
    /// 规整后的合成内容，不从真实附件库取。
    pub base64: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub args: Vec<String>,
    #[serde(default)]
    pub stdin: String,
}

pub fn load_case(path: &Path) -> anyhow::Result<Case> {
    let text = std::fs::read_to_string(path).with_context(|| format!("读取 {}", path.display()))?;
    let case: Case =
        serde_json::from_str(&text).with_context(|| format!("解析 {}", path.display()))?;
    for (i, e) in case.events.iter().enumerate() {
        if i > 0 && matches!(e, Event::Boot {}) {
            bail!("boot 只能是第一个事件");
        }
        if let Event::Switch { connection: c } = e
            && c != MAIN
            && !case.connections.contains_key(c)
        {
            bail!("connections 里没有连接 {c}");
        }
    }
    if case.connections.contains_key(MAIN) {
        bail!("连接名 {MAIN} 留给 connection");
    }
    for p in case.workspace.keys() {
        let ok = !p.is_empty()
            && Path::new(p)
                .components()
                .all(|c| matches!(c, Component::Normal(_)));
        if !ok {
            bail!("工作区文件路径必须是相对路径：{p}");
        }
    }
    Ok(case)
}

/// 把 `{m1}`、`{m2}`……换成对应来信的消息 ID。
fn substitute(s: &str, ids: &[String]) -> String {
    let mut out = s.to_string();
    // 从大到小替换，`{m1}` 不会误伤 `{m10}`（两者本来就不重叠，这里只是稳妥）。
    for (i, id) in ids.iter().enumerate().rev() {
        out = out.replace(&format!("{{m{}}}", i + 1), id);
    }
    out
}

fn wrap(kind: ProviderKind, text: &str) -> Value {
    match kind {
        ProviderKind::Openai => json!({
            "id": "chatcmpl-replay",
            "object": "chat.completion",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 0, "completion_tokens": 0}
        }),
        ProviderKind::Anthropic => json!({
            "id": "msg_replay",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": text}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 0, "output_tokens": 0}
        }),
        ProviderKind::Responses => json!({
            "id": "resp_replay",
            "object": "response",
            "status": "completed",
            "output": [{"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": text}]}],
            "usage": {"input_tokens": 0, "output_tokens": 0}
        }),
    }
}

/// 可执行的回答。`n` 是第几次请求；`openai` 和 `responses` 的调用 ID 带 `:`，换到
/// `anthropic` 时必须替换（26）。
fn wrap_script(
    kind: ProviderKind,
    tool: bool,
    n: usize,
    script: &str,
    think: Option<&str>,
) -> Value {
    let args = json!({"script": script});
    match kind {
        ProviderKind::Openai => {
            let mut v = wrap(kind, script);
            let m = &mut v["choices"][0]["message"];
            if let Some(t) = think {
                m["reasoning_content"] = json!(t);
            }
            if tool {
                m["content"] = Value::Null;
                m["tool_calls"] = json!([{"id": format!("call:{n}"), "type": "function",
                    "function": {"name": "bash", "arguments": args.to_string()}}]);
                v["choices"][0]["finish_reason"] = json!("tool_calls");
            }
            v
        }
        ProviderKind::Anthropic => {
            let mut v = wrap(kind, script);
            if tool {
                v["content"] = json!([{"type": "tool_use", "id": format!("toolu_{n}"),
                    "name": "bash", "input": args}]);
                v["stop_reason"] = json!("tool_use");
            }
            if let (Some(t), Some(blocks)) = (think, v["content"].as_array_mut()) {
                blocks.insert(
                    0,
                    json!({"type": "thinking", "thinking": "", "signature": t}),
                );
            }
            v
        }
        ProviderKind::Responses => {
            let mut v = wrap(kind, script);
            if tool {
                v["output"] = json!([{"type": "function_call", "id": format!("fc_{n}"),
                    "call_id": format!("call:{n}"), "name": "bash", "arguments": args.to_string()}]);
            }
            if let (Some(t), Some(items)) = (think, v["output"].as_array_mut()) {
                items.insert(
                    0,
                    json!({"type": "reasoning", "id": format!("rs_{n}"),
                    "summary": [], "encrypted_content": t}),
                );
            }
            v
        }
    }
}

// ---- 回放服务 ----

#[derive(Default)]
struct Model {
    queue: Mutex<VecDeque<Response>>,
    requests: Mutex<Vec<Value>>,
    ids: Arc<Mutex<Vec<String>>>,
    inflight: AtomicUsize,
    exhausted: AtomicBool,
}

async fn answer(
    m: Arc<Model>,
    kind: ProviderKind,
    Json(req): Json<Value>,
) -> (StatusCode, Json<Value>) {
    m.inflight.fetch_add(1, Ordering::SeqCst);
    let tool = req["tools"].is_array();
    let n = {
        let mut all = m.requests.lock().unwrap();
        all.push(req);
        all.len()
    };
    let next = m.queue.lock().unwrap().pop_front().map(|r| match r {
        Response::Text { text } => wrap(kind, &text),
        Response::Script { script, think } => wrap_script(kind, tool, n, &script, think.as_deref()),
        Response::Raw { raw } => raw,
    });
    let out = match next {
        Some(v) => {
            let ids = m.ids.lock().unwrap().clone();
            let text = substitute(&v.to_string(), &ids);
            let v = serde_json::from_str(&text).unwrap_or(v);
            (StatusCode::OK, Json(v))
        }
        None => {
            m.exhausted.store(true, Ordering::SeqCst);
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": "回放回答用完"}})),
            )
        }
    };
    m.inflight.fetch_sub(1, Ordering::SeqCst);
    out
}

// ---- 回放驱动 ----

struct ReplaySup {
    store: Arc<Store>,
    api: Arc<Api>,
    receipts: Mutex<VecDeque<Receipt>>,
    ids: Arc<Mutex<Vec<String>>>,
    scripts: Mutex<Vec<Value>>,
    busy: AtomicUsize,
    exhausted: AtomicBool,
}

#[async_trait]
impl Supervisor for ReplaySup {
    fn name(&self) -> &'static str {
        "replay"
    }
    async fn start(&self, _req: StartRequest) -> Result<BootInfo, DriverError> {
        Err(DriverError::Unavailable("回放驱动不启动实例".into()))
    }
    async fn stop(&self, _: &str, _: bool, _: Duration) -> Result<(), DriverError> {
        Ok(())
    }
    async fn cancel_job(&self, _: &str, _: &str) -> Result<(), DriverError> {
        Ok(())
    }
    fn wake(&self, _: &str, _: &Inbound, _: &str, _: &str) {}
    fn is_alive(&self, _: &str) -> bool {
        true
    }
    fn stats(&self, _: &str) -> Option<Stats> {
        None
    }
    fn supports_dispatch(&self) -> bool {
        true
    }
    async fn dispatch(
        &self,
        instance: &str,
        epoch: i64,
        job: &str,
        _decision: i64,
        script: &[u8],
    ) -> Result<(), DriverError> {
        self.busy.fetch_add(1, Ordering::SeqCst);
        let r = self.run(instance, epoch, job, script).await;
        self.busy.fetch_sub(1, Ordering::SeqCst);
        r
    }
}

impl ReplaySup {
    async fn run(
        &self,
        instance: &str,
        epoch: i64,
        job: &str,
        script: &[u8],
    ) -> Result<(), DriverError> {
        let receipt = self.receipts.lock().unwrap().pop_front();
        let Some(receipt) = receipt else {
            self.exhausted.store(true, Ordering::SeqCst);
            self.scripts.lock().unwrap().push(json!({
                "job": job,
                "script": String::from_utf8_lossy(script),
                "receipt": null,
            }));
            return Err(DriverError::Failed("回放回执用完".into()));
        };
        let ids = self.ids.lock().unwrap().clone();
        let mut stdout = Vec::new();
        let mut stderr = String::new();
        let mut last = 0;
        let mut calls = Vec::new();
        for c in &receipt.calls {
            let args: Vec<String> = c.args.iter().map(|a| substitute(a, &ids)).collect();
            let stdin = substitute(&c.stdin, &ids);
            let r = self
                .api
                .call(
                    instance,
                    epoch,
                    Some(job.to_string()),
                    args.clone(),
                    stdin.clone().into_bytes(),
                )
                .await;
            calls.push(json!({
                "args": args,
                "stdin": stdin,
                "code": r.code,
                "stdout": String::from_utf8_lossy(&r.stdout),
                "stderr": r.stderr,
            }));
            stdout.extend_from_slice(&r.stdout);
            stderr.push_str(&r.stderr);
            last = r.code;
        }
        for a in &receipt.attachments {
            let bad = |e: String| DriverError::Failed(format!("回放附件 {}：{e}", a.path));
            let (bytes, payload) = attachment(a).map_err(|e| bad(e.to_string()))?;
            let digest = crate::util::sha256_hex(&bytes);
            let row = self
                .store
                .record_media(instance, epoch, &digest, Some(&bytes), payload)
                .map_err(|e| bad(e.to_string()))?;
            stdout.extend_from_slice(crate::render::render(&row).as_bytes());
        }
        stdout.extend_from_slice(substitute(&receipt.stdout, &ids).as_bytes());
        stderr.push_str(&substitute(&receipt.stderr, &ids));
        let exit = receipt.exit.unwrap_or(last);
        self.scripts.lock().unwrap().push(json!({
            "job": job,
            "script": String::from_utf8_lossy(script),
            "calls": calls,
            "exit": exit,
        }));
        let fail =
            |e: crate::store::StoreError| DriverError::Failed(format!("写入作业记录失败：{e}"));
        let mut block = 0;
        for (stream, data) in [("stdout", stdout), ("stderr", stderr.into_bytes())] {
            if data.is_empty() {
                continue;
            }
            block += 1;
            self.store
                .append_job_output(instance, job, block, stream, &data)
                .map_err(fail)?;
        }
        self.store
            .job_top_exit(instance, job, Some(exit), None, block, false)
            .map_err(fail)?;
        Ok(())
    }
}

/// 回执里的附件：和宿主收到上传时一样检查，得到内容和会话记录。
fn attachment(a: &ReceiptAttachment) -> anyhow::Result<(Vec<u8>, Value)> {
    if a.base64.len() > crate::media::MEDIA_MAX.div_ceil(3) * 4 {
        bail!("超过上限");
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(&a.base64)?;
    let meta = crate::media::Meta::of(&bytes)?;
    let accept = crate::media::Limits::default().accept(meta.kind);
    let mut payload = crate::media::validate(&meta, &bytes, &accept)?;
    payload["digest"] = json!(crate::util::sha256_hex(&bytes));
    payload["path"] = json!(a.path);
    Ok((bytes, payload))
}

// ---- 回放 ----

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir() -> anyhow::Result<TempDir> {
    let p = std::env::temp_dir().join(crate::util::random_id("agent-os-replay-"));
    std::fs::create_dir_all(&p)?;
    Ok(TempDir(p))
}

/// 回放一个用例，返回规范化后的轨迹。
pub async fn run_case(case: &Case) -> anyhow::Result<Value> {
    let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
    let tmp = temp_dir()?;
    let dir = tmp.0.clone();

    // 回放服务。
    let ids: Arc<Mutex<Vec<String>>> = Arc::default();
    let model = Arc::new(Model {
        ids: ids.clone(),
        queue: Mutex::new(case.responses.iter().cloned().collect()),
        ..Default::default()
    });
    let mut app = axum::Router::new();
    for (path, kind) in [
        ("/v1/chat/completions", ProviderKind::Openai),
        ("/v1/messages", ProviderKind::Anthropic),
        ("/v1/responses", ProviderKind::Responses),
    ] {
        let m = model.clone();
        app = app.route(path, post(move |req| answer(m.clone(), kind, req)));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let _server = AbortOnDrop(server);

    let key = dir.join("key");
    std::fs::write(&key, "synthetic-replay-key\n")?;
    let base_url = format!("http://{addr}/v1");
    let conns = std::iter::once((MAIN, &case.connection))
        .chain(case.connections.iter().map(|(n, c)| (n.as_str(), c)))
        .map(|(name, c)| c.config(name, &base_url, &key))
        .collect();

    // 数据库和实例。
    let store = Arc::new(Store::new(
        crate::db::open_sqlite(&dir.join("state.db"))?,
        &dir,
    ));
    let inst = store.create_instance(NewInstance {
        name: "replay".into(),
        description: String::new(),
        backend: "native".into(),
        model_connection: MAIN.into(),
        model: model_of(MAIN),
        prompt: case
            .prompt
            .clone()
            .unwrap_or_else(crate::prompt::default_prompt),
        auto_memory: true,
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
    })?;
    let ws = store.workspace_path(&inst.workspace_id);
    for (p, content) in &case.workspace {
        let path = ws.join(p);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, content)?;
    }

    let sup = Arc::new(ReplaySup {
        store: store.clone(),
        api: Api::new(store.clone()),
        receipts: Mutex::new(case.receipts.iter().cloned().collect()),
        ids: ids.clone(),
        scripts: Mutex::default(),
        busy: AtomicUsize::new(0),
        exhausted: AtomicBool::new(false),
    });
    let settings = Arc::new(Settings {
        models: RwLock::new(conns),
        foreground_timeout: Duration::from_secs(120),
        message_grace: Duration::from_secs(10),
    });

    let (epoch, _id) = store.begin_boot(&inst.id)?;
    store.finish_boot(&inst.id, epoch, json!({"reason": "first_start"}))?;
    let lp = AgentLoop {
        id: inst.id.clone(),
        epoch,
        store: store.clone(),
        sup: sup.clone(),
        client: Arc::new(Client::new()?),
        settings,
        native_rejected: Default::default(),
    };
    let _loop = AbortOnDrop(tokio::spawn(lp.run()));

    let mut states = Vec::new();
    let check = |label: &str| -> anyhow::Result<()> {
        // 回执用完时派发被取消，循环可能随后再次请求而又用完回答；先报告回执。
        if sup.exhausted.load(Ordering::SeqCst) {
            bail!("{label}：回放回执用完");
        }
        if model.exhausted.load(Ordering::SeqCst) {
            bail!("{label}：回放回答用完");
        }
        Ok(())
    };
    let idle_after = |label: String| {
        let store = store.clone();
        let model = model.clone();
        let sup = sup.clone();
        let id = inst.id.clone();
        async move {
            let started = Instant::now();
            let mut hits = 0;
            loop {
                if model.exhausted.load(Ordering::SeqCst) || sup.exhausted.load(Ordering::SeqCst) {
                    return Ok::<_, anyhow::Error>(());
                }
                if idle(&store, &id, epoch, &model, &sup)? {
                    hits += 1;
                    if hits >= 2 {
                        return Ok(());
                    }
                } else {
                    hits = 0;
                }
                if started.elapsed() > IDLE_TIMEOUT {
                    let st = store.loop_state(&id)?;
                    bail!("{label}：10 秒内没有空闲，状态 {}", st.state);
                }
                tokio::time::sleep(POLL).await;
            }
        }
    };

    idle_after("boot".into()).await?;
    check("boot")?;
    states.push(state_entry(&store, &inst.id, "boot")?);
    let mut n = 0;
    for e in &case.events {
        let (body, at, from) = match e {
            Event::Boot {} => continue,
            Event::Switch { connection } => {
                let cur = store.get_instance(&inst.id)?;
                let patch = InstancePatch {
                    model_connection: Some(connection.clone()),
                    model: Some(model_of(connection)),
                    ..Default::default()
                };
                store.update_instance(&inst.id, cur.config_rev, patch)?;
                states.push(state_entry(
                    &store,
                    &inst.id,
                    &format!("switch {connection}"),
                )?);
                continue;
            }
            Event::Message { body, at, from } => (body, at, from),
        };
        n += 1;
        let label = format!("m{n}");
        let inbound = store.insert_inbound_at(
            &inst.id,
            "console",
            from.as_deref().unwrap_or("admin"),
            &format!("replay-{n}"),
            body,
            Some(at.as_deref().unwrap_or(DEFAULT_AT)),
        )?;
        ids.lock().unwrap().push(inbound.message_id);
        idle_after(label.clone()).await?;
        check(&label)?;
        states.push(state_entry(&store, &inst.id, &label)?);
    }
    let left = model.queue.lock().unwrap().len();
    if left > 0 {
        bail!("回放结束时还剩 {left} 条回答");
    }
    let left = sup.receipts.lock().unwrap().len();
    if left > 0 {
        bail!("回放结束时还剩 {left} 条回执");
    }

    let timeline: Vec<Value> = store
        .window_rows(&inst.id, 0, i64::MAX)?
        .into_iter()
        .map(|r| json!({"seq": r.seq, "type": r.kind, "payload": r.payload}))
        .collect();
    let outbound = outbound_rows(&store, &inst.id)?;
    let requests = model.requests.lock().unwrap().clone();
    let scripts = sup.scripts.lock().unwrap().clone();
    let mut trace = json!({
        "case": case.name,
        "model_calls": requests.len(),
        "requests": requests,
        "scripts": scripts,
        "timeline": timeline,
        "states": states,
        "outbound": outbound,
    });
    normalize(&mut trace, &inst.id, &inst.workspace_id)?;
    Ok(trace)
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 循环是否空闲：等待中、没有进行中的请求和派发、没有前台脚本，并且循环不会
/// 立刻再发请求（与 `AgentLoop::run` 的判断相同）。
fn idle(
    store: &Store,
    id: &str,
    epoch: i64,
    model: &Model,
    sup: &ReplaySup,
) -> anyhow::Result<bool> {
    if model.inflight.load(Ordering::SeqCst) > 0 || sup.busy.load(Ordering::SeqCst) > 0 {
        return Ok(false);
    }
    let st = store.loop_state(id)?;
    if st.state != "waiting" {
        return Ok(false);
    }
    if store.foreground_script(id, epoch)?.is_some() {
        return Ok(false);
    }
    let has_wake = store.has_wake_after(id, st.delivered_seq)?;
    let cont = match store.latest_observation_after(id, st.delivered_seq)? {
        Some((wait, exit, background)) => background || !(wait && exit == Some(0)),
        None => false,
    };
    Ok(!has_wake && (!cont || st.rounds >= ROUND_LIMIT))
}

fn state_entry(store: &Store, id: &str, after: &str) -> anyhow::Result<Value> {
    let st = store.loop_state(id)?;
    Ok(json!({
        "after": after,
        "state": st.state,
        "delivered_seq": st.delivered_seq,
        "rounds": st.rounds,
    }))
}

fn outbound_rows(store: &Store, id: &str) -> anyhow::Result<Vec<Value>> {
    let conn = store.conn();
    let rows = conn
        .prepare(
            "SELECT id, kind, reply_to, route, body, status FROM outbox
             WHERE instance_id=?1 ORDER BY id",
        )?
        .query_map(params![id], |r| {
            let n: i64 = r.get(0)?;
            let reply_to: Option<i64> = r.get(2)?;
            Ok(json!({
                "id": format!("r{n}"),
                "kind": r.get::<String>(1)?,
                "reply_to": reply_to.map(|s| format!("m{s}")),
                "route": r.get::<String>(3)?,
                "body": r.get::<String>(4)?,
                "status": r.get::<String>(5)?,
            }))
        })?
        .collect::<crate::db::Result<Vec<_>>>()?;
    Ok(rows)
}

/// 去掉易变字段（记录时间、耗时），替换随机 ID，系统提示词换成摘要。
fn normalize(trace: &mut Value, instance: &str, workspace: &str) -> anyhow::Result<()> {
    strip(trace);
    for req in trace["requests"].as_array_mut().into_iter().flatten() {
        redact_media(req)?;
    }
    let mut scripts = Vec::new();
    for item in trace["timeline"].as_array().into_iter().flatten() {
        if let Some(s) = item["payload"]["script_id"].as_str()
            && !scripts.iter().any(|x| x == s)
        {
            scripts.push(s.to_string());
        }
    }
    let mut text = serde_json::to_string(trace)?;
    text = text.replace(instance, "<instance>");
    text = text.replace(workspace, "<workspace>");
    for (i, s) in scripts.iter().enumerate() {
        text = text.replace(s.as_str(), &format!("<s{}>", i + 1));
    }
    *trace = serde_json::from_str(&text)?;
    for req in trace["requests"].as_array_mut().into_iter().flatten() {
        digest_system(req);
    }
    Ok(())
}

// Compare the actual provider payload's order, role, media type, and digest, without
// exposing the attachment bytes in a replay result or its first-difference report.
fn redact_media(v: &mut Value) -> anyhow::Result<()> {
    if let Some(o) = v.as_object_mut() {
        let kind = o.get("type").and_then(Value::as_str);
        let field = match kind {
            Some("image_url") => o.get_mut("image_url").and_then(|x| x.get_mut("url")),
            Some("input_image") => o.get_mut("image_url"),
            Some("image" | "document") => o.get_mut("source").and_then(|x| x.get_mut("data")),
            // Chat Completions 的音频在下一层，Responses 的是 `data:` 地址。
            Some("input_audio") if o.contains_key("audio_url") => o.get_mut("audio_url"),
            Some("input_audio") => o.get_mut("input_audio").and_then(|x| x.get_mut("data")),
            Some("file") => o.get_mut("file").and_then(|x| x.get_mut("file_data")),
            Some("input_file") => o.get_mut("file_data"),
            _ => None,
        };
        if let Some(Value::String(s)) = field {
            let (prefix, encoded) = s.split_once(";base64,").unwrap_or(("", s.as_str()));
            let bytes = base64::engine::general_purpose::STANDARD.decode(encoded)?;
            let digest = crate::util::sha256_hex(&bytes);
            *s = if prefix.is_empty() {
                format!("sha256:{digest}")
            } else {
                format!("{prefix};sha256,{digest}")
            };
        }
        for x in o.values_mut() {
            redact_media(x)?;
        }
    } else if let Some(a) = v.as_array_mut() {
        for x in a {
            redact_media(x)?;
        }
    }
    Ok(())
}

const VOLATILE: &[&str] = &["at", "started_at", "ended_at", "duration_ms", "elapsed_ms"];

fn strip(v: &mut Value) {
    match v {
        Value::Object(o) => {
            for k in VOLATILE {
                o.remove(*k);
            }
            o.values_mut().for_each(strip);
        }
        Value::Array(a) => a.iter_mut().for_each(strip),
        _ => {}
    }
}

fn sha(s: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(s.as_bytes())))
}

fn digest_system(req: &mut Value) {
    let Some(o) = req.as_object_mut() else {
        return;
    };
    if let Some(Value::String(s)) = o.get_mut("instructions") {
        *s = sha(s);
    }
    match o.get_mut("system") {
        Some(Value::String(s)) => *s = sha(s),
        Some(Value::Array(blocks)) => {
            for b in blocks {
                if let Some(Value::String(t)) = b.get_mut("text") {
                    *t = sha(t);
                }
            }
        }
        _ => {}
    }
    if let Some(msgs) = o.get_mut("messages").and_then(Value::as_array_mut) {
        for m in msgs.iter_mut().filter(|m| m["role"] == "system") {
            if let Some(t) = m["content"].as_str() {
                m["content"] = json!(sha(t));
            }
        }
    }
}

/// 两份轨迹第一个不同之处的路径和两边的值；相同时返回 `None`。
pub fn diff(a: &Value, b: &Value) -> Option<String> {
    fn walk(a: &Value, b: &Value, path: &str) -> Option<String> {
        match (a, b) {
            (Value::Object(x), Value::Object(y)) => {
                let keys: std::collections::BTreeSet<&String> = x.keys().chain(y.keys()).collect();
                for k in keys {
                    let p = format!("{path}.{k}");
                    match (x.get(k), y.get(k)) {
                        (Some(u), Some(v)) => {
                            if let Some(d) = walk(u, v, &p) {
                                return Some(d);
                            }
                        }
                        (u, v) => return Some(format!("{p}: {} ≠ {}", show(u), show(v))),
                    }
                }
                None
            }
            (Value::Array(x), Value::Array(y)) => {
                for (i, (u, v)) in x.iter().zip(y).enumerate() {
                    if let Some(d) = walk(u, v, &format!("{path}[{i}]")) {
                        return Some(d);
                    }
                }
                (x.len() != y.len()).then(|| format!("{path}: 长度 {} ≠ {}", x.len(), y.len()))
            }
            _ if a == b => None,
            _ => Some(format!("{path}: {a} ≠ {b}")),
        }
    }
    fn show(v: Option<&Value>) -> String {
        v.map_or("（无）".into(), Value::to_string)
    }
    walk(a, b, "$")
}

/// `agent-os replay`：回放用例，输出轨迹或与期望比较。
pub fn run_cli(case: &Path, expect: Option<&Path>, write: Option<&Path>) -> anyhow::Result<()> {
    let c = load_case(case)?;
    let rt = tokio::runtime::Runtime::new()?;
    let trace = rt.block_on(run_case(&c))?;
    let text = format!("{}\n", serde_json::to_string_pretty(&trace)?);
    match write {
        Some(p) => std::fs::write(p, &text).with_context(|| format!("写入 {}", p.display()))?,
        None if expect.is_none() => print!("{text}"),
        None => {}
    }
    if let Some(p) = expect {
        let want: Value = serde_json::from_str(
            &std::fs::read_to_string(p).with_context(|| format!("读取 {}", p.display()))?,
        )?;
        if let Some(d) = diff(&want, &trace) {
            bail!("轨迹与 {} 不同（期望 ≠ 实际）：{d}", p.display());
        }
        eprintln!("轨迹与 {} 相同", p.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutes_message_ids() {
        let ids = vec!["m3".to_string(), "m7".to_string()];
        assert_eq!(substitute("{m1} {m2} {m3}", &ids), "m3 m7 {m3}");
    }

    #[test]
    fn diff_reports_first_path() {
        let a = json!({"x": [1, {"y": "a"}], "z": 1});
        let b = json!({"x": [1, {"y": "b"}], "z": 2});
        assert_eq!(diff(&a, &b).unwrap(), "$.x[1].y: \"a\" ≠ \"b\"");
        assert!(diff(&a, &a).is_none());
        assert!(diff(&json!([1]), &json!([1, 2])).unwrap().contains("长度"));
    }
}

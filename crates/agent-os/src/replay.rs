//! 确定性回放（04、A20），见 `docs/implementation/replay.md`：用合成的用例固定
//! 输入、工作区、模型回答、来信时刻和作业回执，运行真实的原生模型循环，输出可
//! 比较的轨迹。数据库是临时目录里的 SQLite，模型是本机回环地址上的回放服务，
//! 驱动是按回执写入作业结果的回放驱动。

use std::collections::{BTreeMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use async_trait::async_trait;
use axum::Json;
use axum::http::StatusCode;
use axum::routing::post;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::{ModelConnection, ProviderKind};
use crate::db::params;
use crate::runtime::Settings;
use crate::runtime::agent_loop::AgentLoop;
use crate::runtime::host_api::Api;
use crate::runtime::provider::Client;
use crate::runtime::schedule;
use crate::runtime::store_ext::ROUND_LIMIT;
use crate::store::{Inbound, InstancePatch, Network, NewInstance, RuntimeSettings, Store};
use crate::supervisor::{BootInfo, DriverError, HostApi, StartRequest, Stats, Supervisor};
use crate::util::{fmt_time, parse_time};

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
    /// 另外的实例，按名字在事件的 `to` 里引用（08）。
    #[serde(default)]
    pub instances: BTreeMap<String, CaseInstance>,
    #[serde(default)]
    pub events: Vec<Event>,
    #[serde(default)]
    pub responses: Vec<Response>,
    #[serde(default)]
    pub receipts: Vec<Receipt>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseInstance {
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub workspace: BTreeMap<String, String>,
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
    /// 上下文窗口，写小后触发压缩。
    #[serde(default)]
    pub context_tokens: Option<u64>,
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
            context_tokens: self.context_tokens.unwrap_or(128_000),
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
        /// 收信的实例，不写时是用例本身的实例。
        #[serde(default)]
        to: Option<String>,
    },
    /// 把实例换到 `connections` 里的连接，`replay` 是换回 `connection`（26）。
    Switch {
        connection: String,
        #[serde(default)]
        to: Option<String>,
    },
    /// 虚拟时间走到这一刻，检查一次到期的提醒；`repeat` 是用同一批计划再投递几次（08）。
    Clock {
        at: String,
        #[serde(default)]
        repeat: u32,
    },
    /// Main 的服务重启：循环和宿主接口重建，实例仍在运行。
    Restart {},
    Stop {
        #[serde(default)]
        to: Option<String>,
    },
    /// 以新一代启动停止的实例。
    Start {
        #[serde(default)]
        to: Option<String>,
    },
}

impl Event {
    fn to(&self) -> Option<&str> {
        match self {
            Event::Message { to, .. }
            | Event::Switch { to, .. }
            | Event::Stop { to }
            | Event::Start { to } => to.as_deref(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Response {
    /// 按连接类型包装成普通文本回答。工具模式下不会把这段正文作为脚本派发。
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
        if let Event::Switch { connection: c, .. } = e
            && c != MAIN
            && !case.connections.contains_key(c)
        {
            bail!("connections 里没有连接 {c}");
        }
        if let Some(to) = e.to()
            && !case.instances.contains_key(to)
        {
            bail!("instances 里没有实例 {to}");
        }
    }
    if case.connections.contains_key(MAIN) || case.instances.contains_key(MAIN) {
        bail!("名字 {MAIN} 留给用例本身的连接和实例");
    }
    let others = case.instances.values().flat_map(|i| i.workspace.keys());
    for p in case.workspace.keys().chain(others) {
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

/// 把 `{m1}`、`{m2}`……换成对应来信的消息 ID，`{t1}`……换成提醒的 ID。
fn substitute(s: &str, kind: char, ids: &[String]) -> String {
    let mut out = s.to_string();
    for (i, id) in ids.iter().enumerate() {
        out = out.replace(&format!("{{{kind}{}}}", i + 1), id);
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

// ---- 一个虚构实例 ----

/// 一个实例的回答、回执和已经发生的事。
struct Actor {
    /// 用例里的名字，用例本身的实例是 [`MAIN`]。
    name: String,
    instance: String,
    workspace: String,
    epoch: AtomicI64,
    running: AtomicBool,
    queue: Mutex<VecDeque<Response>>,
    requests: Mutex<Vec<Value>>,
    inflight: AtomicUsize,
    /// 回答或回执用完了。
    no_response: AtomicBool,
    no_receipt: AtomicBool,
    receipts: Mutex<VecDeque<Receipt>>,
    scripts: Mutex<Vec<Value>>,
    busy: AtomicUsize,
    /// 全部实例共用的来信 ID，和本实例设置过的提醒 ID。
    messages: Arc<Mutex<Vec<String>>>,
    schedules: Mutex<Vec<String>>,
    states: Mutex<Vec<Value>>,
}

impl Actor {
    /// 本实例使用的连接名。
    fn connection(&self, name: &str) -> String {
        connection_of(&self.name, name)
    }

    fn fill(&self, s: &str) -> String {
        let s = substitute(s, 'm', &self.messages.lock().unwrap());
        substitute(&s, 't', &self.schedules.lock().unwrap())
    }

    /// 回执用完时派发被取消，循环可能随后再次请求而又用完回答；先报告回执。
    fn check(&self, label: &str) -> anyhow::Result<()> {
        if self.no_receipt.load(Ordering::SeqCst) {
            bail!("{label}：回放回执用完");
        }
        if self.no_response.load(Ordering::SeqCst) {
            bail!("{label}：回放回答用完");
        }
        Ok(())
    }

    fn exhausted(&self) -> bool {
        self.no_receipt.load(Ordering::SeqCst) || self.no_response.load(Ordering::SeqCst)
    }

    fn state(&self, store: &Store, after: &str) -> anyhow::Result<()> {
        let st = store.loop_state(&self.instance)?;
        self.states.lock().unwrap().push(json!({
            "after": after,
            "state": st.state,
            "delivered_seq": st.delivered_seq,
            "rounds": st.rounds,
        }));
        Ok(())
    }
}

/// 每个实例有自己的一套连接，请求因此能对上实例；用例本身的实例不加前缀。
fn connection_of(instance: &str, connection: &str) -> String {
    if instance == MAIN {
        connection.to_string()
    } else {
        format!("{instance}/{connection}")
    }
}

// ---- 回放服务 ----

async fn answer(
    m: Arc<Actor>,
    kind: ProviderKind,
    Json(req): Json<Value>,
) -> (StatusCode, Json<Value>) {
    m.inflight.fetch_add(1, Ordering::SeqCst);
    let tool = req["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty());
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
            let v = serde_json::from_str(&m.fill(&v.to_string())).unwrap_or(v);
            (StatusCode::OK, Json(v))
        }
        None => {
            m.no_response.store(true, Ordering::SeqCst);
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
    /// Main 重启时换新的。
    api: Mutex<Arc<Api>>,
    actors: Vec<Arc<Actor>>,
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
        let a = self.actors.iter().find(|a| a.instance == instance);
        let a = a.ok_or_else(|| DriverError::Failed("没有这个实例".into()))?;
        a.busy.fetch_add(1, Ordering::SeqCst);
        let r = self.run(a, epoch, job, script).await;
        a.busy.fetch_sub(1, Ordering::SeqCst);
        r
    }
}

impl ReplaySup {
    async fn run(
        &self,
        a: &Actor,
        epoch: i64,
        job: &str,
        script: &[u8],
    ) -> Result<(), DriverError> {
        let instance = a.instance.as_str();
        let receipt = a.receipts.lock().unwrap().pop_front();
        let Some(receipt) = receipt else {
            a.no_receipt.store(true, Ordering::SeqCst);
            a.scripts.lock().unwrap().push(json!({
                "job": job,
                "script": String::from_utf8_lossy(script),
                "receipt": null,
            }));
            return Err(DriverError::Failed("回放回执用完".into()));
        };
        let api = self.api.lock().unwrap().clone();
        let mut stdout = Vec::new();
        let mut stderr = String::new();
        let mut last = 0;
        let mut calls = Vec::new();
        for c in &receipt.calls {
            let args: Vec<String> = c.args.iter().map(|x| a.fill(x)).collect();
            let stdin = a.fill(&c.stdin);
            let r = api
                .call(
                    instance,
                    epoch,
                    Some(job.to_string()),
                    args.clone(),
                    stdin.clone().into_bytes(),
                )
                .await;
            if r.code == 0 && args.starts_with(&["schedule".into(), "add".into()]) {
                let out = String::from_utf8_lossy(&r.stdout);
                let id = out.split_whitespace().next().unwrap_or("").to_string();
                a.schedules.lock().unwrap().push(id);
            }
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
        for x in &receipt.attachments {
            let bad = |e: String| DriverError::Failed(format!("回放附件 {}：{e}", x.path));
            let (bytes, payload) = attachment(x).map_err(|e| bad(e.to_string()))?;
            let digest = crate::util::sha256_hex(&bytes);
            let row = self
                .store
                .record_media(instance, epoch, &digest, Some(&bytes), payload)
                .map_err(|e| bad(e.to_string()))?;
            stdout.extend_from_slice(crate::render::render(&row).as_bytes());
        }
        stdout.extend_from_slice(a.fill(&receipt.stdout).as_bytes());
        stderr.push_str(&a.fill(&receipt.stderr));
        let exit = receipt.exit.unwrap_or(last);
        a.scripts.lock().unwrap().push(json!({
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

/// 建一个实例和它的工作区。
fn create(
    store: &Store,
    name: &str,
    case: &CaseInstance,
    messages: &Arc<Mutex<Vec<String>>>,
) -> anyhow::Result<Arc<Actor>> {
    let connection = connection_of(name, MAIN);
    let inst = store.create_instance(NewInstance {
        name: name.into(),
        description: String::new(),
        backend: "native".into(),
        model: model_of(&connection),
        model_connection: connection,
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
    Ok(Arc::new(Actor {
        name: name.into(),
        instance: inst.id,
        workspace: inst.workspace_id,
        epoch: AtomicI64::new(0),
        running: AtomicBool::new(false),
        queue: Mutex::new(case.responses.iter().cloned().collect()),
        requests: Mutex::default(),
        inflight: AtomicUsize::new(0),
        no_response: AtomicBool::new(false),
        no_receipt: AtomicBool::new(false),
        receipts: Mutex::new(case.receipts.iter().cloned().collect()),
        scripts: Mutex::default(),
        busy: AtomicUsize::new(0),
        messages: messages.clone(),
        schedules: Mutex::default(),
        states: Mutex::default(),
    }))
}

/// 正在回放的宿主。
struct Host {
    store: Arc<Store>,
    sup: Arc<ReplaySup>,
    settings: Arc<Settings>,
    client: Arc<Client>,
    /// 每个实例的循环，与 `sup.actors` 顺序相同。
    loops: Vec<Option<AbortOnDrop>>,
    now: DateTime<Utc>,
}

impl Host {
    fn index(&self, to: Option<&str>) -> usize {
        let name = to.unwrap_or(MAIN);
        let at = self.sup.actors.iter().position(|a| a.name == name);
        at.expect("load_case 核对过名字")
    }

    /// 以新一代启动。
    fn boot(&mut self, i: usize, reason: &str) -> anyhow::Result<()> {
        let a = &self.sup.actors[i];
        let (epoch, _id) = self.store.begin_boot(&a.instance)?;
        self.store
            .finish_boot(&a.instance, epoch, json!({"reason": reason}))?;
        a.epoch.store(epoch, Ordering::SeqCst);
        a.running.store(true, Ordering::SeqCst);
        self.spawn(i);
        Ok(())
    }

    fn spawn(&mut self, i: usize) {
        let a = &self.sup.actors[i];
        let lp = AgentLoop {
            id: a.instance.clone(),
            epoch: a.epoch.load(Ordering::SeqCst),
            store: self.store.clone(),
            sup: self.sup.clone(),
            client: self.client.clone(),
            settings: self.settings.clone(),
            native_rejected: Default::default(),
        };
        self.loops[i] = Some(AbortOnDrop(tokio::spawn(lp.run())));
    }

    /// 虚拟时间走到 `at`。
    fn set_clock(&mut self, at: &str) -> anyhow::Result<()> {
        let at = parse_time(at).with_context(|| format!("时刻无效：{at}"))?;
        if at < self.now {
            bail!("虚拟时间只能前进：{}", fmt_time(at));
        }
        self.now = at;
        self.sup.api.lock().unwrap().set_clock(at);
        Ok(())
    }

    async fn settle(&self, label: &str) -> anyhow::Result<()> {
        let started = Instant::now();
        let mut hits = 0;
        while hits < 2 {
            if self.sup.actors.iter().any(|a| a.exhausted()) {
                break;
            }
            let mut all = true;
            for a in &self.sup.actors {
                all &= idle(&self.store, a)?;
            }
            hits = if all { hits + 1 } else { 0 };
            if started.elapsed() > IDLE_TIMEOUT {
                let states: Vec<String> = self
                    .sup
                    .actors
                    .iter()
                    .map(|a| Ok(self.store.loop_state(&a.instance)?.state))
                    .collect::<anyhow::Result<_>>()?;
                bail!("{label}：10 秒内没有空闲，状态 {}", states.join("、"));
            }
            tokio::time::sleep(POLL).await;
        }
        for a in &self.sup.actors {
            a.check(label)?;
            a.state(&self.store, label)?;
        }
        Ok(())
    }

    /// 执行一个事件，返回它在轨迹里的名字。
    fn apply(&mut self, e: &Event) -> anyhow::Result<String> {
        let i = self.index(e.to());
        let a = self.sup.actors[i].clone();
        let named = |what: &str| match e.to() {
            Some(to) => format!("{what} {to}"),
            None => what.to_string(),
        };
        Ok(match e {
            Event::Boot {} => bail!("boot 只能是第一个事件"),
            Event::Switch { connection, .. } => {
                let cur = self.store.get_instance(&a.instance)?;
                let connection = a.connection(connection);
                let patch = InstancePatch {
                    model: Some(model_of(&connection)),
                    model_connection: Some(connection.clone()),
                    ..Default::default()
                };
                self.store
                    .update_instance(&a.instance, cur.config_rev, patch)?;
                format!("switch {connection}")
            }
            Event::Message { body, at, from, .. } => {
                if let Some(at) = at {
                    self.set_clock(at)?;
                }
                let n = a.messages.lock().unwrap().len() + 1;
                let inbound = self.store.insert_inbound_at(
                    &a.instance,
                    "console",
                    from.as_deref().unwrap_or("admin"),
                    &format!("replay-{n}"),
                    body,
                    Some(&fmt_time(self.now)),
                )?;
                a.messages.lock().unwrap().push(inbound.message_id);
                format!("m{n}")
            }
            Event::Clock { at, repeat } => {
                self.set_clock(at)?;
                let rows = self.store.list_schedules(None)?;
                for _ in 0..=*repeat {
                    schedule::fire(&self.store, rows.clone(), self.now);
                }
                format!("clock {at}")
            }
            Event::Restart {} => {
                let api = Api::new(self.store.clone());
                api.set_clock(self.now);
                *self.sup.api.lock().unwrap() = api;
                for i in 0..self.loops.len() {
                    if self.loops[i].take().is_some() {
                        self.spawn(i);
                    }
                }
                "restart".into()
            }
            Event::Stop { .. } => {
                self.loops[i] = None;
                a.running.store(false, Ordering::SeqCst);
                self.store.set_enabled(&a.instance, false)?;
                self.store.set_state(&a.instance, "stopped", None)?;
                named("stop")
            }
            Event::Start { .. } => {
                if a.running.load(Ordering::SeqCst) {
                    bail!("实例 {} 已在运行", a.name);
                }
                self.store.set_enabled(&a.instance, true)?;
                self.boot(i, "start")?;
                named("start")
            }
        })
    }
}

/// 回放一个用例，返回规范化后的轨迹。
pub async fn run_case(case: &Case) -> anyhow::Result<Value> {
    let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
    let tmp = temp_dir()?;
    let dir = tmp.0.clone();

    // 数据库和实例。
    let store = Arc::new(Store::new(
        crate::db::open_sqlite(&dir.join("state.db"))?,
        &dir,
    ));
    let main = CaseInstance {
        prompt: case.prompt.clone(),
        workspace: case.workspace.clone(),
        responses: case.responses.clone(),
        receipts: case.receipts.clone(),
    };
    let messages = Arc::default();
    let actors = std::iter::once((MAIN, &main))
        .chain(case.instances.iter().map(|(n, i)| (n.as_str(), i)))
        .map(|(name, i)| create(&store, name, i, &messages))
        .collect::<anyhow::Result<Vec<_>>>()?;

    // 回放服务：每个实例一个地址。
    let key = dir.join("key");
    std::fs::write(&key, "synthetic-replay-key\n")?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mut app = axum::Router::new();
    let mut conns = Vec::new();
    for (i, a) in actors.iter().enumerate() {
        for (path, kind) in [
            ("chat/completions", ProviderKind::Openai),
            ("messages", ProviderKind::Anthropic),
            ("responses", ProviderKind::Responses),
        ] {
            let m = a.clone();
            let path = format!("/{i}/v1/{path}");
            app = app.route(&path, post(move |req| answer(m.clone(), kind, req)));
        }
        let base_url = format!("http://{addr}/{i}/v1");
        let all = std::iter::once((MAIN, &case.connection))
            .chain(case.connections.iter().map(|(n, c)| (n.as_str(), c)));
        conns.extend(all.map(|(name, c)| c.config(&a.connection(name), &base_url, &key)));
    }
    // 合成附件转为 Base64 后可能超过 Axum 默认的 2 MiB。与生产请求的媒体预算一致。
    let app = app.layer(axum::extract::DefaultBodyLimit::max(
        crate::media::REQUEST_MAX,
    ));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let _server = AbortOnDrop(server);

    // 第一个带时刻的事件是来信时从那一刻开始，是 `clock` 时要留出设置提醒的时间。
    let first = case.events.iter().find_map(|e| match e {
        Event::Message { at, .. } => at.as_deref(),
        Event::Clock { .. } => Some(DEFAULT_AT),
        _ => None,
    });
    let start = first.unwrap_or(DEFAULT_AT);
    let mut host = Host {
        store: store.clone(),
        loops: actors.iter().map(|_| None).collect(),
        sup: Arc::new(ReplaySup {
            store: store.clone(),
            api: Mutex::new(Api::new(store.clone())),
            actors: actors.clone(),
        }),
        settings: Arc::new(Settings {
            models: RwLock::new(conns),
            foreground_timeout: Duration::from_secs(120),
            message_grace: Duration::from_secs(10),
            peer_limit: 60,
        }),
        client: Arc::new(Client::new()?),
        now: DateTime::<Utc>::MIN_UTC,
    };
    host.set_clock(start)?;
    for i in 0..actors.len() {
        host.boot(i, "first_start")?;
    }
    host.settle("boot").await?;
    let events = case.events.iter();
    for e in events.filter(|e| !matches!(e, Event::Boot {})) {
        let label = host.apply(e)?;
        host.settle(&label).await?;
    }
    for a in &actors {
        let left = a.queue.lock().unwrap().len();
        if left > 0 {
            bail!("回放结束时还剩 {left} 条回答");
        }
        let left = a.receipts.lock().unwrap().len();
        if left > 0 {
            bail!("回放结束时还剩 {left} 条回执");
        }
    }

    let mut trace = trace_of(&store, &actors[0])?;
    trace["case"] = json!(case.name);
    if actors.len() > 1 {
        let others = actors[1..].iter();
        trace["instances"] = others
            .map(|a| Ok((a.name.clone(), trace_of(&store, a)?)))
            .collect::<anyhow::Result<serde_json::Map<_, _>>>()?
            .into();
    }
    // SDK 可能启用 serde_json 的 preserve_order。轨迹仍按键排序，数组保持请求原序。
    trace.sort_all_objects();
    Ok(trace)
}

/// 一个实例的轨迹，易变的值已经替换。
fn trace_of(store: &Store, a: &Actor) -> anyhow::Result<Value> {
    let timeline: Vec<Value> = store
        .window_rows(&a.instance, 0, i64::MAX)?
        .into_iter()
        .map(|r| json!({"seq": r.seq, "type": r.kind, "payload": r.payload}))
        .collect();
    let outbound = outbound_rows(store, &a.instance)?;
    let requests = a.requests.lock().unwrap().clone();
    let mut trace = json!({
        "model_calls": requests.len(),
        "requests": requests,
        "scripts": *a.scripts.lock().unwrap(),
        "timeline": timeline,
        "states": *a.states.lock().unwrap(),
        "outbound": outbound,
    });
    let set = a.schedules.lock().unwrap().clone();
    if !set.is_empty() {
        let rows = store.list_schedules(Some(&a.instance))?;
        trace["schedules"] = rows
            .into_iter()
            .map(|s| {
                json!({"id": s.id, "kind": s.kind, "spec": s.spec, "tz": s.tz,
                    "message": s.message, "next_at": s.next_at})
            })
            .collect();
    }
    normalize(&mut trace, a)?;
    let seqs: Vec<i64> = store
        .window_rows(&a.instance, 0, i64::MAX)?
        .iter()
        .map(|r| r.seq)
        .collect();
    for part in ["timeline", "states"] {
        renumber(&mut trace[part], &seqs);
    }
    // 全部实例共用的出站序列和随机的提醒 ID，按实例内的顺序编号。
    let ids = outbound.iter().filter_map(|o| o["id"].as_str()).enumerate();
    let mut map: Vec<(String, String)> = ids
        .map(|(i, id)| (id.to_string(), format!("r{}", i + 1)))
        .collect();
    let slots = seqs.iter().enumerate();
    map.extend(slots.map(|(i, n)| (format!("a{n}"), format!("a{}", i + 1))));
    let ids = set.into_iter().enumerate();
    map.extend(ids.map(|(i, id)| (id, format!("<t{}>", i + 1))));
    Ok(serde_json::from_str(&rename(&trace.to_string(), &map))?)
}

/// 会话记录的序号由全部实例共用，换成它在本实例里的位置。只有一个实例时两者相同。
fn renumber(v: &mut Value, seqs: &[i64]) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                if matches!(k.as_str(), "seq" | "upto" | "delivered_seq") {
                    if let Some(n) = x.as_i64() {
                        *x = json!(seqs.partition_point(|s| *s <= n));
                    }
                } else {
                    renumber(x, seqs);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| renumber(x, seqs)),
        _ => {}
    }
}

/// 把整个单词等于某个旧名字的换成新名字。
fn rename(text: &str, map: &[(String, String)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        let new = map.iter().find(|(old, _)| old == word);
        out.push_str(new.map_or(word.as_str(), |(_, n)| n));
        word.clear();
    };
    let mut escaped = false;
    for c in text.chars() {
        // `\n` 里的 n 不是后面单词的一部分。
        if escaped || !c.is_ascii_alphanumeric() {
            flush(&mut word, &mut out);
            out.push(c);
            escaped = !escaped && c == '\\';
        } else {
            word.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 循环是否空闲：等待中、没有进行中的请求和派发、没有前台脚本，并且循环不会
/// 立刻再发请求（与 `AgentLoop::run` 的判断相同）。停止的实例没有循环。
fn idle(store: &Store, a: &Actor) -> anyhow::Result<bool> {
    if !a.running.load(Ordering::SeqCst) {
        return Ok(true);
    }
    if a.inflight.load(Ordering::SeqCst) > 0 || a.busy.load(Ordering::SeqCst) > 0 {
        return Ok(false);
    }
    let (id, epoch) = (a.instance.as_str(), a.epoch.load(Ordering::SeqCst));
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
fn normalize(trace: &mut Value, a: &Actor) -> anyhow::Result<()> {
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
    text = text.replace(&a.instance, "<instance>");
    text = text.replace(&a.workspace, "<workspace>");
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
        assert_eq!(
            substitute("{m1} {m2} {m3} {t1}", 'm', &ids),
            "m3 m7 {m3} {t1}"
        );
        let map = [
            ("r5".to_string(), "r1".to_string()),
            ("r1".into(), "r2".into()),
        ];
        assert_eq!(
            rename("delivered r5\\n r1,r15 xr1", &map),
            "delivered r1\\n r2,r15 xr1"
        );
    }

    #[tokio::test]
    async fn media_request_can_exceed_the_default_json_body_limit() {
        let mut bytes = b"%PDF-1.7\n".to_vec();
        bytes.resize(1600 * 1024, b'x');
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        assert!(encoded.len() > 2 * 1024 * 1024);
        let case: Case = serde_json::from_value(json!({
            "name": "large-pdf",
            "connection": {"kind": "openai", "media": ["pdf"]},
            "responses": [{"script": "agent attach example.pdf"}, {"script": "agent wait"}],
            "receipts": [
                {"attachments": [{"path": "example.pdf", "base64": encoded}]},
                {"calls": [{"args": ["wait"]}]}
            ]
        }))
        .unwrap();
        let trace = run_case(&case).await.unwrap();
        assert_eq!(trace["model_calls"], 2);
        let request = trace["requests"][1].to_string();
        assert!(request.contains(&format!(
            "data:application/pdf;sha256,{}",
            crate::util::sha256_hex(&bytes)
        )));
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

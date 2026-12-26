//! 只供测试：进程内的模拟 app-server。实现本后端用到的方法，回合的结果由测试安排。
//! 只用合成数据，不连接任何外部服务。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use super::account::{AppServerIo, Spawner};
use crate::runtime::store_backend::CodexAccount;

/// 一个回合的安排。
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// 一条 `final_answer`。
    Answer(String),
    /// 多条 `final_answer`。
    Answers(Vec<String>),
    /// 只有 `commentary`，没有最终回答。
    Commentary(String),
    /// 回合失败。
    Fail(String),
    /// 回合保持进行中，等测试调用 [`FakeCodex::finish`]。
    Hold,
}

#[derive(Debug, Clone)]
struct Turn {
    id: String,
    status: String,
    items: Vec<Value>,
    error: Option<String>,
}

impl Turn {
    fn json(&self, with_items: bool) -> Value {
        json!({
            "id": self.id,
            "status": self.status,
            "items": if with_items { json!(self.items) } else { json!([]) },
            "error": self.error.as_ref().map(|m| json!({"message": m})),
        })
    }
}

#[derive(Debug, Clone)]
struct Thread {
    id: String,
    cwd: String,
    instructions: String,
    environments: Value,
    loaded: bool,
    subscribed: bool,
    memory_mode: Option<String>,
    archived: bool,
    turns: Vec<Turn>,
}

impl Thread {
    fn active(&self) -> Option<usize> {
        self.turns.iter().position(|t| t.status == "inProgress")
    }

    fn json(&self, with_turns: bool) -> Value {
        let status = if !self.loaded {
            "notLoaded"
        } else if self.active().is_some() {
            "active"
        } else {
            "idle"
        };
        json!({
            "id": self.id,
            "cwd": self.cwd,
            "environments": self.environments,
            "status": {"type": status},
            "turns": if with_turns {
                json!(self.turns.iter().map(|t| t.json(true)).collect::<Vec<_>>())
            } else {
                json!([])
            },
        })
    }
}

struct State {
    version: String,
    identity: Option<Value>,
    pending_login: Option<String>,
    bad_config: bool,
    fail_spawn: Option<String>,
    hold_spawn: bool,
    crash_on: Option<String>,
    envs: HashMap<String, (String, String, String)>,
    threads: HashMap<String, Thread>,
    next: u64,
    replies: VecDeque<Reply>,
    default_reply: Reply,
    calls: Vec<(String, Value)>,
    spawns: usize,
    out: Option<mpsc::UnboundedSender<String>>,
    /// 当前连接的读写任务，模拟进程退出时结束它们以断开连接。
    tasks: Vec<tokio::task::AbortHandle>,
    /// `turn/interrupt` 只改回合状态、不发 `turn/completed`（模拟中断后通知送达前进程退出）。
    mute_interrupt: bool,
    hold_steer_ack: bool,
    steer_ack: Option<Value>,
}

/// 模拟 app-server 的共享状态：每次“启动进程”得到一条新连接，状态在重启之间保留
/// （线程变为未载入、环境需要重新注册），与真实 app-server 的持久化行为一致。
pub struct FakeCodex {
    state: Mutex<State>,
}

impl FakeCodex {
    pub fn new(version: &str) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                version: version.to_string(),
                identity: None,
                pending_login: None,
                bad_config: false,
                fail_spawn: None,
                hold_spawn: false,
                crash_on: None,
                envs: HashMap::new(),
                threads: HashMap::new(),
                next: 0,
                replies: VecDeque::new(),
                default_reply: Reply::Answer("好的".into()),
                calls: Vec::new(),
                spawns: 0,
                out: None,
                tasks: Vec::new(),
                mute_interrupt: false,
                hold_steer_ack: false,
                steer_ack: None,
            }),
        })
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn spawner(self: &Arc<Self>) -> Arc<dyn Spawner> {
        Arc::new(FakeSpawner(self.clone()))
    }

    /// 已登录的身份（ChatGPT）。
    pub fn log_in(&self, email: &str) {
        self.st().identity = Some(json!({
            "type": "chatgpt", "email": email, "planType": "plus", "workspaceName": null,
        }));
    }

    /// 完成进行中的设备码登录。
    pub fn complete_login(&self, email: &str, success: bool) {
        let mut st = self.st();
        let login = st.pending_login.take();
        if success {
            st.identity = Some(json!({
                "type": "chatgpt", "email": email, "planType": "plus", "workspaceName": null,
            }));
        }
        let note = json!({"method": "account/login/completed", "params": {
            "loginId": login, "success": success,
            "error": if success { Value::Null } else { json!("用户拒绝") },
        }});
        send(&st, note);
        if success {
            send(
                &st,
                json!({"method": "account/updated", "params": {"authMode": "chatgpt"}}),
            );
        }
    }

    pub fn set_bad_config(&self, bad: bool) {
        self.st().bad_config = bad;
    }

    pub fn set_version(&self, v: &str) {
        self.st().version = v.to_string();
    }

    pub fn fail_spawn(&self, why: Option<&str>) {
        self.st().fail_spawn = why.map(str::to_string);
    }

    /// 之后启动的 app-server 停在启动途中，直到放开（慢设备上启动要好几秒）。
    pub fn hold_spawn(&self, on: bool) {
        self.st().hold_spawn = on;
    }

    /// 下一次收到这个方法时崩溃，不回应。
    pub fn crash_on(&self, method: &str) {
        self.st().crash_on = Some(method.to_string());
    }

    pub fn mute_interrupt(&self, on: bool) {
        self.st().mute_interrupt = on;
    }

    pub fn hold_steer_ack(&self) {
        self.st().hold_steer_ack = true;
    }

    pub fn release_steer_ack(&self) {
        let mut st = self.st();
        st.hold_steer_ack = false;
        if let Some(resp) = st.steer_ack.take() {
            send(&st, resp);
        }
    }

    pub fn push_reply(&self, r: Reply) {
        self.st().replies.push_back(r);
    }

    pub fn set_default_reply(&self, r: Reply) {
        self.st().default_reply = r;
    }

    /// 启动过几次。
    pub fn spawns(&self) -> usize {
        self.st().spawns
    }

    /// 调用过的某个方法的参数。
    pub fn calls(&self, method: &str) -> Vec<Value> {
        self.st()
            .calls
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p.clone())
            .collect()
    }

    /// 全部线程（带回合）。
    pub fn threads(&self) -> Vec<Value> {
        let st = self.st();
        let mut v: Vec<_> = st.threads.values().map(|t| t.json(true)).collect();
        v.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        v
    }

    pub fn thread_instructions(&self, thread: &str) -> Option<String> {
        self.st()
            .threads
            .get(thread)
            .map(|t| t.instructions.clone())
    }

    pub fn thread_memory_mode(&self, thread: &str) -> Option<String> {
        self.st()
            .threads
            .get(thread)
            .and_then(|t| t.memory_mode.clone())
    }

    pub fn thread_archived(&self, thread: &str) -> bool {
        self.st().threads.get(thread).is_some_and(|t| t.archived)
    }

    /// 注册过的环境：（地址，令牌）。
    pub fn environment(&self, env: &str) -> Option<(String, String)> {
        self.st()
            .envs
            .get(env)
            .map(|(u, t, _)| (u.clone(), t.clone()))
    }

    /// 结束进行中的回合（[`Reply::Hold`] 安排的）。没有时返回 false。
    pub fn finish(&self, thread: &str, reply: Reply) -> bool {
        let mut st = self.st();
        let st = &mut *st;
        let Some(t) = st.threads.get_mut(thread) else {
            return false;
        };
        let Some(i) = t.active() else {
            return false;
        };
        let notes = complete(&mut st.next, &mut t.turns[i], thread, &reply);
        for n in notes {
            send(st, n);
        }
        true
    }

    /// 进行中的回合收到一条 `error` 通知（模型请求出错；`will_retry` 时 Codex 会自己重试）。
    /// 没有进行中的回合时返回 false。
    pub fn notify_error(&self, thread: &str, message: &str, will_retry: bool) -> bool {
        let st = self.st();
        let Some(t) = st.threads.get(thread) else {
            return false;
        };
        let Some(i) = t.active() else {
            return false;
        };
        let turn = t.turns[i].id.clone();
        send(
            &st,
            json!({"method": "error", "params": {
                "error": {"message": message, "codexErrorInfo": null, "additionalDetails": null},
                "willRetry": will_retry, "threadId": thread, "turnId": turn}}),
        );
        true
    }

    /// 执行环境断开：状态改为 `disconnected`，选了它的线程收到通知。
    pub fn disconnect_env(&self, env: &str) {
        let mut st = self.st();
        if let Some(e) = st.envs.get_mut(env) {
            e.2 = "disconnected".into();
        }
        let threads: Vec<String> = st
            .threads
            .values()
            .filter(|t| t.environments[0]["environmentId"] == env)
            .map(|t| t.id.clone())
            .collect();
        for t in threads {
            send(
                &st,
                json!({"method": "thread/environment/disconnected",
                       "params": {"threadId": t, "environmentId": env}}),
            );
        }
    }

    /// 模拟进程退出：断开当前连接，线程变为未载入，环境注册失效。
    pub fn crash(&self) {
        let mut st = self.st();
        st.out = None;
        for t in st.tasks.drain(..) {
            t.abort();
        }
        st.envs.clear();
        for t in st.threads.values_mut() {
            t.loaded = false;
            t.subscribed = false;
            for turn in &mut t.turns {
                if turn.status == "inProgress" {
                    turn.status = "interrupted".into();
                }
            }
        }
    }

    fn handle(&self, method: &str, p: &Value) -> (Result<Value, String>, Vec<Value>) {
        let mut guard = self.st();
        let st = &mut *guard;
        st.calls.push((method.to_string(), p.clone()));
        let mut notes = Vec::new();
        let r = match method {
            "initialize" => Ok(json!({
                "userAgent": format!("codex_cli_rs/{} (Linux; x86_64) agent-os", st.version),
                "codexHome": "/fake", "platformFamily": "unix", "platformOs": "linux",
            })),
            "config/read" => Ok(json!({"config": {
                "features": {"memories": st.bad_config, "plugins": false, "hooks": false},
                "memories": {"generate_memories": false, "use_memories": false},
                "skills": {"bundled": {"enabled": false}},
            }})),
            "account/read" => Ok(json!({
                "account": st.identity, "requiresOpenaiAuth": true,
            })),
            "account/login/start" => match p["type"].as_str() {
                Some("chatgptDeviceCode") => {
                    st.next += 1;
                    let id = format!("login-{}", st.next);
                    st.pending_login = Some(id.clone());
                    Ok(json!({
                        "type": "chatgptDeviceCode", "loginId": id,
                        "verificationUrl": "https://auth.openai.com/codex/device",
                        "userCode": "ABCD-1234",
                    }))
                }
                Some("apiKey") if p["apiKey"].as_str().is_some_and(|k| !k.is_empty()) => {
                    st.identity = Some(json!({"type": "apiKey"}));
                    notes.push(json!({"method": "account/login/completed",
                        "params": {"loginId": null, "success": true, "error": null}}));
                    Ok(json!({"type": "apiKey"}))
                }
                _ => Err("不支持的登录方式".into()),
            },
            "account/login/cancel" => {
                st.pending_login = None;
                Ok(json!({"status": "canceled"}))
            }
            "account/logout" => {
                st.identity = None;
                Ok(json!({}))
            }
            "environment/add" => {
                let id = p["environmentId"].as_str().unwrap_or("").to_string();
                st.envs.insert(
                    id,
                    (
                        p["execServerUrl"].as_str().unwrap_or("").to_string(),
                        p["authBearerToken"].as_str().unwrap_or("").to_string(),
                        "ready".into(),
                    ),
                );
                Ok(json!({}))
            }
            "environment/info" => match st.envs.get(p["environmentId"].as_str().unwrap_or("")) {
                Some(_) => Ok(json!({"shell": {"name": "bash"}, "cwd": "file:///workspace"})),
                None => Err("没有这个环境".into()),
            },
            "environment/status" => {
                let s = st
                    .envs
                    .get(p["environmentId"].as_str().unwrap_or(""))
                    .map(|e| e.2.clone())
                    .unwrap_or_else(|| "unknown".into());
                Ok(json!({"status": s}))
            }
            "thread/start" => {
                st.next += 1;
                let id = format!("thr-{}", st.next);
                let t = Thread {
                    id: id.clone(),
                    cwd: p["cwd"].as_str().unwrap_or("").to_string(),
                    instructions: p["developerInstructions"]
                        .as_str()
                        .unwrap_or("")
                        .to_string(),
                    environments: p["environments"].clone(),
                    loaded: true,
                    subscribed: true,
                    memory_mode: None,
                    archived: false,
                    turns: Vec::new(),
                };
                let v = t.json(false);
                st.threads.insert(id, t);
                Ok(json!({"thread": v}))
            }
            _ => thread_method(st, method, p, &mut notes),
        };
        (r, notes)
    }
}

fn thread_method(
    st: &mut State,
    method: &str,
    p: &Value,
    notes: &mut Vec<Value>,
) -> Result<Value, String> {
    let tid = p["threadId"].as_str().unwrap_or("").to_string();
    let mute = st.mute_interrupt;
    let Some(t) = st.threads.get_mut(&tid) else {
        return Err(format!("没有线程 {tid}"));
    };
    match method {
        "thread/read" => Ok(json!({"thread": t.json(p["includeTurns"] == true)})),
        "thread/resume" => {
            // 与真实 app-server 一致：仍有订阅的已载入线程忽略这些参数；重新载入时不带说明
            // 就没有说明。
            if !(t.loaded && t.subscribed) {
                t.instructions = p["developerInstructions"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
            }
            t.loaded = true;
            t.subscribed = true;
            Ok(json!({"thread": t.json(false)}))
        }
        "thread/unsubscribe" => {
            t.subscribed = false;
            Ok(json!({"status": "unsubscribed"}))
        }
        "thread/inject_items" => {
            if !t.loaded {
                return Err("线程未载入".into());
            }
            Ok(json!({}))
        }
        "thread/memoryMode/set" => {
            t.memory_mode = p["mode"].as_str().map(str::to_string);
            Ok(json!({}))
        }
        "thread/settings/update" => {
            if !t.loaded {
                return Err("线程未载入".into());
            }
            t.environments = p["environments"].clone();
            Ok(json!({}))
        }
        "thread/archive" => {
            t.archived = true;
            Ok(json!({}))
        }
        "thread/backgroundTerminals/clean" => Ok(json!({})),
        "turn/start" => {
            if !t.loaded {
                return Err("线程未载入".into());
            }
            if t.active().is_some() {
                return Err("线程有进行中的回合".into());
            }
            st.next += 1;
            let turn_id = format!("turn-{}", st.next);
            let mut turn = Turn {
                id: turn_id.clone(),
                status: "inProgress".into(),
                items: vec![user_message(&mut st.next, p)],
                error: None,
            };
            let resp = json!({"turn": turn.json(true)});
            notes.push(json!({"method": "turn/started",
                "params": {"threadId": tid, "turn": turn.json(false)}}));
            let reply = st
                .replies
                .pop_front()
                .unwrap_or_else(|| st.default_reply.clone());
            if reply != Reply::Hold {
                notes.extend(complete(&mut st.next, &mut turn, &tid, &reply));
            }
            t.turns.push(turn);
            Ok(resp)
        }
        "turn/steer" => {
            let Some(i) = t.active() else {
                return Err("没有进行中的回合".into());
            };
            if p["expectedTurnId"].as_str() != Some(t.turns[i].id.as_str()) {
                return Err("回合 ID 不匹配".into());
            }
            let item = user_message(&mut st.next, p);
            t.turns[i].items.push(item);
            Ok(json!({"turnId": t.turns[i].id}))
        }
        "turn/interrupt" => {
            let Some(i) = t.active() else {
                return Ok(json!({}));
            };
            if p["turnId"].as_str() != Some(t.turns[i].id.as_str()) {
                return Err("回合 ID 不匹配".into());
            }
            t.turns[i].status = "interrupted".into();
            if mute {
                return Ok(json!({}));
            }
            notes.push(json!({"method": "turn/completed",
                "params": {"threadId": tid, "turn": t.turns[i].json(true)}}));
            Ok(json!({}))
        }
        _ => Err(format!("模拟 app-server 不支持 {method}")),
    }
}

fn user_message(next: &mut u64, p: &Value) -> Value {
    *next += 1;
    json!({
        "type": "userMessage", "id": format!("item-{next}"),
        "clientId": p["clientUserMessageId"], "content": p["input"],
    })
}

/// 按安排结束回合，返回要发出的通知。
fn complete(next: &mut u64, turn: &mut Turn, thread: &str, reply: &Reply) -> Vec<Value> {
    let mut notes = Vec::new();
    let mut add = |turn: &mut Turn, text: &str, phase: &str| {
        *next += 1;
        let item = json!({"type": "agentMessage", "id": format!("item-{next}"),
                          "text": text, "phase": phase});
        notes.push(json!({"method": "item/completed",
            "params": {"threadId": thread, "turnId": turn.id, "item": item}}));
        turn.items.push(item);
    };
    match reply {
        Reply::Answer(a) => {
            add(turn, "我看一下。", "commentary");
            add(turn, a, "final_answer");
            turn.status = "completed".into();
        }
        Reply::Answers(list) => {
            for a in list {
                add(turn, a, "final_answer");
            }
            turn.status = "completed".into();
        }
        Reply::Commentary(c) => {
            add(turn, c, "commentary");
            turn.status = "completed".into();
        }
        Reply::Fail(e) => {
            turn.status = "failed".into();
            turn.error = Some(e.clone());
        }
        Reply::Hold => return notes,
    }
    notes.push(json!({"method": "turn/completed",
        "params": {"threadId": thread, "turn": turn.json(true)}}));
    notes
}

fn send(st: &State, v: Value) {
    if let Some(tx) = &st.out {
        let _ = tx.send(v.to_string());
    }
}

/// 每个账号一个模拟 app-server（集成测试用）：各自的登录状态、线程和环境，
/// 与真实部署里每账号一个进程一致。
pub struct FakeAccounts {
    version: String,
    fakes: Mutex<HashMap<String, Arc<FakeCodex>>>,
    /// `Spawner::problem` 的返回值（模拟缺 `codex-code-mode-host` 等）。
    problem: Mutex<Option<String>>,
}

impl FakeAccounts {
    pub fn new(version: &str) -> Arc<Self> {
        Arc::new(Self {
            version: version.to_string(),
            fakes: Mutex::new(HashMap::new()),
            problem: Mutex::new(None),
        })
    }

    /// 设置或清除不妨碍启动的问题。
    pub fn set_problem(&self, why: Option<&str>) {
        *self.problem.lock().unwrap_or_else(|e| e.into_inner()) = why.map(str::to_string);
    }

    /// 账号的模拟 app-server，没有时新建（未登录）。
    pub fn get(&self, account: &str) -> Arc<FakeCodex> {
        self.fakes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(account.to_string())
            .or_insert_with(|| FakeCodex::new(&self.version))
            .clone()
    }

    pub fn spawner(self: &Arc<Self>) -> Arc<dyn Spawner> {
        Arc::new(AccountsSpawner(self.clone()))
    }
}

struct AccountsSpawner(Arc<FakeAccounts>);

impl Spawner for AccountsSpawner {
    fn spawn(&self, account: &CodexAccount) -> BoxFuture<'static, Result<AppServerIo, String>> {
        FakeSpawner(self.0.get(&account.id)).spawn(account)
    }

    fn problem(&self) -> Option<String> {
        self.0
            .problem
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

struct FakeSpawner(Arc<FakeCodex>);

impl Spawner for FakeSpawner {
    fn spawn(&self, _account: &CodexAccount) -> BoxFuture<'static, Result<AppServerIo, String>> {
        let fake = self.0.clone();
        Box::pin(async move {
            while fake.st().hold_spawn {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if let Some(why) = fake.st().fail_spawn.clone() {
                return Err(why);
            }
            let (client, server) = tokio::io::duplex(1 << 20);
            let (sr, mut sw) = tokio::io::split(server);
            let (tx, mut rx) = mpsc::unbounded_channel::<String>();
            {
                let mut st = fake.st();
                st.spawns += 1;
                st.out = Some(tx.clone());
                for t in st.threads.values_mut() {
                    t.loaded = false;
                    t.subscribed = false;
                }
            }
            let writer = tokio::spawn(async move {
                while let Some(line) = rx.recv().await {
                    if sw.write_all(line.as_bytes()).await.is_err()
                        || sw.write_all(b"\n").await.is_err()
                    {
                        break;
                    }
                }
            });
            let weak = Arc::downgrade(&fake);
            let reader = tokio::spawn(async move {
                let mut lines = BufReader::new(sr).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let Some(fake) = weak.upgrade() else { break };
                    // 崩溃后这条连接不再回应。
                    if !fake.st().out.as_ref().is_some_and(|o| o.same_channel(&tx)) {
                        break;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(&l) else {
                        continue;
                    };
                    let Some(method) = v["method"].as_str() else {
                        continue;
                    };
                    let Some(id) = v.get("id") else {
                        continue; // 通知（initialized）
                    };
                    if fake.st().crash_on.take_if(|m| m == method).is_some() {
                        fake.crash();
                        break;
                    }
                    let (r, notes) = fake.handle(method, &v["params"]);
                    let resp = match r {
                        Ok(res) => json!({"id": id, "result": res}),
                        Err(e) => json!({"id": id, "error": {"code": -32000, "message": e}}),
                    };
                    {
                        let mut st = fake.st();
                        if method == "turn/steer" && st.hold_steer_ack {
                            st.steer_ack = Some(resp);
                        } else {
                            let _ = tx.send(resp.to_string());
                        }
                    }
                    for n in notes {
                        let _ = tx.send(n.to_string());
                    }
                }
            });
            {
                let mut st = fake.st();
                for t in st.tasks.drain(..) {
                    t.abort();
                }
                st.tasks = vec![writer.abort_handle(), reader.abort_handle()];
            }
            let (cr, cw) = tokio::io::split(client);
            Ok(AppServerIo {
                reader: Box::new(cr),
                writer: Box::new(cw),
                child: None,
            })
        })
    }
}

//! 对着模拟推送服务的发送测试（A105）。模拟服务是本机回环地址上的 HTTP 服务，记下收到的请求，
//! 按安排好的状态码回答；内容用订阅一侧的密钥解密。只用合成数据。

use std::collections::VecDeque;
use std::sync::Mutex;

use axum::extract::{Path as UrlPath, State as Shared};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use super::*;
use crate::config::Config;

#[derive(Default)]
struct Service {
    seen: Mutex<Vec<(String, HeaderMap, Vec<u8>)>>,
    /// 接下来的回答：状态码、`Retry-After`、正文。用完后回 201。
    answers: Mutex<VecDeque<(u16, Option<u64>, &'static str)>>,
}

async fn receive(
    Shared(m): Shared<Arc<Service>>,
    UrlPath(device): UrlPath<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    m.seen
        .lock()
        .unwrap()
        .push((device, headers, body.to_vec()));
    let (status, after, text) = (m.answers.lock().unwrap().pop_front()).unwrap_or((201, None, ""));
    let mut r = (StatusCode::from_u16(status).unwrap(), text).into_response();
    if let Some(s) = after {
        r.headers_mut().insert("retry-after", s.into());
    }
    r
}

struct Bench {
    dir: tempfile::TempDir,
    detail: &'static str,
    state: Arc<AppState>,
    service: Arc<Service>,
    url: Url,
    instance: String,
}

fn open(dir: &std::path::Path, detail: &str, url: &Url) -> Arc<AppState> {
    let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
    let text = format!(
        "[runtime]\ndata_dir = \"{}\"\ndriver = \"sim\"\nbase_systems = [\"debian-13\"]\n\
         [[model_connections]]\nname = \"demo\"\nmodels = [\"demo-model\"]\n\
         [admin]\nlisten = \"127.0.0.1:0\"\ntls = \"off\"\n\
         [admin.push]\nenabled = true\ndetail = \"{detail}\"\nsubject = \"mailto:test@example.invalid\"\n",
        dir.display()
    );
    let rt = crate::service::open_runtime(&Config::parse(&text).unwrap()).unwrap();
    let state = AppState::new(rt.ctl.clone());
    state.push_mock.set(url.clone()).unwrap();
    state
}

impl Bench {
    async fn new(detail: &'static str) -> Self {
        let service = Arc::new(Service::default());
        let app = axum::Router::new()
            .route("/{device}", axum::routing::post(receive))
            .with_state(service.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url: Url = format!("http://{}/", l.local_addr().unwrap())
            .parse()
            .unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let state = open(dir.path(), detail, &url);
        let instance = state
            .store
            .create_instance(crate::store::NewInstance {
                name: "合成实例".into(),
                description: String::new(),
                backend: "native".into(),
                model_connection: "demo".into(),
                model: "demo-model".into(),
                prompt: "p".into(),
                auto_memory: false,
                routes: vec![],
                runtime: crate::store::RuntimeSettings {
                    base_system: "debian-13".into(),
                    cpu: 1.0,
                    memory_mb: 512,
                    pids: 256,
                    network: crate::store::Network::Offline,
                    isolation: Default::default(),
                },
                codex_account: None,
                codex_prompt: String::new(),
                node_id: "local".into(),
            })
            .unwrap()
            .id;
        Self {
            dir,
            detail,
            state,
            service,
            url,
            instance,
        }
    }

    /// 与订阅接口存的内容相同的一台设备。
    fn device(&self, name: &str) -> webpush::UserAgent {
        let s = &self.state;
        let agent = webpush::UserAgent::generate();
        let sub = agent.subscription(format!("https://fcm.googleapis.com/{name}"));
        let stamp = key_stamp(&key(s).unwrap());
        let sealed = secret::encrypt(
            &s.config().runtime.data_dir,
            &format!("push:{name}:{stamp}"),
            &serde_json::to_string(&sub).unwrap(),
        )
        .unwrap();
        s.store
            .conn()
            .execute(
                "INSERT INTO admin_push_devices(id,username,password_fp,device_name,endpoint_host,secret,subject,created_at,events)
                 VALUES (?1,'admin','fp',?1,'fcm.googleapis.com',?2,'mailto:test@example.invalid',?3,'reply,ask,progress')",
                params![name, format!("{stamp}{sealed}"), ts(0)],
            )
            .unwrap();
        agent
    }

    /// 排入一个事件，再发到队列里没有到期的为止。
    async fn event(&self, key: &str, kind: &str) {
        {
            let mut db = self.state.store.conn();
            let tx = db.transaction().unwrap();
            queue_event(&tx, key, Some(&self.instance), kind).unwrap();
            tx.commit().unwrap();
        }
        self.drain().await;
    }

    async fn drain(&self) {
        for _ in 0..20 {
            if !send_next(&self.state).await.unwrap() {
                return;
            }
        }
        panic!("队列一直发不完");
    }

    /// 让等待重试的事件现在到期。
    async fn due(&self) {
        self.state
            .store
            .conn()
            .execute(
                "UPDATE admin_push_queue SET due_at=?1 WHERE state='queued'",
                [ts(0)],
            )
            .unwrap();
        self.drain().await;
    }

    fn answer(&self, status: u16, after: Option<u64>, text: &'static str) {
        let mut a = self.service.answers.lock().unwrap();
        a.push_back((status, after, text));
    }

    fn seen(&self) -> usize {
        self.service.seen.lock().unwrap().len()
    }

    fn last(&self) -> (String, HeaderMap, Vec<u8>) {
        self.service.seen.lock().unwrap().last().unwrap().clone()
    }

    /// （状态，尝试次数，离到期还有几秒）。
    fn queued(&self, key: &str) -> (String, i64, i64) {
        let (state, tries, due) = self
            .state
            .store
            .conn()
            .query_row(
                "SELECT state,attempts,due_at FROM admin_push_queue WHERE event_key=?1",
                [key],
                |r| Ok((r.get::<String>(0)?, r.get(1)?, r.get::<String>(2)?)),
            )
            .unwrap();
        let due = chrono::DateTime::parse_from_rfc3339(&due).unwrap().to_utc();
        (state, tries, (due - Utc::now()).num_seconds())
    }

    fn error(&self, device: &str) -> Option<String> {
        self.state
            .store
            .conn()
            .query_row(
                "SELECT last_error FROM admin_push_devices WHERE id=?1",
                [device],
                |r| r.get(0),
            )
            .unwrap()
    }
}

fn token(h: &HeaderMap) -> String {
    let auth = h["authorization"].to_str().unwrap();
    let t = auth.strip_prefix("vapid ").unwrap().split(',');
    let mut t = t.filter_map(|p| p.trim().strip_prefix("t="));
    t.next().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a105_message_and_identity() {
    let b = Bench::new("instance").await;
    let agent = b.device("phone");
    b.event("console:1", "reply").await;
    let (device, h, body) = b.last();
    assert_eq!(device, "phone");
    assert_eq!(h["content-encoding"], "aes128gcm");
    let ttl: i64 = h["ttl"].to_str().unwrap().parse().unwrap();
    assert!((86_000..=86_400).contains(&ttl), "{ttl}");
    assert_eq!(h["urgency"], "normal");
    let topic = h["topic"].clone();
    assert!(topic.len() == 32 && topic.as_bytes().iter().all(u8::is_ascii_alphanumeric));

    // 内容只有类型、时间、条数、实例和角标，没有正文。
    let note: Value = serde_json::from_slice(&agent.decrypt(&body).unwrap()).unwrap();
    let mut fields: Vec<_> = note.as_object().unwrap().keys().cloned().collect();
    fields.sort();
    assert_eq!(
        fields,
        [
            "at",
            "attention",
            "count",
            "instance_id",
            "instance_name",
            "kind",
            "v"
        ]
    );
    assert_eq!(
        (&note["kind"], &note["instance_name"], &note["count"]),
        (&json!("reply"), &json!("合成实例"), &json!(1))
    );
    let other = webpush::UserAgent::generate();
    assert!(other.decrypt(&body).is_err(), "别的密钥解不开");

    let jwt = token(&h);
    let claims = URL_SAFE_NO_PAD.decode(jwt.split('.').nth(1).unwrap());
    let claims: Value = serde_json::from_slice(&claims.unwrap()).unwrap();
    assert_eq!(claims["aud"], "https://fcm.googleapis.com");
    assert_eq!(claims["sub"], "mailto:test@example.invalid");
    let left = claims["exp"].as_i64().unwrap() - Utc::now().timestamp();
    assert!((3600..=24 * 3600).contains(&left), "{left}");

    // 提问为高优先级，沿用同一个身份令牌；重发同一事件不再请求。
    b.event("console:2", "ask").await;
    let (_, h, _) = b.last();
    assert_eq!(h["urgency"], "high");
    assert_ne!(h["topic"], topic);
    assert_eq!(token(&h), jwt);
    assert_eq!(b.seen(), 2);
    b.event("console:2", "ask").await;
    assert_eq!(b.seen(), 2);

    let quiet = Bench::new("none").await;
    let agent = quiet.device("phone");
    quiet.event("console:1", "reply").await;
    let note: Value = serde_json::from_slice(&agent.decrypt(&quiet.last().2).unwrap()).unwrap();
    assert!(note.get("instance_name").is_none(), "{note}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a105_answers_of_the_service() {
    let b = Bench::new("instance").await;
    b.device("phone");
    // 429 按给出的时间等，5xx 逐次加长，之后照常送达。
    b.answer(429, Some(120), "");
    b.event("console:1", "reply").await;
    let (state, tries, due) = b.queued("console:1");
    assert_eq!((state.as_str(), tries), ("queued", 1));
    assert!((110..=120).contains(&due), "{due}");
    assert_eq!(b.error("phone").as_deref(), Some("推送服务暂时不可用"));
    b.answer(503, None, "");
    b.due().await;
    let (state, tries, due) = b.queued("console:1");
    assert_eq!((state.as_str(), tries), ("queued", 2));
    assert!((2..=4).contains(&due), "{due}");
    b.due().await;
    assert_eq!(b.queued("console:1").0, "accepted");
    assert_eq!((b.seen(), b.error("phone")), (3, None));

    // 400 和 413 只记录原因，不再发。
    for (i, (status, kind)) in [(400, "ask"), (413, "progress")].into_iter().enumerate() {
        let key = format!("console:{}", i + 2);
        b.answer(status, None, "");
        b.event(&key, kind).await;
        assert_eq!(b.queued(&key).0, "failed");
        assert!(b.error("phone").unwrap().contains(&status.to_string()));
        b.due().await;
        assert_eq!(b.seen(), 4 + i);
    }

    // 404、410 和公钥不符删除这台设备，其他设备不受影响。
    for (status, text) in [
        (404, ""),
        (410, ""),
        (400, r#"{"reason":"VapidPkHashMismatch"}"#),
    ] {
        let b = Bench::new("instance").await;
        b.device("a-gone");
        b.device("b-stays");
        b.answer(status, None, text);
        b.event("console:1", "reply").await;
        let conn = b.state.store.conn();
        let left: Vec<String> = conn
            .prepare("SELECT id FROM admin_push_devices ORDER BY id")
            .unwrap()
            .query_map((), |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, ["b-stays"], "{status}");
        drop(conn);
        assert_eq!((b.seen(), b.queued("console:1").0), (2, "accepted".into()));
    }
}

/// Main 在发送前后重启：已送达的和结果未知的不重发，还没有发的继续。服务连不上时留在队列里
/// 重试，不影响实例。
#[tokio::test(flavor = "multi_thread")]
async fn a105_restart_and_unreachable_service() {
    let b = Bench::new("instance").await;
    b.device("phone");
    b.event("console:1", "reply").await;
    b.event("console:2", "ask").await;
    assert_eq!(b.seen(), 2);
    let sql = "UPDATE admin_push_queue SET state='sending' WHERE event_key='console:2'";
    b.state.store.conn().execute(sql, ()).unwrap();
    b.answer(503, None, "");
    b.event("console:3", "progress").await;
    assert_eq!((b.queued("console:3").0.as_str(), b.seen()), ("queued", 3));

    let Bench {
        dir,
        detail,
        state,
        service,
        url,
        instance,
    } = b;
    drop(state);
    let b = Bench {
        state: open(dir.path(), detail, &url),
        dir,
        detail,
        service,
        url,
        instance,
    };
    // `start` 先做的核对。它还会删掉旧登录信息的设备，这份测试配置没有登录信息，不调用。
    settle_interrupted(&b.state);
    assert_eq!(b.queued("console:2").0, "unknown");
    assert_eq!(b.error("phone").as_deref(), Some("上次推送结果未知"));
    b.due().await;
    assert_eq!(b.seen(), 4);
    assert_eq!(b.queued("console:1").0, "accepted");
    assert_eq!(b.queued("console:2").0, "unknown");
    assert_eq!(b.queued("console:3").0, "accepted");

    // 换成一个没有人监听的端口。
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let nowhere: Url = format!("http://{}/", closed.local_addr().unwrap())
        .parse()
        .unwrap();
    drop(closed);
    let away = Bench {
        state: open(b.dir.path(), detail, &nowhere),
        ..b
    };
    away.state
        .store
        .conn()
        .execute("UPDATE admin_push_queue SET last_attempt_at=NULL", ())
        .unwrap();
    away.event("console:4", "reply").await;
    let (state, tries, due) = away.queued("console:4");
    assert_eq!((state.as_str(), tries), ("queued", 1));
    assert!(due <= 2, "{due}");
    let i = away.state.store.get_instance(&away.instance).unwrap();
    assert_eq!(i.last_error, None);
}

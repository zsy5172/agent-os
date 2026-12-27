//! 管理员设备的 Web Push。发送与实例执行分离，推送负载不含业务正文。
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::{SecondsFormat, Utc};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use webpush::{Client, Subscription, Urgency, VapidKey};

use super::{ApiError, ApiResult, AppState, Body, auth::Authed};
use crate::db::{Conn, OptionalExtension, params};
use crate::im::secret;
use crate::util::{random_token, sha256_hex};

const DEFAULT_HOSTS: &[&str] = &[
    "googleapis.com",
    "push.services.mozilla.com",
    "notify.windows.com",
    "push.apple.com",
];
const EVENTS: &[&str] = &[
    "reply",
    "ask",
    "progress",
    "live_reply",
    "attention",
    "peer_paused",
    "codex_blocked",
    "node_offline",
    "node_invite",
    "im_disconnected",
];

pub(super) type Presence = Mutex<HashMap<String, (String, Instant)>>;
pub(super) type VapidCache =
    Mutex<HashMap<(String, String, String), (reqwest::header::HeaderValue, Instant)>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seen {
    page: String,
    instance_id: Option<String>,
}

pub async fn presence(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Body(seen): Body<Seen>,
) -> ApiResult<StatusCode> {
    if !enabled(&s, &a) {
        return Ok(StatusCode::NO_CONTENT);
    }
    if !(seen.page.len() <= 64
        && seen
            .page
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    {
        return Err(ApiError::bad_request("bad_page_id", "页面标识无效"));
    }
    if let Some(id) = &seen.instance_id {
        s.store.get_instance(id)?;
    }
    let mut pages = s.push_presence.lock().unwrap_or_else(|p| p.into_inner());
    pages.retain(|_, (_, when)| when.elapsed() < Duration::from_secs(45));
    let key = format!("{}:{}", a.token_hash, seen.page);
    if let Some(id) = seen.instance_id {
        if pages.len() < 256 || pages.contains_key(&key) {
            pages.insert(key, (id, Instant::now()));
        }
    } else {
        pages.remove(&key);
    }
    Ok(StatusCode::NO_CONTENT)
}

fn watching(s: &AppState, instance: &str) -> bool {
    s.push_presence
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .values()
        .any(|(id, when)| id == instance && when.elapsed() < Duration::from_secs(45))
}
const MAX_DEVICES: i64 = 32;
/// 每台设备滚动一小时的条数上限，超过后改发一条汇总。
const HOURLY: i64 = 30;
/// 汇总通知的类型，不在可选事件里。
const SUMMARY: &str = "summary";

fn ts(seconds: i64) -> String {
    (Utc::now() + chrono::Duration::seconds(seconds)).to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn key(state: &AppState) -> anyhow::Result<VapidKey> {
    key_on_disk(&state.config().runtime.data_dir, false)
}

pub(crate) fn rotate_key(data_dir: &std::path::Path) -> anyhow::Result<()> {
    key_on_disk(data_dir, true)?;
    Ok(())
}

fn key_on_disk(data_dir: &std::path::Path, rotate: bool) -> anyhow::Result<VapidKey> {
    let dir = data_dir.join("admin-push");
    let path = dir.join("vapid.key");
    if !rotate {
        match fs::read_to_string(&path) {
            Ok(value) => return Ok(value.trim().parse()?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let fresh = VapidKey::generate();
    let tmp = dir.join(format!(".vapid.{}", random_token(12)));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let persist = (|| -> std::io::Result<()> {
        f.write_all(fresh.to_base64().as_bytes())?;
        f.sync_all()?;
        if rotate {
            fs::rename(&tmp, &path)?;
        } else {
            match fs::hard_link(&tmp, &path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        fs::File::open(&dir)?.sync_all()
    })();
    let _ = fs::remove_file(tmp);
    persist?;
    Ok(fs::read_to_string(path)?.trim().parse()?)
}

fn key_stamp(key: &VapidKey) -> String {
    format!("k:{}:", sha256_hex(key.public_key().as_bytes()))
}

fn enabled(state: &AppState, auth: &Authed) -> bool {
    let loopback = Url::parse(&auth.ctx.origin).ok().is_some_and(|u| {
        u.host_str() == Some("localhost")
            || u.host_str()
                .and_then(|x| x.trim_matches(['[', ']']).parse::<IpAddr>().ok())
                .is_some_and(|x| x.is_loopback())
    });
    state.config().admin.push.enabled && (auth.ctx.https || loopback)
}

pub async fn info(State(s): State<Arc<AppState>>, auth: Authed) -> ApiResult<Json<Value>> {
    if !enabled(&s, &auth) {
        return Ok(Json(
            json!({"enabled": false, "reason": "服务未启用通知，或当前地址不是安全来源。"}),
        ));
    }
    let vapid = key(&s).map_err(|_| ApiError::internal("无法读取 Web Push 密钥"))?;
    let devices = list_devices(&s, &auth, &vapid)?;
    let detail = if s.config().admin.push.detail.as_deref() == Some("none") {
        "none"
    } else {
        "name"
    };
    Ok(Json(json!({
        "enabled": true, "public_key": vapid.public_key(), "public_key_id": sha256_hex(vapid.public_key().as_bytes()),
        "devices": devices, "events": EVENTS, "detail": detail,
    })))
}

pub async fn subscriptions(State(s): State<Arc<AppState>>, auth: Authed) -> ApiResult<Json<Value>> {
    if !enabled(&s, &auth) {
        return Ok(Json(json!({"items": []})));
    }
    let vapid = key(&s).map_err(|_| ApiError::internal("无法读取 Web Push 密钥"))?;
    Ok(Json(json!({"items": list_devices(&s, &auth, &vapid)?})))
}

fn list_devices(s: &AppState, auth: &Authed, vapid: &VapidKey) -> ApiResult<Vec<Value>> {
    let stamp = key_stamp(vapid);
    let fp = fingerprint(s)?;
    let db = s.store.conn();
    let devices: Vec<Value> = db.prepare(
        "SELECT id, device_name, endpoint_host, events, created_at, last_accepted_at, last_error, secret
         FROM admin_push_devices WHERE username=?1 AND password_fp=?2 ORDER BY created_at",
    )?.query_map(params![auth.username, fp], |r| {
        Ok(json!({
            "id": r.get::<String>(0)?, "name": r.get::<String>(1)?, "endpoint_host": r.get::<String>(2)?,
            "events": r.get::<String>(3)?.split(',').filter(|e| !e.is_empty()).collect::<Vec<_>>(),
            "created_at": r.get::<String>(4)?, "last_accepted_at": r.get::<Option<String>>(5)?,
            "last_error": r.get::<Option<String>>(6)?,
            "needs_renewal": !r.get::<String>(7)?.starts_with(&stamp),
        }))
    })?.collect::<crate::db::Result<Vec<_>>>()?;
    Ok(devices)
}

fn fingerprint(state: &AppState) -> ApiResult<String> {
    state
        .config()
        .admin
        .credentials
        .as_ref()
        .map(|c| c.fingerprint.clone())
        .ok_or_else(|| ApiError::internal("管理员未配置"))
}

fn invalid_endpoint() -> ApiError {
    ApiError::bad_request(
        "invalid_push_endpoint",
        "推送端点无效，或主机不在允许列表。",
    )
}

fn endpoint(url: &str, custom: &[String]) -> ApiResult<Url> {
    let url = Url::parse(url).map_err(|_| invalid_endpoint())?;
    let host = url
        .host_str()
        .filter(|h| !h.starts_with('[') && h.parse::<IpAddr>().is_err())
        .ok_or_else(invalid_endpoint)?;
    let suffix_ok = |suffix: &str| {
        let suffix = suffix.strip_prefix("*.").unwrap_or(suffix);
        !suffix.is_empty()
            && (host == suffix
                || host
                    .strip_suffix(suffix)
                    .is_some_and(|pre| pre.ends_with('.')))
    };
    let allowed = if custom.is_empty() {
        DEFAULT_HOSTS.iter().copied().any(suffix_ok)
    } else {
        custom.iter().map(String::as_str).any(suffix_ok)
    };
    if !allowed
        || url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.port_or_known_default() != Some(443)
    {
        return Err(invalid_endpoint());
    }
    Ok(url)
}

fn public(ip: IpAddr) -> bool {
    match crate::config::canonical_ip(ip) {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && !ip.is_broadcast()
                && a != 0
                && a < 224
                && !(a == 100 && (64..128).contains(&b))
                && !(a == 198 && (b == 18 || b == 19))
                && !(a == 192 && b == 0 && c == 0)
        }
        IpAddr::V6(ip) => {
            let o = ip.segments();
            // 只允许全球单播，并拒绝文档、转换和特殊用途前缀。
            (o[0] & 0xe000) == 0x2000
                && (o[0] & 0xff00) != 0x3f00
                && o[0] != 0x2002
                && !(o[0] == 0x2001 && (o[1] < 0x0200 || o[1] == 0x0db8))
        }
    }
}

async fn resolves(url: &Url) -> ApiResult<Vec<SocketAddr>> {
    let host = url.host_str().ok_or_else(invalid_endpoint)?;
    let addrs: Vec<_> =
        tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((host, 443)))
            .await
            .map_err(|_| invalid_endpoint())?
            .map_err(|_| invalid_endpoint())?
            .collect();
    if addrs.is_empty() || addrs.iter().any(|a| !public(a.ip())) {
        return Err(invalid_endpoint());
    }
    Ok(addrs)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewDevice {
    name: String,
    subscription: Subscription,
    application_server_key: String,
    previous_id: Option<String>,
    events: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceSettings {
    name: String,
    events: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevicePatch {
    name: Option<String>,
    events: Option<Vec<String>>,
}

fn device_name(name: &str) -> ApiResult<String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 100 || name.chars().any(char::is_control) {
        return Err(ApiError::bad_request(
            "invalid_push_settings",
            "设备名称无效。",
        ));
    }
    Ok(name.to_owned())
}

fn event_names(events: &[String]) -> ApiResult<String> {
    if events.len() > EVENTS.len() || events.iter().any(|e| !EVENTS.contains(&e.as_str())) {
        return Err(ApiError::bad_request(
            "invalid_push_settings",
            "通知类型无效。",
        ));
    }
    Ok(events.join(","))
}

pub async fn subscribe(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Body(device): Body<NewDevice>,
) -> ApiResult<Json<Value>> {
    if !enabled(&s, &a) {
        return Err(ApiError::bad_request(
            "push_disabled",
            "当前不能订阅 Web Push。",
        ));
    }
    let name = device_name(&device.name)?;
    let events = event_names(&device.events)?;
    let vapid = key(&s).map_err(|_| ApiError::internal("无法读取 Web Push 密钥"))?;
    if device.application_server_key != vapid.public_key() {
        return Err(ApiError::bad_request(
            "push_key_changed",
            "通知公钥已更新，请重新订阅。",
        ));
    }
    if device.subscription.endpoint.len() > 4096 || device.subscription.validate().is_err() {
        return Err(invalid_endpoint());
    }
    let cfg = s.config();
    let url = endpoint(
        &device.subscription.endpoint,
        &cfg.admin.push.allow_endpoint_hosts,
    )?;
    let _ = resolves(&url).await?;
    let subject = cfg
        .admin
        .push
        .subject
        .clone()
        .or_else(|| {
            cfg.admin
                .public_origin
                .iter()
                .find(|o| o.scheme == "https")
                .map(|o| o.origin())
        })
        .or_else(|| {
            a.ctx
                .origin
                .starts_with("https:")
                .then_some(a.ctx.origin.clone())
        })
        .ok_or_else(|| {
            ApiError::bad_request(
                "push_subject_required",
                "本机回环启用通知时，请在 [admin.push] 配置 subject。",
            )
        })?;
    let valid_subject = Url::parse(&subject).ok().is_some_and(|u| match u.scheme() {
        "https" => u.host_str().is_some() && u.username().is_empty() && u.password().is_none(),
        "mailto" => !u.path().is_empty() && u.path().contains('@'),
        _ => false,
    });
    if !valid_subject {
        return Err(ApiError::bad_request(
            "push_subject_invalid",
            "通知 subject 必须是 HTTPS 或 mailto 地址。",
        ));
    }
    // Verify the configuration now rather than quietly queueing unusable notifications.
    Client::new(vapid.clone(), &subject).map_err(|_| {
        ApiError::bad_request(
            "push_subject_invalid",
            "通知 subject 必须是 HTTPS 或 mailto 地址。",
        )
    })?;
    let id = sha256_hex(device.subscription.endpoint.as_bytes());
    let plain = serde_json::to_string(&device.subscription).map_err(ApiError::internal)?;
    let stamp = key_stamp(&vapid);
    let sealed = format!(
        "{stamp}{}",
        secret::encrypt(&cfg.runtime.data_dir, &format!("push:{id}:{stamp}"), &plain)
            .map_err(|_| ApiError::internal("无法保存设备凭据"))?
    );
    let now = ts(0);
    let fp = fingerprint(&s)?;
    let mut db = s.store.conn();
    let tx = db.transaction()?;
    let previous_id = device.previous_id.as_deref().unwrap_or(&id);
    if device.previous_id.is_some() {
        let previous_owned: i64 = tx.query_row(
            "SELECT COUNT(*) FROM admin_push_devices WHERE (id=?1 OR id=?2) AND username=?3 AND password_fp=?4",
            params![previous_id,id,a.username,fp], |r| r.get(0),
        )?;
        if previous_owned == 0 {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "push_device_removed",
                "原设备已撤销，请手动开启。",
            ));
        }
    }
    tx.execute(
        "DELETE FROM admin_push_queue WHERE device_id=?1 AND state='queued'
           AND EXISTS (SELECT 1 FROM admin_push_devices WHERE id=?1 AND username=?2 AND secret NOT LIKE ?3)",
        params![id,a.username,format!("{stamp}%")],
    )?;
    let changed = tx.execute(
        "INSERT INTO admin_push_devices (id, username, password_fp, device_name, endpoint_host, secret, subject, created_at, events)
         SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9
         WHERE (SELECT COUNT(*) FROM admin_push_devices WHERE username=?2) < ?10
            OR EXISTS (SELECT 1 FROM admin_push_devices WHERE (id=?1 OR id=?11) AND username=?2)
         ON CONFLICT(id) DO UPDATE SET device_name=excluded.device_name,
          secret=excluded.secret, subject=excluded.subject, events=excluded.events, password_fp=excluded.password_fp
         WHERE admin_push_devices.username=excluded.username",
        params![id, a.username, fp, name, url.host_str(), sealed, subject, now, events, MAX_DEVICES, previous_id],
    )?;
    if changed == 0 {
        return Err(ApiError::bad_request(
            "push_device_limit",
            "无法保存设备，可能已达设备数量上限。",
        ));
    }
    discard_disabled_events(&tx, &id, &events)?;
    if previous_id != id {
        tx.execute(
            "DELETE FROM admin_push_devices WHERE id=?1 AND username=?2 AND password_fp=?3",
            params![previous_id, a.username, fp],
        )?;
    }
    tx.commit()?;
    drop(db);
    s.ctl
        .audit(&a.actor(), "push.subscribe", None, "success", json!({}));
    Ok(Json(json!({"id": id})))
}

pub async fn update(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    Body(device): Body<DeviceSettings>,
) -> ApiResult<StatusCode> {
    apply_settings(
        &s,
        &a,
        &id,
        DevicePatch {
            name: Some(device.name),
            events: Some(device.events),
        },
    )
}

pub async fn patch(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    Body(device): Body<DevicePatch>,
) -> ApiResult<StatusCode> {
    apply_settings(&s, &a, &id, device)
}

fn apply_settings(
    s: &AppState,
    a: &Authed,
    id: &str,
    device: DevicePatch,
) -> ApiResult<StatusCode> {
    if device.name.is_none() && device.events.is_none() {
        return Err(ApiError::bad_request(
            "invalid_push_settings",
            "请提供设备名称或通知类型。",
        ));
    }
    let name = device.name.as_deref().map(device_name).transpose()?;
    let events = device.events.as_deref().map(event_names).transpose()?;
    let fp = fingerprint(s)?;
    let mut db = s.store.conn();
    let tx = db.transaction()?;
    let n = tx.execute(
        "UPDATE admin_push_devices SET device_name=COALESCE(?3,device_name), events=COALESCE(?4,events)
         WHERE id=?1 AND username=?2 AND password_fp=?5",
        params![id, a.username, name, events, fp],
    )?;
    if n == 0 {
        return Err(ApiError::not_found());
    }
    if let Some(events) = events {
        discard_disabled_events(&tx, id, &events)?;
    }
    tx.commit()?;
    Ok(StatusCode::NO_CONTENT)
}

fn discard_disabled_events(tx: &Conn, id: &str, events: &str) -> crate::db::Result<()> {
    tx.execute(
        "DELETE FROM admin_push_queue WHERE device_id=?1 AND state='queued' AND kind!='test'
         AND (',' || ?2 || ',') NOT LIKE ('%,' || kind || ',%')",
        params![id, events],
    )?;
    Ok(())
}

pub async fn remove(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    s.store.conn().execute(
        "DELETE FROM admin_push_devices WHERE id=?1 AND username=?2",
        params![id, a.username],
    )?;
    s.ctl
        .audit(&a.actor(), "push.remove", None, "success", json!({}));
    Ok(StatusCode::NO_CONTENT)
}

pub async fn test_send(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    if !enabled(&s, &a) {
        return Err(ApiError::bad_request(
            "push_disabled",
            "当前不能发送 Web Push。",
        ));
    }
    let stamp = key_stamp(&key(&s).map_err(|_| ApiError::internal("无法读取 Web Push 密钥"))?);
    let mut db = s.store.conn();
    let tx = db.transaction()?;
    let now = ts(0);
    let n = tx.execute(
        "UPDATE admin_push_devices SET last_test_at=?3 WHERE id=?1 AND username=?2 AND password_fp=?5
           AND (last_test_at IS NULL OR last_test_at<=?4) AND secret LIKE ?6",
        params![id, a.username, now, ts(-30), fingerprint(&s)?, format!("{stamp}%")],
    )?;
    if n == 0 {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "push_test_wait",
            "设备不存在或请等待 30 秒再试。",
        ));
    }
    tx.execute(
        "INSERT INTO admin_push_queue(device_id,event_key,kind,at,due_at,expires_at)
         VALUES (?1,?2,'test',?3,?3,?4)",
        params![id, format!("test:{}", random_token(12)), now, ts(60)],
    )?;
    tx.commit()?;
    Ok(StatusCode::ACCEPTED)
}

/// 与 console 出站在同一事务提交，仅保存去重键和必要元数据。不复制正文。
pub(crate) fn queue_console(
    tx: &Conn,
    out: i64,
    instance: &str,
    kind: &str,
) -> crate::db::Result<()> {
    if !matches!(kind, "reply" | "ask" | "progress") {
        return Ok(());
    }
    queue_event(tx, &format!("console:{out}"), Some(instance), kind)
}

pub(crate) fn queue_event(
    tx: &Conn,
    event_key: &str,
    instance: Option<&str>,
    kind: &str,
) -> crate::db::Result<()> {
    if !EVENTS.contains(&kind) {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO admin_push_queue(device_id,event_key,kind,instance_id,at,due_at,expires_at)
         SELECT id,?1,?2,?3,?4,?4,?5 FROM admin_push_devices
         WHERE (',' || events || ',') LIKE ?6 ON CONFLICT DO NOTHING",
        params![
            event_key,
            kind,
            instance,
            ts(0),
            ts(86_400),
            format!("%,{kind},%")
        ],
    )?;
    Ok(())
}

pub(super) fn prune(state: &AppState) {
    state
        .push_presence
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
    let cfg = state.config();
    let conn = state.store.conn();
    let _ = match &cfg.admin.credentials {
        Some(c) => conn.execute(
            "DELETE FROM admin_push_devices WHERE username!=?1 OR password_fp!=?2",
            params![c.username, c.fingerprint],
        ),
        None => conn.execute("DELETE FROM admin_push_devices", ()),
    };
}

/// 上次退出时已经开始、结果未知的发送：在设备上写明，不盲目重发。
fn settle_interrupted(state: &AppState) {
    let conn = state.store.conn();
    let _ = conn.execute(
        "UPDATE admin_push_devices SET last_error='上次推送结果未知'
         WHERE id IN (SELECT device_id FROM admin_push_queue WHERE state='sending')",
        (),
    );
    let _ = conn.execute(
        "UPDATE admin_push_queue SET state='unknown' WHERE state='sending'",
        (),
    );
}

pub(crate) fn start(state: &Arc<AppState>) {
    prune(state);
    settle_interrupted(state);
    let weak = Arc::downgrade(state);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Some(state) = weak.upgrade() else { break };
            if state.config().admin.push.enabled {
                for _ in 0..8 {
                    match send_next(&state).await {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(_) => {
                            tracing::warn!("Web Push 队列处理失败");
                            break;
                        }
                    }
                }
            }
        }
    });
}

struct Row {
    dev: String,
    item: String,
    kind: String,
    instance: Option<String>,
    at: String,
    expiry: String,
    attempts: i32,
    sealed: String,
    subject: String,
    count: i64,
}

fn claim(s: &AppState) -> crate::db::Result<Option<Row>> {
    // 每 2 秒调用一次：队列为空时只读这一下，不读密钥，也不开写事务。
    let any: Option<i64> = s
        .store
        .conn()
        .query_row("SELECT 1 FROM admin_push_queue LIMIT 1", (), |r| r.get(0))
        .optional()?;
    if any.is_none() {
        return Ok(None);
    }
    let match_key =
        key(s).map_err(|_| crate::db::DbError::Other("无法读取 Web Push 密钥".into()))?;
    claim_queue(&mut s.store.conn(), Some(&key_stamp(&match_key)), |id| {
        watching(s, id)
    })
}

fn claim_queue(
    db: &mut Conn,
    stamp: Option<&str>,
    watched: impl Fn(&str) -> bool,
) -> crate::db::Result<Option<Row>> {
    let tx = db.transaction()?;
    let now = ts(0);
    tx.execute("DELETE FROM admin_push_queue WHERE expires_at<=?1", [&now])?;
    // New rows for the same device/instance/kind aggregate behind the one-minute
    // send window. Past the rolling device cap everything queued becomes one summary
    // an hour; later rows wait for a free slot.
    let mut next = tx.query_row(
        &format!("SELECT q.device_id,q.event_key,q.kind,q.instance_id,q.at,q.expires_at,q.attempts,d.secret,d.subject,q.count,
           {SENT}
         FROM admin_push_queue q JOIN admin_push_devices d ON d.id=q.device_id
         WHERE q.state='queued' AND q.due_at<=?1 AND d.secret LIKE ?4
           AND (q.kind IN ('test','{SUMMARY}') OR (',' || d.events || ',') LIKE ('%,' || q.kind || ',%'))
           AND (q.kind='test' OR q.attempts>0 OR {SENT} < {HOURLY} OR NOT EXISTS (
                SELECT 1 FROM admin_push_queue sent WHERE sent.device_id=q.device_id
                  AND sent.kind='{SUMMARY}' AND sent.last_attempt_at>?2))
           AND (q.kind='test' OR q.attempts>0 OR NOT EXISTS (
                SELECT 1 FROM admin_push_queue sent WHERE sent.device_id=q.device_id
                  AND sent.kind=q.kind AND COALESCE(sent.instance_id,'')=COALESCE(q.instance_id,'')
                  AND sent.last_attempt_at>?3))
         ORDER BY q.due_at,q.event_key LIMIT 1"),
        params![now,ts(-3600),ts(-60),format!("{}%", stamp.unwrap_or(""))],
        |r| Ok((Row { dev:r.get(0)?, item:r.get(1)?, kind:r.get(2)?, instance:r.get(3)?,
            at:r.get(4)?, expiry:r.get(5)?, attempts:r.get(6)?, sealed:r.get(7)?, subject:r.get(8)?,count:r.get(9)? },
            r.get::<i64>(10)?)),
    ).optional()?;
    if let Some((r, sent)) = &next
        && *sent >= HOURLY
        && r.attempts == 0
        && r.kind != "test"
    {
        let row = summarize(&tx, r, &now, &watched)?;
        tx.commit()?;
        return Ok(row);
    }
    let mut next = next.take().map(|(r, _)| r);
    if let Some(r) = next.as_mut() {
        // “实例需要处理”在发送前再看一次：实例已离开 error 和 paused 时不发。
        if stale(&tx, &r.kind, r.instance.as_deref())?
            || r.instance.as_deref().is_some_and(&watched)
        {
            tx.execute("UPDATE admin_push_queue SET state='suppressed' WHERE device_id=?1 AND event_key=?2",params![r.dev,r.item])?;
            tx.commit()?;
            return Ok(None);
        }
        if r.kind != "test" && r.attempts == 0 {
            let merged = tx.execute(
                "UPDATE admin_push_queue SET state='merged' WHERE device_id=?1 AND event_key!=?2
                  AND kind=?3 AND COALESCE(instance_id,'')=?4 AND state='queued' AND due_at<=?5
                  AND attempts=0",
                params![
                    r.dev,
                    r.item,
                    r.kind,
                    r.instance.as_deref().unwrap_or(""),
                    now
                ],
            )?;
            r.count += merged as i64;
        }
        tx.execute(
            "UPDATE admin_push_queue SET state='sending',last_attempt_at=?3,count=?4 WHERE device_id=?1 AND event_key=?2",
            params![r.dev,r.item,now,r.count],
        )?;
    }
    tx.commit()?;
    Ok(next)
}

/// `?2` 之后发给这台设备的条数，不含汇总和测试通知。
const SENT: &str = "(SELECT COUNT(*) FROM admin_push_queue sent WHERE sent.device_id=q.device_id
                AND sent.kind NOT IN ('summary','test') AND sent.last_attempt_at>?2)";

/// “实例需要处理”排队后实例已离开 `error` 和 `paused`。
fn stale(tx: &Conn, kind: &str, instance: Option<&str>) -> crate::db::Result<bool> {
    let Some(id) = instance.filter(|_| kind == "attention") else {
        return Ok(false);
    };
    let state: Option<String> = tx
        .query_row("SELECT state FROM instances WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(!matches!(state.as_deref(), Some("error" | "paused")))
}

/// 把 `r` 那台设备排队的全部事件并成一条汇总，直接进入发送中。没有剩下要通知的事件时
/// 返回 `None`。
fn summarize(
    tx: &Conn,
    r: &Row,
    now: &str,
    watched: impl Fn(&str) -> bool,
) -> crate::db::Result<Option<Row>> {
    let rows: Vec<(String, String, Option<String>, i64)> = tx
        .prepare(
            "SELECT event_key, kind, instance_id, count FROM admin_push_queue
             WHERE device_id=?1 AND state='queued' AND attempts=0 AND kind<>'test'",
        )?
        .query_map([&r.dev], |x| {
            Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?))
        })?
        .collect::<crate::db::Result<_>>()?;
    let mut count = 0;
    for (key, kind, instance, n) in rows {
        let skip =
            stale(tx, &kind, instance.as_deref())? || instance.as_deref().is_some_and(&watched);
        if !skip {
            count += n;
        }
        tx.execute(
            "UPDATE admin_push_queue SET state=?3 WHERE device_id=?1 AND event_key=?2",
            params![r.dev, key, if skip { "suppressed" } else { "merged" }],
        )?;
    }
    if count == 0 {
        return Ok(None);
    }
    let row = Row {
        dev: r.dev.clone(),
        item: format!("{SUMMARY}:{}", random_token(12)),
        kind: SUMMARY.into(),
        instance: None,
        at: now.into(),
        expiry: ts(86_400),
        attempts: 0,
        sealed: r.sealed.clone(),
        subject: r.subject.clone(),
        count,
    };
    tx.execute(
        "INSERT INTO admin_push_queue(device_id,event_key,kind,at,due_at,expires_at,state,count,
           last_attempt_at) VALUES (?1,?2,?3,?4,?4,?5,'sending',?6,?4)",
        params![row.dev, row.item, row.kind, row.at, row.expiry, row.count],
    )?;
    Ok(Some(row))
}

enum Outcome {
    Accepted,
    Removed,
    Retry(u64),
    NoRetry(String),
}

/// 实际连接的地址：端点本身和这次核验过的解析结果。单元测试改连本机回环上的模拟推送服务
/// （`push/mock.rs`），发布的程序里没有这条路。
async fn route(s: &AppState, url: &Url) -> anyhow::Result<(Url, Vec<SocketAddr>)> {
    #[cfg(test)]
    if let Some(mock) = s.push_mock.get() {
        return Ok((mock.join(url.path())?, Vec::new()));
    }
    let _ = s;
    let addrs = resolves(url)
        .await
        .map_err(|_| anyhow::anyhow!("推送端点 DNS 无效"))?;
    Ok((url.clone(), addrs))
}

async fn transmit(s: &AppState, r: &Row) -> anyhow::Result<Outcome> {
    let cfg = s.config();
    let vapid = key(s)?;
    let stamp = key_stamp(&vapid);
    let sealed = r
        .sealed
        .strip_prefix(&stamp)
        .ok_or_else(|| anyhow::anyhow!("推送订阅需要续订"))?;
    let subscription: Subscription = serde_json::from_str(&secret::decrypt(
        &cfg.runtime.data_dir,
        &format!("push:{}:{stamp}", r.dev),
        sealed,
    )?)?;
    let url = endpoint(&subscription.endpoint, &cfg.admin.push.allow_endpoint_hosts)
        .map_err(|_| anyhow::anyhow!("推送端点无效"))?;
    let (target, addrs) = route(s, &url).await?;
    let name = if cfg.admin.push.detail.as_deref() != Some("none") {
        r.instance
            .as_ref()
            .and_then(|id| s.store.get_instance(id).ok())
            .map(|i| i.name)
    } else {
        None
    };
    let mut payload =
        json!({"v":1, "kind":r.kind, "at":r.at, "count":r.count, "instance_id":r.instance});
    // 角标：需要处理的实例数，与管理页打开时的算法相同。
    let attention: i64 = s.store.conn().query_row(
        "SELECT COUNT(*) FROM instances WHERE archived=0 AND state IN ('error','paused')",
        (),
        |r| r.get(0),
    )?;
    payload["attention"] = json!(attention);
    if let Some(name) = name {
        payload["instance_name"] = json!(name);
    }
    let ttl =
        (chrono::DateTime::parse_from_rfc3339(&r.expiry)?.to_utc() - Utc::now()).num_seconds();
    if ttl <= 0 {
        return Ok(Outcome::NoRetry("推送已过期".into()));
    }
    let client = Client::new(vapid, &r.subject)?
        .with_ttl(Duration::from_secs(ttl as u64))
        .with_urgency(
            if matches!(r.kind.as_str(), "ask" | "attention" | "codex_blocked") {
                Urgency::High
            } else {
                Urgency::Normal
            },
        )
        .with_topic(
            sha256_hex(format!("{}:{}", r.instance.as_deref().unwrap_or(""), r.kind).as_bytes())
                [..32]
                .to_owned(),
        );
    let mut request = client.request(&subscription, &serde_json::to_vec(&payload)?)?;
    // 复用已签发的 VAPID 头；库生成的密文仍独立于身份头并为每条通知生成。
    if let Some(generated) = request
        .headers()
        .get(reqwest::header::AUTHORIZATION)
        .cloned()
    {
        let cache_key = (
            url.origin().ascii_serialization(),
            r.subject.clone(),
            client.public_key().to_owned(),
        );
        let mut cache = s.push_vapid.lock().unwrap_or_else(|p| p.into_inner());
        cache.retain(|_, (_, when)| when.elapsed() < Duration::from_secs(11 * 3600));
        if let Some((header, _)) = cache.get(&cache_key) {
            request
                .headers_mut()
                .insert(reqwest::header::AUTHORIZATION, header.clone());
        } else if cache.len() < 128 {
            cache.insert(cache_key, (generated, Instant::now()));
        }
    }
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .resolve_to_addrs(url.host_str().expect("validated"), &addrs)
        .build()?;
    let mut request: reqwest::Request = request.try_into()?;
    *request.url_mut() = target;
    let mut resp = match http.execute(request).await {
        Ok(r) => r,
        Err(e) if e.is_connect() => return Ok(Outcome::Retry(0)),
        Err(_) => return Ok(Outcome::NoRetry("推送回执未知".into())),
    };
    Ok(match resp.status().as_u16() {
        201 => Outcome::Accepted,
        404 | 410 => Outcome::Removed,
        429 => Outcome::Retry(
            resp.headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok())
                .unwrap_or(60),
        ),
        500..=599 => Outcome::Retry(0),
        status => {
            let mut body = Vec::new();
            while body.len() < 4096
                && let Ok(Some(part)) = resp.chunk().await
            {
                body.extend_from_slice(&part);
            }
            body.truncate(4096);
            rejected(status, &String::from_utf8_lossy(&body))
        }
    })
}

/// 不重试的拒绝。公钥与订阅时的不一致时，旧订阅不可能再用，删除。
fn rejected(status: u16, body: &str) -> Outcome {
    // Apple 的 reason，与 FCM 的说明文字。
    let mismatch = body.contains("VapidPkHashMismatch")
        || (body.contains("credentials")
            && body.contains("do not correspond to the credentials used to create"));
    match status {
        400 | 401 | 403 if mismatch => Outcome::Removed,
        400 => Outcome::NoRetry("推送服务认为请求无效（400）".into()),
        401 | 403 => Outcome::NoRetry(format!("推送服务没有通过本机的身份（{status}）")),
        413 => Outcome::NoRetry("推送内容过大（413）".into()),
        _ => Outcome::NoRetry(format!("推送服务拒绝请求（{status}）")),
    }
}

async fn send_next(s: &AppState) -> crate::db::Result<bool> {
    let Some(r) = claim(s)? else {
        return Ok(false);
    };
    let outcome = transmit(s, &r)
        .await
        .unwrap_or_else(|_| Outcome::NoRetry("无法生成或发送推送".into()));
    settle_send(&mut s.store.conn(), &r, outcome)?;
    Ok(true)
}

fn settle_send(conn: &mut Conn, r: &Row, outcome: Outcome) -> crate::db::Result<()> {
    let tx = conn.transaction()?;
    match outcome {
        Outcome::Accepted => {
            tx.execute(
                "UPDATE admin_push_devices SET last_accepted_at=?2,last_error=NULL WHERE id=?1",
                params![r.dev, ts(0)],
            )?;
            tx.execute(
                "UPDATE admin_push_queue SET state='accepted' WHERE device_id=?1 AND event_key=?2",
                params![r.dev, r.item],
            )?;
        }
        Outcome::Removed => {
            tx.execute("DELETE FROM admin_push_devices WHERE id=?1", [&r.dev])?;
        }
        Outcome::Retry(after) => {
            let delay = after
                .clamp(0, 86_400)
                .max(2u64.pow((r.attempts + 1).clamp(1, 10) as u32));
            tx.execute(
                "UPDATE admin_push_devices SET last_error='推送服务暂时不可用' WHERE id=?1",
                [&r.dev],
            )?;
            tx.execute("UPDATE admin_push_queue SET state='queued',due_at=?3,attempts=attempts+1 WHERE device_id=?1 AND event_key=?2", params![r.dev,r.item,ts(delay as i64)])?;
        }
        Outcome::NoRetry(reason) => {
            tx.execute(
                "UPDATE admin_push_devices SET last_error=?2 WHERE id=?1",
                params![r.dev, reason],
            )?;
            tx.execute(
                "UPDATE admin_push_queue SET state='failed' WHERE device_id=?1 AND event_key=?2",
                params![r.dev, r.item],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod mock;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_policy_is_explicit_and_dns_addresses_must_be_public() {
        for allowed in [
            "https://fcm.googleapis.com/example",
            "https://web.push.apple.com/a",
        ] {
            assert!(endpoint(allowed, &[]).is_ok());
        }
        for rejected in [
            "http://fcm.googleapis.com/a",
            "https://fcm.googleapis.com:9443/a",
            "https://fcm.googleapis.com.invalid/a",
            "https://x@fcm.googleapis.com/a",
            "https://127.0.0.1/a",
        ] {
            assert!(endpoint(rejected, &[]).is_err());
        }
        for rejected in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "::1",
            "::ffff:192.168.1.1",
            "fd00::1",
            "2001:db8::1",
        ] {
            assert!(!public(rejected.parse().unwrap()));
        }
    }

    #[test]
    fn console_queue_is_atomic_deduplicated_and_filtered() {
        let mut db = crate::db::open_in_memory().unwrap();
        db.execute(
            "INSERT INTO admin_push_devices(id,username,password_fp,device_name,endpoint_host,secret,subject,created_at,events)
             VALUES ('device','admin','fp','phone','test.invalid','sealed','mailto:test@example.invalid',?1,'reply,ask')",
            [ts(0)],
        ).unwrap();
        {
            let tx = db.transaction().unwrap();
            queue_console(&tx, 3, "inst-example", "reply").unwrap();
            drop(tx);
        }
        let tx = db.transaction().unwrap();
        queue_console(&tx, 4, "inst-example", "reply").unwrap();
        queue_console(&tx, 4, "inst-example", "reply").unwrap();
        queue_console(&tx, 5, "inst-example", "progress").unwrap();
        tx.commit().unwrap();
        let row = db
            .query_row("SELECT event_key,kind FROM admin_push_queue", (), |r| {
                Ok((r.get::<String>(0)?, r.get::<String>(1)?))
            })
            .unwrap();
        assert_eq!(row, ("console:4".into(), "reply".into()));
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM admin_push_queue", (), |r| r
                .get::<i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn interoperable_local_push_payload_has_no_business_text() {
        let receiver = webpush::UserAgent::generate();
        let sub = receiver.subscription("https://fcm.googleapis.com/a-dummy-endpoint");
        let sender = Client::new(VapidKey::generate(), "mailto:test@example.invalid")
            .unwrap()
            .with_ttl(Duration::from_secs(60))
            .with_topic("synthetic")
            .with_urgency(Urgency::High);
        let note = json!({"v": 1, "kind": "ask", "count": 1});
        let request = sender
            .request(&sub, &serde_json::to_vec(&note).unwrap())
            .unwrap();
        assert_eq!(request.headers()["content-encoding"], "aes128gcm");
        assert_eq!(request.headers()["ttl"], "60");
        assert_eq!(request.headers()["urgency"], "high");
        assert!(
            request.headers()["authorization"]
                .to_str()
                .unwrap()
                .starts_with("vapid ")
        );
        let restored: Value =
            serde_json::from_slice(&receiver.decrypt(request.body()).unwrap()).unwrap();
        assert_eq!(restored, note);
    }

    #[test]
    fn push_queue_claim_coalesces_and_tracks_acceptance() {
        let mut db = if let Ok(url) = std::env::var("AGENT_OS_TEST_PG_URL") {
            let _ =
                rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
            let schema = format!(
                "test_push_{}_{}",
                std::process::id(),
                Utc::now().timestamp_micros()
            );
            let ca = std::env::var_os("AGENT_OS_TEST_PG_CA_FILE").map(std::path::PathBuf::from);
            let settings = crate::db::PgSettings::new(
                &url,
                &schema,
                None,
                ca.as_deref(),
                Duration::from_secs(8),
            )
            .unwrap();
            crate::db::open(&crate::db::Target::Postgres(Box::new(settings))).unwrap()
        } else {
            crate::db::open_in_memory().unwrap()
        };
        db.execute(
            "INSERT INTO admin_push_devices(id,username,password_fp,device_name,endpoint_host,secret,subject,created_at,events)
             VALUES ('local','admin','fp','phone','test.invalid','sealed','mailto:test@example.invalid',?1,'reply,ask')",
            [ts(0)],
        ).unwrap();
        let tx = db.transaction().unwrap();
        queue_console(&tx, 1, "inst-a", "ask").unwrap();
        queue_console(&tx, 2, "inst-a", "ask").unwrap();
        tx.commit().unwrap();
        assert!(
            claim_queue(&mut db, Some("unknown-stamp:"), |_| false)
                .unwrap()
                .is_none()
        );
        let r = claim_queue(&mut db, None, |_| false).unwrap().unwrap();
        assert_eq!(r.count, 2);
        assert_eq!(r.kind, "ask");
        assert_eq!(r.item, "console:1");
        assert!(claim_queue(&mut db, None, |_| false).unwrap().is_none());
        settle_send(&mut db, &r, Outcome::Accepted).unwrap();
        let state: String = db
            .query_row(
                "SELECT state FROM admin_push_queue WHERE event_key='console:1'",
                (),
                |x| x.get(0),
            )
            .unwrap();
        assert_eq!(state, "accepted");
        let received: Option<String> = db
            .query_row(
                "SELECT last_accepted_at FROM admin_push_devices WHERE id='local'",
                (),
                |x| x.get(0),
            )
            .unwrap();
        assert!(received.is_some());
        queue_console(&db, 3, "inst-a", "ask").unwrap();
        assert!(claim_queue(&mut db, None, |_| false).unwrap().is_none());
        queue_console(&db, 4, "inst-b", "reply").unwrap();
        assert!(
            claim_queue(&mut db, None, |id| id == "inst-b")
                .unwrap()
                .is_none()
        );
        let state: String = db
            .query_row(
                "SELECT state FROM admin_push_queue WHERE event_key='console:4'",
                (),
                |x| x.get(0),
            )
            .unwrap();
        assert_eq!(state, "suppressed");
        // Distinct late reply for a different instance isn't silently suppressed.
        queue_console(&db, 5, "inst-c", "reply").unwrap();
        let r = claim_queue(&mut db, None, |_| false).unwrap().unwrap();
        settle_send(&mut db, &r, Outcome::Retry(60)).unwrap();
        assert!(claim_queue(&mut db, None, |_| false).unwrap().is_none());
    }

    /// 一小时里发满 30 条后，排队的事件并成一条汇总；每小时一条，之后的事件等名额。
    #[test]
    fn past_the_hourly_cap_one_summary_goes_out() {
        let fx = crate::testutil::fixture();
        let mut db = fx.store.conn();
        for dev in ["a", "b"] {
            db.execute(
                "INSERT INTO admin_push_devices(id,username,password_fp,device_name,endpoint_host,secret,subject,created_at,events)
                 VALUES (?1,'admin','fp','phone','test.invalid','sealed','mailto:test@example.invalid',?2,'reply,ask,attention')",
                params![dev, ts(0)],
            )
            .unwrap();
        }
        let states = |db: &Conn, state: &str| -> i64 {
            db.query_row(
                "SELECT COUNT(*) FROM admin_push_queue WHERE device_id='a' AND state=?1",
                [state],
                |r| r.get(0),
            )
            .unwrap()
        };
        for i in 0..29 {
            queue_console(&db, i, &format!("inst-{i}"), "reply").unwrap();
        }
        db.execute("DELETE FROM admin_push_queue WHERE device_id='b'", ())
            .unwrap();
        while let Some(r) = claim_queue(&mut db, None, |_| false).unwrap() {
            assert_eq!((r.kind.as_str(), r.count), ("reply", 1));
            settle_send(&mut db, &r, Outcome::Accepted).unwrap();
        }
        assert_eq!(states(&db, "accepted"), 29);
        // 测试通知单独限速，不占普通事件每小时的 30 条。
        db.execute(
            "INSERT INTO admin_push_queue(device_id,event_key,kind,at,due_at,expires_at)
             VALUES ('a','test:0','test',?1,?1,?2)",
            [ts(0), ts(60)],
        )
        .unwrap();
        let r = claim_queue(&mut db, None, |_| false).unwrap().unwrap();
        assert_eq!(r.kind, "test");
        settle_send(&mut db, &r, Outcome::Accepted).unwrap();

        // 第 30 条照常发，其余 5 条里正在看的和已恢复的不算，剩 3 条并成汇总。
        queue_console(&db, 100, "inst-x", "ask").unwrap();
        db.execute("DELETE FROM admin_push_queue WHERE device_id='b'", ())
            .unwrap();
        let r = claim_queue(&mut db, None, |_| false).unwrap().unwrap();
        assert_eq!((r.dev.as_str(), r.kind.as_str()), ("a", "ask"));
        settle_send(&mut db, &r, Outcome::Accepted).unwrap();
        for (out, inst, kind) in [
            (101, "inst-x", "ask"),
            (102, "inst-y", "reply"),
            (103, "inst-z", "ask"),
            (104, "inst-watched", "reply"),
        ] {
            queue_console(&db, out, inst, kind).unwrap();
        }
        queue_event(&db, "attention:gone", Some("inst-gone"), "attention").unwrap();
        db.execute("DELETE FROM admin_push_queue WHERE device_id='b'", ())
            .unwrap();
        let r = claim_queue(&mut db, None, |id| id == "inst-watched")
            .unwrap()
            .unwrap();
        assert_eq!((r.kind.as_str(), r.count, &r.instance), (SUMMARY, 3, &None));
        assert_eq!((states(&db, "merged"), states(&db, "suppressed")), (3, 2));
        // 暂时失败时重试的还是这一条。
        settle_send(&mut db, &r, Outcome::Retry(0)).unwrap();
        db.execute(
            "UPDATE admin_push_queue SET due_at=?1 WHERE kind='summary'",
            [ts(-1)],
        )
        .unwrap();
        let again = claim_queue(&mut db, None, |_| false).unwrap().unwrap();
        assert_eq!((&again.item, again.count, again.attempts), (&r.item, 3, 1));
        settle_send(&mut db, &again, Outcome::Accepted).unwrap();

        // 之后的事件等着，别的设备和测试通知不受影响。
        queue_console(&db, 105, "inst-w", "reply").unwrap();
        let r = claim_queue(&mut db, None, |_| false).unwrap().unwrap();
        assert_eq!(r.dev, "b");
        assert!(claim_queue(&mut db, None, |_| false).unwrap().is_none());
        db.execute(
            "INSERT INTO admin_push_queue(device_id,event_key,kind,at,due_at,expires_at)
             VALUES ('a','test:1','test',?1,?1,?2)",
            [ts(0), ts(60)],
        )
        .unwrap();
        let r = claim_queue(&mut db, None, |_| false).unwrap().unwrap();
        assert_eq!((r.dev.as_str(), r.kind.as_str()), ("a", "test"));

        // 一小时前的不再计数，空出名额后照常发送。
        db.execute(
            "UPDATE admin_push_queue SET last_attempt_at=?1 WHERE last_attempt_at IS NOT NULL",
            [ts(-3601)],
        )
        .unwrap();
        let r = claim_queue(&mut db, None, |_| false).unwrap().unwrap();
        assert_eq!((r.item.as_str(), r.kind.as_str()), ("console:105", "reply"));
    }

    #[test]
    fn rejections_say_why_and_a_changed_key_removes_the_device() {
        let apple = r#"{"reason":"VapidPkHashMismatch"}"#;
        let fcm = "the VAPID credentials in the authorization header do not correspond to \
                   the credentials used to create the subscriptions.";
        for (status, body) in [(400, apple), (403, apple), (401, fcm), (403, fcm)] {
            assert!(
                matches!(rejected(status, body), Outcome::Removed),
                "{status}"
            );
        }
        for (status, body) in [
            (400, r#"{"reason":"BadWebPushTopic"}"#),
            (403, r#"{"reason":"BadJwtToken"}"#),
            (401, "invalid credentials"),
            (413, apple),
            (302, ""),
        ] {
            match rejected(status, body) {
                Outcome::NoRetry(why) => assert!(why.contains(&status.to_string()), "{why}"),
                _ => panic!("{status} {body}"),
            }
        }
    }

    #[test]
    fn attention_is_dropped_once_the_instance_recovered() {
        let mut db = crate::db::open_in_memory().unwrap();
        db.execute(
            "INSERT INTO admin_push_devices(id,username,password_fp,device_name,endpoint_host,secret,subject,created_at,events)
             VALUES ('local','admin','fp','phone','test.invalid','sealed','mailto:test@example.invalid',?1,'attention')",
            [ts(0)],
        ).unwrap();
        for (id, state) in [("inst-a", "waiting"), ("inst-b", "error")] {
            db.execute(
                "INSERT INTO instances(id,state,workspace_id,prompt,config_rev,name,backend,model_connection,
                   model,auto_memory,runtime_applied,runtime_pending,created_at,updated_at)
                 VALUES (?1,?2,?1,'',1,?1,'native','c','m',0,'{}','{}',?3,?3)",
                params![id, state, ts(0)],
            )
            .unwrap();
        }
        queue_event(&db, "attention:a", Some("inst-a"), "attention").unwrap();
        assert!(claim_queue(&mut db, None, |_| false).unwrap().is_none());
        let state: String = db
            .query_row(
                "SELECT state FROM admin_push_queue WHERE event_key='attention:a'",
                (),
                |x| x.get(0),
            )
            .unwrap();
        assert_eq!(state, "suppressed", "已恢复的实例不再推送");
        queue_event(&db, "attention:b", Some("inst-b"), "attention").unwrap();
        let r = claim_queue(&mut db, None, |_| false).unwrap().unwrap();
        assert_eq!(r.item, "attention:b");
    }
}

//! 登录、会话与 CSRF（16、A38）。

use std::sync::Arc;

use crate::db::{OptionalExtension, params};
use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use super::guard::is_mutating;
use super::{ApiError, ApiResult, AppState, Body, ReqCtx, audit};
use crate::util::{fmt_time, now, parse_time, random_token, sha256_hex};

pub const SECURE_COOKIE: &str = "__Host-aos_session";
pub const PLAIN_COOKIE: &str = "aos_session";

const WINDOW_MIN: i64 = 15;
const ADDR_MAX_FAILURES: i64 = 10;
const ADDR_BLOCK_MIN: i64 = 15;
const USER_DELAY_FROM: i64 = 5;
const USER_DELAY_MAX_SECS: i64 = 30;

pub fn dummy_hash() -> String {
    hash_password("agent-os-dummy-password").expect("argon2 可用")
}

/// 生成 Argon2id 哈希（PHC 字符串），参数为 argon2 crate 的默认值 m=19 MiB、t=2、p=1。
pub fn hash_password(password: &str) -> anyhow::Result<String> {
    let mut salt = [0u8; 16];
    rand::fill(&mut salt[..]);
    let h: PasswordHash = Argon2::default()
        .hash_password_with_salt(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(h.to_string())
}

fn verify(hash: &str, password: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(h) => Argon2::default()
            .verify_password(password.as_bytes(), &h)
            .is_ok(),
        Err(_) => false,
    }
}

/// 已登录的管理员。修改请求同时校验 CSRF 令牌。
pub struct Authed {
    pub token_hash: String,
    pub username: String,
    pub ctx: ReqCtx,
}

impl Authed {
    /// 管理代码里的操作者（17）。
    pub fn actor(&self) -> crate::manage::Actor {
        crate::manage::Actor::Admin {
            session: self.token_hash.clone(),
            addr: self.ctx.client_ip.to_string(),
            username: self.username.clone(),
        }
    }
}

fn cookie_name(ctx: &ReqCtx) -> &'static str {
    if ctx.https {
        SECURE_COOKIE
    } else {
        PLAIN_COOKIE
    }
}

fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for v in headers.get_all(header::COOKIE) {
        let Ok(s) = v.to_str() else { continue };
        for part in s.split(';') {
            if let Some((k, v)) = part.trim().split_once('=')
                && k == name
            {
                return Some(v.to_string());
            }
        }
    }
    None
}

pub fn ctx_of(parts: &Parts) -> Result<ReqCtx, ApiError> {
    parts
        .extensions
        .get::<ReqCtx>()
        .cloned()
        .ok_or_else(|| ApiError::internal("缺少请求上下文"))
}

pub(super) fn not_configured(state: &AppState) -> ApiError {
    let cfg = state.config();
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "admin_not_configured",
        "未配置管理员账号。用 agent-os admin hash-password 生成哈希，写入配置文件的 [admin]，然后重新加载服务",
    )
    .with(json!({"problem": cfg.admin.credentials_problem}))
}

pub(super) struct SessionRow {
    token_hash: String,
    pub(super) csrf: String,
    username: String,
    created_at: String,
}

/// 按 Cookie 查找有效会话。无效会话顺便删除。
pub(super) fn current_session(
    state: &AppState,
    headers: &HeaderMap,
    ctx: &ReqCtx,
) -> Result<Option<SessionRow>, ApiError> {
    find_session(state, headers, ctx, true)
}

/// 会话是否仍然有效，不算作一次使用（长连接定时核对用）。
pub(super) fn session_alive(state: &AppState, headers: &HeaderMap, ctx: &ReqCtx) -> bool {
    matches!(find_session(state, headers, ctx, false), Ok(Some(_)))
}

fn find_session(
    state: &AppState,
    headers: &HeaderMap,
    ctx: &ReqCtx,
    touch: bool,
) -> Result<Option<SessionRow>, ApiError> {
    let cfg = state.config();
    let Some(cred) = cfg.admin.credentials.as_ref() else {
        return Ok(None);
    };
    let Some(token) = read_cookie(headers, cookie_name(ctx)) else {
        return Ok(None);
    };
    let token_hash = sha256_hex(token.as_bytes());
    let conn = state.store.conn();
    let row = conn
        .query_row(
            "SELECT csrf, password_fp, username, created_at, last_seen_at, secure FROM admin_sessions
             WHERE token_hash=?1",
            [&token_hash],
            |r| {
                Ok((
                    r.get::<String>(0)?,
                    r.get::<String>(1)?,
                    r.get::<String>(2)?,
                    r.get::<String>(3)?,
                    r.get::<String>(4)?,
                    r.get::<bool>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((csrf, fp, username, created, last_seen, secure)) = row else {
        return Ok(None);
    };
    let now_t = Utc::now();
    let idle = Duration::minutes(cfg.admin.session_idle_minutes as i64);
    let max = Duration::hours(cfg.admin.session_max_hours as i64);
    let valid = fp == cred.fingerprint
        && username == cred.username
        && secure == ctx.https
        && parse_time(&last_seen).is_some_and(|t| now_t - t < idle)
        && parse_time(&created).is_some_and(|t| now_t - t < max);
    if !valid {
        conn.execute(
            "DELETE FROM admin_sessions WHERE token_hash=?1",
            [&token_hash],
        )?;
        return Ok(None);
    }
    if touch && parse_time(&last_seen).is_some_and(|t| now_t - t > Duration::seconds(60)) {
        conn.execute(
            "UPDATE admin_sessions SET last_seen_at=?2 WHERE token_hash=?1",
            params![token_hash, fmt_time(now_t)],
        )?;
    }
    Ok(Some(SessionRow {
        token_hash,
        csrf,
        username,
        created_at: created,
    }))
}

impl FromRequestParts<Arc<AppState>> for Authed {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let ctx = ctx_of(parts)?;
        if state.config().admin.credentials.is_none() {
            return Err(not_configured(state));
        }
        let s = current_session(state, &parts.headers, &ctx)?.ok_or_else(|| {
            ApiError::new(StatusCode::UNAUTHORIZED, "unauthenticated", "请先登录")
        })?;
        if is_mutating(&parts.method) {
            let got = parts
                .headers
                .get("x-csrf-token")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !bool::from(got.as_bytes().ct_eq(s.csrf.as_bytes())) {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "csrf_failed",
                    "缺少或错误的 X-CSRF-Token",
                ));
            }
        }
        Ok(Authed {
            token_hash: s.token_hash,
            username: s.username,
            ctx,
        })
    }
}

/// 只读取请求上下文，不要求登录。
pub struct Ctx(pub ReqCtx);

impl FromRequestParts<Arc<AppState>> for Ctx {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        Ok(Ctx(ctx_of(parts)?))
    }
}

fn session_json(state: &AppState, s: Option<&SessionRow>) -> Value {
    let cfg = state.config();
    let configured = cfg.admin.credentials.is_some();
    match s {
        Some(s) => {
            let expires = parse_time(&s.created_at)
                .map(|t| fmt_time(t + Duration::hours(cfg.admin.session_max_hours as i64)));
            json!({
                "configured": true,
                "authenticated": true,
                "username": s.username,
                "csrf_token": s.csrf,
                "live": cfg.live.is_some(),
                "idle_timeout_minutes": cfg.admin.session_idle_minutes,
                "expires_at": expires,
            })
        }
        None => json!({
            "configured": configured,
            "authenticated": false,
            "problem": if configured { None } else { cfg.admin.credentials_problem.clone() },
        }),
    }
}

pub async fn get_session(
    State(state): State<Arc<AppState>>,
    Ctx(ctx): Ctx,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let s = current_session(&state, &headers, &ctx)?;
    if s.is_some() {
        super::pages::remember_origin(&state.store, &ctx);
    }
    Ok(Json(session_json(&state, s.as_ref())))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginReq {
    username: String,
    password: String,
}

struct Limit {
    failures: i64,
    window_start: String,
    next_allowed: Option<String>,
}

fn load_limit(state: &AppState, key: &str) -> Result<Option<Limit>, ApiError> {
    Ok(state
        .store
        .conn()
        .query_row(
            "SELECT failures, window_start, next_allowed FROM admin_login_failures WHERE key=?1",
            [key],
            |r| {
                Ok(Limit {
                    failures: r.get(0)?,
                    window_start: r.get(1)?,
                    next_allowed: r.get(2)?,
                })
            },
        )
        .optional()?)
}

/// 仍需等待的秒数。
fn wait_secs(l: &Option<Limit>) -> Option<i64> {
    let next = parse_time(l.as_ref()?.next_allowed.as_deref()?)?;
    let left = (next - Utc::now()).num_milliseconds();
    (left > 0).then(|| (left + 999) / 1000)
}

/// 记一次失败，返回本窗口内的失败次数。
fn add_failure(
    state: &AppState,
    key: &str,
    next: impl Fn(i64) -> Option<Duration>,
) -> Result<i64, ApiError> {
    let cur = load_limit(state, key)?;
    let now_t = Utc::now();
    let (failures, start) = match cur {
        Some(l)
            if parse_time(&l.window_start)
                .is_some_and(|t| now_t - t < Duration::minutes(WINDOW_MIN)) =>
        {
            (l.failures + 1, l.window_start)
        }
        _ => (1, fmt_time(now_t)),
    };
    let next_allowed = next(failures).map(|d| fmt_time(now_t + d));
    state.store.conn().execute(
        "INSERT INTO admin_login_failures (key, failures, window_start, next_allowed) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(key) DO UPDATE SET failures=?2, window_start=?3, next_allowed=?4",
        params![key, failures, start, next_allowed],
    )?;
    Ok(failures)
}

fn too_many(secs: i64) -> ApiError {
    let mut e = ApiError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
        "登录失败次数过多，请稍后再试",
    )
    .with(json!({"retry_after": secs}));
    e.headers.push((header::RETRY_AFTER, secs.to_string()));
    e
}

pub async fn login(
    State(state): State<Arc<AppState>>,
    Ctx(ctx): Ctx,
    Body(req): Body<LoginReq>,
) -> ApiResult<Response> {
    let cfg = state.config();
    let Some(cred) = cfg.admin.credentials.clone() else {
        return Err(not_configured(&state));
    };
    if req.username.len() > 256 || req.password.len() > 1024 {
        return Err(ApiError::bad_request("invalid_body", "用户名或密码过长"));
    }
    let addr_key = format!("addr:{}", ctx.client_ip);
    let user_key = format!("user:{}", req.username);
    if let Some(s) = wait_secs(&load_limit(&state, &addr_key)?) {
        audit::record(
            &state,
            &ctx,
            None,
            "login",
            None,
            "rate_limited",
            json!({"by": "address"}),
        );
        return Err(too_many(s));
    }
    if let Some(s) = wait_secs(&load_limit(&state, &user_key)?) {
        audit::record(
            &state,
            &ctx,
            None,
            "login",
            None,
            "rate_limited",
            json!({"by": "account"}),
        );
        return Err(too_many(s));
    }

    let user_ok = bool::from(req.username.as_bytes().ct_eq(cred.username.as_bytes()));
    let hash = if user_ok {
        cred.password_hash.clone()
    } else {
        state.dummy_hash.clone()
    };
    let password = req.password;
    let pw_ok = tokio::task::spawn_blocking(move || verify(&hash, &password))
        .await
        .map_err(ApiError::internal)?;

    if !(user_ok && pw_ok) {
        add_failure(&state, &addr_key, |n| {
            (n >= ADDR_MAX_FAILURES).then(|| Duration::minutes(ADDR_BLOCK_MIN))
        })?;
        add_failure(&state, &user_key, |n| {
            (n >= USER_DELAY_FROM).then(|| {
                let exp = (n - USER_DELAY_FROM).min(5) as u32;
                Duration::seconds((1i64 << exp).min(USER_DELAY_MAX_SECS))
            })
        })?;
        audit::record(&state, &ctx, None, "login", None, "failure", json!({}));
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "用户名或密码错误",
        ));
    }

    state
        .store
        .conn()
        .execute("DELETE FROM admin_login_failures WHERE key=?1", [&user_key])?;
    let token = random_token(32);
    let token_hash = sha256_hex(token.as_bytes());
    let csrf = random_token(32);
    let ts = now();
    state.store.conn().execute(
        "INSERT INTO admin_sessions (token_hash, csrf, password_fp, username, created_at, last_seen_at,
           source_addr, secure) VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7)",
        params![
            token_hash,
            csrf,
            cred.fingerprint,
            cred.username,
            ts,
            ctx.client_ip.to_string(),
            ctx.https
        ],
    )?;
    audit::record(
        &state,
        &ctx,
        Some(&token_hash),
        "login",
        None,
        "success",
        json!({}),
    );
    let row = SessionRow {
        token_hash,
        csrf,
        username: cred.username.clone(),
        created_at: ts,
    };
    super::pages::remember_origin(&state.store, &ctx);
    let max_age = cfg.admin.session_max_hours * 3600;
    let mut cookie = format!(
        "{}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age}",
        cookie_name(&ctx)
    );
    if ctx.https {
        cookie.push_str("; Secure");
    }
    let mut resp = Json(session_json(&state, Some(&row))).into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).map_err(ApiError::internal)?,
    );
    Ok(resp)
}

#[derive(serde::Deserialize)]
pub struct LogoutQuery {
    push_device: Option<String>,
}

pub async fn logout(
    State(state): State<Arc<AppState>>,
    a: Authed,
    axum::extract::Query(q): axum::extract::Query<LogoutQuery>,
) -> ApiResult<Response> {
    {
        let mut db = state.store.conn();
        let tx = db.transaction()?;
        if let Some(device) = q.push_device {
            tx.execute(
                "DELETE FROM admin_push_devices WHERE id=?1 AND username=?2",
                params![device, a.username],
            )?;
        }
        tx.execute(
            "DELETE FROM admin_sessions WHERE token_hash=?1",
            [&a.token_hash],
        )?;
        tx.commit()?;
    }
    audit::record(
        &state,
        &a.ctx,
        Some(&a.token_hash),
        "logout",
        None,
        "success",
        json!({}),
    );
    let mut cookie = format!(
        "{}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0",
        cookie_name(&a.ctx)
    );
    if a.ctx.https {
        cookie.push_str("; Secure");
    }
    let mut resp = StatusCode::NO_CONTENT.into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).map_err(ApiError::internal)?,
    );
    Ok(resp)
}

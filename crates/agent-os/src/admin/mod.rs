//! 管理端 HTTP 服务（16）。

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{FromRequest, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::config::Config;
use crate::lifecycle::Lifecycle;
use crate::manage::Control;
use crate::store::{Store, StoreError};

mod assets;
mod audit;
mod auth;
mod codex;
mod guard;
mod im;
mod instances;
pub(crate) mod live;
mod memory_api;
mod nodes;
pub mod pages;
pub(crate) mod push;
mod split;
pub(crate) mod timeline;
pub(crate) mod validate;

pub use auth::hash_password;
pub use guard::{ListenerInfo, ReqCtx};

pub struct AppState {
    pub store: Arc<Store>,
    pub life: Arc<Lifecycle>,
    /// 与宿主接口共用的管理代码（17）。
    pub ctl: Arc<Control>,
    /// 用户名错误时用来校验的哈希，使两种失败耗时相同。
    dummy_hash: String,
    push_presence: push::Presence,
    push_vapid: push::VapidCache,
    /// 单元测试里的模拟推送服务。
    #[cfg(test)]
    push_mock: std::sync::OnceLock<reqwest::Url>,
}

impl AppState {
    pub fn new(ctl: Arc<Control>) -> Arc<Self> {
        Arc::new(Self {
            store: ctl.store.clone(),
            life: ctl.life.clone(),
            ctl,
            dummy_hash: auth::dummy_hash(),
            push_presence: Default::default(),
            push_vapid: Default::default(),
            #[cfg(test)]
            push_mock: Default::default(),
        })
    }

    pub fn config(&self) -> Arc<Config> {
        self.ctl.config()
    }

    /// 重新加载后替换配置。密码哈希变化时删除旧会话。
    pub fn replace_config(&self, cfg: Config) {
        let fp = cfg
            .admin
            .credentials
            .as_ref()
            .map(|c| c.fingerprint.clone());
        self.ctl.set_config(cfg);
        if let Some(p) = self.ctl.pages() {
            p.apply(false);
        }
        push::prune(self);
        let conn = self.store.conn();
        let res = match fp {
            Some(fp) => conn.execute("DELETE FROM admin_sessions WHERE password_fp != ?1", [fp]),
            None => conn.execute("DELETE FROM admin_sessions", ()),
        };
        if let Err(e) = res {
            tracing::warn!("清理会话失败：{e}");
        }
    }
}

/// 管理端路由。每个监听器另外通过 `Extension<ListenerInfo>` 注明是否 TLS。
pub fn router(state: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/live", get(live::upgrade))
        .route(
            "/session",
            get(auth::get_session)
                .post(auth::login)
                .delete(auth::logout),
        )
        .route("/push", get(push::info).post(push::subscribe))
        .route("/push/presence", post(push::presence))
        .route(
            "/push/subscriptions",
            get(push::subscriptions).post(push::subscribe),
        )
        .route(
            "/push/subscriptions/{id}",
            axum::routing::patch(push::patch).delete(push::remove),
        )
        .route("/push/subscriptions/{id}/test", post(push::test_send))
        .route("/push/devices/{id}", put(push::update).delete(push::remove))
        .route("/push/devices/{id}/test", post(push::test_send))
        .route("/meta", get(instances::meta))
        .route("/instances", get(instances::list).post(instances::create))
        .route(
            "/instances/{id}",
            get(instances::detail).patch(instances::patch),
        )
        .route("/instances/{id}/operations", post(instances::operate))
        .route("/operations/{op}", get(instances::operation))
        .route(
            "/instances/{id}/prompt-preview",
            get(instances::prompt_preview),
        )
        .route("/instances/{id}/timeline", get(timeline::timeline))
        .route("/instances/{id}/stream", get(timeline::stream))
        .route("/instances/{id}/messages", post(timeline::send_message))
        .route("/instances/{id}/jobs", get(timeline::jobs))
        .route(
            "/instances/{id}/jobs/{job}/output",
            get(timeline::job_output),
        )
        .route(
            "/instances/{id}/jobs/{job}/cancel",
            post(timeline::cancel_job),
        )
        .route("/instances/{id}/memory", get(memory_api::listing))
        .route(
            "/instances/{id}/workspace/usage",
            get(memory_api::workspace_usage),
        )
        .route("/instances/{id}/memory/snapshot", get(memory_api::snapshot))
        .route("/instances/{id}/memory/tidy", post(memory_api::tidy))
        .route(
            "/instances/{id}/memory/agents",
            get(memory_api::read_agents).put(memory_api::write_agents),
        )
        .route(
            "/instances/{id}/memory/index",
            get(memory_api::read_index).put(memory_api::write_index),
        )
        .route(
            "/instances/{id}/memory/entries/{name}",
            get(memory_api::read_entry)
                .put(memory_api::write_entry)
                .delete(memory_api::delete_entry),
        )
        .route("/audit", get(audit::list))
        .route("/instances/{id}/manage", put(instances::set_manager))
        .route(
            "/instances/{id}/config-revisions",
            get(instances::revisions),
        )
        .route(
            "/instances/{id}/config-revisions/{rev}/restore",
            post(instances::restore_revision),
        )
        .route("/instances/{id}/unarchive", post(instances::unarchive))
        .route("/instances/{id}/memory/versions", get(memory_api::versions))
        .route("/peer-pauses", get(instances::peer_pauses))
        .route("/peer-pauses/resume", post(instances::resume_peers))
        .route(
            "/codex/accounts",
            get(codex::list_accounts).post(codex::create_account),
        )
        .route(
            "/codex/accounts/{id}",
            get(codex::account).delete(codex::delete_account),
        )
        .route("/codex/accounts/{id}/login", post(codex::login))
        .route("/codex/accounts/{id}/logout", post(codex::logout))
        // 兼容 16 的账号和邀请地址，与管理页共用鉴权和处理逻辑。
        .route(
            "/accounts",
            get(codex::list_accounts).post(codex::create_account),
        )
        .route(
            "/accounts/{id}/login",
            post(codex::login).delete(codex::logout),
        )
        .route(
            "/node-invitations",
            get(nodes::invites).post(nodes::create_invite),
        )
        .route("/node-invitations/{id}/claim", post(nodes::claim_invite))
        .route(
            "/node-invitations/{id}",
            axum::routing::delete(nodes::revoke_invite),
        )
        .route("/im/entries", get(im::entries).post(im::create_entry))
        .route(
            "/im/entries/{name}",
            put(im::update_entry).delete(im::delete_entry),
        )
        .route("/im/chats", get(im::chats))
        .route(
            "/im/chats/{entry}/{key}/binding",
            put(im::bind).delete(im::unbind),
        )
        .route(
            "/im/chats/{entry}/{key}/operators",
            get(im::operators).put(im::set_operators),
        )
        .route("/im/rejections", get(im::rejections))
        .route("/im/names/{entry}", get(im::names).put(im::set_names))
        .route("/instances/{id}/attachments/{digest}", get(im::attachment))
        .route("/nodes", get(nodes::list))
        .route("/nodes/{id}", get(nodes::get).patch(nodes::rename))
        .route("/nodes/{id}/revoke", post(nodes::revoke))
        .route(
            "/nodes/{id}/hardware",
            get(nodes::hardware).post(nodes::enable_hardware),
        )
        .route(
            "/hardware/{hw}",
            axum::routing::patch(nodes::update_hardware).delete(nodes::disable_hardware),
        )
        .route(
            "/hardware/{hw}/grants/{instance}",
            put(nodes::grant_hardware).delete(nodes::revoke_hardware),
        )
        .route(
            "/instances/{id}/ports/{target}",
            axum::routing::delete(instances::close_port),
        )
        .route("/instances/{id}/hardware", get(nodes::instance_hardware))
        .route("/hardware/{hw}/activity", get(nodes::hardware_activity))
        .route("/hardware/{hw}/eject", post(nodes::eject_hardware))
        .route("/nodes/{id}/usbip/list", post(nodes::list_usbip_devices))
        .route("/nodes/{id}/usbip", post(nodes::add_usbip_source))
        .route(
            "/usbip/{source}",
            axum::routing::delete(nodes::remove_usbip_source),
        )
        .route(
            "/node-invites",
            get(nodes::invites).post(nodes::create_invite),
        )
        .route("/node-invites/{id}/claim", post(nodes::claim_invite))
        .route("/node-invites/{id}/revoke", post(nodes::revoke_invite))
        .route(
            "/node-endpoints",
            get(nodes::endpoints).put(nodes::set_endpoints),
        )
        .route("/instances/{id}/backend", get(codex::backend))
        .route(
            "/instances/{id}/backend/sessions/{sid}/events",
            get(codex::events),
        )
        .route("/instances/{id}/backend/interrupt", post(codex::interrupt))
        .fallback(|| async { ApiError::not_found() });
    // 节点的 WSS 入口不经过 16 的来源检查（19）。
    let node = Router::new().route("/node/v1/connect", get(nodes::connect));
    Router::new()
        .nest("/api", api)
        .fallback(assets::serve)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            guard::guard,
        ))
        .merge(node)
        .with_state(state)
}

/// 统一的错误响应：`{"error": code, "message": ..., ...}`。
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub extra: Option<Box<Value>>,
    pub headers: Vec<(axum::http::HeaderName, String)>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            extra: None,
            headers: Vec::new(),
        }
    }

    pub fn with(mut self, extra: Value) -> Self {
        self.extra = Some(Box::new(extra));
        self
    }

    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "不存在")
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    pub fn internal(e: impl std::fmt::Display) -> Self {
        tracing::error!("内部错误：{e}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "服务内部错误",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({"error": self.code, "message": self.message});
        if let Some(Value::Object(extra)) = self.extra.map(|v| *v)
            && let Value::Object(b) = &mut body
        {
            b.extend(extra);
        }
        let mut resp = (self.status, Json(body)).into_response();
        for (k, v) in self.headers {
            if let Ok(v) = v.parse() {
                resp.headers_mut().insert(k, v);
            }
        }
        resp
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound => ApiError::not_found(),
            StoreError::Conflict(m) => ApiError::conflict("conflict", m),
            StoreError::Invalid(m) => ApiError::bad_request("invalid", m),
            other => ApiError::internal(other),
        }
    }
}

impl From<crate::db::DbError> for ApiError {
    fn from(e: crate::db::DbError) -> Self {
        ApiError::internal(e)
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

/// JSON 请求体。拒绝未知字段和格式错误，统一返回 400。
pub struct Body<T>(pub T);

impl<S, T> FromRequest<S> for Body<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(Body(v)),
            Err(e) => Err(ApiError::bad_request("invalid_body", e.body_text())),
        }
    }
}

/// 在 `listener` 上提供管理端服务。`tls` 为 `None` 时为明文。
pub async fn serve(
    listener: std::net::TcpListener,
    tls: Option<axum_server::tls_rustls::RustlsConfig>,
    app: Router,
    handle: axum_server::Handle<SocketAddr>,
    hub: Option<Arc<crate::node::hub::NodeHub>>,
) -> std::io::Result<()> {
    let local = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let app = app.layer(axum::Extension(ListenerInfo {
        tls: tls.is_some(),
        local,
    }));
    let svc = app.into_make_service_with_connect_info::<SocketAddr>();
    match tls {
        Some(cfg) => {
            axum_server::from_tcp(listener)?
                .acceptor(split::SplitAcceptor { tls: cfg, hub })
                .handle(handle)
                .serve(svc)
                .await
        }
        None => {
            axum_server::from_tcp(listener)?
                .handle(handle)
                .serve(svc)
                .await
        }
    }
}

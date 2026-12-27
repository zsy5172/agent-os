//! 执行节点的管理端接口（18）。业务逻辑在 `manage::nodes`。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use serde_json::Value;

use super::auth::Authed;
use super::{ApiResult, AppState, Body};

pub async fn list(State(state): State<Arc<AppState>>, a: Authed) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.nodes(&a.actor())?))
}

#[derive(serde::Deserialize)]
pub struct NodeQuery {
    #[serde(default)]
    machine: bool,
}

pub async fn get(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    Query(q): Query<NodeQuery>,
) -> ApiResult<Json<Value>> {
    let node = state.ctl.node(&a.actor(), &id)?;
    if !q.machine {
        return Ok(Json(node));
    }
    // 仅在查看资源时发起实时查询。节点列表轮询、撤销确认无需等待远端。
    let mut nodes = state.ctl.with_machines(vec![node]).await?;
    Ok(Json(nodes.pop().ok_or_else(super::ApiError::not_found)?))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameBody {
    name: String,
}

pub async fn rename(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    Body(b): Body<RenameBody>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.rename_node(&a.actor(), &id, &b.name)?))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointsBody {
    endpoints: Vec<String>,
}

pub async fn invites(State(state): State<Arc<AppState>>, a: Authed) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.node_invites(&a.actor())?))
}

pub async fn create_invite(
    State(state): State<Arc<AppState>>,
    a: Authed,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.create_node_invite(&a.actor(), None).await?))
}

pub async fn claim_invite(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.claim_node_invite(&a.actor(), &id)?))
}

pub async fn revoke_invite(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.revoke_node_invite(&a.actor(), &id)?))
}

pub async fn endpoints(State(state): State<Arc<AppState>>, a: Authed) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.node_endpoints(&a.actor())?))
}

pub async fn set_endpoints(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Body(b): Body<EndpointsBody>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.set_node_endpoints(&a.actor(), b.endpoints)?))
}

pub async fn revoke(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.revoke_node(&a.actor(), &id)?))
}

/// `GET /node/v1/connect`：WSS 入口（19）。在 16 的来源检查之外，不读 Cookie。
pub async fn connect(
    State(state): State<Arc<AppState>>,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(hub) = state.ctl.node_hub().cloned() else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };
    let Some(permit) = hub.permit() else {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.max_message_size(crate::node::ws::MAX_MESSAGE)
        .max_frame_size(crate::node::ws::MAX_MESSAGE)
        .on_upgrade(move |socket| async move {
            let io = crate::node::ws::WsIo::<_, axum::extract::ws::Message>::new(socket);
            hub.serve_io(io, permit);
        })
}

// ---- 硬件（24）----

pub async fn hardware(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.node_hardware(&a.actor(), &id)?))
}

pub async fn enable_hardware(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    Body(b): Body<Value>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.enable_hardware(&a.actor(), &id, &b).await?))
}

pub async fn update_hardware(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(hw): Path<String>,
    Body(b): Body<Value>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.update_hardware(&a.actor(), &hw, &b)?))
}

pub async fn disable_hardware(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(hw): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.disable_hardware(&a.actor(), &hw)?))
}

pub async fn grant_hardware(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path((hw, instance)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.grant_hardware(
        &a.actor(),
        &hw,
        &instance,
    )?))
}

pub async fn revoke_hardware(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path((hw, instance)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.revoke_hardware(
        &a.actor(),
        &hw,
        &instance,
    )?))
}

pub async fn instance_hardware(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.instance_hardware(&a.actor(), &id)?))
}

pub async fn hardware_activity(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(hw): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.hardware_activity(&a.actor(), &hw).await?))
}

pub async fn eject_hardware(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(hw): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.eject_hardware(&a.actor(), &hw).await?))
}

pub async fn list_usbip_devices(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    Body(b): Body<Value>,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        state.ctl.list_usbip_devices(&a.actor(), &id, &b).await?,
    ))
}

pub async fn add_usbip_source(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    Body(b): Body<Value>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.add_usbip_source(&a.actor(), &id, &b).await?))
}

pub async fn remove_usbip_source(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(source): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.remove_usbip_source(&a.actor(), &source)?))
}

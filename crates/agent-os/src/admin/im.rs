//! 即时消息入口的管理端接口（22）。业务逻辑在 `manage::im`。

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use serde_json::Value;

use super::auth::Authed;
use super::{ApiResult, AppState, Body};
use crate::manage::im::{Binding, EntryPatch, NewEntry};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntryQuery {
    #[serde(default)]
    entry: Option<String>,
}

pub async fn entries(State(s): State<Arc<AppState>>, a: Authed) -> ApiResult<Json<Value>> {
    Ok(Json(s.ctl.im_entries(&a.actor())?))
}

pub async fn create_entry(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Body(b): Body<NewEntry>,
) -> ApiResult<Json<Value>> {
    Ok(Json(s.ctl.create_im_entry(&a.actor(), b)?))
}

pub async fn update_entry(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path(name): Path<String>,
    Body(b): Body<EntryPatch>,
) -> ApiResult<Json<Value>> {
    Ok(Json(s.ctl.update_im_entry(&a.actor(), &name, b)?))
}

pub async fn delete_entry(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(s.ctl.delete_im_entry(&a.actor(), &name)?))
}

pub async fn chats(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Query(q): Query<EntryQuery>,
) -> ApiResult<Json<Value>> {
    Ok(Json(s.ctl.im_chats(&a.actor(), q.entry.as_deref())?))
}

pub async fn bind(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path((entry, key)): Path<(String, String)>,
    Body(b): Body<Binding>,
) -> ApiResult<Json<Value>> {
    Ok(Json(s.ctl.bind_im_chat(&a.actor(), &entry, &key, b)?))
}

pub async fn unbind(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path((entry, key)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    Ok(Json(s.ctl.unbind_im_chat(&a.actor(), &entry, &key)?))
}

pub async fn operators(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path((entry, key)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    Ok(Json(s.ctl.im_operators(&a.actor(), &entry, &key)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorsBody {
    user_ids: Vec<String>,
}

pub async fn set_operators(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path((entry, key)): Path<(String, String)>,
    Body(b): Body<OperatorsBody>,
) -> ApiResult<Json<Value>> {
    Ok(Json(s.ctl.set_im_operators(
        &a.actor(),
        &entry,
        &key,
        b.user_ids,
    )?))
}

pub async fn rejections(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Query(q): Query<EntryQuery>,
) -> ApiResult<Json<Value>> {
    Ok(Json(s.ctl.im_rejections(&a.actor(), q.entry.as_deref())?))
}

pub async fn names(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path(entry): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(s.ctl.im_names(&a.actor(), &entry)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamesBody {
    /// 平台用户 ID → 称呼。
    names: BTreeMap<String, String>,
}

pub async fn set_names(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path(entry): Path<String>,
    Body(b): Body<NamesBody>,
) -> ApiResult<Json<Value>> {
    Ok(Json(s.ctl.set_im_names(
        &a.actor(),
        &entry,
        b.names.into_iter().collect(),
    )?))
}

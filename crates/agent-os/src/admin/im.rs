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

/// 以 `name` 下载的 `Content-Disposition`。
fn download(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || ".-_".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b".-_".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

/// `GET /api/instances/{id}/attachments/{digest}`：读取附件原件。来信的附件按文件头判断为
/// 四种图片的以固定 MIME 内联返回，其他类型以下载返回（22）；`agent attach` 的附件，图片和
/// 音频内联，PDF 下载（23）。
pub async fn attachment(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path((id, digest)): Path<(String, String)>,
) -> ApiResult<axum::response::Response> {
    use axum::http::header;
    use axum::response::IntoResponse;
    // Access is scoped to an attachment referenced by this exact instance.
    if let Some((mime, path)) = s.store.native_media_info(&id, &digest)? {
        let disposition = match crate::media::Kind::of_mime(&mime) {
            Some(crate::media::Kind::Pdf) => {
                let name = path.rsplit('/').next().unwrap_or_default();
                let pdf = name.to_ascii_lowercase().ends_with(".pdf");
                download(&format!("{name}{}", if pdf { "" } else { ".pdf" }))
            }
            Some(_) => "inline".to_string(),
            None => return Err(super::ApiError::not_found()),
        };
        let bytes = s.store.native_media(&digest)?.ok_or_else(|| {
            super::ApiError::new(axum::http::StatusCode::GONE, "purged", "原件不可用")
        })?;
        return Ok((
            [
                (header::CONTENT_TYPE, mime),
                (header::CONTENT_DISPOSITION, disposition),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
                (header::CONTENT_SECURITY_POLICY, "sandbox".to_string()),
                (
                    header::HeaderName::from_static("cross-origin-resource-policy"),
                    "same-origin".to_string(),
                ),
                (header::CACHE_CONTROL, "private, no-store".to_string()),
            ],
            bytes,
        )
            .into_response());
    }
    let (mime, name) = s.ctl.im_attachment(&a.actor(), &id, &digest)?;
    let path = crate::im::attach::stored_path(s.store.data_dir(), &digest);
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| super::ApiError::new(axum::http::StatusCode::GONE, "purged", "原件已过期"))?;
    let thumb = crate::im::attach::is_thumbnail_image(&mime);
    let ctype = if thumb {
        mime.clone()
    } else {
        "application/octet-stream".to_string()
    };
    let disposition = if thumb {
        "inline".to_string()
    } else {
        download(&name)
    };
    Ok((
        [
            (header::CONTENT_TYPE, ctype),
            (header::CONTENT_DISPOSITION, disposition),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (header::CONTENT_SECURITY_POLICY, "sandbox".to_string()),
            (header::CACHE_CONTROL, "private, no-store".to_string()),
        ],
        bytes,
    )
        .into_response())
}

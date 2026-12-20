//! 静态资源。带 `embed-web` 特性时嵌入 `web/dist`，否则显示说明页。

use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};

#[cfg(feature = "embed-web")]
#[derive(rust_embed::Embed)]
#[folder = "../../web/dist"]
struct Dist;

#[cfg(feature = "embed-web")]
pub async fn serve(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let (file, name) = match Dist::get(path) {
        Some(f) if !path.is_empty() => (f, path.to_string()),
        _ if path == "sw.js"
            || path == "manifest.webmanifest"
            || path.starts_with("assets/")
            || path.starts_with("icons/") =>
        {
            return StatusCode::NOT_FOUND.into_response();
        }
        _ => match Dist::get("index.html") {
            Some(f) => (f, "index.html".to_string()),
            None => return placeholder(),
        },
    };
    let mime = if name == "manifest.webmanifest" {
        "application/manifest+json".parse().expect("manifest MIME")
    } else {
        mime_guess::from_path(&name).first_or_octet_stream()
    };
    let mut resp = (StatusCode::OK, file.data.into_owned()).into_response();
    if let Ok(v) = HeaderValue::from_str(mime.as_ref()) {
        resp.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    let cache = if name.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    resp
}

#[cfg(not(feature = "embed-web"))]
pub async fn serve(_uri: Uri) -> Response {
    placeholder()
}

const PLACEHOLDER: &str = "<!doctype html>
<html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><title>Agent OS</title></head>
<body><h1>Agent OS 管理端</h1>
<p>前端未构建。本二进制不含网页，接口在 <code>/api</code> 下照常可用。</p>
<p>构建前端后用 <code>cargo build --features embed-web</code> 重新编译。</p>
</body></html>
";

fn placeholder() -> Response {
    let mut resp = (StatusCode::OK, PLACEHOLDER).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

//! Claude Messages 通过官方 SDK 发出。使用自定义请求保留兼容网关的字段和原样重放的内容。

use anthropic::{CallError, Client};
use serde_json::Value;
use tracing::instrument::WithSubscriber;

use super::{HttpResponse, ProviderError, REQUEST_TIMEOUT};

pub(super) async fn send(
    http: reqwest::Client,
    base: &str,
    key: &str,
    body: &Value,
) -> Result<HttpResponse, ProviderError> {
    // 连接的 base 已含版本路径。SDK 0.5 的 api_key() 会发送 Bearer，原协议需要 x-api-key。
    let client = Client::builder()
        .base_url(base)
        .without_auth()
        .http_client(http)
        .timeout(REQUEST_TIMEOUT)
        .max_redirects(0)
        .max_retries(0)
        .build()
        .map_err(|_| ProviderError::Fatal("Anthropic 客户端配置无效".into()))?;
    let result = client
        .post::<Value>("/messages")
        .header("x-api-key", key)
        .header("anthropic-version", "2023-06-01")
        .json_body(body)
        .raw()
        // SDK 在 trace 级别记录请求和错误正文，其中可能有附件或服务回显的密钥。
        .with_subscriber(tracing::Dispatch::none())
        .await;
    let retryable = |message: &str| ProviderError::Retryable {
        message: message.to_owned(),
        retry_after: None,
    };
    match result {
        Ok(response) => Ok(HttpResponse {
            status: response.status(),
            headers: response.headers().clone(),
            text: response
                .text()
                .await
                .map_err(|_| retryable("读取 Anthropic 响应失败"))?,
        }),
        // 由上层统一处理额度、Retry-After、附件拒绝、原样重放失败和脱敏。
        Err(CallError::Api(e)) => Ok(HttpResponse {
            status: e.status(),
            headers: e.headers().clone(),
            text: e.raw_body().to_owned(),
        }),
        Err(CallError::Connection(_)) => Err(retryable("连接 Anthropic 服务失败")),
        Err(CallError::Timeout(_)) => Err(retryable("Anthropic 请求超时")),
        Err(_) => Err(ProviderError::Fatal("Anthropic 请求或响应无效".into())),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    use serde_json::json;

    use super::*;

    fn http() -> reqwest::Client {
        let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn gateway_keeps_path_auth_body_and_errors_without_retrying() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/gateway/v1", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let received = calls.clone();
        let app = Router::new().route(
            "/gateway/v1/messages",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let i = received.fetch_add(1, Ordering::Relaxed);
                async move {
                    assert_eq!(headers["x-api-key"], "mock-key");
                    assert!(!headers.contains_key("authorization"));
                    assert_eq!(headers["anthropic-version"], "2023-06-01");
                    assert_eq!(body, json!({"model": "mock", "extra": {"gateway": true}}));
                    match i {
                        0 => (
                            StatusCode::OK,
                            [("retry-after", "0")],
                            r#"{"extra":"kept"}"#,
                        ),
                        1 => (
                            StatusCode::TOO_MANY_REQUESTS,
                            [("retry-after", "9")],
                            r#"{"error":{"code":"insufficient_quota"}}"#,
                        ),
                        _ => (
                            StatusCode::BAD_GATEWAY,
                            [("retry-after", "0")],
                            "upstream unavailable",
                        ),
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = http();
        let body = json!({"model": "mock", "extra": {"gateway": true}});
        let request = || send(client.clone(), &base, "mock-key", &body);
        let ok = request().await.unwrap();
        assert_eq!(ok.status, StatusCode::OK);
        assert_eq!(ok.text, r#"{"extra":"kept"}"#);
        let limited = request().await.unwrap();
        assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.headers["retry-after"], "9");
        assert_eq!(limited.text, r#"{"error":{"code":"insufficient_quota"}}"#);
        let failed = request().await.unwrap();
        assert_eq!(failed.status, StatusCode::BAD_GATEWAY);
        assert_eq!(failed.text, "upstream unavailable");
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        server.abort();
    }

    #[tokio::test]
    async fn invalid_key_is_not_echoed() {
        let result = send(http(), "http://127.0.0.1:1/v1", "private\nkey", &json!({})).await;
        assert!(
            matches!(result, Err(ProviderError::Fatal(message)) if !message.contains("private"))
        );
    }
}

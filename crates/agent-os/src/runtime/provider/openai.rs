//! Chat Completions 和 Responses 共用 SDK。用 BYOT 保留中转服务的扩展字段和原生推理项。

use async_openai::types::{chat, responses};
use async_openai::{
    Client, config::OpenAIConfig, error::OpenAIError, middleware::HttpRequestFactory,
};
use serde_json::{Value, json};
use tracing::instrument::WithSubscriber;

use super::{ChatRequest, HttpResponse, ProviderError, ProviderKind, without_url};

/// 两个接口的工具封装由 SDK 定义，脚本和调用策略保持一致。
pub(super) fn register_bash(body: &mut Value, kind: ProviderKind) {
    let name = super::TOOL.into();
    let description = Some(super::TOOL_DESCRIPTION.into());
    let parameters = Some(super::tool_parameters());
    body["tools"] = match kind {
        ProviderKind::Openai => json!([chat::ChatCompletionTools::Function(
            chat::ChatCompletionTool {
                function: chat::FunctionObject {
                    name,
                    description,
                    parameters,
                    ..Default::default()
                },
            }
        )]),
        ProviderKind::Responses => json!([responses::Tool::Function(responses::FunctionTool {
            name,
            description,
            parameters,
            ..Default::default()
        })]),
        ProviderKind::Anthropic => unreachable!(),
    };
    body["tool_choice"] = json!("auto");
    body["parallel_tool_calls"] = json!(false);
}

/// 在 SDK 把非 2xx 响应转成 API 错误前保留状态、Retry-After 和原始错误体。
#[derive(Debug, thiserror::Error)]
#[error("模型服务返回 HTTP 错误")]
struct HttpError(reqwest::Response);

impl super::Client {
    pub(super) async fn openai(
        &self,
        http: reqwest::Client,
        base: &str,
        key: &str,
        conn: &super::ModelConnection,
        body: Value,
        req: &ChatRequest,
    ) -> Result<Value, ProviderError> {
        // OpenAIConfig 的默认值取自进程环境。连接之间不能共用组织、项目或凭据。
        let config = OpenAIConfig::new()
            .with_api_base(base)
            .with_api_key(key)
            .with_org_id("")
            .with_project_id("");
        // SDK 的默认重试会与模型循环的重试和附件降级叠加。每次只发一个请求。
        let client = Client::build(http.clone(), config).with_http_service(tower::service_fn(
            move |factory: HttpRequestFactory| {
                let http = http.clone();
                async move {
                    let response = http.execute(factory.build().await?).await?;
                    if response.status().is_success() {
                        Ok(response)
                    } else {
                        Err(OpenAIError::Boxed(Box::new(HttpError(response))))
                    }
                }
            },
        ));
        let transport = |e| ProviderError::Retryable {
            message: format!("请求失败：{}", without_url(e)),
            retry_after: None,
        };
        let result = async {
            match conn.kind {
                ProviderKind::Openai => client.chat().create_byot(&body).await,
                ProviderKind::Responses => client.responses().create_byot(&body).await,
                ProviderKind::Anthropic => unreachable!(),
            }
        }
        // SDK 反序列化失败时会记录整段响应，可能含请求里的附件和密钥。
        .with_subscriber(tracing::Dispatch::none())
        .await;
        match result {
            Ok(value) => Ok(value),
            Err(OpenAIError::Reqwest(e)) => Err(transport(e)),
            // 不按错误内容改参数重发：拒绝的原因原样交给用户，由用户改配置。
            Err(OpenAIError::Boxed(error)) => {
                let HttpError(response) = *error
                    .downcast::<HttpError>()
                    .map_err(|_| ProviderError::Fatal("OpenAI 请求失败".into()))?;
                HttpResponse {
                    status: response.status(),
                    headers: response.headers().clone(),
                    text: response.text().await.map_err(transport)?,
                }
                .into_json(req, key)
            }
            Err(OpenAIError::JSONDeserialize(..)) => {
                Err(ProviderError::Fatal("响应不是 JSON".into()))
            }
            Err(_) => Err(ProviderError::Fatal("OpenAI 请求或响应无效".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        routing::post,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn gateway_errors_keep_status_retry_after_and_never_echo_credentials() {
        let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/gateway/v1/", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let received = calls.clone();
        let app = Router::new().fallback(post(
            move |uri: Uri, headers: HeaderMap, Json(body): Json<Value>| {
                let i = received.fetch_add(1, Ordering::Relaxed);
                async move {
                    assert!(!headers.contains_key("openai-project"));
                    assert!(!headers.contains_key("openai-organization"));
                    assert_eq!(body["tool_choice"], "auto");
                    assert_eq!(body["parallel_tool_calls"], false);
                    if i == 0 {
                        assert_eq!(uri.path(), "/gateway/v1/chat/completions");
                        assert_eq!(headers["authorization"], "Bearer mock-chat");
                        (
                            StatusCode::TOO_MANY_REQUESTS,
                            [("retry-after", "7")],
                            "model busy (mock-chat)",
                        )
                    } else {
                        assert_eq!(uri.path(), "/gateway/v1/responses");
                        assert_eq!(headers["authorization"], "Bearer mock-resp");
                        (
                            StatusCode::BAD_GATEWAY,
                            [("retry-after", "9")],
                            "upstream unavailable (mock-resp)",
                        )
                    }
                }
            },
        ));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        let mut conn = crate::testutil::connection(&base);
        conn.api_key_file = Some(path.clone());
        let client = super::super::Client::new().unwrap();
        let req = ChatRequest {
            system: "test".into(),
            messages: vec![],
            max_tokens: 20,
            bash_tool: true,
        };
        for (kind, key, status, delay) in [
            (ProviderKind::Openai, "mock-chat", "429", 7),
            (ProviderKind::Responses, "mock-resp", "502", 9),
        ] {
            std::fs::write(&path, key).unwrap();
            conn.kind = kind;
            let err = client.complete(&conn, "mock", &req).await.unwrap_err();
            let ProviderError::Retryable {
                message,
                retry_after,
            } = err
            else {
                panic!("expected a retry")
            };
            assert_eq!(retry_after, Some(Duration::from_secs(delay)));
            assert!(message.contains(status) && message.contains("[redacted]"));
            assert!(!message.contains(key));
        }
        std::fs::write(path, "private\nkey").unwrap();
        assert!(matches!(client.complete(&conn, "mock", &req).await,
            Err(ProviderError::Fatal(message)) if !message.contains("private")));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        server.abort();
    }

    /// 型号不接受推理与工具并用时不擅自关掉推理，提供方的说明原样报出，只请求一次。
    #[tokio::test]
    async fn a_refused_parameter_is_reported_in_the_providers_words() {
        const WHY: &str = "Function tools with reasoning_effort are not supported for this model \
             in /v1/chat/completions. To use function tools, use /v1/responses or set \
             reasoning_effort to 'none'.";
        let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let received = calls.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                received.fetch_add(1, Ordering::Relaxed);
                async move {
                    assert!(body.get("reasoning_effort").is_none());
                    let e = json!({"error": {"param": "reasoning_effort", "message": WHY}});
                    (StatusCode::BAD_REQUEST, Json(e))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        std::fs::write(&path, "mock-key").unwrap();
        let mut conn = crate::testutil::connection(&base);
        conn.api_key_file = Some(path);
        let client = super::super::Client::new().unwrap();
        let req = ChatRequest {
            system: "test".into(),
            messages: vec![],
            max_tokens: 20,
            bash_tool: true,
        };
        let Err(ProviderError::Fatal(message)) = client.complete(&conn, "mock", &req).await else {
            panic!("expected a permanent error")
        };
        assert!(
            message.contains("400") && message.contains(WHY),
            "{message}"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        server.abort();
    }
}

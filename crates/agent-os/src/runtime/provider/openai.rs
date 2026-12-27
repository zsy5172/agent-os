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

// 只对明确要求将 reasoning_effort 设为 none 的模型适配，避免把其他 400 误当成能力差异。
fn needs_no_reasoning(error: &HttpResponse) -> bool {
    error.status == reqwest::StatusCode::BAD_REQUEST
        && serde_json::from_str::<Value>(&error.text).is_ok_and(|v| {
            let err = &v["error"];
            err["param"] == "reasoning_effort"
                && err["message"].as_str().is_some_and(|s| {
                    let s = s.to_ascii_lowercase();
                    s.contains("tool") && s.contains("none")
                })
        })
}

impl super::Client {
    pub(super) async fn openai(
        &self,
        http: reqwest::Client,
        base: &str,
        key: &str,
        conn: &super::ModelConnection,
        mut body: Value,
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
        let chat_tools = conn.kind == ProviderKind::Openai && req.bash_tool;
        let route = (
            conn.name.clone(),
            body["model"].as_str().unwrap_or_default().to_owned(),
        );
        let known = chat_tools
            && self
                .chat_without_reasoning
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&route);
        let mut no_reasoning = known;
        loop {
            if no_reasoning {
                body["reasoning_effort"] = json!(chat::ReasoningEffort::None);
            }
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
            let response = match result {
                Ok(value) => {
                    if no_reasoning && !known {
                        tracing::warn!(
                            connection = route.0,
                            model = route.1,
                            "这个型号在 Chat Completions 上用工具必须关掉推理，已经关掉；要保留推理，把连接的 kind 改成 responses"
                        );
                        self.chat_without_reasoning
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(route);
                    }
                    return Ok(value);
                }
                Err(OpenAIError::Reqwest(e)) => return Err(transport(e)),
                Err(OpenAIError::Boxed(error)) => {
                    let HttpError(response) = *error
                        .downcast::<HttpError>()
                        .map_err(|_| ProviderError::Fatal("OpenAI 请求失败".into()))?;
                    HttpResponse {
                        status: response.status(),
                        headers: response.headers().clone(),
                        text: response.text().await.map_err(transport)?,
                    }
                }
                Err(OpenAIError::JSONDeserialize(..)) => {
                    return Err(ProviderError::Fatal("响应不是 JSON".into()));
                }
                Err(_) => return Err(ProviderError::Fatal("OpenAI 请求或响应无效".into())),
            };
            if chat_tools && !no_reasoning && needs_no_reasoning(&response) {
                // 只重发一次被参数校验拒绝的请求。仍保留工具，不把正文当脚本。
                no_reasoning = true;
                continue;
            }
            return response.into_json(req, key);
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

    #[tokio::test]
    async fn chat_adapts_only_on_explicit_tool_reasoning_errors_and_remembers_per_model() {
        let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let received = calls.clone();
        let app = Router::new().route("/v1/chat/completions", post(
            move |Json(body): Json<Value>| {
                let i = received.fetch_add(1, Ordering::Relaxed);
                async move {
                    let none = body["reasoning_effort"] == "none";
                    assert_eq!(none, matches!(i, 1 | 2 | 5));
                    assert_eq!(body["tools"][0]["function"]["name"], "bash");
                    if matches!(i, 0 | 4 | 5) {
                        (StatusCode::BAD_REQUEST, Json(json!({"error":{
                            "param":"reasoning_effort","message":"For function tools set reasoning_effort to none."
                        }})))
                    } else {
                        (StatusCode::OK, Json(json!({"choices":[{
                            "message":{"role":"assistant","content":"ok"}, "finish_reason":"stop"
                        }]})))
                    }
                }
            },
        ));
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
        for model in ["first", "first", "second"] {
            let out = client.complete(&conn, model, &req).await.unwrap();
            assert!(matches!(out.kind, super::super::Kind::Reply { .. }));
        }
        assert!(matches!(
            client.complete(&conn, "third", &req).await,
            Err(ProviderError::Fatal(_))
        ));
        assert_eq!(calls.load(Ordering::Relaxed), 6);
        server.abort();
    }
}

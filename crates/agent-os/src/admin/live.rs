//! GPT-Live（21）。通话状态只在连接存活期间保留。
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use axum::extract::{
    State, WebSocketUpgrade,
    ws::{Message, WebSocket},
};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::time::{Instant, timeout};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{Message as Event, client::IntoClientRequest, protocol::WebSocketConfig},
};

use super::{
    ApiError, ApiResult, AppState,
    auth::{self, Authed},
};
use crate::config::LiveConfig;

const URL: &str = "wss://api.openai.com/v1/live/sessions";
const INSTRUCTIONS: &str =
    "用简短自然的中文交谈。听不清就追问。只有收到执行结果后才能说事情已经办好。";
const PCM_LIMIT: usize = 24_000; // 500 ms
const WRITE: Duration = Duration::from_secs(2);

pub async fn upgrade(
    State(state): State<Arc<AppState>>,
    user: Authed,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    let cfg = state
        .config()
        .live
        .clone()
        .ok_or_else(ApiError::not_found)?;
    Ok(ws
        .max_frame_size(PCM_LIMIT)
        .max_message_size(PCM_LIMIT)
        .on_upgrade(move |mut browser| async move {
            if call(&mut browser, &state, &user, &headers, cfg)
                .await
                .is_err()
            {
                let _ = timeout(
                    WRITE,
                    browser.send(Message::Text(
                        json!({"type":"error","message":"通话已中断，请检查设置或重新拨打"})
                            .to_string()
                            .into(),
                    )),
                )
                .await;
            }
            let _ = timeout(WRITE, browser.send(Message::Close(None))).await;
        })
        .into_response())
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Command {
    Start {
        csrf: String,
        instance_id: String,
        entry: String,
    },
    Mute,
    Unmute,
    Hangup,
}

struct Binding<'a> {
    state: &'a AppState,
    user: &'a Authed,
    headers: &'a HeaderMap,
    instance: String,
    manager: bool,
}

impl Binding<'_> {
    fn check(&self) -> Result<()> {
        ensure!(
            auth::current_session(self.state, self.headers, &self.user.ctx)
                .ok()
                .flatten()
                .is_some(),
            "会话失效"
        );
        let i = self.state.store.get_instance(&self.instance)?;
        ensure!(
            self.state.config().live.is_some() && !i.archived && i.can_manage == self.manager,
            "接听实例已变更"
        );
        Ok(())
    }
}

async fn call(
    browser: &mut WebSocket,
    state: &AppState,
    user: &Authed,
    headers: &HeaderMap,
    cfg: LiveConfig,
) -> Result<()> {
    let Some(Ok(Message::Text(start))) = timeout(Duration::from_secs(10), browser.recv()).await?
    else {
        bail!("缺少首帧")
    };
    let Command::Start {
        csrf,
        instance_id,
        entry,
    } = serde_json::from_str(&start)?
    else {
        bail!("首帧无效")
    };
    let session = auth::current_session(state, headers, &user.ctx)
        .ok()
        .flatten()
        .context("会话失效")?;
    ensure!(
        bool::from(csrf.as_bytes().ct_eq(session.csrf.as_bytes())),
        "CSRF"
    );
    let i = state.store.get_instance(&instance_id)?;
    ensure!(
        !i.archived && (entry == "instance" || (entry == "home" && i.can_manage)),
        "接听实例已变更"
    );
    let binding = Binding {
        state,
        user,
        headers,
        instance: instance_id,
        manager: i.can_manage,
    };
    let key = match &cfg.api_key_file {
        Some(p) => std::fs::read_to_string(p)?,
        None => std::env::var(cfg.api_key_env.as_deref().unwrap_or("OPENAI_API_KEY"))?,
    };
    let mut req = cfg.url.as_deref().unwrap_or(URL).into_client_request()?;
    ensure!(
        !key.trim().is_empty()
            && (req.uri().scheme_str() == Some("wss") || req.uri().host() == Some("127.0.0.1")),
        "需要 WSS"
    );
    req.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {}", key.trim()).parse()?,
    );
    let config = WebSocketConfig::default()
        .max_message_size(Some(256 * 1024))
        .max_frame_size(Some(256 * 1024));
    let connect = async {
        let (mut up, _) = connect_async_with_config(req, Some(config), true).await?;
        up.send(event(json!({"type":"session.start","session":{
            "model":"gpt-live-1.2","instructions":cfg.instructions.as_deref().unwrap_or(INSTRUCTIONS),
            "audio":{"format":{"type":"audio/pcm","rate":24000},"output":{"voice":cfg.voice.as_deref().unwrap_or("marin")}}
        }}))).await?;
        loop {
            match up.next().await.context("上游已断开")?? {
                Event::Text(t) => {
                    let v: Value = serde_json::from_str(&t)?;
                    ensure!(v["type"] == "session.started", "启动失败");
                    let id = v["session"]["id"]
                        .as_str()
                        .context("没有会话 ID")?
                        .to_owned();
                    return Ok((up, id));
                }
                Event::Ping(_) | Event::Pong(_) => (),
                _ => bail!("上游启动失败"),
            }
        }
    };
    let (mut up, _sid) = tokio::select! {
        biased;
        _=browser.recv()=>bail!("通话尚未就绪"),
        r=timeout(Duration::from_secs(15),connect)=>r??,
    };
    binding.check()?;
    browser
        .send(Message::Text(r#"{"type":"ready"}"#.into()))
        .await?;
    let mut muted = false;
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_check = Instant::now();
    loop {
        tokio::select! {
            frame = browser.recv() => {
                let msg = match frame.context("浏览器已断开")?? {
                    Message::Binary(b) if !muted && pcm(&b) => {
                        json!({"type":"session.input_audio.append","audio":STANDARD.encode(b)})
                    }
                    Message::Text(t) => match serde_json::from_str(&t)? {
                        Command::Mute if !muted => {
                            muted = true;
                            json!({"type":"session.input_audio.mute"})
                        }
                        Command::Unmute if muted => {
                            muted = false;
                            json!({"type":"session.input_audio.unmute"})
                        }
                        Command::Hangup => break,
                        _ => bail!("非法通话命令"),
                    },
                    Message::Ping(_) | Message::Pong(_) => continue,
                    Message::Close(_) => break,
                    _ => bail!("音频格式错误"),
                };
                timeout(WRITE, up.send(event(msg))).await??;
            }
            frame = up.next() => {
                let t = match frame.context("上游已断开")?? {
                    Event::Text(t) => t,
                    Event::Ping(_) | Event::Pong(_) => continue,
                    _ => bail!("上游连接中断"),
                };
                if let Some(msg) = upstream(serde_json::from_str(&t)?)? {
                    timeout(WRITE, browser.send(msg)).await??;
                }
            }
            _ = tick.tick() => {
                if last_check.elapsed() >= Duration::from_secs(1) {
                    binding.check()?;
                    last_check = Instant::now();
                }
            }
        }
    }
    timeout(WRITE, up.send(event(json!({"type":"session.close"})))).await??;
    let _ = timeout(WRITE, async {
        while let Some(Ok(e)) = up.next().await {
            if let Event::Text(t) = e
                && serde_json::from_str::<Value>(&t).is_ok_and(|v| v["type"] == "session.closed")
            {
                break;
            }
        }
    })
    .await;
    timeout(
        WRITE,
        browser.send(Message::Text(r#"{"type":"closed"}"#.into())),
    )
    .await??;
    Ok(())
}

fn event(v: Value) -> Event {
    Event::Text(v.to_string().into())
}
fn pcm(b: &[u8]) -> bool {
    !b.is_empty() && b.len() <= PCM_LIMIT && b.len().is_multiple_of(2)
}

fn upstream(v: Value) -> Result<Option<Message>> {
    let msg = match v["type"].as_str().unwrap_or_default() {
        "session.output_audio.delta" => {
            let data = STANDARD.decode(v["delta"].as_str().context("音频缺失")?)?;
            ensure!(
                !data.is_empty() && data.len().is_multiple_of(2),
                "音频格式错误"
            );
            Message::Binary(data.into())
        }
        "session.input_transcript.delta" | "session.output_transcript.delta" => {
            let text = v["delta"].as_str().context("转写缺失")?;
            let role = if v["type"] == "session.input_transcript.delta" {
                "user"
            } else {
                "assistant"
            };
            Message::Text(
                json!({"type":"caption","role":role,"delta":text})
                    .to_string()
                    .into(),
            )
        }
        "session.closed" | "session.error" | "error" => bail!("上游已结束"),
        _ => return Ok(None),
    };
    Ok(Some(msg))
}

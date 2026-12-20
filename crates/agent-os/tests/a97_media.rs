//! Native guest CLI, bridge, persisted terminal record and provider request;
//! uses synthetic screenshots and a loopback-only model.
mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post};
use common::*;
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Vec<Value>>>);

async fn response(State(fake): State<Fake>, Json(req): Json<Value>) -> impl IntoResponse {
    let n = {
        let mut seen = fake.0.lock().unwrap();
        let n = seen
            .iter()
            .filter(|r| r.to_string().contains("看合成图片"))
            .count();
        seen.push(req.clone());
        n
    };
    let text = if n == 0 && req.to_string().contains("看合成图片") {
        "agent attach first.png second.png"
    } else if n == 1 && req.to_string().contains("看合成图片") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":{"code":"invalid_image_format"}})),
        )
            .into_response();
    } else {
        "agent wait"
    };
    Json(json!({"choices":[{"message":{"content":text},"finish_reason":"stop"}]})).into_response()
}

fn fixture(path: &std::path::Path, seed: u32) {
    // Deterministically noisy enough that 30 KiB of wire budget admits only one image.
    let mut state = seed;
    let image = image::RgbImage::from_fn(80, 72, |_, _| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        image::Rgb([state as u8, (state >> 8) as u8, (state >> 16) as u8])
    });
    image.save(path).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a97_two_images_budget_then_provider_rejection() {
    let fake = Fake::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/v1/chat/completions", post(response))
        .with_state(fake.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("key");
    std::fs::write(&key, "synthetic-media-test-key").unwrap();
    let h = Harness::with(Opts {
        process: true,
        sim_echo: false,
        extra: format!(
            "[[model_connections]]\nname = 'fake'\nkind = 'openai'\nmodels = ['fake-model']\n\
             base_url = 'http://{addr}/v1'\napi_key_file = {:?}\n\
             media = {{ 'fake-model' = ['image'] }}\nmax_request_attachment_bytes = 30720\n",
            key,
        ),
        ..Default::default()
    })
    .await;
    let c = h.admin().await;
    let v = c
        .create(
            "media",
            json!({"start":true, "model_connection":"fake", "model":"fake-model"}),
        )
        .await;
    let id = v["id"].as_str().unwrap();
    let done = c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    let inst = h.state.store.get_instance(id).unwrap();
    let ws = h.state.store.workspace_path(&inst.workspace_id);
    fixture(&ws.join("first.png"), 19025);
    fixture(&ws.join("second.png"), 178103);
    c.post(
        &format!("/api/instances/{id}/messages"),
        json!({"client_msg_id":"picture-1", "body":"看合成图片"}),
    )
    .await;
    eventually_for(Duration::from_secs(20), || async {
        fake.0
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v.to_string().contains("看合成图片"))
            .count()
            >= 3
    })
    .await;
    let reqs: Vec<_> = fake
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|v| v.to_string().contains("看合成图片"))
        .cloned()
        .collect();
    let first = reqs[1].to_string();
    assert_eq!(first.matches("\"type\":\"image_url\"").count(), 1);
    assert!(first.contains("超出请求预算"));
    assert!(first.len() <= 30_720);
    let retry = reqs[2].to_string();
    assert!(
        !retry.contains("data:image"),
        "rejected or budget-omitted images should not be sent on retry"
    );
    assert!(retry.contains("提供方拒绝") && retry.contains("超出请求预算"));
    let rows = h.state.store.timeline_page(id, None, Some(0), 200).unwrap();
    let descriptions: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == "attachment")
        .map(agent_os::render::render)
        .collect();
    assert_eq!(descriptions.len(), 2);
    assert!(descriptions[0].contains("first.png") && descriptions[1].contains("second.png"));
    assert!(descriptions.iter().all(|s| !s.contains("未附带")));
    let attempts: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == "media.attempt" && r.payload["media"].is_array())
        .collect();
    assert!(attempts.len() >= 2);
    assert_eq!(attempts[0].payload["media"][0]["disposition"], "budget");
    assert_eq!(attempts[0].payload["media"][1]["disposition"], "included");
    assert_eq!(attempts[1].payload["media"][1]["disposition"], "rejected");
}

#[tokio::test]
async fn a97_host_upload_and_preview_are_instance_scoped() {
    use agent_os::supervisor::HostApi as _;
    let h = Harness::with(Opts {
        extra: "[[model_connections]]\nname = 'media'\nmodels = ['synthetic']\nmedia = { synthetic = ['image'] }\n".into(),
        ..Default::default()
    }).await;
    let c = h.admin().await;
    let v = c
        .create(
            "media-target",
            json!({"start":true,"model_connection":"media","model":"synthetic"}),
        )
        .await;
    let id = v["id"].as_str().unwrap();
    assert_eq!(
        c.wait_op(v["operation"]["id"].as_str().unwrap()).await["phase"],
        "succeeded"
    );
    let inst = h.state.store.get_instance(id).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("picture");
    // The guest reads the file header, not its extension (fixture writes PNG explicitly).
    let png = image::RgbImage::from_pixel(2, 3, image::Rgb([20, 70, 201]));
    png.save_with_format(&path, image::ImageFormat::Png)
        .unwrap();
    let (normalized, size) = agent_os::media::normalize(&path).unwrap();
    assert_eq!(size, (2, 3));
    let call = |args: Vec<&str>, bytes| {
        h.api.call(
            id,
            inst.epoch,
            None,
            args.into_iter().map(str::to_owned).collect(),
            bytes,
        )
    };
    assert_eq!(call(vec!["attach", "check"], Vec::new()).await.code, 0);
    let len = normalized.len().to_string();
    assert_eq!(
        call(vec!["attach", "begin", "test", "picture", &len], Vec::new())
            .await
            .code,
        0
    );
    assert_eq!(
        call(vec!["attach", "part", "test", "1"], normalized.clone())
            .await
            .code,
        1
    );
    assert_eq!(
        call(vec!["attach", "part", "test", "0"], normalized.clone())
            .await
            .code,
        0
    );
    assert_eq!(
        call(vec!["attach", "finish", "test"], Vec::new())
            .await
            .code,
        0
    );
    let digest = agent_os::util::sha256_hex(&normalized);
    let preview = c
        .get(&format!("/api/instances/{id}/attachments/{digest}"))
        .await;
    assert_eq!(preview.status, StatusCode::OK);
    assert_eq!(preview.header("Content-Type").as_deref(), Some("image/png"));
    assert_eq!(
        preview.header("Content-Security-Policy").as_deref(),
        Some("sandbox")
    );
    let other = c.running("unrelated-media").await;
    assert_eq!(
        c.get(&format!("/api/instances/{other}/attachments/{digest}"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

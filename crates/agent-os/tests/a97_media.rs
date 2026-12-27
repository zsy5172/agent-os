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
            "[[model_connections]]\nname = 'fake'\nkind = 'openai'\nmodels = ['fake-model']\nbash_text_models = ['fake-model']\n\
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
    assert!(reqs.iter().all(|r| r.get("tools").is_none()));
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
    let cfg = h.state.ctl.config();
    let conn = cfg.model_connections.iter().find(|c| c.name == "media");
    let conn = conn.unwrap();
    let ready = agent_os::media::prepare(&path, &conn.accepted_media("synthetic")).unwrap();
    assert_eq!(ready.meta.original, Some((2, 3)));
    let normalized = ready.bytes;
    let call = |args: Vec<&str>, bytes| {
        h.api.call(
            id,
            inst.epoch,
            None,
            args.into_iter().map(str::to_owned).collect(),
            bytes,
        )
    };
    // 旧版 CLI 的 `check` 和不带类型的 `begin` 仍按图片处理。
    assert_eq!(call(vec!["attach", "check"], Vec::new()).await.code, 0);
    let limits = call(vec!["attach", "limits"], Vec::new()).await;
    let limits: Value = serde_json::from_slice(&limits.stdout).unwrap();
    assert_eq!(limits["image"]["max_bytes"], 5 << 20);
    assert!(limits.get("audio").is_none());
    let pdf = call(
        vec!["attach", "begin", "p", "a.pdf", "8", r#"{"kind":"pdf"}"#],
        Vec::new(),
    )
    .await;
    assert_eq!((pdf.code, pdf.stderr.contains("不接受 pdf")), (1, true));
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

/// 音频和 PDF：真实 CLI、bridge、入库和请求（A97、A98、A100）。PDF 因页数被拒后去掉它重试，
/// 成功带过的音频留着。
#[tokio::test(flavor = "multi_thread")]
async fn a97_audio_and_pdf_reach_the_model() {
    const PAGES: &str = "A maximum of 100 PDF pages may be provided.";
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let log = seen.clone();
    let answer = move |Json(req): Json<Value>| {
        let log = log.clone();
        async move {
            let text = req.to_string();
            log.lock().unwrap().push(req);
            if text.contains("application/pdf;base64") {
                let e = json!({"error": {"type": "invalid_request_error", "message": PAGES}});
                return (StatusCode::BAD_REQUEST, Json(e)).into_response();
            }
            let script = if text.contains("PDF pages") || !text.contains("听一下") {
                "agent wait"
            } else if text.contains("[audio a") {
                "agent attach 合同.pdf"
            } else {
                "agent attach voice clip.mp4 notes.txt"
            };
            let m = json!({"choices":[{"message":{"content":script},"finish_reason":"stop"}]});
            Json(m).into_response()
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/v1/chat/completions", post(answer));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("key");
    std::fs::write(&key, "synthetic-media-test-key").unwrap();
    let h = Harness::with(Opts {
        process: true,
        sim_echo: false,
        extra: format!(
            "[[model_connections]]\nname = 'fake'\nmodels = ['omni']\nbash_text_models = ['omni']\n\
             base_url = 'http://{addr}/v1'\napi_key_file = {key:?}\n\
             media = {{ omni = ['audio', 'pdf'] }}\n",
        ),
        ..Default::default()
    })
    .await;
    let c = h.admin().await;
    let v = c
        .create(
            "媒体",
            json!({"start": true, "model_connection": "fake", "model": "omni"}),
        )
        .await;
    let id = v["id"].as_str().unwrap();
    let done = c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    let inst = h.state.store.get_instance(id).unwrap();
    let ws = h.state.store.workspace_path(&inst.workspace_id);
    // 1.5 秒的 8 kHz 单声道 WAV，没有扩展名。
    let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
    wav.extend(8000u32.to_le_bytes());
    wav.extend(8000u32.to_le_bytes());
    wav.extend(b"\x01\0\x08\0data");
    wav.extend(12_000u32.to_le_bytes());
    wav.resize(wav.len() + 12_000, 0x80);
    let pdf = b"%PDF-1.4\n%%EOF\n".to_vec();
    std::fs::write(ws.join("voice"), &wav).unwrap();
    std::fs::write(ws.join("合同.pdf"), &pdf).unwrap();
    std::fs::write(ws.join("clip.mp4"), b"\0\0\0\x20ftypisom").unwrap();
    std::fs::write(ws.join("notes.txt"), "文本").unwrap();
    c.post(
        &format!("/api/instances/{id}/messages"),
        json!({"client_msg_id": "m-1", "body": "听一下录音，再看合同"}),
    )
    .await;
    eventually_for(Duration::from_secs(20), || async {
        let all = seen.lock().unwrap();
        all.last().is_some_and(|r| r.to_string().contains(PAGES))
    })
    .await;

    let rows = h.state.store.timeline_page(id, None, Some(0), 200).unwrap();
    let lines: Vec<String> = rows
        .iter()
        .filter(|r| r.kind == "attachment")
        .map(agent_os::render::render)
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    let dir = ws.display();
    assert!(lines[0].starts_with("[audio a"));
    assert!(lines[0].ends_with(&format!("{dir}/voice, audio/wav, 12 KB, 0:02]\n")));
    assert!(lines[1].ends_with(&format!("{dir}/合同.pdf, application/pdf, 15 B]\n")));

    let reqs = seen.lock().unwrap().clone();
    let heard = reqs
        .iter()
        .find(|r| r.to_string().contains("input_audio"))
        .unwrap()
        .to_string();
    assert!(heard.contains(r#""format":"wav""#));
    assert!(
        heard.contains("不接受 video") && heard.contains("文本用 cat"),
        "{heard}"
    );
    let n = reqs
        .iter()
        .position(|r| r.to_string().contains("application/pdf;base64"))
        .unwrap();
    assert!(reqs[n].to_string().contains(r#""filename":"合同.pdf""#));
    // 只重试一次：去掉 PDF 并说明原因，录音照常附带。
    let retry = reqs[n + 1].to_string();
    assert!(retry.contains(&format!("未附带（提供方拒绝：{PAGES}）")));
    assert!(retry.contains("input_audio") && !retry.contains("application/pdf;base64"));
    let with_pdf = reqs
        .iter()
        .filter(|r| r.to_string().contains("application/pdf;base64"));
    assert_eq!(with_pdf.count(), 1);
    // 说明行是会话记录，未附带的说明只在请求里；历史里没有文件内容。
    let history = h.cli(id, &["history"], "").await.out;
    assert!(history.contains("[pdf a") && !history.contains("未附带"));
    assert!(!history.contains("base64"));

    // 原文件删掉后仍能再次附带；同一内容只存一份。
    std::fs::remove_file(ws.join("voice")).unwrap();
    let seq = rows.iter().find(|r| r.kind == "attachment").unwrap().seq;
    let again = h.cli(id, &["attach", "id", &format!("a{seq}")], "").await;
    assert_eq!(again.code, 0, "{}", again.err);
    assert!(again.out.contains("/voice, audio/wav, 12 KB, 0:02]"));
    assert_eq!(h.cli(id, &["attach", "id", "a1"], "").await.code, 1);
    let store = h.state.store.data_dir().join("attachments");
    let files = std::fs::read_dir(store)
        .unwrap()
        .flat_map(|d| std::fs::read_dir(d.unwrap().path()).unwrap());
    assert_eq!(files.count(), 2);

    // 管理页：音频内联播放，PDF 只能下载，都不能在管理页的来源里执行。
    for (bytes, mime, disposition) in [
        (&wav, "audio/wav", "inline"),
        (
            &pdf,
            "application/pdf",
            "attachment; filename=\"__.pdf\"; filename*=UTF-8''%E5%90%88%E5%90%8C.pdf",
        ),
    ] {
        let digest = agent_os::util::sha256_hex(bytes);
        let r = c
            .get(&format!("/api/instances/{id}/attachments/{digest}"))
            .await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(r.header("Content-Type").as_deref(), Some(mime));
        let d = r.header("Content-Disposition").unwrap();
        assert!(d.starts_with(disposition), "{d}");
        assert_eq!(
            r.header("X-Content-Type-Options").as_deref(),
            Some("nosniff")
        );
        assert_eq!(
            r.header("Content-Security-Policy").as_deref(),
            Some("sandbox")
        );
    }
}

//! A94：即时消息附件写入工作区，来信只有附件行（22）。

mod common;

use std::time::Duration;

use agent_os::im::adapter::*;
use common::im_mock::*;
use common::*;
use serde_json::json;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDRsynthetic";

fn att(kind: AttachKind, name: Option<&str>, id: &str) -> AttachmentRef {
    AttachmentRef {
        kind,
        file_name: name.map(str::to_string),
        resource: json!({"id": id}),
        ephemeral: None,
        note: None,
    }
}

#[tokio::test]
async fn attachments_land_in_workspace_inbox() {
    let h = Harness::start().await;
    let (mock, c) = setup(&h, MockAdapter::editable()).await;
    let id = c.create("dev", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    bind(&c, &mock, "c1", ChatKind::P2p, &id, "私聊").await;
    {
        let mut f = mock.files.lock().unwrap();
        f.insert("png".into(), PNG.to_vec());
        f.insert("log".into(), "构建失败：超时\n".as_bytes().to_vec());
        f.insert("fake".into(), b"%PDF-1.4 pretend".to_vec());
        f.insert("big".into(), vec![b'x'; 2 * 1024 * 1024]);
    }
    let mut sticker = att(AttachKind::Image, None, "");
    sticker.note = Some("表情包不能下载".into());
    let ev = InboundEvent::Message(InboundMessage {
        chat_key: "c1".into(),
        chat_kind: ChatKind::P2p,
        sender_id: "u-1".into(),
        sender_is_bot: false,
        mentions_bot: true,
        text: "这是什么问题".into(),
        quote: None,
        attachments: vec![
            att(AttachKind::Image, None, "png"),
            att(AttachKind::File, Some("../../etc/build.log"), "log"),
            att(AttachKind::File, Some("build.log"), "log"),
            att(AttachKind::File, Some("report.png"), "fake"),
            att(AttachKind::Video, Some("huge.mp4"), "big"),
            att(AttachKind::Image, None, "expired"),
            sticker,
        ],
        platform_msg_id: "a-1".into(),
        reply_token: None,
    });
    mock.inject(ev.clone()).await.unwrap();
    mock.inject(ev).await.unwrap();

    let mut t = String::new();
    for _ in 0..200 {
        t = c.timeline_text(&id).await;
        if t.contains("这是什么问题") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let seq: i64 = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT seq FROM events WHERE instance_id=?1 AND external_id='a-1'",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    let dir = h.workspace(&id).join("inbox").join(format!("m{seq}"));
    let p = |l: &str| format!("/workspace/inbox/m{seq}/{l}");
    assert!(
        t.contains(&format!("[附件 1: {}, 图片, image/png, ", p("1.png"))),
        "{t}"
    );
    assert!(
        t.contains(&format!(
            "[附件 2: {}, 文件, text/plain, ",
            p("etcbuild.log")
        )),
        "{t}"
    );
    assert!(
        t.contains(&format!("[附件 3: {}, 文件, text/plain, ", p("build.log"))),
        "{t}"
    );
    assert!(
        t.contains(&format!(
            "[附件 4: {}, 文件, application/pdf, ",
            p("report.png")
        )),
        "按文件头判断格式：{t}"
    );
    assert!(t.contains("[附件 5: 超过单个附件上限 1.0 MB，视频]"), "{t}");
    assert!(t.contains("[附件 6: 下载地址已过期，图片]"), "{t}");
    assert!(t.contains("[附件 7: 表情包不能下载，图片]"), "{t}");
    assert!(t.contains("]\n这是什么问题\nEOF\n"), "{t}");
    assert_eq!(t.matches("这是什么问题").count(), 1, "重推只投递一次");

    assert_eq!(std::fs::read(dir.join("1.png")).unwrap(), PNG);
    assert!(dir.join("etcbuild.log").exists());
    assert!(dir.join("build.log").exists());
    assert!(!dir.join("huge.mp4").exists());
    // 同一内容只存一份。
    let stored: i64 = h
        .state
        .store
        .conn()
        .query_row("SELECT COUNT(*) FROM attachments", (), |r| r.get(0))
        .unwrap();
    assert_eq!(stored, 3);

    // 第二封信里同名文件不覆盖已有文件。
    std::fs::create_dir_all(dir.parent().unwrap().join(format!("m{}", seq + 1))).unwrap();
    std::fs::write(
        dir.parent()
            .unwrap()
            .join(format!("m{}", seq + 1))
            .join("build.log"),
        "实例自己的文件",
    )
    .unwrap();
    mock.inject(InboundEvent::Message(InboundMessage {
        chat_key: "c1".into(),
        chat_kind: ChatKind::P2p,
        sender_id: "u-1".into(),
        sender_is_bot: false,
        mentions_bot: true,
        text: "再看一份".into(),
        quote: None,
        attachments: vec![att(AttachKind::File, Some("build.log"), "log")],
        platform_msg_id: "a-2".into(),
        reply_token: None,
    }))
    .await
    .unwrap();
    for _ in 0..200 {
        t = c.timeline_text(&id).await;
        if t.contains("再看一份") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let seq2: i64 = h
        .state
        .store
        .conn()
        .query_row(
            "SELECT seq FROM events WHERE instance_id=?1 AND external_id='a-2'",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    if seq2 == seq + 1 {
        assert!(
            t.contains(&format!("/workspace/inbox/m{seq2}/build-2.log")),
            "{t}"
        );
        assert_eq!(
            std::fs::read_to_string(
                dir.parent()
                    .unwrap()
                    .join(format!("m{seq2}"))
                    .join("build.log")
            )
            .unwrap(),
            "实例自己的文件"
        );
    }

    // 会话页读取原件：图片内联，其他类型下载；只能登录后读取，且只能读本实例的。
    let tl = c.get(&format!("/api/instances/{id}/timeline")).await.body;
    let msg = tl["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "message.in" && i["body"] == "这是什么问题")
        .cloned()
        .unwrap_or_else(|| panic!("{tl}"));
    let atts = msg["attachments"]
        .as_array()
        .unwrap_or_else(|| panic!("{msg}"));
    assert_eq!(atts[0]["state"], "written");
    assert_eq!(atts[0]["mime"], "image/png");
    let png = atts[0]["digest"].as_str().unwrap();
    let log = atts[1]["digest"].as_str().unwrap();
    let r = c
        .get(&format!("/api/instances/{id}/attachments/{png}"))
        .await;
    assert_eq!(r.status, reqwest::StatusCode::OK);
    assert_eq!(r.header("content-type").as_deref(), Some("image/png"));
    assert_eq!(
        r.header("x-content-type-options").as_deref(),
        Some("nosniff")
    );
    assert_eq!(r.header("content-disposition").as_deref(), Some("inline"));
    let r = c
        .get(&format!("/api/instances/{id}/attachments/{log}"))
        .await;
    assert_eq!(
        r.header("content-type").as_deref(),
        Some("application/octet-stream")
    );
    assert!(
        r.header("content-disposition")
            .unwrap()
            .starts_with("attachment; filename=")
    );
    let other = c.create("other", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = c
        .get(&format!("/api/instances/{other}/attachments/{png}"))
        .await;
    assert_eq!(r.status, reqwest::StatusCode::NOT_FOUND);
    let anon = h.client();
    let r = anon
        .get(&format!("/api/instances/{id}/attachments/{png}"))
        .await;
    assert_eq!(r.status, reqwest::StatusCode::UNAUTHORIZED);

    // 模型看到的只有文字：会话记录里没有文件内容。
    let payload = msg.to_string();
    assert!(!payload.contains("IHDR"), "{payload}");
    assert!(!payload.contains("构建失败"), "{payload}");
}

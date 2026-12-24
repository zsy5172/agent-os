//! A42：查看和修改记忆文件。版本校验、索引同步、拒绝符号链接与特殊文件、大小上限。

mod common;

use std::os::unix::fs::symlink;
use std::path::PathBuf;

use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};

async fn setup() -> (Harness, Client, String, PathBuf) {
    let h = Harness::start().await;
    let c = h.admin().await;
    let v = c.create("mem", json!({})).await;
    let id = v["id"].as_str().unwrap().to_string();
    let ws = h.workspace(&id);
    (h, c, id, ws)
}

fn events(tl: &Value, kind: &str) -> Vec<Value> {
    tl["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] == kind)
        .cloned()
        .collect()
}

#[tokio::test]
async fn create_read_update_with_versions() {
    let (_h, c, id, ws) = setup().await;
    let base = format!("/api/instances/{id}/memory");

    assert_eq!(
        c.get(&format!("{base}/agents")).await.status,
        StatusCode::NOT_FOUND
    );
    let r = c
        .send(
            c.req(reqwest::Method::PUT, &format!("{base}/agents"))
                .json(&json!({"content": "x"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_REQUIRED);

    let r = c
        .put(
            &format!("{base}/agents"),
            json!({"content": "# 规则\n只用示例数据。\n"}),
            ("if-none-match", "*"),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let v1 = r.body["sha256"].as_str().unwrap().to_string();
    assert_eq!(r.body["path"], "/workspace/AGENTS.md");
    assert_eq!(
        std::fs::read_to_string(ws.join("AGENTS.md")).unwrap(),
        "# 规则\n只用示例数据。\n"
    );

    let r = c
        .put(
            &format!("{base}/agents"),
            json!({"content": "again"}),
            ("if-none-match", "*"),
        )
        .await;
    assert_eq!(r.code(), "exists");

    let r = c
        .put(
            &format!("{base}/agents"),
            json!({"content": "# 规则\n更新\n"}),
            ("if-match", &v1),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = c
        .put(
            &format!("{base}/agents"),
            json!({"content": "过期版本"}),
            ("if-match", &v1),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.code(), "version_conflict");
    assert_eq!(r.body["current"]["content"], "# 规则\n更新\n");

    let r = c.get(&format!("{base}/agents")).await;
    assert_eq!(r.body["content"], "# 规则\n更新\n");

    let tl = c.get(&format!("/api/instances/{id}/timeline")).await.body;
    let changes = events(&tl, "memory.changed");
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0]["path"], "/workspace/AGENTS.md");
}

#[tokio::test]
async fn entries_keep_the_index_in_sync() {
    let (_h, c, id, ws) = setup().await;
    let base = format!("/api/instances/{id}/memory");
    let content = "---\nname: 示例偏好\ndescription: 合成的测试条目\ntype: preference\n---\n喜欢简短的回复。\n";
    let r = c
        .put(
            &format!("{base}/entries/sample-pref"),
            json!({"content": content}),
            ("if-none-match", "*"),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_eq!(r.body["index_updated"], true);
    let index = std::fs::read_to_string(ws.join(".agent/memory/MEMORY.md")).unwrap();
    assert!(index.contains("sample-pref.md"), "{index}");
    assert!(index.contains("合成的测试条目"), "{index}");

    let list = c.get(&base).await.body;
    let e = &list["entries"][0];
    assert_eq!(e["filename"], "sample-pref.md");
    assert_eq!(e["name"], "示例偏好");
    assert_eq!(e["type"], "preference");
    assert_eq!(e["editable"], true);
    assert_eq!(list["index"]["exists"], true);

    for bad in ["Upper", "-lead", "a.b", "../x", "x".repeat(65).as_str()] {
        let r = c.get(&format!("{base}/entries/{bad}")).await;
        assert!(
            r.status == StatusCode::BAD_REQUEST || r.status == StatusCode::NOT_FOUND,
            "{bad}: {}",
            r.status
        );
        assert_ne!(r.status, StatusCode::OK);
    }

    let sha = c.get(&format!("{base}/entries/sample-pref")).await.body["sha256"]
        .as_str()
        .unwrap()
        .to_string();
    let r = c.delete(&format!("{base}/entries/sample-pref"), None).await;
    assert_eq!(r.status, StatusCode::PRECONDITION_REQUIRED);
    let r = c
        .delete(
            &format!("{base}/entries/sample-pref"),
            Some(("if-match", &"0".repeat(64))),
        )
        .await;
    assert_eq!(r.code(), "version_conflict");
    let r = c
        .delete(
            &format!("{base}/entries/sample-pref"),
            Some(("if-match", &sha)),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["index_line_removed"], true);
    assert!(!ws.join(".agent/memory/sample-pref.md").exists());
    let index = std::fs::read_to_string(ws.join(".agent/memory/MEMORY.md")).unwrap();
    assert!(!index.contains("sample-pref.md"));
}

#[tokio::test]
async fn symlinks_fifos_and_directories_are_refused() {
    let (h, c, id, ws) = setup().await;
    let base = format!("/api/instances/{id}/memory");
    let outside = h.dir.path().join("outside-secret.txt");
    std::fs::write(&outside, "宿主机上的合成文件").unwrap();

    symlink(&outside, ws.join("AGENTS.md")).unwrap();
    let r = c.get(&format!("{base}/agents")).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert_eq!(r.code(), "not_regular_file");
    assert!(!r.text.contains("宿主机上的合成文件"));
    let r = c
        .put(
            &format!("{base}/agents"),
            json!({"content": "覆盖"}),
            ("if-none-match", "*"),
        )
        .await;
    assert_ne!(r.status, StatusCode::CREATED);
    assert_eq!(
        std::fs::read_to_string(&outside).unwrap(),
        "宿主机上的合成文件",
        "不能经符号链接写到工作区外"
    );
    std::fs::remove_file(ws.join("AGENTS.md")).unwrap();

    // 记忆目录本身是符号链接。
    std::fs::create_dir_all(ws.join(".agent")).unwrap();
    let elsewhere = h.dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, ws.join(".agent/memory")).unwrap();
    let r = c
        .put(
            &format!("{base}/index"),
            json!({"content": "x"}),
            ("if-none-match", "*"),
        )
        .await;
    assert_ne!(r.status, StatusCode::CREATED, "{}", r.text);
    assert!(std::fs::read_dir(&elsewhere).unwrap().next().is_none());
    let list = c.get(&base).await;
    assert_eq!(list.status, StatusCode::OK);
    assert!(list.body["directory_problem"].is_string(), "{}", list.text);
    std::fs::remove_file(ws.join(".agent/memory")).unwrap();

    // 目录和管道。
    std::fs::create_dir_all(ws.join(".agent/memory/dir-entry.md")).unwrap();
    let r = c.get(&format!("{base}/entries/dir-entry")).await;
    assert_eq!(r.code(), "not_regular_file");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        ws.join(".agent/memory/pipe-entry.md"),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    let started = std::time::Instant::now();
    let r = c.get(&format!("{base}/entries/pipe-entry")).await;
    assert_eq!(r.code(), "not_regular_file");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "读管道不应阻塞"
    );
    let list = c.get(&base).await.body;
    let problems: Vec<_> = list["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["editable"] == false)
        .collect();
    assert_eq!(problems.len(), 2, "{list}");
}

#[tokio::test]
async fn files_over_256kb_are_refused() {
    let (_h, c, id, ws) = setup().await;
    let base = format!("/api/instances/{id}/memory");
    let big = "a".repeat(256 * 1024 + 1);
    let r = c
        .put(
            &format!("{base}/agents"),
            json!({"content": big}),
            ("if-none-match", "*"),
        )
        .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", r.code());
    assert!(!ws.join("AGENTS.md").exists());
    // 智能体自己写出的大文件：1 MB 以内仍可查看，超过则只显示原因。
    std::fs::write(ws.join("AGENTS.md"), "b".repeat(300 * 1024)).unwrap();
    let r = c.get(&format!("{base}/agents")).await;
    assert_eq!(r.status, StatusCode::OK);
    std::fs::write(ws.join("AGENTS.md"), "b".repeat(2 * 1024 * 1024)).unwrap();
    let r = c.get(&format!("{base}/agents")).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.body["reason"], "too_large");
}

#[tokio::test]
async fn snapshot_warning_and_disk_preview() {
    let (_h, c, id, _ws) = setup().await;
    let base = format!("/api/instances/{id}/memory");
    let long = "说明\n".repeat(12 * 1024);
    let r = c
        .put(
            &format!("{base}/agents"),
            json!({"content": long}),
            ("if-none-match", "*"),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert!(r.body["snapshot_warning"].is_string());
    let snap = c.get(&format!("{base}/snapshot")).await.body;
    let text = snap["disk"]["text"].as_str().unwrap();
    assert!(text.len() < long.len() + 4096);
    assert!(snap["window"].is_null(), "未启动的实例还没有窗口快照");

    // 关闭自动记忆时，快照里不再包含记忆说明。
    let d = c.get(&format!("/api/instances/{id}")).await.body;
    let rev = d["config_rev"].as_i64().unwrap();
    c.send(
        c.req(reqwest::Method::PATCH, &format!("/api/instances/{id}"))
            .header("if-match", rev.to_string())
            .json(&json!({"auto_memory": false})),
    )
    .await;
    let p = c.get(&format!("/api/instances/{id}/prompt-preview")).await;
    assert_eq!(p.status, StatusCode::OK, "{}", p.text);
}

#[tokio::test]
async fn tidy_sends_a_console_message() {
    let (_h, c, id, _ws) = setup().await;
    let r = c
        .post(&format!("/api/instances/{id}/memory/tidy"), json!({}))
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let tl = c.get(&format!("/api/instances/{id}/timeline")).await.body;
    assert!(terminal(&tl).contains("请整理记忆"));
}

#[tokio::test]
async fn workspace_usage_counts_files_and_skips_links() {
    let (h, c, id, ws) = setup().await;
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/data.bin"), vec![3u8; 128 * 1024]).unwrap();
    let outside = h.dir.path().join("outside.bin");
    std::fs::write(&outside, vec![1u8; 2 * 1024 * 1024]).unwrap();
    symlink(&outside, ws.join("link")).unwrap();

    let r = c.get(&format!("/api/instances/{id}/workspace/usage")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let b = &r.body;
    assert!(b["files"].as_u64().unwrap() >= 2, "{b}");
    assert!(b["dirs"].as_u64().unwrap() >= 1, "{b}");
    let bytes = b["bytes"].as_u64().unwrap();
    assert!(bytes >= 128 * 1024, "{b}");
    assert!(bytes < 2 * 1024 * 1024, "不跟随指向工作区外的链接：{b}");
    assert_eq!(b["partial"], false);
    assert!(b["measured_at"].is_string());

    let r = c.get("/api/instances/nope/workspace/usage").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
}

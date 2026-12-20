//! 确定性回放（A20，见 docs/implementation/replay.md）：`tests/replay/` 下每个用例
//! 回放两次，两次轨迹相同，且与同名的 `.trace.json` 相同。设置
//! `AGENT_OS_REPLAY_UPDATE=1` 时改为写出期望轨迹。只用合成数据。

use std::path::{Path, PathBuf};

use agent_os::replay::{diff, load_case, run_case};
use serde_json::Value;

fn cases() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/replay");
    let mut out: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy();
            name.ends_with(".json") && !name.ends_with(".trace.json")
        })
        .collect();
    out.sort();
    assert!(out.len() >= 5, "回放用例少于 5 个：{out:?}");
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_cases_match_expected_traces() {
    let update = std::env::var("AGENT_OS_REPLAY_UPDATE").is_ok_and(|v| v == "1");
    for path in cases() {
        let case = load_case(&path).unwrap();
        let first = run_case(&case)
            .await
            .unwrap_or_else(|e| panic!("{}：{e:#}", case.name));
        let second = run_case(&case)
            .await
            .unwrap_or_else(|e| panic!("{}：{e:#}", case.name));
        if let Some(d) = diff(&first, &second) {
            panic!("{} 两次回放不同：{d}", case.name);
        }
        assert_eq!(
            first["model_calls"].as_u64().unwrap() as usize,
            case.responses.len(),
            "{}：模型调用次数应等于回答数",
            case.name
        );
        let golden = path.with_extension("trace.json");
        if update {
            let text = format!("{}\n", serde_json::to_string_pretty(&first).unwrap());
            std::fs::write(&golden, text).unwrap();
            continue;
        }
        let want: Value = serde_json::from_str(
            &std::fs::read_to_string(&golden)
                .unwrap_or_else(|e| panic!("读取 {}：{e}", golden.display())),
        )
        .unwrap();
        if let Some(d) = diff(&want, &first) {
            panic!(
                "{} 的轨迹与 {} 不同（期望 ≠ 实际）：{d}\n有意改变行为时用 AGENT_OS_REPLAY_UPDATE=1 更新",
                case.name,
                golden.display()
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_response_or_receipt_fails() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/replay");
    let mut case = load_case(&dir.join("reply-and-wait.json")).unwrap();
    case.responses.pop();
    let e = run_case(&case).await.unwrap_err().to_string();
    assert!(e.contains("回答用完"), "{e}");

    let mut case = load_case(&dir.join("reply-and-wait.json")).unwrap();
    case.receipts.pop();
    let e = run_case(&case).await.unwrap_err().to_string();
    assert!(e.contains("回执用完"), "{e}");

    let mut case = load_case(&dir.join("reply-and-wait.json")).unwrap();
    case.responses.push(case.responses[0].clone());
    let e = run_case(&case).await.unwrap_err().to_string();
    assert!(e.contains("还剩 1 条回答"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn native_image_compares_digest_without_printing_media_bytes() {
    let case =
        load_case(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/replay/native-image.fixture"))
            .unwrap();
    let first = run_case(&case).await.unwrap();
    let second = run_case(&case).await.unwrap();
    assert_eq!(diff(&first, &second), None);
    assert_eq!(first["model_calls"], 3);
    let out = first.to_string();
    assert!(out.contains(
        "data:image/png;sha256,d220355abb4483298addfcae6959dcadbb69552c422a0f005176197133fe6122"
    ));
    assert!(!out.contains("data:image/png;base64,"));
    assert!(
        first["timeline"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["type"] == "media.attempt")
    );
}

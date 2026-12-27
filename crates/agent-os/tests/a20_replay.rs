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

/// 换连接后的请求（26、A128）：接口类型由请求形状判断；工具调用和结果成对、紧挨着；
/// `anthropic` 的调用 ID 只有它接受的字符；推理只发给产生它的连接，而且一份不少。
#[tokio::test(flavor = "multi_thread")]
async fn switching_connections_keeps_requests_valid() {
    for name in ["switch-tools", "switch-default"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/replay/{name}.json"));
        let case = load_case(&path).unwrap();
        let trace = run_case(&case).await.unwrap();
        let mut thoughts: Vec<(String, String)> = Vec::new();
        for (i, (req, answer)) in trace["requests"]
            .as_array()
            .unwrap()
            .iter()
            .zip(&case.responses)
            .enumerate()
        {
            let at = format!("{name} 第 {} 次请求", i + 1);
            let conn = req["model"].as_str().unwrap().strip_suffix("-model");
            let conn = conn.unwrap().to_string();
            let text = req.to_string();
            for (from, think) in &thoughts {
                assert_eq!(text.contains(think), *from == conn, "{at}：{think}");
            }
            let agent_os::replay::Response::Script {
                think: Some(think), ..
            } = answer
            else {
                panic!("{at}：用例里的回答都带推理");
            };
            assert!(think.contains(&conn), "{at}：{think}");
            thoughts.push((conn, think.clone()));

            // 按顺序取出调用（true）和结果（false）。
            let mut calls: Vec<(bool, &str)> = Vec::new();
            if let Some(items) = req["input"].as_array() {
                for x in items {
                    match x["type"].as_str().unwrap() {
                        "function_call" => calls.push((true, x["call_id"].as_str().unwrap())),
                        "function_call_output" => {
                            calls.push((false, x["call_id"].as_str().unwrap()));
                        }
                        "message" | "reasoning" => {}
                        other => panic!("{at}：{other}"),
                    }
                }
            } else {
                for m in req["messages"].as_array().unwrap() {
                    if m["role"] == "tool" {
                        calls.push((false, m["tool_call_id"].as_str().unwrap()));
                    }
                    for c in m["tool_calls"].as_array().into_iter().flatten() {
                        calls.push((true, c["id"].as_str().unwrap()));
                    }
                    for b in m["content"].as_array().into_iter().flatten() {
                        match b["type"].as_str().unwrap() {
                            "tool_use" => calls.push((true, b["id"].as_str().unwrap())),
                            "tool_result" => {
                                calls.push((false, b["tool_use_id"].as_str().unwrap()));
                            }
                            "text" | "thinking" => {}
                            other => panic!("{at}：{other}"),
                        }
                    }
                }
            }
            for pair in calls.chunks(2) {
                assert!(
                    matches!(pair, [(true, a), (false, b)] if a == b),
                    "{at}：调用和结果不成对 {calls:?}"
                );
            }
            // 文本模式的请求没有工具，历史里的调用都写成普通文本。
            assert!(req["tools"].is_array() || calls.is_empty(), "{at}");
            assert!(name != "switch-tools" || calls.len() == 2 * i, "{at}");
            if req["system"].is_array() {
                let ok = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
                assert!(
                    calls.iter().all(|(_, id)| id.chars().all(ok)),
                    "{at}：{calls:?}"
                );
            }
        }
        assert_eq!(trace["outbound"].as_array().unwrap().len(), 7);
    }
}

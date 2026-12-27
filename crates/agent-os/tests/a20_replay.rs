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

/// 默认 Chat Completions 先调用 bash，随后结束回合。正文即使命令合法也只作为回复投递。
#[tokio::test(flavor = "multi_thread")]
async fn default_chat_distinguishes_tool_calls_from_replies() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/replay/chat-direct-reply.json");
    let trace = run_case(&load_case(&path).unwrap()).await.unwrap();
    let requests = trace["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests.iter().all(|r| {
        r["tools"][0]["function"]["name"] == "bash" && r["parallel_tool_calls"] == false
    }));
    let scripts = trace["scripts"].as_array().unwrap();
    assert_eq!(scripts.len(), 2, "{scripts:?}");
    assert_eq!(scripts[1]["script"], "ls");

    let history = requests[3]["messages"].as_array().unwrap();
    let direct = history
        .iter()
        .filter(|m| m["role"] == "assistant" && m["content"] == "cat notes.txt")
        .collect::<Vec<_>>();
    assert_eq!(direct.len(), 1, "{history:?}");
    assert!(direct[0].get("tool_calls").is_none());
    assert!(
        history
            .iter()
            .filter_map(|m| m.get("tool_calls"))
            .all(|calls| !calls.to_string().contains("cat notes.txt"))
    );

    let timeline = trace["timeline"].as_array().unwrap();
    let incoming = timeline
        .iter()
        .filter(|r| r["type"] == "message.in")
        .collect::<Vec<_>>();
    let answers = timeline
        .iter()
        .filter(|r| r["type"] == "generation" && r["payload"]["final_answer"].is_string())
        .collect::<Vec<_>>();
    let outbound = trace["outbound"].as_array().unwrap();
    assert_eq!(incoming.len(), 2);
    assert_eq!(answers.len(), 2);
    assert_eq!(outbound.len(), 2, "{outbound:?}");
    assert_eq!(
        timeline
            .iter()
            .filter(|r| r["type"] == "message.out" && r["payload"]["auto"] == true)
            .count(),
        2
    );
    for (i, body) in ["cat notes.txt", "notes.txt"].into_iter().enumerate() {
        assert_eq!(outbound[i]["kind"], "reply");
        assert_eq!(outbound[i]["body"], body);
        assert_eq!(outbound[i]["status"], "delivered");
        assert_eq!(
            outbound[i]["reply_to"],
            incoming[i]["payload"]["message_id"]
        );
        let answer = &answers[i]["payload"];
        assert_eq!(answer["final_answer"], body);
        assert_eq!(answer["auto_reply_to"], outbound[i]["reply_to"]);
        assert_eq!(answer["out_id"], outbound[i]["id"]);
        assert_eq!(answer["delivered"], true);
        assert_eq!(trace["states"][i + 1]["state"], "waiting");
    }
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
            // 默认情况下，只有 Anthropic 使用正文脚本。
            assert_eq!(
                req["tools"].is_array(),
                name == "switch-tools" || conn != "claude",
                "{at}"
            );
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
            // 文本模式的历史不包含工具调用。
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

/// 08 的例子：每个实例的每个时刻只收到一次提醒，停机错过的只补最近一次。
#[tokio::test(flavor = "multi_thread")]
async fn reminders_reach_each_instance_once() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/replay/duplicate-reminder.json");
    let trace = run_case(&load_case(&path).unwrap()).await.unwrap();
    let got = |t: &Value| -> Vec<(String, u64)> {
        t["timeline"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["payload"]["kind"] == "schedule")
            .map(|r| {
                let due = r["payload"]["due"].as_str().unwrap();
                (due[..10].into(), r["payload"]["skipped"].as_u64().unwrap())
            })
            .collect()
    };
    let day = |d: u32, skipped| (format!("2026-12-{d}"), skipped);
    assert_eq!(
        got(&trace),
        [day(16, 0), day(17, 0), day(18, 0), day(19, 0)]
    );
    let other = &trace["instances"]["周报"];
    assert_eq!(got(other), [day(16, 0), day(17, 0), day(19, 1)]);
}

/// 压缩后的请求从摘要开始，没回复的来信附原文，被压缩的记录和推理不再出现。
#[tokio::test(flavor = "multi_thread")]
async fn compaction_starts_a_new_window() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/replay/compaction.json");
    let trace = run_case(&load_case(&path).unwrap()).await.unwrap();
    let reqs = trace["requests"].as_array().unwrap();
    let text = |i: usize| reqs[i]["messages"].to_string();
    assert!(text(2).contains("[压缩上下文]") && text(2).contains("synthetic-1"));
    assert!(text(3).contains("共 110 行，还没有回复") && text(3).contains("只要总行数"));
    assert!(!text(3).contains("sample line") && !text(3).contains("synthetic-1"));
    // 第二次退回单独的请求：一条消息，带着上一份摘要。
    assert!(text(5).contains("[压缩上下文]"));
    assert_eq!(reqs[6]["messages"].as_array().unwrap().len(), 1);
    assert!(text(6).contains("上一份压缩摘要"));
    assert!(text(7).contains("上一次的结果是 110 行"));
}

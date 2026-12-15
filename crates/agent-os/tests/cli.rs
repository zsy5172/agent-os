//! 命令行：生成密码哈希、显示证书指纹、`serve` 端到端启动与退出。

mod common;

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

use common::*;
use reqwest::StatusCode;

const BIN: &str = env!("CARGO_BIN_EXE_agent-os");

#[test]
fn hash_password_from_stdin_produces_argon2id() {
    let mut child = Command::new(BIN)
        .args(["admin", "hash-password", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"synthetic-cli-password\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let hash = String::from_utf8(out.stdout).unwrap().trim().to_string();
    assert!(hash.starts_with("$argon2id$"), "{hash}");
    assert!(!hash.contains("synthetic-cli-password"));
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn serve_starts_with_self_signed_tls_and_fingerprint_matches() {
    install_provider();
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let text = config_text(
        dir.path(),
        &Opts {
            tls: "self-signed",
            ..Opts::default()
        },
    )
    .replace(
        "listen = \"127.0.0.1:0\"",
        &format!("listen = \"127.0.0.1:{port}\""),
    );
    let cfg = dir.path().join("agent-os.toml");
    std::fs::write(&cfg, text).unwrap();

    let mut child = tokio::process::Command::new(BIN)
        .arg("--config")
        .arg(&cfg)
        .arg("serve")
        .env("RUST_LOG", "warn")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let http = reqwest::Client::builder()
        .no_proxy()
        .tls_danger_accept_invalid_certs(true)
        .tls_info(true)
        .build()
        .unwrap();
    let url = format!("https://127.0.0.1:{port}/api/session");
    let mut resp = None;
    for _ in 0..100 {
        if let Ok(r) = http.get(&url).send().await {
            resp = Some(r);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let resp = resp.expect("serve 没有在时限内开始监听");
    assert_eq!(resp.status(), StatusCode::OK);
    let der = resp
        .extensions()
        .get::<reqwest::tls::TlsInfo>()
        .and_then(|t| t.peer_certificate().map(<[u8]>::to_vec))
        .unwrap();
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["configured"], true);

    let out = Command::new(BIN)
        .arg("--config")
        .arg(&cfg)
        .args(["admin", "tls-fingerprint"])
        .stderr(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success());
    let printed = String::from_utf8(out.stdout).unwrap().trim().to_string();
    use sha2::Digest;
    let hex: Vec<String> = sha2::Sha256::digest(&der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
    assert_eq!(printed, format!("SHA256:{}", hex.join(":")));

    // 同一数据目录不能再启动第二个服务。
    let second = Command::new(BIN)
        .arg("--config")
        .arg(&cfg)
        .arg("serve")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!second.success());

    let pid = rustix::process::Pid::from_raw(child.id().unwrap() as i32).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .expect("SIGTERM 后应退出")
        .unwrap();
    assert!(status.success(), "{status:?}");
}

//! 小工具：时间、随机标识、摘要。

use base64::Engine as _;
use sha2::{Digest, Sha256};

/// 当前 UTC 时间，RFC 3339，毫秒精度。字符串可直接按字典序比较。
pub fn now() -> String {
    fmt_time(chrono::Utc::now())
}

pub fn fmt_time(t: chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn parse_time(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&chrono::Utc))
}

/// `n` 字节随机数的 base64url 编码。
pub fn random_token(n: usize) -> String {
    let mut buf = vec![0u8; n];
    rand::fill(&mut buf[..]);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&buf)
}

/// 由小写字母和数字组成的随机标识，用于实例、工作区和操作。
pub fn random_id(prefix: &str) -> String {
    const ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let mut buf = [0u8; 12];
    rand::fill(&mut buf[..]);
    let body: String = buf
        .iter()
        .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char)
        .collect();
    format!("{prefix}{body}")
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// 让即将执行的程序从描述符 3 取得文件或套接字。源本来就是 3 时，dup2 不会
/// 清除 CLOEXEC，必须单独处理。
///
/// # Safety
/// 只能在子进程的 pre_exec 最后调用。源描述符仍须有效，原来的 3 可以被覆盖，
/// 此后直到 exec 或退出不能再访问它原先指向的文件。
pub(crate) unsafe fn inherit_fd3(src: std::os::fd::RawFd) -> std::io::Result<()> {
    // SAFETY: 调用者保证描述符 3 可以交给子程序使用。两个调用都异步信号安全。
    let r = unsafe {
        if src == 3 {
            libc::fcntl(src, libc::F_SETFD, 0)
        } else {
            libc::dup2(src, 3)
        }
    };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

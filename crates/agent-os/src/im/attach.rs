//! 附件：格式判断、文件名清理、附件库（22 的“附件”，im-entry.md 的“附件”）。

use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// 按文件头判断格式（自定）。判断不出时返回 `None`。
pub fn sniff(head: &[u8]) -> Option<&'static str> {
    let starts = |p: &[u8]| head.starts_with(p);
    if starts(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if starts(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if starts(b"GIF87a") || starts(b"GIF89a") {
        return Some("image/gif");
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    if starts(b"%PDF-") {
        return Some("application/pdf");
    }
    if starts(b"PK\x03\x04") {
        return Some("application/zip");
    }
    if starts(b"OggS") {
        return Some("audio/ogg");
    }
    if head.len() >= 12 && &head[4..8] == b"ftyp" {
        return Some(if &head[8..10] == b"qt" {
            "video/quicktime"
        } else {
            "video/mp4"
        });
    }
    if !head.is_empty() && !head.contains(&0) {
        // 末尾可能截断在多字节字符中间：去掉最后不完整的部分再判断。
        let cut = match std::str::from_utf8(head) {
            Ok(_) => head.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => return None,
        };
        if cut > 0 {
            return Some("text/plain");
        }
    }
    None
}

/// 缩略图只给这四种（22）。
pub fn is_thumbnail_image(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

pub fn extension(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "audio/wav" => "wav",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "audio/ogg" => "ogg",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "text/plain" => "txt",
        _ => return None,
    })
}

/// 清理平台给的文件名（自定）：去掉 `/`、`\`、NUL 和控制字符，去掉开头的点和空白，
/// 截到 120 字节且不切断字符。结果为空时用序号加按格式推断的扩展名。
pub fn sanitize_name(given: Option<&str>, idx: usize, mime: Option<&str>) -> String {
    let cleaned: String = given
        .unwrap_or("")
        .chars()
        .filter(|c| !matches!(c, '/' | '\\') && !c.is_control())
        .collect();
    let trimmed = cleaned.trim_start_matches(|c: char| c == '.' || c.is_whitespace());
    let trimmed = trimmed.trim_end();
    let mut out = String::new();
    for c in trimmed.chars() {
        if out.len() + c.len_utf8() > 120 {
            break;
        }
        out.push(c);
    }
    if out.is_empty() {
        match mime.and_then(extension) {
            Some(ext) => format!("{idx}.{ext}"),
            None => idx.to_string(),
        }
    } else {
        out
    }
}

/// 大小的显示：`182 KB`、`1.2 MB`。
pub fn fmt_size(n: i64) -> String {
    const K: f64 = 1024.0;
    let f = n as f64;
    if f < K {
        format!("{n} B")
    } else if f < K * K {
        format!("{:.0} KB", (f / K).max(1.0))
    } else if f < K * K * K {
        format!("{:.1} MB", f / K / K)
    } else {
        format!("{:.1} GB", f / K / K / K)
    }
}

pub fn store_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("attachments")
}

/// 附件库里一个摘要对应的文件。
pub fn stored_path(data_dir: &Path, digest: &str) -> PathBuf {
    store_dir(data_dir).join(&digest[..2]).join(digest)
}

/// 下载中的临时文件：写入时累计摘要和大小，`finish` 时改名进附件库。
pub struct Download {
    path: PathBuf,
    file: tokio::fs::File,
    hasher: Sha256,
    size: i64,
    head: Vec<u8>,
    limit: i64,
}

impl Download {
    pub async fn new(data_dir: &Path, limit: i64) -> std::io::Result<Self> {
        let dir = store_dir(data_dir).join("tmp");
        tokio::fs::create_dir_all(&dir).await?;
        let path = dir.join(crate::util::random_id("dl-"));
        let file = tokio::fs::File::create(&path).await?;
        Ok(Self {
            path,
            file,
            hasher: Sha256::new(),
            size: 0,
            head: Vec::new(),
            limit,
        })
    }

    pub fn size(&self) -> i64 {
        self.size
    }

    /// 完成下载：返回摘要、格式（判断不出时为 `None`）和大小。
    pub async fn finish(
        mut self,
        data_dir: &Path,
    ) -> std::io::Result<(String, Option<String>, i64)> {
        use tokio::io::AsyncWriteExt as _;
        self.file.flush().await?;
        self.file.sync_all().await?;
        let digest = hex::encode(self.hasher.finalize_reset());
        let target = stored_path(data_dir, &digest);
        tokio::fs::create_dir_all(target.parent().expect("parent")).await?;
        if tokio::fs::try_exists(&target).await? {
            tokio::fs::remove_file(&self.path).await?;
        } else {
            tokio::fs::rename(&self.path, &target).await?;
        }
        Ok((digest, sniff(&self.head).map(str::to_string), self.size))
    }

    pub async fn discard(self) {
        let _ = tokio::fs::remove_file(&self.path).await;
    }
}

impl tokio::io::AsyncWrite for Download {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.size + buf.len() as i64 > self.limit {
            return std::task::Poll::Ready(Err(std::io::Error::other(TooLarge)));
        }
        let this = &mut *self;
        let res = std::pin::Pin::new(&mut this.file).poll_write(cx, buf);
        if let std::task::Poll::Ready(Ok(n)) = &res {
            this.hasher.update(&buf[..*n]);
            this.size += *n as i64;
            if this.head.len() < 8192 {
                let take = (8192 - this.head.len()).min(*n);
                this.head.extend_from_slice(&buf[..take]);
            }
        }
        res
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.file).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.file).poll_shutdown(cx)
    }
}

/// 超过单个附件上限。
#[derive(Debug, thiserror::Error)]
#[error("超过单个附件上限")]
pub struct TooLarge;

pub fn is_too_large(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<TooLarge>())
}

/// 按块读取附件库里的文件（写入工作区用）。
pub fn read_chunks(
    path: &Path,
    chunk: usize,
    mut f: impl FnMut(u64, &[u8], bool) -> Result<(), crate::memory::MemoryError>,
) -> Result<(), crate::memory::MemoryError> {
    if chunk == 0 {
        return Err(std::io::Error::other("附件分块不能为零").into());
    }
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let mut buf = vec![0u8; chunk];
    let mut offset = 0u64;
    loop {
        let mut filled = 0;
        while filled < chunk {
            let n = file.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        let last = offset + filled as u64 >= len;
        if !last && filled < chunk {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
        }
        f(offset, &buf[..filled], last)?;
        offset += filled as u64;
        if last {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_by_header_not_extension() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff(b"\xff\xd8\xff\xe0"), Some("image/jpeg"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b"%PDF-1.7"), Some("application/pdf"));
        assert_eq!(sniff(b"\0\0\0\x18ftypisom"), Some("video/mp4"));
        assert_eq!(sniff("构建失败\n".as_bytes()), Some("text/plain"));
        assert_eq!(sniff(b"<svg"), Some("text/plain"));
        assert!(!is_thumbnail_image("text/plain"));
        assert_eq!(sniff(b"\x00\x01\x02"), None);
        // 截断在多字节字符中间仍算文本。
        let s = "日志".as_bytes();
        assert_eq!(sniff(&s[..4]), Some("text/plain"));
    }

    #[test]
    fn cleans_names() {
        assert_eq!(
            sanitize_name(Some("../../etc/passwd"), 1, None),
            "etcpasswd"
        );
        assert_eq!(sanitize_name(Some(".hidden"), 1, None), "hidden");
        assert_eq!(sanitize_name(Some("a\u{0}b\nc.txt"), 1, None), "abc.txt");
        assert_eq!(sanitize_name(None, 2, Some("image/png")), "2.png");
        assert_eq!(sanitize_name(Some("..."), 3, None), "3");
        let long = "日".repeat(100);
        let n = sanitize_name(Some(&long), 1, None);
        assert!(n.len() <= 120 && n.chars().all(|c| c == '日'), "{n}");
        assert_eq!(fmt_size(500), "500 B");
        assert_eq!(fmt_size(182 * 1024), "182 KB");
        assert_eq!(fmt_size(1_258_291), "1.2 MB");
    }
}

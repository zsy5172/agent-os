//! 实例里的 `agent call` 与 Main 之间的通话格式（live.md 的“从设备上通话”）。
//! 每个包是 `u8 种类 | u32 长度（大端）| 内容`，声音是 24 kHz 单声道 16 位小端 PCM。

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const RATE: usize = 24_000;
/// 20 毫秒的声音。
pub const FRAME: usize = RATE / 50 * 2;
/// 上行每个包最多 500 毫秒，与浏览器相同。
pub const UPLOAD: usize = RATE;
/// 单个包的上限。
const LIMIT: usize = 256 * 1024;

/// 声音的响度（均方根）。
pub fn level(pcm: &[u8]) -> f32 {
    let n = (pcm.len() / 2).max(1) as f32;
    let sum: f32 = pcm
        .chunks_exact(2)
        .map(|b| (i16::from_le_bytes([b[0], b[1]]) as f32).powi(2))
        .sum();
    (sum / n).sqrt()
}

/// 记住环境有多安静，判断有没有人出声。话筒的增益各不相同，不能用固定的音量判断。
#[derive(Default)]
pub struct Noise(f32);

impl Noise {
    pub fn hear(&mut self, pcm: &[u8]) {
        let level = level(pcm);
        // 全零不是环境的声音，是静音。安静时马上跟着降，变吵时每秒只涨一成。
        if level >= 1.0 {
            let seconds = pcm.len() as f32 / (RATE * 2) as f32;
            self.0 = match self.0 {
                0.0 => level,
                quiet => level.min(quiet * (1.0 + 0.1 * seconds)),
            };
        }
    }

    /// 超过这个音量算有人出声。
    pub fn limit(&self) -> f32 {
        (self.0 * 4.0).max(150.0)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Packet {
    Audio(Vec<u8>),
    Note(Value),
}

/// 读一个包。在包的边界断开返回 `None`。不能在 `select!` 里取消。
pub async fn read<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<Packet>> {
    let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string());
    let mut head = [0u8; 5];
    if r.read(&mut head[..1]).await? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut head[1..]).await?;
    let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
    if len > LIMIT {
        return Err(bad("通话数据过长"));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    match head[0] {
        0 => Ok(Some(Packet::Audio(body))),
        1 => serde_json::from_slice(&body)
            .map(|v| Some(Packet::Note(v)))
            .map_err(|_| bad("通话数据无效")),
        _ => Err(bad("通话数据无效")),
    }
}

pub async fn write<W: AsyncWrite + Unpin>(w: &mut W, p: &Packet) -> std::io::Result<()> {
    let note;
    let (kind, body) = match p {
        Packet::Audio(b) => (0u8, b.as_slice()),
        Packet::Note(v) => {
            note = v.to_string();
            (1, note.as_bytes())
        }
    };
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(kind);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(body);
    w.write_all(&out).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn packets_round_trip_and_bad_ones_are_refused() {
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        let sent = [
            Packet::Note(json!({"type": "ready"})),
            Packet::Audio(vec![1, 2, 3, 4]),
        ];
        for p in &sent {
            write(&mut a, p).await.unwrap();
        }
        for p in &sent {
            assert_eq!(read(&mut b).await.unwrap().as_ref(), Some(p));
        }
        a.write_all(&[0, 0xff, 0, 0, 0]).await.unwrap();
        assert!(read(&mut b).await.is_err());
        drop(a);
        assert_eq!(read(&mut b).await.unwrap(), None);
    }
}

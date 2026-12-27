//! 原生媒体输入（23，见 docs/implementation/native-media.md）：类型判断、检查和规整。
//! 解码和读时长只在实例里的 CLI 进程做；宿主只核对规整后内容的文件头、要素和大小。

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

/// 读取前单个文件的上限。
pub const SOURCE_MAX: usize = 32 * 1024 * 1024;
pub const IMAGE_MAX: usize = 5 * 1024 * 1024;
/// 规整后任何附件的上限。
pub const MEDIA_MAX: usize = 20 * 1024 * 1024;
pub const CHUNK: usize = 512 * 1024;
/// 每次请求附带的附件个数和请求大小，配置只能调低。
pub const REQUEST_COUNT: usize = 50;
pub const REQUEST_MAX: usize = 20 * 1024 * 1024;
/// 首版音频时长的上限，配置只能调低。
pub const AUDIO_SECONDS: u64 = 120;
/// MP3 的帧之间最多容忍多少杂项数据。
const MP3_JUNK: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Image,
    Audio,
    Pdf,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Image => "image",
            Kind::Audio => "audio",
            Kind::Pdf => "pdf",
        }
    }

    pub fn of_mime(mime: &str) -> Option<Self> {
        match mime {
            "image/png" | "image/jpeg" => Some(Kind::Image),
            "audio/wav" | "audio/mpeg" => Some(Kind::Audio),
            "application/pdf" => Some(Kind::Pdf),
            _ => None,
        }
    }
}

/// 字节数：整数，或带 `KiB`、`MiB` 的字符串。
pub(crate) fn size<'de, D: Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        N(usize),
        S(String),
    }
    match Raw::deserialize(d)? {
        Raw::N(n) => Ok(n),
        Raw::S(s) => parse_size(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("大小写成 {s}，应为整数字节或 20MiB"))),
    }
}

/// [`size`]，用于可以不写的项。
pub fn optional_size<'de, D: Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
    size(d).map(Some)
}

fn parse_size(s: &str) -> Option<usize> {
    let s = s.trim();
    let (n, unit) = [("KiB", 1024), ("MiB", 1024 * 1024)]
        .iter()
        .find_map(|(u, k)| Some((s.strip_suffix(u)?, *k)))
        .unwrap_or((s, 1));
    n.trim().parse::<usize>().ok()?.checked_mul(unit)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageLimits {
    #[serde(deserialize_with = "size")]
    pub max_bytes: usize,
    pub tokens: u64,
}

impl Default for ImageLimits {
    fn default() -> Self {
        Self {
            max_bytes: IMAGE_MAX,
            tokens: 1600,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AudioLimits {
    pub max_seconds: u64,
    #[serde(deserialize_with = "size")]
    pub max_bytes: usize,
    pub tokens_per_second: u64,
}

impl Default for AudioLimits {
    fn default() -> Self {
        Self {
            max_seconds: AUDIO_SECONDS,
            max_bytes: MEDIA_MAX,
            tokens_per_second: 25,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PdfLimits {
    #[serde(deserialize_with = "size")]
    pub max_bytes: usize,
    pub bytes_per_token: u64,
}

impl Default for PdfLimits {
    fn default() -> Self {
        Self {
            max_bytes: MEDIA_MAX,
            bytes_per_token: 100,
        }
    }
}

/// `[model_connections.media_limits]`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub image: ImageLimits,
    pub audio: AudioLimits,
    pub pdf: PdfLimits,
}

impl Limits {
    pub fn validate(&self) -> Result<()> {
        for (name, n, max) in [
            ("image.max_bytes", self.image.max_bytes, IMAGE_MAX),
            ("audio.max_bytes", self.audio.max_bytes, MEDIA_MAX),
            ("pdf.max_bytes", self.pdf.max_bytes, MEDIA_MAX),
            (
                "audio.max_seconds",
                self.audio.max_seconds as usize,
                AUDIO_SECONDS as usize,
            ),
        ] {
            ensure!(n > 0 && n <= max, "media_limits.{name} 须为 1 到 {max}");
        }
        ensure!(
            self.image.tokens > 0
                && self.audio.tokens_per_second > 0
                && self.pdf.bytes_per_token > 0,
            "media_limits 里估算 token 的数值必须大于 0"
        );
        Ok(())
    }

    /// 告诉实例里的 CLI 的上限。
    pub fn accept(&self, kind: Kind) -> Accept {
        let (max_bytes, max_seconds) = match kind {
            Kind::Image => (self.image.max_bytes, None),
            Kind::Audio => (self.audio.max_bytes, Some(self.audio.max_seconds)),
            Kind::Pdf => (self.pdf.max_bytes, None),
        };
        Accept {
            max_bytes,
            max_seconds,
        }
    }

    /// 估算窗口占用时按多少 token 计。
    pub fn tokens(&self, kind: Kind, bytes: usize, seconds: u64) -> u64 {
        match kind {
            Kind::Image => self.image.tokens,
            Kind::Audio => seconds.saturating_mul(self.audio.tokens_per_second),
            Kind::Pdf => (bytes as u64).div_ceil(self.pdf.bytes_per_token),
        }
    }
}

/// 当前型号对一种类型的上限。新旧版本的 CLI 和宿主可能不同，多出的字段忽略。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accept {
    pub max_bytes: usize,
    #[serde(default)]
    pub max_seconds: Option<u64>,
}

/// `attach limits` 的回答：当前型号接受的类型，键是 [`Kind::name`]。
pub type Accepts = BTreeMap<String, Accept>;

/// 类型以外的要素，随 `attach begin` 送回宿主。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub kind: Kind,
    /// 音频的秒数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
    /// 图片缩小之前的宽高。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<(u32, u32)>,
}

impl Meta {
    /// 从规整后的内容读出要素，用于回放的合成附件。
    pub fn of(bytes: &[u8]) -> Result<Self> {
        let (kind, seconds) = match sniff(bytes) {
            Some(Format::Image(_)) => (Kind::Image, None),
            Some(Format::Wav | Format::Mp3) => (Kind::Audio, Some(seconds(bytes)?)),
            Some(Format::Pdf) => (Kind::Pdf, None),
            _ => bail!("不支持的文件类型"),
        };
        Ok(Self {
            kind,
            seconds,
            original: None,
        })
    }
}

/// 按文件头判断出的格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Image(image::ImageFormat),
    OtherImage,
    Wav,
    Mp3,
    OtherAudio,
    Pdf,
    Video,
}

fn sniff(b: &[u8]) -> Option<Format> {
    let at = |p: usize, s: &[u8]| b.get(p..p + s.len()) == Some(s);
    if at(0, b"RIFF") {
        return match b.get(8..12)? {
            b"WAVE" => Some(Format::Wav),
            b"AVI " => Some(Format::Video),
            b"WEBP" => Some(Format::Image(image::ImageFormat::WebP)),
            _ => None,
        };
    }
    if at(4, b"ftyp") {
        return Some(match b.get(8..12)? {
            b"M4A " | b"M4B " | b"M4P " => Format::OtherAudio,
            b"heic" | b"heix" | b"mif1" | b"msf1" | b"avif" | b"avis" => Format::OtherImage,
            _ => Format::Video,
        });
    }
    if at(0, b"%PDF-") {
        return Some(Format::Pdf);
    }
    if at(0, b"\x1a\x45\xdf\xa3") || at(0, b"\0\0\x01\xba") || at(0, b"FLV\x01") {
        return Some(Format::Video);
    }
    if at(0, b"OggS") || at(0, b"fLaC") {
        return Some(Format::OtherAudio);
    }
    if at(0, b"ID3") || mp3_start(b, 0) {
        return Some(Format::Mp3);
    }
    // ADTS AAC：同步字后面的层编号是 0。
    if b.len() > 2 && b[0] == 0xff && b[1] & 0xf6 == 0xf0 {
        return Some(Format::OtherAudio);
    }
    match image::guess_format(b).ok()? {
        f @ (image::ImageFormat::Png
        | image::ImageFormat::Jpeg
        | image::ImageFormat::Gif
        | image::ImageFormat::WebP) => Some(Format::Image(f)),
        _ => Some(Format::OtherImage),
    }
}

/// 实例里规整好、可以送回宿主的文件。
#[derive(Debug)]
pub struct Prepared {
    pub bytes: Vec<u8>,
    pub meta: Meta,
}

/// 在实例里读取、判断和规整一个文件。
pub fn prepare(path: &Path, accepts: &Accepts) -> Result<Prepared> {
    use rustix::fs::{Mode, OFlags, open};
    let f = std::fs::File::from(open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let meta = f.metadata()?;
    ensure!(meta.is_file(), "只接受普通文件");
    ensure!(meta.len() <= SOURCE_MAX as u64, "文件超过 32 MiB");
    let mut raw = Vec::new();
    let mut f = f.take((SOURCE_MAX + 1) as u64);
    // 先看文件头，当前型号不接受的类型不用读完。
    f.by_ref().take(64 * 1024).read_to_end(&mut raw)?;
    let format = sniff(&raw);
    let accept = |kind: Kind| {
        accepts
            .get(kind.name())
            .with_context(|| format!("当前模型不接受 {}", kind.name()))
    };
    let (kind, limit) = match format {
        Some(Format::Image(_)) => (Kind::Image, accept(Kind::Image)?),
        Some(Format::OtherImage) => {
            accept(Kind::Image)?;
            bail!("仅接受 PNG、JPEG、GIF、WebP")
        }
        Some(Format::Wav | Format::Mp3) => (Kind::Audio, accept(Kind::Audio)?),
        Some(Format::OtherAudio) => {
            accept(Kind::Audio)?;
            bail!("当前模型只接受 wav、mp3，先用程序转换")
        }
        Some(Format::Pdf) => (Kind::Pdf, accept(Kind::Pdf)?),
        Some(Format::Video) => bail!("当前模型不接受 video，可以抽帧后附带图片"),
        None => bail!("不支持的文件类型；文本用 cat 等命令读"),
    };
    f.read_to_end(&mut raw)?;
    ensure!(raw.len() <= SOURCE_MAX, "文件超过 32 MiB");
    let mut meta = Meta {
        kind,
        seconds: None,
        original: None,
    };
    let bytes = match format {
        Some(Format::Image(f)) => {
            let (bytes, original) = normalize(raw, f, limit.max_bytes)?;
            meta.original = Some(original);
            bytes
        }
        Some(Format::Wav | Format::Mp3) => {
            let s = seconds(&raw)?;
            let max = limit.max_seconds.unwrap_or(AUDIO_SECONDS);
            ensure!(s <= max as f64, "音频长 {s:.1} 秒，超过 {max} 秒的上限");
            meta.seconds = Some((s * 1000.0).round() / 1000.0);
            raw
        }
        _ => raw,
    };
    ensure!(
        bytes.len() <= limit.max_bytes,
        "{} 超过 {} 的上限",
        kind.name(),
        crate::im::attach::fmt_size(limit.max_bytes as i64)
    );
    Ok(Prepared { bytes, meta })
}

/// 宿主核对送回的内容，返回写进会话记录的 MIME 和要素。
pub fn validate(meta: &Meta, bytes: &[u8], accept: &Accept) -> Result<Value> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= accept.max_bytes,
        "附件大小不在允许范围"
    );
    let mut out = match meta.kind {
        Kind::Image => {
            let (mime, w, h) = image_header(bytes)?;
            let mut v = json!({"mime": mime, "width": w, "height": h});
            if let Some(o) = meta.original.filter(|o| *o != (w, h)) {
                ensure!(dimensions_ok(o, 16_384), "图片尺寸超过上限");
                v["original"] = json!(o);
            }
            v
        }
        Kind::Audio => {
            let mime = match sniff(bytes) {
                Some(Format::Wav) => "audio/wav",
                Some(Format::Mp3) => "audio/mpeg",
                _ => bail!("宿主只接受 WAV 或 MP3"),
            };
            let max = accept.max_seconds.unwrap_or(AUDIO_SECONDS) as f64;
            let s = meta.seconds.context("音频缺少时长")?;
            ensure!(s > 0.0 && s <= max, "音频时长不在允许范围");
            json!({"mime": mime, "seconds": s})
        }
        Kind::Pdf => {
            ensure!(sniff(bytes) == Some(Format::Pdf), "不是 PDF 文件");
            json!({"mime": "application/pdf"})
        }
    };
    out["bytes"] = json!(bytes.len());
    Ok(out)
}

/// WAV 或 MP3 的时长。
fn seconds(b: &[u8]) -> Result<f64> {
    let s = if b.starts_with(b"RIFF") {
        wav_seconds(b)
    } else {
        mp3_seconds(b)
    }
    .context("读不出音频时长")?;
    ensure!(s > 0.0, "音频没有内容");
    Ok(s)
}

fn le32(b: &[u8], p: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(p..p + 4)?.try_into().ok()?) as usize)
}

fn wav_seconds(b: &[u8]) -> Option<f64> {
    let mut p = 12;
    let mut rate = None;
    loop {
        let (id, len, body) = (b.get(p..p + 4)?, le32(b, p + 4)?, p + 8);
        match id {
            b"fmt " => rate = Some(le32(b, body + 8)?).filter(|r| *r > 0),
            b"data" => {
                let left = b.len() - body;
                // 边录边写的文件没有回填长度。
                let n = if len == 0 || len == u32::MAX as usize {
                    left
                } else {
                    len.min(left)
                };
                return Some(n as f64 / rate? as f64);
            }
            _ => {}
        }
        p = body.checked_add(len)?.checked_add(len & 1)?;
    }
}

/// 一个 MPEG Layer III 帧头：帧的字节数和秒数。
fn mp3_frame(b: &[u8], p: usize) -> Option<(usize, f64)> {
    const V1: [usize; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const V2: [usize; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let h = b.get(p..p + 4)?;
    if h[0] != 0xff || h[1] & 0xe0 != 0xe0 || (h[1] >> 1) & 3 != 1 {
        return None;
    }
    let base = *[44_100, 48_000, 32_000].get(usize::from((h[2] >> 2) & 3))?;
    let (rates, rate, samples) = match (h[1] >> 3) & 3 {
        3 => (V1, base, 1152),
        2 => (V2, base / 2, 576),
        0 => (V2, base / 4, 576),
        _ => return None,
    };
    let kbps = *rates.get(usize::from(h[2] >> 4)).filter(|k| **k > 0)?;
    let len = samples / 8 * kbps * 1000 / rate + usize::from((h[2] >> 1) & 1);
    Some((len, samples as f64 / rate as f64))
}

/// `p` 处是一个帧，并且紧接着又是一个帧或文件末尾。
fn mp3_start(b: &[u8], p: usize) -> bool {
    mp3_frame(b, p).is_some_and(|(n, _)| p + n == b.len() || mp3_frame(b, p + n).is_some())
}

fn mp3_seconds(b: &[u8]) -> Option<f64> {
    let mut p = 0;
    while b.get(p..p + 3) == Some(b"ID3") {
        let h = b.get(p..p + 10)?;
        let n = h[6..10]
            .iter()
            .fold(0usize, |n, x| (n << 7) | usize::from(x & 0x7f));
        p = p + 10 + n + if h[5] & 0x10 != 0 { 10 } else { 0 };
    }
    let (mut total, mut junk, mut synced) = (0.0, 0, false);
    while p + 4 <= b.len() {
        if (synced || mp3_start(b, p))
            && let Some((n, s)) = mp3_frame(b, p)
        {
            if p + n > b.len() {
                break;
            }
            (total, junk, synced) = (total + s, 0, true);
            p += n;
        } else if b[p..].starts_with(b"TAG") || b[p..].starts_with(b"APETAGEX") {
            break;
        } else {
            (synced, junk, p) = (false, junk + 1, p + 1);
            if junk > MP3_JUNK {
                return None;
            }
        }
    }
    (total > 0.0).then_some(total)
}

fn dimensions_ok((w, h): (u32, u32), side: u32) -> bool {
    w > 0 && h > 0 && w <= side && h <= side && u64::from(w) * u64::from(h) <= 40_000_000
}

/// 解码、缩小并重新编码，返回内容和原图宽高。
fn normalize(
    raw: Vec<u8>,
    format: image::ImageFormat,
    max: usize,
) -> Result<(Vec<u8>, (u32, u32))> {
    let original = image::ImageReader::with_format(Cursor::new(&raw), format).into_dimensions()?;
    ensure!(dimensions_ok(original, 16_384), "图片尺寸超过上限");
    let mut reader = image::ImageReader::with_format(Cursor::new(raw), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let mut decoded = reader.decode()?;
    if original.0.max(original.1) > 2048 {
        decoded = decoded.resize(2048, 2048, image::imageops::FilterType::Triangle);
    }
    let mut png = Cursor::new(Vec::new());
    decoded.write_to(&mut png, image::ImageFormat::Png)?;
    let bytes = if png.get_ref().len() <= max.min(2 * 1024 * 1024) {
        png.into_inner()
    } else {
        let rgba = decoded.into_rgba8();
        let mut rgb = image::RgbImage::new(rgba.width(), rgba.height());
        for (src, dst) in rgba.pixels().zip(rgb.pixels_mut()) {
            let a = u32::from(src[3]);
            for i in 0..3 {
                dst[i] = ((u32::from(src[i]) * a + 255 * (255 - a) + 127) / 255) as u8;
            }
        }
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85).encode_image(&rgb)?;
        jpeg
    };
    image_header(&bytes)?;
    Ok((bytes, original))
}

/// 读 PNG 的 IHDR 或 JPEG 的 SOF 段里的宽高，不解码像素。
fn image_header(bytes: &[u8]) -> Result<(&'static str, u32, u32)> {
    let (mime, w, h) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ensure!(bytes.get(8..16) == Some(b"\0\0\0\x0dIHDR"), "无效 PNG 头");
        let d = bytes.get(16..24).context("PNG 头不完整")?;
        (
            "image/png",
            u32::from_be_bytes(d[..4].try_into()?),
            u32::from_be_bytes(d[4..].try_into()?),
        )
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        let mut p = 2;
        let dims = loop {
            ensure!(bytes.get(p) == Some(&0xff), "无效 JPEG 段");
            while bytes.get(p) == Some(&0xff) {
                p += 1;
            }
            let marker = *bytes.get(p).context("JPEG 段不完整")?;
            p += 1;
            ensure!(!matches!(marker, 0x00 | 0xda | 0xd9), "JPEG 缺少尺寸");
            let n = u16::from_be_bytes(bytes.get(p..p + 2).context("JPEG 段不完整")?.try_into()?)
                as usize;
            ensure!(n >= 2 && p + n <= bytes.len(), "JPEG 段长度无效");
            if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
                ensure!(n >= 7, "JPEG 尺寸不完整");
                let h = u16::from_be_bytes(bytes[p + 3..p + 5].try_into()?) as u32;
                let w = u16::from_be_bytes(bytes[p + 5..p + 7].try_into()?) as u32;
                break (w, h);
            }
            p += n;
            ensure!(p < 128 * 1024, "JPEG 尺寸头超过上限");
        };
        ("image/jpeg", dims.0, dims.1)
    } else {
        bail!("宿主只接受规整后的 PNG 或 JPEG")
    };
    ensure!(dimensions_ok((w, h), 2048), "规整图片尺寸超过上限");
    Ok((mime, w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(rate: u32, data: usize, declared: u32) -> Vec<u8> {
        let mut b = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
        b.extend((rate / 2).to_le_bytes());
        b.extend(rate.to_le_bytes());
        b.extend(b"\x02\0\x10\0LIST\x03\0\0\0abc\0data");
        b.extend(declared.to_le_bytes());
        b.resize(b.len() + data, 0);
        b
    }

    /// MPEG-1 Layer III、44.1 kHz，`idx` 是码率编号。
    fn frame(idx: u8) -> Vec<u8> {
        let mut b = vec![0xff, 0xfb, idx << 4, 0];
        let n = mp3_frame(&b, 0).unwrap().0;
        b.resize(n, 0);
        b
    }

    fn accepts(kinds: &[Kind]) -> Accepts {
        let l = Limits::default();
        kinds
            .iter()
            .map(|k| (k.name().to_string(), l.accept(*k)))
            .collect()
    }

    fn write(dir: &tempfile::TempDir, bytes: &[u8]) -> std::path::PathBuf {
        let p = dir.path().join("无扩展名");
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn audio_duration_from_headers() {
        let close = |b: &[u8], s: f64| {
            let got = seconds(b).unwrap();
            assert!((got - s).abs() < 0.001, "{got} ≠ {s}");
        };
        close(&wav(32_000, 64_000, 64_000), 2.0);
        // 边录边写没有回填长度；声明得比文件长时按实际内容。
        for declared in [0, u32::MAX, 1 << 30] {
            close(&wav(32_000, 48_000, declared), 1.5);
        }
        let one = 1152.0 / 44_100.0;
        let cbr = frame(9).repeat(40);
        close(&cbr, 40.0 * one);
        let vbr: Vec<u8> = (0..60).flat_map(|i| frame(1 + i % 14)).collect();
        close(&vbr, 60.0 * one);
        // ID3v2 标签、中间的杂项、ID3v1 标签和不完整的最后一帧都不影响。
        let mut b = b"ID3\x04\0\0\0\0\x01\x00".to_vec();
        b.resize(10 + 128, 0xff);
        b.extend(&cbr);
        b.extend([0u8; 500]);
        b.extend(&vbr);
        let whole = b.len();
        b.extend(b"TAG");
        b.resize(whole + 128, b'x');
        close(&b, 100.0 * one);
        let mut cut = cbr.clone();
        cut.truncate(cut.len() - 10);
        close(&cut, 39.0 * one);

        for bad in [
            wav(0, 100, 100),
            wav(32_000, 0, 0),
            b"RIFF\0\0\0\0WAVEdata\x04\0\0\0abcd".to_vec(),
            b"RIFF\0\0\0\0WAVEfmt \xff\xff\xff\xff".to_vec(),
            b"ID3\x04\0\0\x7f\x7f\x7f\x7f".to_vec(),
            [b"ID3\x04\0\0\0\0\0\0".to_vec(), vec![7; 200_000]].concat(),
        ] {
            assert!(seconds(&bad).is_err());
        }
    }

    #[test]
    fn files_are_judged_by_header() {
        let dir = tempfile::tempdir().unwrap();
        let all = accepts(&[Kind::Image, Kind::Audio, Kind::Pdf]);
        let err = |b: &[u8], a: &Accepts| prepare(&write(&dir, b), a).unwrap_err().to_string();

        let p = prepare(&write(&dir, b"%PDF-1.7\n%%EOF"), &all).unwrap();
        assert_eq!((p.meta.kind, p.bytes.len()), (Kind::Pdf, 14));
        let p = prepare(&write(&dir, &frame(9).repeat(3)), &all).unwrap();
        assert_eq!(p.meta.kind, Kind::Audio);
        assert_eq!(p.meta.seconds, Some(0.078));
        let p = prepare(&write(&dir, &wav(32_000, 32_000, 32_000)), &all).unwrap();
        assert_eq!(p.meta.seconds, Some(1.0));

        // 不接受的类型、不能携带的格式和文本各有说明。
        let image_only = accepts(&[Kind::Image]);
        assert_eq!(err(b"%PDF-1.7", &image_only), "当前模型不接受 pdf");
        assert_eq!(
            err(&frame(9).repeat(2), &image_only),
            "当前模型不接受 audio"
        );
        assert_eq!(err(b"OggS\0\0\0\0", &image_only), "当前模型不接受 audio");
        for b in [
            &b"OggS\0\0"[..],
            b"fLaC\0\0\0\x22",
            b"\0\0\0\x20ftypM4A ",
            b"\xff\xf1\x50\x80",
        ] {
            assert!(err(b, &all).contains("只接受 wav、mp3"));
        }
        for b in [
            &b"\0\0\0\x20ftypisom"[..],
            b"\x1a\x45\xdf\xa3",
            b"RIFF\0\0\0\0AVI ",
        ] {
            assert!(err(b, &all).contains("不接受 video"));
        }
        assert!(err(b"\0\0\0\x18ftypheic", &all).contains("PNG"));
        assert!(err("# 说明\n".as_bytes(), &all).contains("cat"));
        assert!(err(b"", &all).contains("不支持"));
        assert!(err(&wav(32_000, 32_000 * 121, 0), &all).contains("超过 120 秒"));
        let mut small = all.clone();
        small.get_mut("pdf").unwrap().max_bytes = 8;
        assert!(err(b"%PDF-1.7\n", &small).contains("超过"));
        assert!(
            prepare(dir.path(), &all)
                .unwrap_err()
                .to_string()
                .contains("普通文件")
        );
        let huge = std::fs::File::create(dir.path().join("huge")).unwrap();
        huge.set_len(SOURCE_MAX as u64 + 1).unwrap();
        let e = prepare(&dir.path().join("huge"), &all).unwrap_err();
        assert!(e.to_string().contains("32 MiB"), "{e}");
    }

    #[test]
    fn images_shrink_and_keep_the_original_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        image::RgbImage::from_pixel(4096, 16, image::Rgb([9, 9, 9]))
            .save_with_format(&path, image::ImageFormat::Png)
            .unwrap();
        let a = accepts(&[Kind::Image]);
        let p = prepare(&path, &a).unwrap();
        let v = validate(&p.meta, &p.bytes, &a["image"]).unwrap();
        assert_eq!((&v["width"], &v["height"]), (&json!(2048), &json!(8)));
        assert_eq!(v["original"], json!([4096, 16]));

        // PNG 超过 2 MiB 改为 JPEG；上限调低后超出的报错。
        let mut x = 7u32;
        let noise = image::RgbImage::from_fn(1000, 900, |_, _| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgb([(x >> 24) as u8, (x >> 16) as u8, (x >> 8) as u8])
        });
        noise
            .save_with_format(&path, image::ImageFormat::Png)
            .unwrap();
        let p = prepare(&path, &a).unwrap();
        assert_eq!(image_header(&p.bytes).unwrap(), ("image/jpeg", 1000, 900));
        let mut small = a.clone();
        small.get_mut("image").unwrap().max_bytes = 100_000;
        let e = prepare(&path, &small).unwrap_err().to_string();
        assert_eq!(e, "image 超过 98 KB 的上限");

        // GIF 只取第一帧；符号链接按本机文件系统解析。
        let mut gif = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut gif);
            for c in [10, 200] {
                let f = image::RgbaImage::from_pixel(4, 4, image::Rgba([c, c, c, 255]));
                enc.encode_frame(image::Frame::new(f)).unwrap();
            }
        }
        std::fs::write(&path, &gif).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let p = prepare(&link, &a).unwrap();
        let first = image::load_from_memory(&p.bytes).unwrap().into_rgb8();
        assert!(first.get_pixel(0, 0)[0] < 50);

        // 尺寸超限的不解码，SVG 和坏掉的图片报错。
        let mut big = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        big.extend(16_385u32.to_be_bytes());
        big.extend(1u32.to_be_bytes());
        big.extend(b"\x08\x02\0\0\0");
        let crc = {
            let mut c = !0u32;
            for b in &big[12..29] {
                c ^= u32::from(*b);
                for _ in 0..8 {
                    c = (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg());
                }
            }
            !c
        };
        big.extend(crc.to_be_bytes());
        big.extend(b"\0\0\0\0IDAT\x35\xaf\x06\x1e");
        for (b, want) in [
            (big, "尺寸"),
            (
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec(),
                "不支持",
            ),
            (b"\x89PNG\r\n\x1a\nbroken".to_vec(), ""),
        ] {
            std::fs::write(&path, b).unwrap();
            let e = prepare(&path, &a).unwrap_err().to_string();
            assert!(e.contains(want), "{e}");
        }
    }

    #[test]
    fn host_checks_header_kind_and_elements() {
        let l = Limits::default();
        let check = |kind, seconds, b: &[u8]| {
            let meta = Meta {
                kind,
                seconds,
                original: None,
            };
            validate(&meta, b, &l.accept(kind))
        };
        let mp3 = frame(9).repeat(2);
        let v = check(Kind::Audio, Some(3.5), &mp3).unwrap();
        assert_eq!(
            v,
            json!({"mime": "audio/mpeg", "seconds": 3.5, "bytes": mp3.len()})
        );
        for s in [None, Some(0.0), Some(-1.0), Some(121.0), Some(f64::NAN)] {
            assert!(check(Kind::Audio, s, &mp3).is_err(), "{s:?}");
        }
        assert!(check(Kind::Audio, Some(1.0), b"%PDF-1.7").is_err());
        assert!(check(Kind::Pdf, None, &mp3).is_err());
        assert!(check(Kind::Pdf, None, b"").is_err());
        assert!(check(Kind::Image, None, b"%PDF-1.7").is_err());
        assert_eq!(l.tokens(Kind::Audio, 0, 2), 50);
        assert_eq!(l.tokens(Kind::Pdf, 1001, 0), 11);
    }

    #[test]
    fn sizes_with_units() {
        for (s, n) in [
            ("20MiB", Some(20 << 20)),
            ("512 KiB", Some(512 << 10)),
            ("7", Some(7)),
        ] {
            assert_eq!(parse_size(s), n);
        }
        for s in ["20MB", "", "-1", "1.5MiB", "99999999999999999999MiB"] {
            assert_eq!(parse_size(s), None, "{s}");
        }
    }
}

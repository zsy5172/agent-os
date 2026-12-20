//! Native image input: dimensions and normalization are bounded in the guest;
//! the host validates the already normalized envelope without decoding pixels.

use std::io::{Cursor, Read};
use std::path::Path;

use anyhow::{Context, Result, ensure};

pub const SOURCE_MAX: usize = 32 * 1024 * 1024;
pub const IMAGE_MAX: usize = 5 * 1024 * 1024;
pub const CHUNK: usize = 512 * 1024;
pub const IMAGE_COUNT: usize = 50;
pub const REQUEST_MAX: usize = 20 * 1024 * 1024;

fn dimensions_ok((w, h): (u32, u32), side: u32) -> bool {
    w > 0 && h > 0 && w <= side && h <= side && u64::from(w) * u64::from(h) <= 40_000_000
}

pub fn normalize(path: &Path) -> Result<(Vec<u8>, (u32, u32))> {
    use rustix::fs::{Mode, OFlags, open};
    let f = std::fs::File::from(open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let meta = f.metadata()?;
    ensure!(meta.is_file(), "只接受普通文件");
    ensure!(meta.len() <= SOURCE_MAX as u64, "图片文件超过 32 MiB");
    let mut raw = Vec::new();
    f.take((SOURCE_MAX + 1) as u64).read_to_end(&mut raw)?;
    ensure!(raw.len() <= SOURCE_MAX, "图片文件超过 32 MiB");
    let format = image::guess_format(&raw)?;
    ensure!(
        matches!(
            format,
            image::ImageFormat::Png
                | image::ImageFormat::Jpeg
                | image::ImageFormat::Gif
                | image::ImageFormat::WebP
        ),
        "仅接受 PNG、JPEG、GIF、WebP"
    );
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
    let bytes = if png.get_ref().len() <= 2 * 1024 * 1024 {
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
    validate(&bytes)?;
    Ok((bytes, original))
}

/// Parse a bounded PNG IHDR or JPEG SOF marker. No pixel decoder on Main.
pub fn validate(bytes: &[u8]) -> Result<(&'static str, u32, u32)> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= IMAGE_MAX,
        "图片超过 5 MiB"
    );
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
        anyhow::bail!("宿主只接受规整后的 PNG 或 JPEG")
    };
    ensure!(dimensions_ok((w, h), 2048), "规整图片尺寸超过上限");
    Ok((mime, w, h))
}

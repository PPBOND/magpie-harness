use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader, Limits};
use serde_json::{Value, json};
use std::io::{BufRead, Cursor, Read};

pub const MAX_ENCODED: usize = 8 * 1024 * 1024;
const MAX_RAW: usize = MAX_ENCODED / 4 * 3;
const PNG_MIN: usize = 256 << 10;

pub fn block(mime: &str, data: &str) -> Result<Value> {
    ensure!(
        matches!(
            mime,
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ),
        "Unsupported image type"
    );
    ensure!(
        !data.is_empty() && data.len() <= MAX_ENCODED,
        "Invalid or oversized image"
    );
    let raw = STANDARD.decode(data).context("Invalid image data")?;
    let format = image::guess_format(&raw).context("Invalid image")?;
    ensure!(format.to_mime_type() == mime, "Image type mismatch");
    check_header(format, &raw)?;
    Ok(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}))
}

fn check_header(format: ImageFormat, raw: &[u8]) -> Result<()> {
    let (width, height) = ImageReader::with_format(Cursor::new(raw), format)
        .into_dimensions()
        .context("Invalid image header")?;
    ensure!(width > 0 && height > 0, "Empty image");
    Ok(())
}

pub fn encoded(mime: &str, raw: &[u8]) -> Result<Value> {
    ensure!(
        !raw.is_empty() && raw.len() <= MAX_RAW,
        "Image is too large"
    );
    Ok(
        json!({"type":"image","source":{"type":"base64","media_type":mime,"data":STANDARD.encode(raw)}}),
    )
}

// Only recompress plain 8-bit RGB(A) attachments. Never drop animation, profiles or metadata.
fn smaller_png(raw: &[u8]) -> Option<Vec<u8>> {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    if raw.len() < PNG_MIN || raw[24] != 8 || !matches!(raw[25], 2 | 6) {
        return None;
    }
    let mut chunks = &raw[33..];
    while chunks.get(4..8)? == b"IDAT" {
        let size = u32::from_be_bytes(chunks[..4].try_into().ok()?) as usize;
        chunks = chunks.get(size.checked_add(12)?..)?;
    }
    if chunks.len() != 12 || &chunks[4..8] != b"IEND" {
        return None;
    }
    let mut reader = ImageReader::with_format(Cursor::new(raw), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(32 << 20);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Default, FilterType::Adaptive)
        .write_image(
            img.as_bytes(),
            img.width(),
            img.height(),
            img.color().into(),
        )
        .ok()?;
    // Tiny savings do not justify changing every chunk key on a cached attachment.
    (out.len() <= raw.len() - raw.len() / 20).then_some(out)
}

pub async fn optimize_attachments(mut message: Value) -> Result<Value> {
    fn candidate(block: &Value) -> Option<&str> {
        let source = &block["source"];
        let data = source["data"].as_str()?;
        (source["media_type"] == "image/png" && data.len() >= PNG_MIN.div_ceil(3) * 4)
            .then_some(data)
    }
    if !message["content"]
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(|b| candidate(b).is_some()))
    {
        return Ok(message);
    }
    Ok(tokio::task::spawn_blocking(move || {
        for block in message["content"].as_array_mut().into_iter().flatten() {
            if let Some(data) = candidate(block)
                && let Ok(raw) = STANDARD.decode(data)
                && let Some(png) = smaller_png(&raw)
            {
                block["source"]["data"] = Value::String(STANDARD.encode(png));
            }
        }
        message
    })
    .await?)
}

pub fn read_file(file: &mut impl BufRead) -> Result<Option<Value>> {
    let head = file.fill_buf()?;
    // Short signatures such as BM and P1 also occur in ordinary source files.
    if !head.contains(&0) && !std::str::from_utf8(head).is_err_and(|e| e.error_len().is_some()) {
        return Ok(None);
    }
    let Ok(format) = image::guess_format(head) else {
        return Ok(None);
    };
    ensure!(
        matches!(
            format,
            ImageFormat::Png
                | ImageFormat::Bmp
                | ImageFormat::Jpeg
                | ImageFormat::Gif
                | ImageFormat::WebP
        ),
        "Unsupported image file format"
    );
    let mut raw = Vec::new();
    file.take((MAX_RAW + 1) as u64).read_to_end(&mut raw)?;
    ensure!(raw.len() <= MAX_RAW, "Image is too large");
    if format == ImageFormat::Bmp {
        let mut reader = ImageReader::with_format(Cursor::new(&raw), ImageFormat::Bmp);
        let mut limits = Limits::default();
        limits.max_image_width = Some(4096);
        limits.max_image_height = Some(4096);
        limits.max_alloc = Some(64 * 1024 * 1024);
        reader.limits(limits);
        let decoded = reader.decode().context("Decode BMP image")?;
        raw.clear();
        decoded.write_to(&mut Cursor::new(&mut raw), ImageFormat::Png)?;
        return Ok(Some(encoded("image/png", &raw)?));
    }
    check_header(format, &raw)?;
    Ok(Some(encoded(format.to_mime_type(), &raw)?))
}

pub fn acp_image(block: &Value) -> Value {
    json!({"type":"image","mimeType":block["source"]["media_type"],"data":block["source"]["data"]})
}

pub fn tool_content(content: &Value) -> Vec<Value> {
    let wrap = |value| json!({"type":"content","content":value});
    if let Some(text) = content.as_str() {
        return vec![wrap(json!({"type":"text","text":text}))];
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| match block["type"].as_str() {
            Some("image") => Some(wrap(acp_image(block))),
            Some("text") => Some(wrap(block.clone())),
            _ => None,
        })
        .collect()
}

pub fn data_url(block: &Value) -> Result<String> {
    let source = &block["source"];
    Ok(format!(
        "data:{};base64,{}",
        source["media_type"].as_str().context("Image type")?,
        source["data"].as_str().context("Image data")?
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_recompression_preserves_pixels() {
        use image::ImageEncoder;
        use image::codecs::png::{CompressionType, FilterType, PngEncoder};
        let rgb = vec![71; 512 * 512 * 3];
        let mut png = Vec::new();
        PngEncoder::new_with_quality(
            &mut png,
            CompressionType::Uncompressed,
            FilterType::NoFilter,
        )
        .write_image(&rgb, 512, 512, image::ExtendedColorType::Rgb8)
        .unwrap();
        let smaller = smaller_png(&png).unwrap();
        assert!(smaller.len() < png.len() / 10);
        assert_eq!(image::load_from_memory(&smaller).unwrap().as_bytes(), rgb);
        png[37..41].copy_from_slice(b"acTL");
        assert!(smaller_png(&png).is_none());
    }

    #[test]
    fn file_images_round_trip_through_acp() {
        for format in [
            ImageFormat::Png,
            ImageFormat::Gif,
            ImageFormat::Jpeg,
            ImageFormat::WebP,
            ImageFormat::Bmp,
        ] {
            let mut raw = Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(3, 2)
                .write_to(&mut raw, format)
                .unwrap();
            let data = raw.into_inner();
            let image = read_file(&mut &data[..]).unwrap().unwrap();
            let acp = acp_image(&image);
            let mime = acp["mimeType"].as_str().unwrap();
            let encoded = acp["data"].as_str().unwrap();
            assert_eq!(block(mime, encoded).unwrap(), image);
            if format == ImageFormat::Bmp {
                assert_eq!(mime, "image/png");
            } else {
                assert_eq!(STANDARD.decode(encoded).unwrap(), data);
            }
        }
    }
}

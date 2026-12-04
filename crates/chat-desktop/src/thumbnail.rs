//! Bounded decoding for local preview; the original upload is never changed.
use image::ImageDecoder;
use std::io::Cursor;
const MAX_EDGE: u32 = 4096;
const MAX_PIXELS: u64 = 8 * 1024 * 1024;
const MAX_ALLOC: u64 = 64 * 1024 * 1024;
const THUMB_EDGE: u32 = 160;

pub const WORKER_ARG: &str = "--chat-thumbnail-worker-v1";
const MAX_INPUT: usize = chat_local::bundle::MAX_ATTACHMENT_BYTES;
const MAX_OUTPUT: usize = 8 + THUMB_EDGE as usize * THUMB_EDGE as usize * 4;
const WORKER_ERROR: &str = "图片预览失败 / Image preview worker failed";

pub async fn generate_isolated(
    bytes: std::sync::Arc<zeroize::Zeroizing<Vec<u8>>>,
) -> Result<(u32, u32, Vec<u8>), String> {
    let exe = std::env::current_exe().map_err(|_| WORKER_ERROR.to_owned())?;
    run_worker(&exe, WORKER_ARG, bytes, std::time::Duration::from_secs(10)).await
}

async fn run_worker(
    exe: &std::path::Path,
    arg: &str,
    bytes: std::sync::Arc<zeroize::Zeroizing<Vec<u8>>>,
    deadline: std::time::Duration,
) -> Result<(u32, u32, Vec<u8>), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if bytes.len() > MAX_INPUT {
        return Err(WORKER_ERROR.into());
    }
    let mut command = tokio::process::Command::new(exe);
    command
        .arg(arg)
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(target_os = "windows")]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let mut child = command.spawn().map_err(|_| WORKER_ERROR.to_owned())?;
    let mut input = child.stdin.take().ok_or(WORKER_ERROR)?;
    let output = child.stdout.take().ok_or(WORKER_ERROR)?;
    let result = tokio::time::timeout(deadline, async {
        tokio::try_join!(
            async {
                input.write_all(&bytes).await?;
                input.shutdown().await
            },
            async {
                let mut buf = Vec::new();
                output
                    .take((MAX_OUTPUT + 1) as u64)
                    .read_to_end(&mut buf)
                    .await?;
                Ok::<_, std::io::Error>(buf)
            },
            child.wait()
        )
    })
    .await;
    let (_, output, status) = match result {
        Ok(Ok(value)) => value,
        _ => {
            let _ = child.kill().await;
            return Err(WORKER_ERROR.into());
        }
    };
    if !status.success() || output.len() < 8 || output.len() > MAX_OUTPUT {
        return Err(WORKER_ERROR.into());
    }
    let width = u32::from_be_bytes(output[0..4].try_into().map_err(|_| WORKER_ERROR)?);
    let height = u32::from_be_bytes(output[4..8].try_into().map_err(|_| WORKER_ERROR)?);
    if width == 0
        || height == 0
        || width > THUMB_EDGE
        || height > THUMB_EDGE
        || output.len() != 8 + width as usize * height as usize * 4
    {
        return Err(WORKER_ERROR.into());
    }
    Ok((width, height, output[8..].to_vec()))
}

pub fn worker_entry() -> i32 {
    use std::io::{Read, Write};
    if !limit_worker() {
        return 1;
    }
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    if std::io::stdin()
        .lock()
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > MAX_INPUT
    {
        return 1;
    }
    let Ok((width, height, pixels)) = generate(&bytes) else {
        return 1;
    };
    let mut out = std::io::stdout().lock();
    if out
        .write_all(&width.to_be_bytes())
        .and_then(|_| out.write_all(&height.to_be_bytes()))
        .and_then(|_| out.write_all(&pixels))
        .and_then(|_| out.flush())
        .is_err()
    {
        return 1;
    }
    0
}

#[cfg(target_os = "linux")]
fn limit_worker() -> bool {
    fn limit(resource: libc::__rlimit_resource_t, soft: u64, hard: u64) -> bool {
        let values = libc::rlimit {
            rlim_cur: soft as libc::rlim_t,
            rlim_max: hard as libc::rlim_t,
        };
        // SAFETY: values points to an initialized rlimit and lives for the call.
        unsafe { libc::setrlimit(resource, &values) == 0 }
    }
    limit(libc::RLIMIT_AS, 768 * 1024 * 1024, 768 * 1024 * 1024)
        && limit(libc::RLIMIT_CPU, 5, 6) && limit(libc::RLIMIT_CORE, 0, 0)
        // SAFETY: PR_SET_NO_NEW_PRIVS accepts these scalar arguments.
        && unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0 }
}
#[cfg(target_os = "windows")]
fn limit_worker() -> bool {
    true
}

pub fn generate(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let format = image::guess_format(bytes).map_err(|_| "无法预览图片 / Cannot preview image")?;
    if !matches!(
        format,
        image::ImageFormat::Png
            | image::ImageFormat::Jpeg
            | image::ImageFormat::Gif
            | image::ImageFormat::WebP
    ) {
        return Err("不支持预览此格式 / Unsupported preview format".into());
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_EDGE);
    limits.max_image_height = Some(MAX_EDGE);
    limits.max_alloc = Some(MAX_ALLOC);
    let mut header = image::ImageReader::with_format(Cursor::new(bytes), format);
    header.limits(limits.clone());
    let (width, height) = header
        .into_dimensions()
        .map_err(|_| "无法读取图片尺寸 / Cannot read image dimensions")?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err("图片太大，无法预览 / Image too large to preview".into());
    }
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits.clone());
    let mut metadata_reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    metadata_reader.limits(limits);
    let orientation = metadata_reader
        .into_decoder()
        .ok()
        .and_then(|mut decoder| decoder.orientation().ok())
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let decoded = reader
        .decode()
        .map_err(|_| "无法解码图片 / Cannot decode image")?;
    let mut thumbnail = decoded.thumbnail(THUMB_EDGE, THUMB_EDGE);
    thumbnail.apply_orientation(orientation);
    let thumbnail = thumbnail.into_rgba8();
    Ok((thumbnail.width(), thumbnail.height(), thumbnail.into_raw()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stalled_worker_is_stopped_at_deadline() {
        let bytes = std::sync::Arc::new(zeroize::Zeroizing::new(vec![1]));
        let start = std::time::Instant::now();
        let result = run_worker(
            std::path::Path::new("/bin/sleep"),
            "2",
            bytes,
            std::time::Duration::from_millis(50),
        )
        .await;
        assert!(result.is_err());
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }
    #[test]
    fn creates_bounded_preview_without_changing_original() {
        let source = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            800,
            400,
            image::Rgba([1, 2, 3, 255]),
        ));
        let mut bytes = Cursor::new(Vec::new());
        source
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let original = bytes.into_inner();
        let copy = original.clone();
        let (w, h, pixels) = generate(&original).unwrap();
        assert_eq!((w, h), (160, 80));
        assert_eq!(pixels.len(), (w * h * 4) as usize);
        assert_eq!(original, copy);
        assert!(generate(b"\x89PNG\r\n\x1a\ninvalid").is_err());
    }
    #[test]
    fn rejects_overlarge_dimension_without_decoding_pixels() {
        let source = image::DynamicImage::ImageRgba8(image::RgbaImage::new(4097, 1));
        let mut bytes = Cursor::new(Vec::new());
        source
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        assert!(generate(&bytes.into_inner()).is_err());
    }
    #[test]
    fn preview_applies_jpeg_exif_orientation() {
        let source = image::DynamicImage::ImageRgb8(image::RgbImage::new(4, 2));
        let mut bytes = Cursor::new(Vec::new());
        source
            .write_to(&mut bytes, image::ImageFormat::Jpeg)
            .unwrap();
        let original = bytes.into_inner();
        let exif: &[u8] =
            b"Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe1];
        jpeg.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(exif);
        jpeg.extend_from_slice(&original[2..]);
        let (width, height, _) = generate(&jpeg).unwrap();
        assert_eq!((width, height), (80, 160));
    }
}

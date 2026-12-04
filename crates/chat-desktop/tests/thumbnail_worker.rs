use std::io::{Cursor, Write};
use std::process::{Command, Stdio};

fn run_worker(bytes: &[u8]) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_chat-desktop"))
        .arg("--chat-thumbnail-worker-v1")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn actual_executable_decodes_and_rejects_bad_input() {
    let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        40,
        20,
        image::Rgba([1, 2, 3, 255]),
    ));
    let mut png = Cursor::new(Vec::new());
    image.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let result = run_worker(&png.into_inner());
    assert!(result.status.success(), "{:?}", result.stderr);
    let width = u32::from_be_bytes(result.stdout[0..4].try_into().unwrap());
    let height = u32::from_be_bytes(result.stdout[4..8].try_into().unwrap());
    assert_eq!((width, height), (160, 80));
    assert_eq!(result.stdout.len(), 8 + (width * height * 4) as usize);
    let invalid = run_worker(b"\x89PNG\r\n\x1a\ninvalid");
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
}

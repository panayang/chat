//! Offline QR encoding of the fixed, server-issued TOTP enrollment parameters.
use qrcode::{Color, QrCode};
use uuid::Uuid;
use zeroize::Zeroizing;

/// A QR image is a secret: anyone who scans it can generate the same codes.
pub struct EnrollmentQr(QrCode);

impl EnrollmentQr {
    pub fn new(user: Uuid, secret: &str) -> Option<Self> {
        // The server generates 64 random bytes and returns canonical unpadded
        // Base32. Enforce the last padding bits as well as the alphabet.
        if secret.len() != 103
            || !secret
                .bytes()
                .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
            || !matches!(secret.as_bytes().last(), Some(b'A' | b'I' | b'Q' | b'Y'))
        {
            return None;
        }
        let uri = Zeroizing::new(format!(
            "otpauth://totp/chat.apich.org:{user}?secret={secret}&issuer=chat.apich.org&algorithm=SHA512&digits=8&period=30"
        ));
        QrCode::new(uri.as_bytes()).ok().map(Self)
    }

    pub fn size(&self) -> usize {
        self.0.width() + 8 // four-module quiet zone on every edge
    }

    pub fn dark(&self, x: usize, y: usize) -> bool {
        x >= 4
            && y >= 4
            && x < self.size() - 4
            && y < self.size() - 4
            && self.0[(x - 4, y - 4)] == Color::Dark
    }

    /// Generated exclusively from integer coordinates; contains no raw URI.
    pub fn svg(&self) -> String {
        let size = self.size();
        let mut path = String::new();
        for y in 0..size {
            for x in 0..size {
                if self.dark(x, y) {
                    use std::fmt::Write;
                    let _ = write!(path, "M{x} {y}h1v1h-1z");
                }
            }
        }
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {size} {size}\" width=\"320\" height=\"320\" shape-rendering=\"crispEdges\" role=\"img\" aria-label=\"TOTP enrollment QR code\"><rect width=\"100%\" height=\"100%\" fill=\"white\"/><path fill=\"black\" d=\"{path}\"/></svg>"
        )
    }

    /// Four pixels per module for crisp native rendering.
    pub fn rgba(&self) -> (u32, Vec<u8>) {
        let width = self.size() * 4;
        let mut pixels = vec![255; width * width * 4];
        for y in 0..width {
            for x in 0..width {
                if self.dark(x / 4, y / 4) {
                    let i = (y * width + x) * 4;
                    pixels[i..i + 3].fill(0);
                }
            }
        }
        (width as u32, pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_qr_contains_exact_parameters_and_rejects_bad_secrets() {
        let id = Uuid::parse_str("b2f3bef0-d5f8-44ab-b002-e0bbdb71c514").unwrap();
        let secret = "A".repeat(103);
        let qr = EnrollmentQr::new(id, &secret).unwrap();
        let (width, rgba) = qr.rgba();
        let gray = rgba.chunks_exact(4).map(|p| p[0]).collect::<Vec<_>>();
        let mut decoder = quircs::Quirc::default();
        let codes = decoder.identify(width as usize, width as usize, &gray);
        let payload = codes
            .map(|code| code.unwrap().decode().unwrap().payload)
            .next()
            .unwrap();
        assert_eq!(
            String::from_utf8(payload).unwrap(),
            format!(
                "otpauth://totp/chat.apich.org:{id}?secret={secret}&issuer=chat.apich.org&algorithm=SHA512&digits=8&period=30"
            )
        );
        assert!(!qr.svg().contains(&secret));
        assert!(EnrollmentQr::new(id, "ABC").is_none());
        assert!(EnrollmentQr::new(id, &format!("{}B", "A".repeat(102))).is_none());
        assert!(EnrollmentQr::new(id, &format!("{}<", "A".repeat(102))).is_none());
    }
}

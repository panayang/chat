//! Bounded checks for supported DeepSeek ASR input. The provider remains the
//! authority for Ogg container integrity and duration.
use crate::Error;
const MAX_AUDIO: usize = 8 * 1024 * 1024;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Wav,
    OggOpus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transcript {
    pub text: String,
    pub duration_ms: u64,
}

/// Parse a bounded successful DeepSeek ASR response. An HTTP success alone does
/// not establish that the body is a complete transcript.
pub fn parse_transcript(bytes: &[u8]) -> Result<Transcript, Error> {
    if bytes.len() > 1024 * 1024 {
        return Err(Error::ResponseTooLarge);
    }
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    if value.get("error").is_some_and(|error| !error.is_null()) {
        return Err(Error::ProviderFailed);
    }
    #[derive(serde::Deserialize)]
    struct Raw {
        request_id: String,
        text: String,
        duration_ms: u64,
    }
    let raw: Raw = serde_json::from_value(value).map_err(|_| Error::InvalidResponse)?;
    if raw.request_id.trim().is_empty() || raw.request_id.len() > 256 || raw.duration_ms > 120_000 {
        return Err(Error::InvalidResponse);
    }
    Ok(Transcript {
        text: raw.text,
        duration_ms: raw.duration_ms,
    })
}

/// Detect common audio container formats by magic bytes for multipart/inline ASR uploads.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn detect_audio_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        Some("audio/wav")
    } else if bytes.starts_with(b"OggS") {
        Some("audio/ogg")
    } else if bytes.starts_with(b"fLaC") {
        Some("audio/flac")
    } else if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0)
    {
        Some("audio/mpeg")
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        Some("audio/mp4")
    } else if bytes.starts_with(b"\x1A\x45\xDF\xA3") {
        Some("audio/webm")
    } else {
        None
    }
}

pub fn validate_asr(bytes: &[u8]) -> Result<Kind, Error> {
    if bytes.is_empty() || bytes.len() > MAX_AUDIO {
        return Err(Error::InvalidInput);
    }
    if bytes.starts_with(b"OggS") {
        if bytes.len() < 28 || bytes[4] != 0 {
            return Err(Error::InvalidInput);
        }
        let segments = usize::from(bytes[26]);
        let start = 27usize.checked_add(segments).ok_or(Error::InvalidInput)?;
        if segments == 0 || start > bytes.len() {
            return Err(Error::InvalidInput);
        }
        let lacing = &bytes[27..start];
        let page_size: usize = lacing.iter().map(|value| usize::from(*value)).sum();
        let packet_end = lacing
            .iter()
            .position(|value| *value < 255)
            .ok_or(Error::InvalidInput)?;
        let packet_size: usize = lacing[..=packet_end]
            .iter()
            .map(|value| usize::from(*value))
            .sum();
        if start
            .checked_add(page_size)
            .is_none_or(|end| end > bytes.len())
            || packet_size < 19
            || !bytes[start..].starts_with(b"OpusHead")
            || bytes[start + 8] > 15
            || !matches!(bytes[start + 9], 1 | 2)
        {
            return Err(Error::InvalidInput);
        }
        return Ok(Kind::OggOpus);
    }
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(Error::InvalidInput);
    }
    let read_u16 = |data: &[u8]| u16::from_le_bytes([data[0], data[1]]);
    let read_u32 = |data: &[u8]| u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    if (read_u32(&bytes[4..8]) as usize).checked_add(8) != Some(bytes.len()) {
        return Err(Error::InvalidInput);
    }
    let mut offset = 12usize;
    let mut format = None;
    let mut data_size = None;
    while offset < bytes.len() {
        if bytes.len() - offset < 8 {
            return Err(Error::InvalidInput);
        }
        let kind = &bytes[offset..offset + 4];
        let size = read_u32(&bytes[offset + 4..offset + 8]) as usize;
        let start = offset + 8;
        let end = start.checked_add(size).ok_or(Error::InvalidInput)?;
        let next = end.checked_add(size % 2).ok_or(Error::InvalidInput)?;
        if next > bytes.len() {
            return Err(Error::InvalidInput);
        }
        if kind == b"fmt " {
            if format.is_some() || size < 16 {
                return Err(Error::InvalidInput);
            }
            let f = &bytes[start..end];
            let channels = read_u16(&f[2..4]);
            let rate = read_u32(&f[4..8]);
            let block = read_u16(&f[12..14]);
            if read_u16(&f[..2]) != 1
                || !matches!(channels, 1 | 2)
                || !matches!(rate, 8000 | 16000 | 22050 | 24000 | 32000 | 44100 | 48000)
                || read_u16(&f[14..16]) != 16
                || block != channels * 2
                || read_u32(&f[8..12]) != rate * u32::from(block)
            {
                return Err(Error::InvalidInput);
            }
            format = Some((rate, block));
        } else if kind == b"data" && data_size.replace(size).is_some() {
            return Err(Error::InvalidInput);
        }
        offset = next;
    }
    let (rate, block) = format.ok_or(Error::InvalidInput)?;
    let size = data_size.ok_or(Error::InvalidInput)?;
    if size == 0
        || !size.is_multiple_of(usize::from(block))
        || size / usize::from(block) > rate as usize * 120
    {
        return Err(Error::InvalidInput);
    }
    Ok(Kind::Wav)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn wav(rate: u32, frames: usize) -> Vec<u8> {
        let size = frames * 2;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36u32 + size as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(size as u32).to_le_bytes());
        out.resize(44 + size, 0);
        out
    }
    #[test]
    fn wav_limits_and_malformed_files() {
        assert_eq!(validate_asr(&wav(8000, 8000)).unwrap(), Kind::Wav);
        assert!(validate_asr(&wav(8000, 8000 * 120 + 1)).is_err());
        assert!(validate_asr(&wav(11025, 10)).is_err());
        let mut bad = wav(8000, 10);
        bad.pop();
        assert!(validate_asr(&bad).is_err());
    }
    #[test]
    fn accepts_only_opus_header_for_ogg() {
        let mut data = b"OggS\0".to_vec();
        data.resize(27, 0);
        data[26] = 1;
        data.push(19);
        data.extend_from_slice(b"OpusHead\x01\x01");
        data.resize(47, 0);
        assert_eq!(validate_asr(&data).unwrap(), Kind::OggOpus);
        data[28] = b'X';
        assert!(validate_asr(&data).is_err());
    }

    #[test]
    fn transcript_requires_a_complete_bounded_success_response() {
        let valid = br#"{"request_id":"req-1","text":"hello","duration_ms":120000}"#;
        assert_eq!(
            parse_transcript(valid).unwrap(),
            Transcript {
                text: "hello".into(),
                duration_ms: 120_000,
            }
        );
        assert_eq!(
            parse_transcript(br#"{"error":{"message":"failed"}}"#),
            Err(Error::ProviderFailed)
        );
        for invalid in [
            &br#"{"request_id":" ","text":"hello","duration_ms":1}"#[..],
            &br#"{"request_id":"x","text":"hello","duration_ms":120001}"#[..],
            &br#"{"request_id":"x","text":"hello"}"#[..],
            &br#"{"request_id":"x","text":"hello","duration_ms":-1}"#[..],
            &valid[..valid.len() - 1],
        ] {
            assert!(parse_transcript(invalid).is_err());
        }
        let too_large = vec![b' '; 1024 * 1024 + 1];
        assert!(matches!(
            parse_transcript(&too_large),
            Err(Error::ResponseTooLarge)
        ));
    }
}

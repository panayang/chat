//! Bounded SSE decoder for provisional and final Images API events.
use super::{Format, MAX_IMAGE, decode_image};
use crate::Error;
use serde_json::Value;
use zeroize::Zeroizing;

const MAX_FRAME: usize = MAX_IMAGE.div_ceil(3) * 4 + 128 * 1024;
const MAX_STREAM: usize = MAX_FRAME * 4 + 1024 * 1024;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Generate,
    Edit,
}
impl Operation {
    fn partial(self) -> &'static str {
        match self {
            Self::Generate => "image_generation.partial_image",
            Self::Edit => "image_edit.partial_image",
        }
    }
    fn completed(self) -> &'static str {
        match self {
            Self::Generate => "image_generation.completed",
            Self::Edit => "image_edit.completed",
        }
    }
}
/// A partial image is provisional; it is not evidence that the request succeeded.
pub struct PartialImage {
    pub index: u8,
    pub bytes: Vec<u8>,
    pub format: Format,
}
pub struct StreamResult {
    pub bytes: Vec<u8>,
    pub format: Format,
    pub usage: Option<Value>,
}
pub struct ImageStreamDecoder {
    operation: Operation,
    format: Format,
    expected_partials: u8,
    line: Zeroizing<Vec<u8>>,
    data: Zeroizing<Vec<u8>>,
    event: Option<String>,
    skip_lf: bool,
    total: usize,
    last_partial: Option<u8>,
    result: Option<StreamResult>,
    failed: bool,
}
impl ImageStreamDecoder {
    pub fn new(operation: Operation, format: Format, partial_images: u8) -> Result<Self, Error> {
        if partial_images > 3 || matches!(format, Format::Gif | Format::Svg) {
            return Err(Error::InvalidInput);
        }
        Ok(Self {
            operation,
            format,
            expected_partials: partial_images,
            line: Zeroizing::new(Vec::new()),
            data: Zeroizing::new(Vec::new()),
            event: None,
            skip_lf: false,
            total: 0,
            last_partial: None,
            result: None,
            failed: false,
        })
    }
    pub fn push(
        &mut self,
        input: &[u8],
        callback: &mut impl FnMut(PartialImage),
    ) -> Result<(), Error> {
        if self.failed {
            return Err(Error::InvalidResponse);
        }
        let result = self.push_inner(input, callback);
        if result.is_err() {
            self.failed = true;
        }
        result
    }
    fn push_inner(
        &mut self,
        input: &[u8],
        callback: &mut impl FnMut(PartialImage),
    ) -> Result<(), Error> {
        self.total = self
            .total
            .checked_add(input.len())
            .ok_or(Error::ResponseTooLarge)?;
        if self.total > MAX_STREAM {
            return Err(Error::ResponseTooLarge);
        }
        for &byte in input {
            if self.skip_lf {
                self.skip_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if byte == b'\r' || byte == b'\n' {
                if byte == b'\r' {
                    self.skip_lf = true;
                }
                self.finish_line(callback)?;
            } else {
                self.line.push(byte);
                if self.line.len().saturating_add(self.data.len()) > MAX_FRAME {
                    return Err(Error::ResponseTooLarge);
                }
            }
        }
        Ok(())
    }
    fn finish_line(&mut self, callback: &mut impl FnMut(PartialImage)) -> Result<(), Error> {
        if self.line.is_empty() {
            if self.data.is_empty() {
                self.event = None;
                return Ok(());
            }
            let data = std::mem::replace(&mut self.data, Zeroizing::new(Vec::new()));
            let event = self.event.take();
            if data.as_slice() == b"[DONE]" {
                return Ok(());
            }
            if self.result.is_some() {
                return Err(Error::InvalidResponse);
            }
            let value: Value = serde_json::from_slice(&data).map_err(|_| Error::InvalidResponse)?;
            let kind = value
                .get("type")
                .and_then(Value::as_str)
                .ok_or(Error::InvalidResponse)?;
            if event
                .as_deref()
                .is_some_and(|e| e != "message" && e != kind)
            {
                return Err(Error::InvalidResponse);
            }
            if kind == "error" {
                return Err(Error::ProviderFailed);
            }
            if kind != self.operation.partial() && kind != self.operation.completed() {
                return Err(Error::UnsupportedOutput);
            }
            if let Some(format) = value.get("output_format") {
                let format: Format =
                    serde_json::from_value(format.clone()).map_err(|_| Error::InvalidResponse)?;
                if format != self.format {
                    return Err(Error::InvalidResponse);
                }
            }
            let encoded = value
                .get("b64_json")
                .and_then(Value::as_str)
                .ok_or(Error::InvalidResponse)?;
            if kind == self.operation.partial() {
                let index = value
                    .get("partial_image_index")
                    .and_then(Value::as_u64)
                    .and_then(|v| u8::try_from(v).ok())
                    .ok_or(Error::InvalidResponse)?;
                if index >= self.expected_partials
                    || self.last_partial.is_some_and(|previous| index <= previous)
                {
                    return Err(Error::InvalidResponse);
                }
                let bytes = decode_image(encoded, self.format)?;
                self.last_partial = Some(index);
                callback(PartialImage {
                    index,
                    bytes,
                    format: self.format,
                });
            } else {
                let bytes = decode_image(encoded, self.format)?;
                self.result = Some(StreamResult {
                    bytes,
                    format: self.format,
                    usage: value.get("usage").filter(|v| !v.is_null()).cloned(),
                });
            }
            return Ok(());
        }
        let line = std::mem::replace(&mut self.line, Zeroizing::new(Vec::new()));
        if line[0] == b':' {
            return Ok(());
        }
        let split = line.iter().position(|&b| b == b':').unwrap_or(line.len());
        let mut value = if split < line.len() {
            &line[split + 1..]
        } else {
            &[]
        };
        if value.first() == Some(&b' ') {
            value = &value[1..];
        }
        match &line[..split] {
            b"event" => {
                self.event = Some(
                    std::str::from_utf8(value)
                        .map_err(|_| Error::InvalidResponse)?
                        .to_owned(),
                )
            }
            b"data" => {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(value);
                if self.data.len() > MAX_FRAME {
                    return Err(Error::ResponseTooLarge);
                }
            }
            _ => {}
        }
        Ok(())
    }
    /// A clean end of stream and a completed event are both required.
    pub fn finish(self) -> Result<StreamResult, Error> {
        if self.failed {
            return Err(Error::InvalidResponse);
        }
        if !self.line.is_empty() || !self.data.is_empty() {
            return Err(Error::StreamInterrupted);
        }
        self.result.ok_or(Error::StreamInterrupted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nexample";
    fn frame(kind: &str, extra: &str) -> String {
        format!(
            "event: {kind}\r\ndata: {{\"type\":\"{kind}\",\"b64_json\":\"{}\"{extra}}}\r\n\r\n",
            STANDARD.encode(PNG)
        )
    }
    #[test]
    fn arbitrary_chunks_deliver_provisional_and_require_clean_completion() {
        for (operation, prefix) in [
            (Operation::Generate, "image_generation"),
            (Operation::Edit, "image_edit"),
        ] {
            let wire = format!(
                "{}{}data: [DONE]\n\n",
                frame(
                    &format!("{prefix}.partial_image"),
                    ",\"partial_image_index\":0"
                ),
                frame(
                    &format!("{prefix}.completed"),
                    ",\"usage\":{\"total_tokens\":7}"
                )
            );
            let mut decoder = ImageStreamDecoder::new(operation, Format::Png, 2).unwrap();
            let mut partials = Vec::new();
            for byte in wire.as_bytes() {
                decoder
                    .push(&[*byte], &mut |v| partials.push((v.index, v.bytes)))
                    .unwrap();
            }
            assert_eq!(partials, vec![(0, PNG.to_vec())]);
            let result = decoder.finish().unwrap();
            assert_eq!(result.bytes, PNG);
            assert_eq!(result.usage.unwrap()["total_tokens"], 7);
        }
    }
    #[test]
    fn interrupted_wrong_type_and_duplicate_events_fail_closed() {
        let partial = frame(
            "image_generation.partial_image",
            ",\"partial_image_index\":0",
        );
        let mut decoder = ImageStreamDecoder::new(Operation::Generate, Format::Png, 1).unwrap();
        decoder.push(partial.as_bytes(), &mut |_| {}).unwrap();
        assert!(matches!(decoder.finish(), Err(Error::StreamInterrupted)));
        let mut decoder = ImageStreamDecoder::new(Operation::Generate, Format::Png, 1).unwrap();
        decoder.push(partial.as_bytes(), &mut |_| {}).unwrap();
        assert!(matches!(
            decoder.push(partial.as_bytes(), &mut |_| {}),
            Err(Error::InvalidResponse)
        ));
        let mut decoder = ImageStreamDecoder::new(Operation::Edit, Format::Png, 0).unwrap();
        assert!(matches!(
            decoder.push(
                frame("image_generation.completed", "").as_bytes(),
                &mut |_| {}
            ),
            Err(Error::UnsupportedOutput)
        ));
        let mut decoder = ImageStreamDecoder::new(Operation::Generate, Format::Png, 0).unwrap();
        let completed = frame("image_generation.completed", "");
        decoder.push(completed.as_bytes(), &mut |_| {}).unwrap();
        decoder.push(b"data: {", &mut |_| {}).unwrap();
        assert!(matches!(decoder.finish(), Err(Error::StreamInterrupted)));
        let mut decoder = ImageStreamDecoder::new(Operation::Generate, Format::Png, 0).unwrap();
        decoder.push(completed.as_bytes(), &mut |_| {}).unwrap();
        assert!(decoder.push(completed.as_bytes(), &mut |_| {}).is_err());
        assert!(matches!(decoder.finish(), Err(Error::InvalidResponse)));
        assert!(matches!(
            ImageStreamDecoder::new(Operation::Generate, Format::Gif, 1),
            Err(Error::InvalidInput)
        ));
    }
}

//! Bounded SSE framing and Responses semantic events.
use crate::{Error, Response, parse_response};
use serde_json::Value;

const MAX_FRAME: usize = 2 * 1024 * 1024;
const MAX_STREAM: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaKind {
    Text,
    Refusal,
}

/// One decoder per response. Callbacks are provisional until a terminal event.
pub(crate) struct Decoder {
    line: Vec<u8>,
    event: Option<String>,
    data: Vec<u8>,
    skip_lf: bool,
    total: usize,
    terminal: bool,
}

impl Decoder {
    pub(crate) fn new() -> Self {
        Self {
            line: Vec::new(),
            event: None,
            data: Vec::new(),
            skip_lf: false,
            total: 0,
            terminal: false,
        }
    }

    pub(crate) fn push(
        &mut self,
        input: &[u8],
        callback: &mut impl FnMut(DeltaKind, &str),
    ) -> Result<Option<Response>, Error> {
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
                if let Some(response) = self.finish_line(callback)? {
                    return Ok(Some(response));
                }
            } else {
                self.line.push(byte);
                if self.line.len() + self.data.len() > MAX_FRAME {
                    return Err(Error::ResponseTooLarge);
                }
            }
        }
        Ok(None)
    }

    fn finish_line(
        &mut self,
        callback: &mut impl FnMut(DeltaKind, &str),
    ) -> Result<Option<Response>, Error> {
        if self.line.is_empty() {
            if self.data.is_empty() {
                self.event = None;
                return Ok(None);
            }
            let data = std::mem::take(&mut self.data);
            let event = self.event.take();
            // Some Responses endpoints send a sentinel after the terminal event.
            // It is never sufficient proof of successful completion.
            if data == b"[DONE]" {
                return Ok(None);
            }
            let value: Value = serde_json::from_slice(&data).map_err(|_| Error::InvalidResponse)?;
            let kind = value
                .get("type")
                .and_then(Value::as_str)
                .ok_or(Error::InvalidResponse)?;
            if event
                .as_deref()
                .is_some_and(|name| name != kind && name != "message")
            {
                return Err(Error::InvalidResponse);
            }
            match kind {
                "response.output_text.delta" | "response.refusal.delta" => {
                    let delta = value
                        .get("delta")
                        .and_then(Value::as_str)
                        .ok_or(Error::InvalidResponse)?;
                    callback(
                        if kind == "response.output_text.delta" {
                            DeltaKind::Text
                        } else {
                            DeltaKind::Refusal
                        },
                        delta,
                    );
                }
                "response.completed" | "response.incomplete" => {
                    let response = value.get("response").ok_or(Error::InvalidResponse)?;
                    let expected = if kind == "response.completed" {
                        "completed"
                    } else {
                        "incomplete"
                    };
                    if response.get("status").and_then(Value::as_str) != Some(expected) {
                        return Err(Error::InvalidResponse);
                    }
                    let result = parse_response(
                        &serde_json::to_vec(response).map_err(|_| Error::InvalidResponse)?,
                    )?;
                    self.terminal = true;
                    return Ok(Some(result));
                }
                "response.failed" | "error" => return Err(Error::ProviderFailed),
                // Function/tool execution is not implemented. Do not silently drop it.
                kind if kind.contains("function_call")
                    || kind.contains("tool_call")
                    || kind.contains("web_search")
                    || kind.contains("computer_call")
                    || kind.contains("custom_tool") =>
                {
                    return Err(Error::UnsupportedOutput);
                }
                _ => {}
            }
            return Ok(None);
        }
        let line = std::mem::take(&mut self.line);
        if line[0] == b':' {
            return Ok(None);
        }
        let split = line.iter().position(|&b| b == b':').unwrap_or(line.len());
        let field = &line[..split];
        let mut value = if split < line.len() {
            &line[split + 1..]
        } else {
            &[]
        };
        if value.first() == Some(&b' ') {
            value = &value[1..];
        }
        match field {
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
        Ok(None)
    }

    pub(crate) fn finish(self) -> Result<(), Error> {
        if self.terminal {
            Ok(())
        } else {
            Err(Error::StreamInterrupted)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytewise_utf8_multiline_crlf_and_completion() {
        let wire = concat!(
            ": keepalive\r\n\r\n",
            "event: response.output_text.delta\r\n",
            "data: {\"type\":\"response.output_text.delta\",\r\n",
            "data: \"delta\":\"你好\"}\r\n\r\n",
            "event: response.completed\r\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"你好\"}]}]}}\r\n\r\n"
        );
        let mut decoder = Decoder::new();
        let mut deltas = String::new();
        let mut final_response = None;
        for byte in wire.as_bytes() {
            if let Some(response) = decoder
                .push(&[*byte], &mut |kind, text| {
                    assert_eq!(kind, DeltaKind::Text);
                    deltas.push_str(text);
                })
                .unwrap()
            {
                final_response = Some(response);
                break;
            }
        }
        assert_eq!(deltas, "你好");
        assert_eq!(final_response.unwrap().text, "你好");
        assert!(decoder.finish().is_ok());
    }

    #[test]
    fn interruption_error_and_malformed_events_are_not_success() {
        let mut decoder = Decoder::new();
        decoder.push(b"data: [DONE]\n\n", &mut |_, _| {}).unwrap();
        assert_eq!(decoder.finish(), Err(Error::StreamInterrupted));
        let mut decoder = Decoder::new();
        assert_eq!(
            decoder
                .push(
                    b"event: response.completed\ndata: {\"type\":\"response.failed\"}\n\n",
                    &mut |_, _| {}
                )
                .err(),
            Some(Error::InvalidResponse)
        );
        let mut decoder = Decoder::new();
        assert_eq!(
            decoder
                .push(b"data: {\"type\":\"error\"}\n\n", &mut |_, _| {})
                .err(),
            Some(Error::ProviderFailed)
        );
        let mut decoder = Decoder::new();
        assert_eq!(
            decoder
                .push(&vec![b'a'; MAX_FRAME + 1], &mut |_, _| {})
                .err(),
            Some(Error::ResponseTooLarge)
        );
    }
}

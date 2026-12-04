//! Bounded SSE framing and Responses semantic events.
use crate::{Error, Response, memory_tools, parse_response_value};
use serde_json::Value;

pub(crate) const MAX_FRAME: usize = 2 * 1024 * 1024;
pub(crate) const MAX_STREAM: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaKind {
    Text,
    Refusal,
}

/// Shared byte-wise bounded SSE framer (`event:` / `data:` / CRLF / keepalives).
pub(crate) struct SseParser {
    line: Vec<u8>,
    event: Option<String>,
    data: Vec<u8>,
    skip_lf: bool,
    total: usize,
    max_stream: usize,
}

impl SseParser {
    pub(crate) fn new(max_stream: usize) -> Self {
        Self {
            line: Vec::new(),
            event: None,
            data: Vec::new(),
            skip_lf: false,
            total: 0,
            max_stream,
        }
    }

    pub(crate) fn push<T>(
        &mut self,
        input: &[u8],
        mut on_frame: impl FnMut(Option<&str>, &[u8]) -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        self.total = self
            .total
            .checked_add(input.len())
            .ok_or(Error::ResponseTooLarge)?;
        if self.total > self.max_stream {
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
                if let Some(done) = self.finish_line(&mut on_frame)? {
                    return Ok(Some(done));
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

    fn finish_line<T>(
        &mut self,
        on_frame: &mut impl FnMut(Option<&str>, &[u8]) -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        if self.line.is_empty() {
            if self.data.is_empty() {
                self.event = None;
                return Ok(None);
            }
            let data = std::mem::take(&mut self.data);
            let event = self.event.take();
            return on_frame(event.as_deref(), &data);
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

    pub(crate) fn has_pending(&self) -> bool {
        !self.line.is_empty() || !self.data.is_empty()
    }
}

/// One decoder per response. Callbacks are provisional until a terminal event.
pub(crate) struct Decoder {
    sse: SseParser,
    allow_tools: bool,
    completed_items: Vec<Value>,
    terminal: bool,
}

impl Decoder {
    pub(crate) fn new() -> Self {
        Self {
            sse: SseParser::new(MAX_STREAM),
            allow_tools: false,
            completed_items: Vec::new(),
            terminal: false,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn new_with_tools() -> Self {
        Self {
            sse: SseParser::new(MAX_STREAM),
            allow_tools: true,
            completed_items: Vec::new(),
            terminal: false,
        }
    }

    pub(crate) fn push(
        &mut self,
        input: &[u8],
        callback: &mut impl FnMut(DeltaKind, &str),
    ) -> Result<Option<Response>, Error> {
        match self.push_round(input, callback)? {
            Some(memory_tools::Round::Finished(resp)) => Ok(Some(resp)),
            Some(memory_tools::Round::Calls { .. }) => Err(Error::UnsupportedOutput),
            None => Ok(None),
        }
    }

    pub(crate) fn push_round(
        &mut self,
        input: &[u8],
        callback: &mut impl FnMut(DeltaKind, &str),
    ) -> Result<Option<memory_tools::Round>, Error> {
        let allow_tools = self.allow_tools;
        let completed_items = &mut self.completed_items;
        let result = self.sse.push(input, |event, data| {
            if data == b"[DONE]" {
                return Ok(None);
            }
            let value: Value = serde_json::from_slice(data).map_err(|_| Error::InvalidResponse)?;
            let kind = value
                .get("type")
                .and_then(Value::as_str)
                .ok_or(Error::InvalidResponse)?;
            if event.is_some_and(|name| name != kind && name != "message") {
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
                "response.output_item.done" if allow_tools => {
                    if let Some(item) = value.get("item").filter(|v| v.is_object()) {
                        completed_items.push(item.clone());
                    }
                }
                "response.completed" | "response.incomplete" => {
                    let mut response = value
                        .get("response")
                        .cloned()
                        .ok_or(Error::InvalidResponse)?;
                    let expected = if kind == "response.completed" {
                        "completed"
                    } else {
                        "incomplete"
                    };
                    if response.get("status").and_then(Value::as_str) != Some(expected) {
                        return Err(Error::InvalidResponse);
                    }
                    if allow_tools
                        && response
                            .get("output")
                            .and_then(Value::as_array)
                            .is_none_or(Vec::is_empty)
                        && !completed_items.is_empty()
                    {
                        response["output"] = Value::Array(std::mem::take(completed_items));
                    }
                    let round = if allow_tools {
                        memory_tools::parse_round_value(&response)?
                    } else {
                        memory_tools::Round::Finished(parse_response_value(&response)?)
                    };
                    return Ok(Some(round));
                }
                "response.failed" | "error" => return Err(Error::ProviderFailed),
                kind if kind.contains("web_search")
                    || kind.contains("computer_call")
                    || kind.contains("custom_tool") =>
                {
                    return Err(Error::UnsupportedOutput);
                }
                kind if !allow_tools
                    && (kind.contains("function_call") || kind.contains("tool_call")) =>
                {
                    return Err(Error::UnsupportedOutput);
                }
                _ => {}
            }
            Ok(None)
        })?;
        if result.is_some() {
            self.terminal = true;
        }
        Ok(result)
    }

    pub(crate) fn finish(self) -> Result<(), Error> {
        if self.terminal && !self.sse.has_pending() {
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

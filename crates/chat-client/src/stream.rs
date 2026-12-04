//! Bounded decoding for the development gateway's SSE protocol.
use crate::{Generation, identifier, integer};
use serde_json::Value;
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_EVENT: usize = chat_core::conversation::MAX_IMPORT_BYTES + 65_536;
const MAX_TOTAL: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamDeltaKind {
    Text,
    Refusal,
}

pub(crate) struct Decoder {
    line: Zeroizing<Vec<u8>>,
    data: Zeroizing<Vec<u8>>,
    skip_lf: bool,
    total: usize,
    request_id: Uuid,
    reservation: i64,
    completed: bool,
}
impl Decoder {
    pub(crate) fn new(request_id: Uuid, reservation: i64) -> Self {
        Self {
            line: Zeroizing::new(Vec::new()),
            data: Zeroizing::new(Vec::new()),
            skip_lf: false,
            total: 0,
            request_id,
            reservation,
            completed: false,
        }
    }
    pub(crate) fn push(
        &mut self,
        input: &[u8],
        on_delta: &mut impl FnMut(StreamDeltaKind, &str),
    ) -> Result<Option<Generation>, String> {
        self.total = self
            .total
            .checked_add(input.len())
            .ok_or("server stream too large")?;
        if self.total > MAX_TOTAL {
            return Err("server stream too large".into());
        }
        let mut completed = None;
        for &byte in input {
            if self.skip_lf {
                self.skip_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if self.completed {
                return Err("unexpected data after server completion".into());
            }
            if byte == b'\n' || byte == b'\r' {
                self.skip_lf = byte == b'\r';
                if let Some(result) = self.finish_line(on_delta)? {
                    self.completed = true;
                    completed = Some(result);
                }
            } else {
                self.line.push(byte);
                if self.line.len().saturating_add(self.data.len()) > MAX_EVENT {
                    return Err("server stream event too large".into());
                }
            }
        }
        Ok(completed)
    }
    fn finish_line(
        &mut self,
        on_delta: &mut impl FnMut(StreamDeltaKind, &str),
    ) -> Result<Option<Generation>, String> {
        if self.line.is_empty() {
            if self.data.is_empty() {
                return Ok(None);
            }
            let value: Value =
                serde_json::from_slice(&self.data).map_err(|_| "invalid server stream")?;
            self.data.clear();
            match value["type"].as_str() {
                Some("delta") => {
                    let kind = match value["kind"].as_str() {
                        Some("text") => StreamDeltaKind::Text,
                        Some("refusal") => StreamDeltaKind::Refusal,
                        _ => return Err("invalid server stream".into()),
                    };
                    let text = value["text"]
                        .as_str()
                        .filter(|s| s.len() <= 65_536)
                        .ok_or("invalid server stream")?;
                    on_delta(kind, text);
                    Ok(None)
                }
                Some("completed") | Some("error") => {
                    let settlement = value["settlement"].as_str();
                    if identifier(&value["request_id"])? != self.request_id
                        || !matches!(settlement, Some("auto" | "manual"))
                        || integer(&value, "reserved_microusd")? != self.reservation
                        || self.reservation <= 0
                    {
                        return Err("invalid server stream".into());
                    }
                    if value["type"] == "error" {
                        if value["error"] != "outcome_unknown" {
                            return Err("invalid server stream".into());
                        }
                        return Err(
                            "generation outcome unknown; reservation requires reconciliation"
                                .into(),
                        );
                    }
                    let actual_microusd = if value.get("actual_microusd").is_none_or(Value::is_null)
                    {
                        None
                    } else {
                        let amount = integer(&value, "actual_microusd")?;
                        if amount < 0 {
                            return Err("invalid server stream".into());
                        }
                        Some(amount)
                    };
                    let text = value["text"]
                        .as_str()
                        .ok_or("invalid server stream")?
                        .to_owned();
                    let refusal = if value["refusal"].is_null() {
                        None
                    } else {
                        Some(
                            value["refusal"]
                                .as_str()
                                .ok_or("invalid server stream")?
                                .to_owned(),
                        )
                    };
                    let incomplete = value["incomplete"]
                        .as_bool()
                        .ok_or("invalid server stream")?;
                    Ok(Some(Generation {
                        text,
                        refusal,
                        incomplete,
                        reserved_microusd: self.reservation,
                        actual_microusd,
                    }))
                }
                _ => Err("invalid server stream".into()),
            }
        } else {
            let line = Zeroizing::new(std::mem::take(&mut *self.line));
            if line[0] == b':' {
                return Ok(None);
            }
            let split = line
                .iter()
                .position(|byte| *byte == b':')
                .unwrap_or(line.len());
            if &line[..split] == b"data" {
                let mut value = if split < line.len() {
                    &line[split + 1..]
                } else {
                    &[]
                };
                if value.first() == Some(&b' ') {
                    value = &value[1..];
                }
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(value);
                if self.data.len() > MAX_EVENT {
                    return Err("server stream event too large".into());
                }
            }
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bytewise_events_are_provisional_until_verified_terminal() {
        let id = Uuid::nil();
        let wire = format!(
            "data: {{\"type\":\"delta\",\"kind\":\"text\",\"text\":\"你好\"}}\r\n\r\ndata: {{\"type\":\"completed\",\"request_id\":\"{id}\",\"settlement\":\"manual\",\"reserved_microusd\":42,\"text\":\"final\",\"refusal\":null,\"incomplete\":false}}\r\n\r\n"
        );
        let mut decoder = Decoder::new(id, 42);
        let mut provisional = String::new();
        let mut result = None;
        for byte in wire.as_bytes() {
            if let Some(value) = decoder
                .push(&[*byte], &mut |kind, text| {
                    assert_eq!(kind, StreamDeltaKind::Text);
                    provisional.push_str(text);
                })
                .unwrap()
            {
                result = Some(value);
            }
        }
        assert_eq!(provisional, "你好");
        assert_eq!(result.unwrap().text, "final");
    }
    #[test]
    fn rejects_wrong_reservation_and_unknown_outcome() {
        let id = Uuid::nil();
        for (kind, reserved) in [("completed", 41), ("error", 42)] {
            let wire = format!(
                "data: {{\"type\":\"{kind}\",\"request_id\":\"{id}\",\"settlement\":\"manual\",\"reserved_microusd\":{reserved},\"error\":\"outcome_unknown\"}}\n\n"
            );
            assert!(
                Decoder::new(id, 42)
                    .push(wire.as_bytes(), &mut |_, _| {})
                    .is_err()
            );
        }
    }

    #[test]
    fn terminal_must_be_last_even_when_frames_share_a_chunk() {
        let id = Uuid::nil();
        let terminal = format!(
            "data: {{\"type\":\"completed\",\"request_id\":\"{id}\",\"settlement\":\"manual\",\"reserved_microusd\":42,\"text\":\"final\",\"refusal\":null,\"incomplete\":false}}\n\n"
        );
        let following = "data: {\"type\":\"delta\",\"kind\":\"text\",\"text\":\"unexpected\"}\n\n";
        let mut decoder = Decoder::new(id, 42);
        assert!(
            decoder
                .push(format!("{terminal}{following}").as_bytes(), &mut |_, _| {})
                .is_err()
        );
        let mut decoder = Decoder::new(id, 42);
        assert!(
            decoder
                .push(terminal.as_bytes(), &mut |_, _| {})
                .unwrap()
                .is_some()
        );
        assert!(decoder.push(following.as_bytes(), &mut |_, _| {}).is_err());
    }
}

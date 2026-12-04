//! Bounded decoding for the development server's provisional SSE stream.
use serde_json::Value;
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_EVENT: usize = 512 * 1024;
const MAX_TOTAL: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delta {
    Text,
    Refusal,
}

pub(crate) struct Decoder {
    line: Zeroizing<Vec<u8>>,
    data: Zeroizing<Vec<u8>>,
    skip_lf: bool,
    total: usize,
    request: Uuid,
    reservation: i64,
    completed: bool,
}
impl Decoder {
    pub(crate) fn new(request: Uuid, reservation: i64) -> Self {
        Self {
            line: Zeroizing::new(Vec::new()),
            data: Zeroizing::new(Vec::new()),
            skip_lf: false,
            total: 0,
            request,
            reservation,
            completed: false,
        }
    }
    pub(crate) fn push(
        &mut self,
        input: &[u8],
        on_delta: &mut impl FnMut(Delta, &str),
    ) -> Result<Option<String>, ()> {
        self.total = self.total.checked_add(input.len()).ok_or(())?;
        if self.total > MAX_TOTAL {
            return Err(());
        }
        let mut complete = None;
        for &byte in input {
            if self.skip_lf {
                self.skip_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if self.completed {
                return Err(());
            }
            if byte == b'\n' || byte == b'\r' {
                self.skip_lf = byte == b'\r';
                if let Some(result) = self.line(on_delta)? {
                    self.completed = true;
                    complete = Some(result);
                }
            } else {
                self.line.push(byte);
                if self.line.len().saturating_add(self.data.len()) > MAX_EVENT {
                    return Err(());
                }
            }
        }
        Ok(complete)
    }
    fn line(&mut self, on_delta: &mut impl FnMut(Delta, &str)) -> Result<Option<String>, ()> {
        if self.line.is_empty() {
            if self.data.is_empty() {
                return Ok(None);
            }
            let value: Value = serde_json::from_slice(&self.data).map_err(|_| ())?;
            self.data.clear();
            match value.get("type").and_then(Value::as_str) {
                Some("delta") => {
                    let kind = match value.get("kind").and_then(Value::as_str) {
                        Some("text") => Delta::Text,
                        Some("refusal") => Delta::Refusal,
                        _ => return Err(()),
                    };
                    let text = value
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|v| v.len() <= 65_536)
                        .ok_or(())?;
                    on_delta(kind, text);
                    Ok(None)
                }
                Some("completed") => {
                    crate::server_generation::parse_response(&value, self.request, self.reservation)
                        .map(Some)
                }
                Some("error") => Err(()),
                _ => Err(()),
            }
        } else {
            let line = Zeroizing::new(std::mem::take(&mut *self.line));
            if line[0] == b':' {
                return Ok(None);
            }
            let split = line.iter().position(|v| *v == b':').unwrap_or(line.len());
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
                    return Err(());
                }
            }
            Ok(None)
        }
    }
    pub(crate) fn complete(&self) -> bool {
        self.completed && self.line.is_empty() && self.data.is_empty()
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn generate(
    body: &Value,
    token: &str,
    request_id: Uuid,
    reservation: i64,
    controller: web_sys::AbortController,
    mut delta: impl FnMut(Delta, &str),
) -> Result<String, ()> {
    use js_sys::{Reflect, Uint8Array};
    use wasm_bindgen::{JsCast, JsValue, closure::Closure};
    use wasm_bindgen_futures::JsFuture;
    use web_sys::{
        ReadableStreamDefaultReader, Request, RequestCache, RequestCredentials, RequestInit,
        RequestMode, RequestRedirect, Response,
    };

    struct Timer {
        window: web_sys::Window,
        id: i32,
        _callback: Closure<dyn FnMut()>,
    }
    impl Drop for Timer {
        fn drop(&mut self) {
            self.window.clear_timeout_with_handle(self.id);
        }
    }
    fn timer(
        window: &web_sys::Window,
        controller: &web_sys::AbortController,
        millis: i32,
    ) -> Result<Timer, ()> {
        let abort = controller.clone();
        let callback = Closure::wrap(Box::new(move || abort.abort()) as Box<dyn FnMut()>);
        let id = window
            .set_timeout_with_callback_and_timeout_and_arguments_0(
                callback.as_ref().unchecked_ref(),
                millis,
            )
            .map_err(|_| ())?;
        Ok(Timer {
            window: window.clone(),
            id,
            _callback: callback,
        })
    }
    struct AbortOnDrop(web_sys::AbortController);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _abort_on_drop = AbortOnDrop(controller.clone());
    let window = crate::passkey::browser()?;
    let _deadline = timer(&window, &controller, 600_000)?;
    let init = RequestInit::new();
    init.set_method("POST");
    init.set_mode(RequestMode::SameOrigin);
    init.set_credentials(RequestCredentials::Omit);
    init.set_cache(RequestCache::NoStore);
    init.set_redirect(RequestRedirect::Error);
    init.set_referrer_policy(web_sys::ReferrerPolicy::NoReferrer);
    init.set_signal(Some(&controller.signal()));
    let serialized = Zeroizing::new(body.to_string());
    init.set_body(&JsValue::from_str(&serialized));
    let req = Request::new_with_str_and_init("/api/generate/stream", &init).map_err(|_| ())?;
    req.headers()
        .set("Content-Type", "application/json")
        .map_err(|_| ())?;
    req.headers()
        .set("Accept", "text/event-stream")
        .map_err(|_| ())?;
    req.headers()
        .set("Authorization", &format!("Bearer {token}"))
        .map_err(|_| ())?;
    let idle = timer(&window, &controller, 30_000)?;
    let response: Response = JsFuture::from(window.fetch_with_request(&req))
        .await
        .map_err(|_| ())?
        .dyn_into()
        .map_err(|_| ())?;
    drop(idle);
    if !response.ok()
        || !response
            .headers()
            .get("content-type")
            .map_err(|_| ())?
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"))
            })
    {
        return Err(());
    }
    let reader: ReadableStreamDefaultReader = response
        .body()
        .ok_or(())?
        .get_reader()
        .dyn_into()
        .map_err(|_| ())?;
    let mut decoder = Decoder::new(request_id, reservation);
    let mut terminal = None;
    loop {
        let idle = timer(&window, &controller, 30_000)?;
        let chunk = JsFuture::from(reader.read()).await.map_err(|_| ())?;
        drop(idle);
        if Reflect::get(&chunk, &"done".into())
            .map_err(|_| ())?
            .as_bool()
            .ok_or(())?
        {
            break;
        }
        let value = Reflect::get(&chunk, &"value".into()).map_err(|_| ())?;
        let bytes = Uint8Array::new(&value);
        if bytes.length() as usize > MAX_TOTAL {
            let _ = reader.cancel();
            return Err(());
        }
        if let Some(result) = decoder.push(&bytes.to_vec(), &mut delta)? {
            terminal = Some(result);
        }
    }
    if !decoder.complete() {
        return Err(());
    }
    terminal.ok_or(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_split_frames_and_terminal_identity() {
        let id = Uuid::new_v4();
        let wire = format!(
            "data: {{\"type\":\"delta\",\"kind\":\"text\",\"text\":\"你好\"}}\r\n\r\ndata: {{\"type\":\"completed\",\"request_id\":\"{id}\",\"settlement\":\"manual\",\"reserved_microusd\":42,\"text\":\"final\",\"refusal\":null,\"incomplete\":false}}\r\n\r\n"
        );
        let mut d = Decoder::new(id, 42);
        let mut provisional = String::new();
        let mut result = None;
        for byte in wire.as_bytes() {
            if let Some(v) = d
                .push(&[*byte], &mut |_, s| provisional.push_str(s))
                .unwrap()
            {
                result = Some(v);
            }
        }
        assert_eq!(provisional, "你好");
        assert_eq!(result.as_deref(), Some("final"));
        assert!(d.complete());
        assert!(d.push(b"x", &mut |_, _| {}).is_err());
        let mut wrong = Decoder::new(Uuid::new_v4(), 42);
        assert!(wrong.push(wire.as_bytes(), &mut |_, _| {}).is_err());
    }
    #[test]
    fn rejects_unknown_outcome_and_unfinished_event() {
        let mut d = Decoder::new(Uuid::new_v4(), 42);
        assert!(
            d.push(b"data: {\"type\":\"error\"}\n\n", &mut |_, _| {})
                .is_err()
        );
        let mut d = Decoder::new(Uuid::new_v4(), 42);
        assert!(d.push(b"data: {", &mut |_, _| {}).is_ok());
        assert!(!d.complete());
    }
}

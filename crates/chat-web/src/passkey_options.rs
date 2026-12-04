//! Check the relying party before invoking the browser credential API.
use serde_json::Value;

fn expected_rp_id() -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    if let Some(window) = web_sys::window()
        && let Ok(hostname) = window.location().hostname()
        && matches!(hostname.as_str(), "chat.apich.org" | "localhost" | "127.0.0.1")
    {
        return Some(hostname);
    }
    Some("chat.apich.org".to_owned())
}

pub(crate) fn public_key(options: &Value) -> Result<&Value, ()> {
    let public = options.get("publicKey").ok_or(())?;
    let expected = expected_rp_id().ok_or(())?;
    if public.get("rpId").and_then(Value::as_str) != Some(expected.as_str()) {
        return Err(());
    }
    Ok(public)
}

pub(crate) fn creation_public_key(options: &Value) -> Result<&Value, ()> {
    let public = options.get("publicKey").ok_or(())?;
    let expected = expected_rp_id().ok_or(())?;
    if public
        .get("rp")
        .and_then(|v| v.get("id"))
        .and_then(Value::as_str)
        != Some(expected.as_str())
    {
        return Err(());
    }
    Ok(public)
}

pub(crate) fn valid_totp(code: &str) -> bool {
    code.len() == 8 && code.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn totp_requires_exactly_eight_ascii_digits() {
        assert!(valid_totp("00001234"));
        for invalid in [
            "1234567",
            "123456789",
            "1234567a",
            "１２３４５６７８",
            " 12345678",
        ] {
            assert!(!valid_totp(invalid));
        }
    }

    #[test]
    fn creation_requires_the_exact_relying_party() {
        assert!(creation_public_key(&json!({"publicKey":{"rp":{"id":"chat.apich.org"}}})).is_ok());
        for options in [
            json!({}),
            json!({"publicKey":{"rp":{}}}),
            json!({"publicKey":{"rp":{"id":"apich.org"}}}),
            json!({"publicKey":{"rp":{"id":"evil.example"}}}),
        ] {
            assert!(creation_public_key(&options).is_err());
        }
    }

    #[test]
    fn accepts_only_the_configured_relying_party() {
        assert!(public_key(&json!({"publicKey":{"rpId":"chat.apich.org"}})).is_ok());
        for options in [
            json!({}),
            json!({"publicKey":{}}),
            json!({"publicKey":{"rpId":"evil.example"}}),
            json!({"publicKey":{"rpId":"apich.org"}}),
            json!({"publicKey":{"rpId":"chat.apich.org:443"}}),
        ] {
            assert!(public_key(&options).is_err());
        }
    }
}

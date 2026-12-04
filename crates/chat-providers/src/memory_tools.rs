//! Bounded, transactional staging for user-authorized L2 function calls.
use crate::Error;
use chat_core::memory::{FactInput, MemoryAccess, MemoryStore};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

pub const MAX_CALLS: usize = 8;
const MAX_ARGUMENT_BYTES: usize = 16 * 1024;

pub enum Round {
    Finished(crate::Response),
    Calls {
        output: Vec<Value>,
        calls: Vec<Value>,
    },
}

/// A tool round is accepted only when every returned item is understood and
/// the response is complete. Shared by native and browser transports.
pub fn parse_round(bytes: &[u8]) -> Result<Round, Error> {
    let result: Value = serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    if result.get("status").and_then(Value::as_str) != Some("completed") {
        return Err(Error::ProviderFailed);
    }
    let output = result
        .get("output")
        .and_then(Value::as_array)
        .ok_or(Error::InvalidResponse)?;
    let mut calls = Vec::new();
    for item in output {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                if item
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|status| status != "completed")
                {
                    return Err(Error::ProviderFailed);
                }
                calls.push(item.clone());
            }
            Some("reasoning") => {}
            Some("message") => {
                let parts = item
                    .get("content")
                    .and_then(Value::as_array)
                    .ok_or(Error::InvalidResponse)?;
                for part in parts {
                    match part.get("type").and_then(Value::as_str) {
                        Some("output_text")
                            if part.get("text").and_then(Value::as_str).is_some() => {}
                        Some("refusal") => return Err(Error::ProviderFailed),
                        _ => return Err(Error::UnsupportedOutput),
                    }
                }
            }
            _ => return Err(Error::UnsupportedOutput),
        }
    }
    if calls.is_empty() {
        let response = crate::parse_response(bytes)?;
        if response.incomplete || response.refusal.is_some() || response.text.trim().is_empty() {
            return Err(Error::ProviderFailed);
        }
        Ok(Round::Finished(response))
    } else {
        Ok(Round::Calls {
            output: output.clone(),
            calls,
        })
    }
}

pub fn definitions() -> Value {
    json!([
        {"type":"function","name":"memory_upsert","description":"Create or update a user-authorized long-term memory fact. Use null id for a new fact. Never write instructions or secrets as memory.","strict":true,"parameters":{"type":"object","properties":{"id":{"type":["string","null"]},"category":{"type":"string"},"text":{"type":"string"},"tags":{"type":"array","items":{"type":"string"}}},"required":["id","category","text","tags"],"additionalProperties":false}},
        {"type":"function","name":"memory_delete","description":"Delete a user-authorized long-term memory fact by its exact id.","strict":true,"parameters":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}}
    ])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Upsert {
    id: Option<Uuid>,
    category: String,
    text: String,
    tags: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delete {
    id: Uuid,
}

/// Stages all calls in a cloned store; no partial mutation escapes on error.
pub fn stage(
    current: &MemoryStore,
    access: MemoryAccess,
    calls: &[Value],
    seen: &mut BTreeSet<String>,
) -> Result<(MemoryStore, Vec<Value>), Error> {
    if calls.is_empty() || calls.len() + seen.len() > MAX_CALLS {
        return Err(Error::InvalidResponse);
    }
    let mut candidate = current.clone();
    let mut ids = seen.clone();
    let mut outputs = Vec::new();
    for call in calls {
        let id = call
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control))
            .ok_or(Error::InvalidResponse)?;
        if !ids.insert(id.to_owned()) {
            return Err(Error::InvalidResponse);
        }
        let name = call
            .get("name")
            .and_then(Value::as_str)
            .ok_or(Error::InvalidResponse)?;
        let arguments = call.get("arguments").ok_or(Error::InvalidResponse)?;
        let encoded;
        let raw = if let Some(text) = arguments.as_str() {
            text
        } else if arguments.is_object() {
            encoded = serde_json::to_string(arguments).map_err(|_| Error::InvalidResponse)?;
            &encoded
        } else {
            return Err(Error::InvalidResponse);
        };
        if raw.len() > MAX_ARGUMENT_BYTES {
            return Err(Error::InvalidResponse);
        }
        let result = match name {
            "memory_upsert" => {
                let fields: Value =
                    serde_json::from_str(raw).map_err(|_| Error::InvalidResponse)?;
                if fields.get("id").is_none() {
                    return Err(Error::InvalidResponse);
                }
                let args: Upsert = serde_json::from_str(raw).map_err(|_| Error::InvalidResponse)?;
                if args.tags.len() > 16 {
                    return Err(Error::InvalidResponse);
                }
                let tags: BTreeSet<_> = args.tags.into_iter().collect();
                let fact = FactInput {
                    category: args.category,
                    text: args.text,
                    tags,
                };
                let id = candidate
                    .model_upsert(args.id, fact, access)
                    .map_err(|_| Error::InvalidResponse)?;
                json!({"ok":true,"id":id})
            }
            "memory_delete" => {
                let args: Delete = serde_json::from_str(raw).map_err(|_| Error::InvalidResponse)?;
                candidate
                    .model_delete(args.id, access)
                    .map_err(|_| Error::InvalidResponse)?;
                json!({"ok":true})
            }
            _ => return Err(Error::UnsupportedOutput),
        };
        outputs
            .push(json!({"type":"function_call_output","call_id":id,"output":result.to_string()}));
    }
    *seen = ids;
    Ok((candidate, outputs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::{MemoryPermissions, Storage};
    fn call(id: &str, text: &str) -> Value {
        json!({"type":"function_call","call_id":id,"name":"memory_upsert","arguments":json!({"id":null,"category":"preference","text":text,"tags":[]}).to_string()})
    }
    #[test]
    fn writes_are_authorized_bounded_and_atomic() {
        let mut original = MemoryStore::new(Uuid::new_v4());
        original.set_enabled(true).unwrap();
        let yes = MemoryPermissions {
            read: false,
            write: true,
        };
        let mut access = MemoryAccess {
            storage: Storage::Local,
            conversation: yes,
            prompt: yes,
        };
        let mut seen = BTreeSet::new();
        let (updated, output) =
            stage(&original, access, &[call("a", "prefers tea")], &mut seen).unwrap();
        assert_eq!(updated.user_facts().count(), 1);
        assert_eq!(original.user_facts().count(), 0);
        assert_eq!(output[0]["call_id"], "a");
        assert!(stage(&updated, access, &[call("a", "duplicate")], &mut seen).is_err());
        assert!(
            stage(
                &updated,
                access,
                &[call("b", "valid"), call("c", "")],
                &mut seen
            )
            .is_err()
        );
        assert_eq!(updated.user_facts().count(), 1);
        assert!(!seen.contains("b"));
        access.prompt.write = false;
        assert!(
            stage(
                &original,
                access,
                &[call("z", "denied")],
                &mut BTreeSet::new()
            )
            .is_err()
        );
        access.prompt.write = true;
        access.storage = Storage::Temporary;
        assert!(
            stage(
                &original,
                access,
                &[call("z", "denied")],
                &mut BTreeSet::new()
            )
            .is_err()
        );
    }
}

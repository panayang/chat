//! Structured catalog edits that retain untouched TOML formatting.
use crate::{Capability, Catalog, Modality, Model, ModelKind};
use toml_edit::{Array, DocumentMut, InlineTable, Item, TableLike, Value, value};

const MAX_CATALOG: usize = 512 * 1024;
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.trim() == id && !id.chars().any(char::is_control)
}
pub fn capability_name(v: Capability) -> &'static str {
    match v {
        Capability::Chat => "chat",
        Capability::ImageGeneration => "image_generation",
        Capability::Ocr => "ocr",
        Capability::Search => "search",
        Capability::Tts => "tts",
        Capability::Asr => "asr",
        Capability::Live => "live",
        Capability::Translation => "translation",
    }
}
pub fn modality_name(v: Modality) -> &'static str {
    match v {
        Modality::Text => "text",
        Modality::Image => "image",
        Modality::Audio => "audio",
        Modality::Document => "document",
    }
}
fn set(table: &mut dyn TableLike, key: &str, mut item: Item) {
    if let (Some(old), Some(new)) = (table.get(key).and_then(Item::as_value), item.as_value_mut()) {
        *new.decor_mut() = old.decor().clone();
    }
    table.insert(key, item);
}
fn array<'a>(values: impl Iterator<Item = &'a str>) -> Item {
    let mut result = Array::new();
    for v in values {
        result.push(v);
    }
    value(Value::Array(result))
}
fn update_document(
    source: &str,
    section: &str,
    id: &str,
    edit: impl FnOnce(&mut dyn TableLike) -> Result<(), ()>,
) -> Result<String, ()> {
    if source.len() > MAX_CATALOG || !valid_id(id) || Catalog::from_toml(source).is_err() {
        return Err(());
    }
    let mut doc = source.parse::<DocumentMut>().map_err(|_| ())?;
    let parent = doc
        .get_mut(section)
        .and_then(Item::as_table_like_mut)
        .ok_or(())?;
    if !parent.contains_key(id) {
        parent.insert(id, Item::Value(Value::InlineTable(InlineTable::new())));
    }
    edit(
        parent
            .get_mut(id)
            .and_then(Item::as_table_like_mut)
            .ok_or(())?,
    )?;
    let result = doc.to_string();
    if result.len() > MAX_CATALOG || Catalog::from_toml(&result).is_err() {
        return Err(());
    }
    Ok(result)
}
fn update_model_inner(source: &str, id: &str, model: &Model) -> Result<String, ()> {
    let fields = [
        &model.name,
        &model.provider,
        &model.protocol,
        &model.model_id,
    ];
    if fields
        .iter()
        .any(|v| v.len() > 512 || v.chars().any(char::is_control))
        || model
            .endpoint
            .as_ref()
            .is_some_and(|v| v.len() > 2048 || v.chars().any(char::is_control))
        || model
            .documentation
            .as_ref()
            .is_some_and(|v| v.len() > 2048 || v.chars().any(char::is_control))
    {
        return Err(());
    }
    update_document(source, "models", id, |table| {
        set(table, "name", value(&model.name));
        set(table, "provider", value(&model.provider));
        set(table, "model_id", value(&model.model_id));
        set(
            table,
            "kind",
            value(match model.kind {
                ModelKind::Model => "model",
                ModelKind::Tool => "tool",
            }),
        );
        set(table, "protocol", value(&model.protocol));
        for (key, optional) in [
            ("endpoint", &model.endpoint),
            ("documentation", &model.documentation),
        ] {
            if let Some(v) = optional {
                set(table, key, value(v));
            } else {
                table.remove(key);
            }
        }
        let caps = model
            .capabilities
            .iter()
            .copied()
            .map(capability_name)
            .collect::<Vec<_>>();
        let input = model
            .input
            .iter()
            .copied()
            .map(modality_name)
            .collect::<Vec<_>>();
        let output = model
            .output
            .iter()
            .copied()
            .map(modality_name)
            .collect::<Vec<_>>();
        set(table, "capabilities", array(caps.into_iter()));
        set(table, "input", array(input.into_iter()));
        set(table, "output", array(output.into_iter()));
        Ok(())
    })
}
fn update_route_inner(
    source: &str,
    id: &str,
    capability: Capability,
    model: &str,
) -> Result<String, ()> {
    if !valid_id(model) {
        return Err(());
    }
    update_document(source, "routes", id, |table| {
        set(table, "capability", value(capability_name(capability)));
        set(table, "model", value(model));
        Ok(())
    })
}
fn remove_entry_inner(source: &str, section: &str, id: &str) -> Result<String, ()> {
    if source.len() > MAX_CATALOG || !valid_id(id) || Catalog::from_toml(source).is_err() {
        return Err(());
    }
    let mut doc = source.parse::<DocumentMut>().map_err(|_| ())?;
    if doc
        .get_mut(section)
        .and_then(Item::as_table_like_mut)
        .and_then(|t| t.remove(id))
        .is_none()
    {
        return Err(());
    }
    let result = doc.to_string();
    if result.len() > MAX_CATALOG || Catalog::from_toml(&result).is_err() {
        return Err(());
    }
    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditError;

pub fn update_model(source: &str, id: &str, model: &Model) -> Result<String, EditError> {
    update_model_inner(source, id, model).map_err(|()| EditError)
}
pub fn update_route(
    source: &str,
    id: &str,
    capability: Capability,
    model: &str,
) -> Result<String, EditError> {
    update_route_inner(source, id, capability, model).map_err(|()| EditError)
}
pub fn remove_entry(source: &str, section: &str, id: &str) -> Result<String, EditError> {
    if !matches!(section, "models" | "routes") {
        return Err(EditError);
    }
    remove_entry_inner(source, section, id).map_err(|()| EditError)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_inline_tables_and_quoted_unicode_keys() {
        let source = r#"
[models]
base = { name = "Base", provider = "example", model_id = "upstream", protocol = "example", capabilities = ["chat"], input = ["text"], output = ["text"] }
[routes]
chat = { capability = "chat", model = "base" }
"#;
        let model = Catalog::from_toml(source)
            .unwrap()
            .models
            .remove("base")
            .unwrap();
        let edited = update_model(source, "模型.二", &model).unwrap();
        assert!(
            Catalog::from_toml(&edited)
                .unwrap()
                .models
                .contains_key("模型.二")
        );
        let edited = update_route(&edited, "自定义.用途", Capability::Chat, "模型.二").unwrap();
        assert_eq!(
            Catalog::from_toml(&edited).unwrap().routes["自定义.用途"].model,
            "模型.二"
        );
        assert!(remove_entry(&edited, "models", "模型.二").is_err());
        let edited = remove_entry(&edited, "routes", "自定义.用途").unwrap();
        assert!(remove_entry(&edited, "models", "模型.二").is_ok());
    }
}

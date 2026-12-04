//! Structured catalog edits that retain untouched TOML formatting.
use crate::{Capability, Catalog, MAX_CATALOG_BYTES, Modality, Model, ModelKind, Pricing};
use toml_edit::{Array, DocumentMut, Item, Table, TableLike, Value, value};

const MAX_CATALOG: usize = MAX_CATALOG_BYTES;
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
fn set_pricing(table: &mut dyn TableLike, pricing: &Pricing) {
    if pricing.is_zero() {
        table.remove("pricing");
        return;
    }
    if !table.contains_key("pricing") || !table.get("pricing").is_some_and(Item::is_table_like) {
        table.insert("pricing", Item::Table(Table::new()));
    }
    if let Some(sub) = table.get_mut("pricing").and_then(Item::as_table_like_mut) {
        let fields = [
            ("input_usd_per_1m", pricing.input_usd_per_1m),
            ("cached_input_usd_per_1m", pricing.cached_input_usd_per_1m),
            ("output_usd_per_1m", pricing.output_usd_per_1m),
            ("per_image_usd", pricing.per_image_usd),
            ("per_request_usd", pricing.per_request_usd),
            ("per_page_usd", pricing.per_page_usd),
            ("per_10k_chars_usd", pricing.per_10k_chars_usd),
            ("per_minute_usd", pricing.per_minute_usd),
            ("standby_per_minute_usd", pricing.standby_per_minute_usd),
        ];
        for (key, val) in fields {
            if val == 0.0 {
                sub.remove(key);
            } else {
                set(sub, key, value(val));
            }
        }
    }
}
fn update_document(
    source: &str,
    section: &str,
    id: &str,
    edit: impl FnOnce(&mut dyn TableLike) -> Result<(), EditError>,
) -> Result<String, EditError> {
    if source.len() > MAX_CATALOG {
        return Err(EditError("Catalog exceeds 512 KiB".into()));
    }
    if !valid_id(id) {
        return Err(EditError("Invalid identifier".into()));
    }
    Catalog::from_toml(source).map_err(EditError)?;
    let mut doc = source
        .parse::<DocumentMut>()
        .map_err(|e| EditError(e.to_string()))?;
    if !doc.contains_key(section) {
        doc.insert(section, Item::Table(Table::new()));
    }
    let parent = doc
        .get_mut(section)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| EditError(format!("Section [{section}] is not a table")))?;
    if !parent.contains_key(id) {
        let mut entry = Table::new();
        entry.set_implicit(false);
        parent.insert(id, Item::Table(entry));
    }
    edit(
        parent
            .get_mut(id)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| EditError(format!("Entry {id:?} is not a table")))?,
    )?;
    let result = doc.to_string();
    if result.len() > MAX_CATALOG {
        return Err(EditError("Updated catalog exceeds 512 KiB".into()));
    }
    Catalog::from_toml(&result).map_err(EditError)?;
    Ok(result)
}
fn update_model_inner(source: &str, id: &str, model: &Model) -> Result<String, EditError> {
    update_document(source, "models", id, |table| {
        set(table, "name", value(&model.name));
        set(table, "provider", value(&model.provider));
        if model.kind == ModelKind::Model || !model.model_id.trim().is_empty() {
            set(table, "model_id", value(&model.model_id));
        } else {
            table.remove("model_id");
        }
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
            ("base_url", &model.base_url),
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
        set_pricing(table, &model.pricing);
        Ok(())
    })
}
fn update_route_inner(
    source: &str,
    id: &str,
    capability: Capability,
    model: &str,
) -> Result<String, EditError> {
    if !valid_id(model) {
        return Err(EditError("Invalid target model id".into()));
    }
    update_document(source, "routes", id, |table| {
        set(table, "capability", value(capability_name(capability)));
        set(table, "model", value(model));
        Ok(())
    })
}
fn remove_entry_inner(source: &str, section: &str, id: &str) -> Result<String, EditError> {
    if source.len() > MAX_CATALOG {
        return Err(EditError("Catalog exceeds 512 KiB".into()));
    }
    if !valid_id(id) {
        return Err(EditError("Invalid identifier".into()));
    }
    Catalog::from_toml(source).map_err(EditError)?;
    let mut doc = source
        .parse::<DocumentMut>()
        .map_err(|e| EditError(e.to_string()))?;
    if doc
        .get_mut(section)
        .and_then(Item::as_table_like_mut)
        .and_then(|t| t.remove(id))
        .is_none()
    {
        return Err(EditError(format!("Entry {id:?} not found in [{section}]")));
    }
    let result = doc.to_string();
    if result.len() > MAX_CATALOG {
        return Err(EditError("Updated catalog exceeds 512 KiB".into()));
    }
    Catalog::from_toml(&result).map_err(EditError)?;
    Ok(result)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditError(pub String);
impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for EditError {}

pub fn update_model(source: &str, id: &str, model: &Model) -> Result<String, EditError> {
    update_model_inner(source, id, model)
}
pub fn update_route(
    source: &str,
    id: &str,
    capability: Capability,
    model: &str,
) -> Result<String, EditError> {
    update_route_inner(source, id, capability, model)
}
pub fn remove_entry(source: &str, section: &str, id: &str) -> Result<String, EditError> {
    if !matches!(section, "models" | "routes") {
        return Err(EditError("Section must be models or routes".into()));
    }
    remove_entry_inner(source, section, id)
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

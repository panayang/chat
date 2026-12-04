//! Structured catalog edits shared by the Android screen and its tests.
use chat_core::{Capability, Catalog, Modality, Model, ModelKind, Route};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelForm {
    pub original_id: Option<String>,
    pub id: String,
    pub name: String,
    pub provider: String,
    pub model_id: String,
    pub protocol: String,
    pub endpoint: String,
    pub documentation: String,
    pub price_input: String,
    pub price_cached: String,
    pub price_output: String,
    pub price_image: String,
    pub price_request: String,
    pub price_page: String,
    pub price_10k_chars: String,
    pub price_minute: String,
    pub price_standby: String,
    pub tool: bool,
    pub capabilities: BTreeSet<Capability>,
    pub input: BTreeSet<Modality>,
    pub output: BTreeSet<Modality>,
}

fn fmt_price(v: f64) -> String {
    if v == 0.0 { String::new() } else { format!("{v}") }
}

fn parse_price(s: &str) -> Result<f64, String> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(0.0);
    }
    t.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .ok_or_else(|| "Invalid non-negative pricing rate".into())
}

impl ModelForm {
    pub fn from_catalog(catalog: &Catalog, id: &str) -> Option<Self> {
        let model = catalog.models.get(id)?;
        Some(Self {
            original_id: Some(id.into()),
            id: id.into(),
            name: model.name.clone(),
            provider: model.provider.clone(),
            model_id: model.model_id.clone(),
            protocol: model.protocol.clone(),
            endpoint: model.endpoint.clone().unwrap_or_default(),
            documentation: model.documentation.clone().unwrap_or_default(),
            price_input: fmt_price(model.pricing.input_usd_per_1m),
            price_cached: fmt_price(model.pricing.cached_input_usd_per_1m),
            price_output: fmt_price(model.pricing.output_usd_per_1m),
            price_image: fmt_price(model.pricing.per_image_usd),
            price_request: fmt_price(model.pricing.per_request_usd),
            price_page: fmt_price(model.pricing.per_page_usd),
            price_10k_chars: fmt_price(model.pricing.per_10k_chars_usd),
            price_minute: fmt_price(model.pricing.per_minute_usd),
            price_standby: fmt_price(model.pricing.standby_per_minute_usd),
            tool: model.kind == ModelKind::Tool,
            capabilities: model.capabilities.clone(),
            input: model.input.clone(),
            output: model.output.clone(),
        })
    }

    /// Construct and validate a replacement before the active catalog is touched.
    pub fn apply(&self, catalog: &Catalog) -> Result<Catalog, String> {
        let id = self.id.trim();
        if id.is_empty() || id.len() > 128 || id.chars().any(|c| c.is_control()) {
            return Err("Invalid model key".into());
        }
        if self
            .original_id
            .as_deref()
            .is_some_and(|original| original != id)
        {
            return Err("Model key cannot be changed while editing".into());
        }
        if self.original_id.is_none() && catalog.models.contains_key(id) {
            return Err("Model key already exists".into());
        }
        if self
            .original_id
            .as_deref()
            .is_some_and(|original| !catalog.models.contains_key(original))
        {
            return Err("Model no longer exists".into());
        }
        let optional = |value: &str| (!value.trim().is_empty()).then(|| value.trim().to_owned());
        let mut candidate = catalog.clone();
        candidate.models.insert(
            id.to_owned(),
            Model {
                name: self.name.trim().to_owned(),
                provider: self.provider.trim().to_owned(),
                model_id: self.model_id.trim().to_owned(),
                protocol: self.protocol.trim().to_owned(),
                endpoint: optional(&self.endpoint),
                base_url: None,
                documentation: optional(&self.documentation),
                kind: if self.tool {
                    ModelKind::Tool
                } else {
                    ModelKind::Model
                },
                capabilities: self.capabilities.clone(),
                input: self.input.clone(),
                output: self.output.clone(),
                pricing: chat_core::Pricing {
                    input_usd_per_1m: parse_price(&self.price_input)?,
                    cached_input_usd_per_1m: parse_price(&self.price_cached)?,
                    output_usd_per_1m: parse_price(&self.price_output)?,
                    per_image_usd: parse_price(&self.price_image)?,
                    per_request_usd: parse_price(&self.price_request)?,
                    per_page_usd: parse_price(&self.price_page)?,
                    per_10k_chars_usd: parse_price(&self.price_10k_chars)?,
                    per_minute_usd: parse_price(&self.price_minute)?,
                    standby_per_minute_usd: parse_price(&self.price_standby)?,
                },
            },
        );
        candidate.validate()?;
        // Enforce the same bound as file loading before replacing live state.
        let serialized = candidate.to_toml()?;
        if serialized.len() > super::MAX_CATALOG_BYTES {
            return Err("Catalog too large".into());
        }
        Ok(candidate)
    }
}

pub fn assign_route(catalog: &Catalog, usage: &str, model: &str) -> Result<Catalog, String> {
    let mut candidate = catalog.clone();
    let route = candidate.routes.get_mut(usage).ok_or("Unknown usage")?;
    route.model = model.to_owned();
    candidate.validate()?;
    if candidate.to_toml()?.len() > super::MAX_CATALOG_BYTES {
        return Err("Catalog too large".into());
    }
    Ok(candidate)
}

pub fn create_route(
    catalog: &Catalog,
    usage: &str,
    capability: Capability,
    model: &str,
) -> Result<Catalog, String> {
    let usage = usage.trim();
    if usage.is_empty() || usage.len() > 128 || usage.chars().any(|c| c.is_control()) {
        return Err("Invalid usage key".into());
    }
    if catalog.routes.contains_key(usage) {
        return Err("Usage key already exists".into());
    }
    let mut candidate = catalog.clone();
    candidate.routes.insert(
        usage.to_owned(),
        Route {
            capability,
            model: model.to_owned(),
        },
    );
    candidate.validate()?;
    if candidate.to_toml()?.len() > super::MAX_CATALOG_BYTES {
        return Err("Catalog too large".into());
    }
    Ok(candidate)
}

pub fn remove_route(catalog: &Catalog, usage: &str) -> Result<Catalog, String> {
    let mut candidate = catalog.clone();
    if candidate.routes.remove(usage).is_none() {
        return Err("Unknown usage".into());
    }
    candidate.validate()?;
    Ok(candidate)
}

pub fn remove_model(catalog: &Catalog, id: &str) -> Result<Catalog, String> {
    if !catalog.models.contains_key(id) {
        return Err("Unknown model".into());
    }
    let usages: Vec<&str> = catalog
        .routes
        .iter()
        .filter(|(_, route)| route.model == id)
        .map(|(usage, _)| usage.as_str())
        .collect();
    if !usages.is_empty() {
        return Err(format!("Model is used by: {}", usages.join(", ")));
    }
    let mut candidate = catalog.clone();
    candidate.models.remove(id);
    candidate.validate()?;
    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn catalog() -> Catalog {
        Catalog::from_toml(include_str!("../../../config/models.example.toml")).unwrap()
    }
    #[test]
    fn editing_preserves_routes_and_rejects_invalid_candidate() {
        let source = catalog();
        let mut form = ModelForm::from_catalog(&source, "openai_astra").unwrap();
        form.name = "Custom display name".into();
        let changed = form.apply(&source).unwrap();
        assert_eq!(changed.models["openai_astra"].name, "Custom display name");
        assert_eq!(
            changed.routes["conversation"].model,
            source.routes["conversation"].model
        );
        form.capabilities.clear();
        assert!(form.apply(&source).is_err());
        assert_ne!(source.models["openai_astra"].name, "Custom display name");
    }
    #[test]
    fn duplicate_or_renamed_keys_cannot_replace_another_model() {
        let source = catalog();
        let mut form = ModelForm::from_catalog(&source, "openai_astra").unwrap();
        form.id = "openai_sol".into();
        assert!(form.apply(&source).is_err());
        form.original_id = None;
        assert!(form.apply(&source).is_err());
        form.id = "custom".into();
        let changed = form.apply(&source).unwrap();
        assert_eq!(
            changed.models["custom"].model_id,
            source.models["openai_astra"].model_id
        );
    }

    #[test]
    fn route_assignment_requires_matching_capability_and_preserves_original() {
        let source = catalog();
        let changed = assign_route(&source, "conversation", "openai_sol").unwrap();
        assert_eq!(changed.routes["conversation"].model, "openai_sol");
        assert!(assign_route(&source, "conversation", "image_26_sunburst").is_err());
        assert_eq!(source.routes["conversation"].model, "openai_astra");
        assert!(assign_route(&source, "unknown", "openai_sol").is_err());
    }

    #[test]
    fn custom_usage_and_model_deletion_are_validated_and_roundtrip() {
        let source = catalog();
        let with_route =
            create_route(&source, "custom_usage", Capability::Chat, "openai_sol").unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("models.toml");
        super::super::save_catalog(&path, &with_route.to_toml().unwrap()).unwrap();
        let persisted = Catalog::from_toml(&super::super::read_catalog(&path).unwrap()).unwrap();
        assert_eq!(persisted.routes["custom_usage"].model, "openai_sol");
        assert!(create_route(&with_route, "custom_usage", Capability::Chat, "openai_sol").is_err());
        assert!(create_route(&source, "custom_usage", Capability::Ocr, "openai_sol").is_err());
        assert!(
            remove_model(&with_route, "openai_sol")
                .unwrap_err()
                .contains("custom_usage")
        );
        let without_route = remove_route(&with_route, "custom_usage").unwrap();
        let without_model = remove_model(&without_route, "openai_sol").unwrap();
        let restored = Catalog::from_toml(&without_model.to_toml().unwrap()).unwrap();
        assert!(!restored.models.contains_key("openai_sol"));
        assert!(!restored.routes.contains_key("custom_usage"));
        assert!(source.models.contains_key("openai_sol"));
        assert!(remove_model(&source, "openai_astra").is_err());

        super::super::save_catalog(&path, &without_model.to_toml().unwrap()).unwrap();
        let persisted = Catalog::from_toml(&super::super::read_catalog(&path).unwrap()).unwrap();
        assert!(!persisted.models.contains_key("openai_sol"));
        assert!(!persisted.routes.contains_key("custom_usage"));
    }
}

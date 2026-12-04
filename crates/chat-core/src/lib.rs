//! Shared configuration and policy primitives. No networking or credential storage.
pub mod catalog_edit;
pub mod dream_schedule;
pub mod enrollment_qr;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

pub const MAX_CATALOG_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Chat,
    ImageGeneration,
    Ocr,
    Search,
    Tts,
    Asr,
    Live,
    Translation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Image,
    Audio,
    Document,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ModelKind {
    #[default]
    Model,
    Tool,
}

/// Optional per-model USD pricing rates used for automatic client & server cost accounting.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    #[serde(default)]
    pub input_usd_per_1m: f64,
    #[serde(default)]
    pub cached_input_usd_per_1m: f64,
    #[serde(default)]
    pub output_usd_per_1m: f64,
    #[serde(default)]
    pub per_image_usd: f64,
    #[serde(default)]
    pub per_request_usd: f64,
    #[serde(default)]
    pub per_page_usd: f64,
    #[serde(default)]
    pub per_10k_chars_usd: f64,
    #[serde(default)]
    pub per_minute_usd: f64,
    #[serde(default)]
    pub standby_per_minute_usd: f64,
}

/// Observed or worst-case resource units for converting model activity to micro-USD.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageMetrics {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub images: u32,
    pub requests: u32,
    pub pages: u32,
    pub chars: usize,
    pub seconds: u64,
    pub standby_seconds: u64,
}

impl Pricing {
    pub fn is_zero(&self) -> bool {
        [
            self.input_usd_per_1m,
            self.cached_input_usd_per_1m,
            self.output_usd_per_1m,
            self.per_image_usd,
            self.per_request_usd,
            self.per_page_usd,
            self.per_10k_chars_usd,
            self.per_minute_usd,
            self.standby_per_minute_usd,
        ]
        .iter()
        .all(|v| *v == 0.0)
    }

    pub fn validate(&self) -> Result<(), String> {
        let fields = [
            self.input_usd_per_1m,
            self.cached_input_usd_per_1m,
            self.output_usd_per_1m,
            self.per_image_usd,
            self.per_request_usd,
            self.per_page_usd,
            self.per_10k_chars_usd,
            self.per_minute_usd,
            self.standby_per_minute_usd,
        ];
        if fields.iter().any(|v| !v.is_finite() || *v < 0.0 || *v > 100_000.0) {
            return Err("invalid pricing rate".into());
        }
        Ok(())
    }

    /// Estimate cost in micro-USD ($1 = 1_000_000 µUSD) using direct micro-USD math.
    pub fn estimate_microusd(&self, usage: UsageMetrics) -> i64 {
        let uncached = usage.input_tokens.saturating_sub(usage.cached_tokens);
        // $1 / 1M tokens == 1 µUSD / token; $1 / 10k chars == 100 µUSD / char.
        let micro = (uncached as f64) * self.input_usd_per_1m
            + (usage.cached_tokens as f64) * self.cached_input_usd_per_1m
            + (usage.output_tokens as f64) * self.output_usd_per_1m
            + f64::from(usage.images) * (self.per_image_usd * 1_000_000.0)
            + f64::from(usage.requests) * (self.per_request_usd * 1_000_000.0)
            + f64::from(usage.pages) * (self.per_page_usd * 1_000_000.0)
            + (usage.chars as f64) * (self.per_10k_chars_usd * 100.0)
            + (usage.seconds as f64) * (self.per_minute_usd * 1_000_000.0 / 60.0)
            + (usage.standby_seconds as f64) * (self.standby_per_minute_usd * 1_000_000.0 / 60.0);
        if !micro.is_finite() || micro <= 0.0 {
            return 0;
        }
        let rounded = (micro - 1e-9).max(0.0).ceil();
        let cap = (i64::MAX / 2) as f64;
        if rounded >= cap {
            i64::MAX / 2
        } else {
            rounded as i64
        }
    }
}

/// Standard application usage route keys paired with their expected capabilities.
pub fn standard_usage_roles() -> &'static [(&'static str, Capability)] {
    &[
        ("conversation", Capability::Chat),
        ("memory_summary", Capability::Chat),
        ("search", Capability::Search),
        ("ocr", Capability::Ocr),
        ("read_aloud", Capability::Tts),
        ("transcription", Capability::Asr),
        ("live_conversation", Capability::Live),
        ("image_generation", Capability::ImageGeneration),
        ("live_translation", Capability::Translation),
    ]
}

/// The protocol names an adapter implementation, not merely a vendor.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub name: String,
    pub provider: String,
    /// Tool endpoints need not have an upstream model ID.
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub kind: ModelKind,
    /// A relative API path for standalone tools, never a secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Optional custom HTTPS base URL (for regional hubs or compatible relays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<String>,
    pub protocol: String,
    pub capabilities: BTreeSet<Capability>,
    pub input: BTreeSet<Modality>,
    pub output: BTreeSet<Modality>,
    #[serde(default, skip_serializing_if = "Pricing::is_zero")]
    pub pricing: Pricing,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub capability: Capability,
    pub model: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub models: BTreeMap<String, Model>,
    /// Arbitrary application use names (e.g. chat, memory_summary, read_aloud).
    pub routes: BTreeMap<String, Route>,
}

fn has_control_or_newline(value: &str) -> bool {
    value.chars().any(char::is_control)
}

fn valid_https_base_url(value: &str) -> bool {
    if value.len() > 512 || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    !rest.is_empty()
        && !rest.starts_with('/')
        && !rest.contains('@')
        && !rest.contains(['?', '#', '\\'])
}

impl Catalog {
    pub fn from_toml(input: &str) -> Result<Self, String> {
        if input.len() > MAX_CATALOG_BYTES {
            return Err("catalog exceeds 512 KiB limit".into());
        }
        let catalog: Self = toml::from_str(input).map_err(|e| e.to_string())?;
        catalog.validate()?;
        Ok(catalog)
    }

    pub fn validate(&self) -> Result<(), String> {
        for (id, model) in &self.models {
            if id.trim().is_empty()
                || id.len() > 128
                || id.trim() != id
                || has_control_or_newline(id)
                || [&model.name, &model.provider, &model.protocol]
                    .iter()
                    .any(|v| v.trim().is_empty() || v.len() > 512 || has_control_or_newline(v))
                || model.model_id.len() > 512
                || has_control_or_newline(&model.model_id)
            {
                return Err(format!("model {id:?} has an invalid or empty required field"));
            }
            if let Some(base_url) = &model.base_url
                && !valid_https_base_url(base_url)
            {
                return Err(format!("model {id:?} has an invalid base_url"));
            }
            if let Some(doc) = &model.documentation
                && (doc.len() > 2048
                    || doc.chars().any(|c| c.is_control() || c.is_whitespace())
                    || !(doc.starts_with("https://") || doc.starts_with("http://")))
            {
                return Err(format!("model {id:?} has an invalid documentation URL"));
            }
            model.pricing.validate()?;
            match model.kind {
                ModelKind::Model if model.model_id.trim().is_empty() => {
                    return Err(format!("model {id:?} has no model ID"));
                }
                ModelKind::Tool
                    if model.endpoint.as_ref().is_none_or(|path| {
                        path.len() > 512
                            || has_control_or_newline(path)
                            || !path.starts_with('/')
                            || path.starts_with("//")
                            || path.contains(['?', '#', '\\'])
                            || path.split('/').any(|seg| seg == "." || seg == "..")
                    }) =>
                {
                    return Err(format!("tool {id:?} needs a safe relative endpoint path"));
                }
                ModelKind::Model
                    if model.endpoint.as_ref().is_some_and(|path| {
                        path.len() > 512
                            || has_control_or_newline(path)
                            || !path.starts_with('/')
                            || path.starts_with("//")
                            || path.contains(['?', '#', '\\'])
                            || path.split('/').any(|seg| seg == "." || seg == "..")
                    }) =>
                {
                    return Err(format!("model {id:?} has an invalid endpoint path"));
                }
                _ => {}
            }
            if model.capabilities.is_empty() || model.input.is_empty() || model.output.is_empty() {
                return Err(format!(
                    "model {id:?} must declare capabilities, input and output"
                ));
            }
            for &cap in &model.capabilities {
                let ok = match cap {
                    Capability::Chat | Capability::Search => {
                        model.input.contains(&Modality::Text)
                            && model.output.contains(&Modality::Text)
                    }
                    Capability::ImageGeneration => model.output.contains(&Modality::Image),
                    Capability::Tts => {
                        model.input.contains(&Modality::Text)
                            && model.output.contains(&Modality::Audio)
                    }
                    Capability::Asr => {
                        model.input.contains(&Modality::Audio)
                            && model.output.contains(&Modality::Text)
                    }
                    Capability::Ocr => {
                        (model.input.contains(&Modality::Image)
                            || model.input.contains(&Modality::Document))
                            && model.output.contains(&Modality::Text)
                    }
                    Capability::Live => {
                        (model.input.contains(&Modality::Audio)
                            || model.input.contains(&Modality::Text))
                            && (model.output.contains(&Modality::Audio)
                                || model.output.contains(&Modality::Text))
                    }
                    Capability::Translation => {
                        model.input.contains(&Modality::Audio)
                            && (model.output.contains(&Modality::Audio)
                                || model.output.contains(&Modality::Text))
                    }
                };
                if !ok {
                    return Err(format!(
                        "model {id:?} has incompatible input/output modalities for {cap:?}"
                    ));
                }
            }
        }
        for (usage, route) in &self.routes {
            if usage.trim().is_empty()
                || usage.len() > 128
                || usage.trim() != usage
                || has_control_or_newline(usage)
            {
                return Err("invalid usage name".into());
            }
            let model = self.models.get(&route.model).ok_or_else(|| {
                format!("route {usage:?} references missing model {:?}", route.model)
            })?;
            if !model.capabilities.contains(&route.capability) {
                return Err(format!(
                    "route {usage:?}: model {:?} does not support {:?}",
                    route.model, route.capability
                ));
            }
        }
        Ok(())
    }

    /// Discover independently of vendor; availability depends on registered adapters.
    pub fn by_capability(&self, capability: Capability) -> impl Iterator<Item = (&str, &Model)> {
        self.models
            .iter()
            .filter(move |(_, model)| model.capabilities.contains(&capability))
            .map(|(id, model)| (id.as_str(), model))
    }

    pub fn to_toml(&self) -> Result<String, String> {
        self.validate()?;
        toml::to_string_pretty(self).map_err(|e| e.to_string())
    }

    pub fn resolve(&self, usage: &str) -> Option<&Model> {
        self.routes
            .get(usage)
            .and_then(|route| self.models.get(&route.model))
    }
}

/// Atomic in-memory replacement; an invalid candidate leaves all readers on the
/// previous snapshot. Filesystem watching and adapter loading are separate.
#[derive(Clone)]
pub struct CatalogSnapshot {
    pub revision: u64,
    pub catalog: Arc<Catalog>,
}

pub struct CatalogStore {
    current: RwLock<CatalogSnapshot>,
}
impl CatalogStore {
    pub fn new(catalog: Catalog) -> Result<Self, String> {
        catalog.validate()?;
        Ok(Self {
            current: RwLock::new(CatalogSnapshot {
                revision: 0,
                catalog: Arc::new(catalog),
            }),
        })
    }
    pub fn snapshot(&self) -> Result<CatalogSnapshot, String> {
        self.current
            .read()
            .map(|snapshot| snapshot.clone())
            .map_err(|_| "catalog lock poisoned".into())
    }
    pub fn replace_toml(&self, input: &str) -> Result<u64, String> {
        let candidate = Arc::new(Catalog::from_toml(input)?);
        let mut current = self.current.write().map_err(|_| "catalog lock poisoned")?;
        let revision = current
            .revision
            .checked_add(1)
            .ok_or("catalog revision exhausted")?;
        *current = CatalogSnapshot {
            revision,
            catalog: candidate,
        };
        Ok(revision)
    }
}

/// Default response language is independent of the interface language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AnswerLanguage {
    #[default]
    Auto,
    Chinese,
    English,
}
impl AnswerLanguage {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Chinese, Self::English];
    pub fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Chinese => "chinese",
            Self::English => "english",
        }
    }
    pub fn from_key(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|item| item.key() == value)
    }
    /// A preference, not an instruction to disregard a user's explicit request.
    pub fn instructions(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Chinese => Some(
                "By default, respond in Simplified Chinese. If the user explicitly requests another language, follow that request.",
            ),
            Self::English => Some(
                "By default, respond in English. If the user explicitly requests another language, follow that request.",
            ),
        }
    }
}
impl std::fmt::Display for AnswerLanguage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Auto => "自动 / Automatic",
            Self::Chinese => "中文 / Chinese",
            Self::English => "英语 / English",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionMode {
    Byok,
    Server,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Storage {
    Synced,
    Local,
    Temporary,
}

impl Storage {
    pub fn default_for(_mode: ConnectionMode) -> Self {
        Self::Synced
    }
    pub fn persists(self) -> bool {
        self != Self::Temporary
    }
    pub fn syncs(self) -> bool {
        self == Self::Synced
    }
}

/// Denials at a broader scope cannot be overridden by a narrower scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryPermissions {
    pub read: bool,
    pub write: bool,
}
impl MemoryPermissions {
    pub fn effective(enabled: bool, conversation: Self, prompt: Self) -> Self {
        Self {
            read: enabled && conversation.read && prompt.read,
            write: enabled && conversation.write && prompt.write,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SAMPLE: &str = include_str!("../../../config/models.example.toml");
    #[test]
    fn answer_language_keys_are_closed_and_automatic_has_no_instruction() {
        for language in AnswerLanguage::ALL {
            assert_eq!(AnswerLanguage::from_key(language.key()), Some(language));
        }
        assert_eq!(AnswerLanguage::from_key("other"), None);
        assert_eq!(AnswerLanguage::Auto.instructions(), None);
    }
    #[test]
    fn example_is_valid_and_routes_are_capability_checked() {
        let catalog = Catalog::from_toml(SAMPLE).unwrap();
        assert_eq!(
            catalog.resolve("conversation").unwrap().model_id,
            "gpt-6.2-astra"
        );
        let bad = SAMPLE.replace("capability = \"chat\"", "capability = \"tts\"");
        assert!(Catalog::from_toml(&bad).is_err());
        let missing = SAMPLE.replace("model = \"openai_astra\"", "model = \"missing\"");
        assert!(Catalog::from_toml(&missing).is_err());
    }
    #[test]
    fn complete_catalog_roundtrips_and_hot_reload_is_atomic() {
        let catalog = Catalog::from_toml(SAMPLE).unwrap();
        assert!(catalog.models.contains_key("gemini_4_carbon"));
        assert!(catalog.models.contains_key("agnes_30_flash"));
        assert!(catalog.by_capability(Capability::ImageGeneration).count() >= 4);
        assert!(catalog.by_capability(Capability::Asr).count() >= 4);
        let search = catalog.resolve("search").unwrap();
        assert_eq!(search.kind, ModelKind::Tool);
        assert!(search.model_id.is_empty());
        assert_eq!(search.endpoint.as_deref(), Some("/v1/tools/search"));
        let roundtrip = catalog.to_toml().unwrap();
        assert_eq!(Catalog::from_toml(&roundtrip).unwrap().models.len(), catalog.models.len());
        let store = CatalogStore::new(catalog).unwrap();
        let before = store.snapshot().unwrap();
        assert!(store.replace_toml("bad toml").is_err());
        assert_eq!(store.snapshot().unwrap().revision, 0);
        let changed = SAMPLE.replace("model = \"openai_astra\"", "model = \"openai_sol\"");
        assert_eq!(store.replace_toml(&changed).unwrap(), 1);
        assert_eq!(
            before.catalog.resolve("conversation").unwrap().model_id,
            "gpt-6.2-astra"
        );
        assert_eq!(
            store
                .snapshot()
                .unwrap()
                .catalog
                .resolve("conversation")
                .unwrap()
                .model_id,
            "gpt-6.2-sol"
        );
        let bad_tool = SAMPLE.replace("/v1/tools/search", "https://bad.example/search");
        assert!(store.replace_toml(&bad_tool).is_err());
        assert_eq!(store.snapshot().unwrap().revision, 1);
    }

    #[test]
    fn memory_denials_compose_and_temporary_does_not_persist() {
        let yes = MemoryPermissions {
            read: true,
            write: true,
        };
        let no_write = MemoryPermissions {
            read: true,
            write: false,
        };
        assert_eq!(MemoryPermissions::effective(true, no_write, yes), no_write);
        assert_eq!(
            MemoryPermissions::effective(false, yes, yes),
            MemoryPermissions {
                read: false,
                write: false
            }
        );
        assert!(!Storage::Temporary.persists());
        assert!(!Storage::Temporary.syncs());
        assert_eq!(Storage::default_for(ConnectionMode::Byok), Storage::Synced);
        assert_eq!(
            Storage::default_for(ConnectionMode::Server),
            Storage::Synced
        );
    }

    #[test]
    fn pricing_and_security_validation_work() {
        let p = Pricing {
            input_usd_per_1m: 2.0,
            cached_input_usd_per_1m: 0.1,
            output_usd_per_1m: 10.0,
            per_image_usd: 0.04,
            ..Default::default()
        };
        let cost = p.estimate_microusd(UsageMetrics {
            input_tokens: 1_000,
            cached_tokens: 500,
            output_tokens: 100,
            images: 1,
            ..Default::default()
        });
        // 500 uncached @ $2/1M = $0.001 (1000 µUSD) + 500 cached @ $0.1/1M = $0.00005 (50 µUSD)
        // + 100 output @ $10/1M = $0.001 (1000 µUSD) + 1 image @ $0.04 (40000 µUSD) = 42050 µUSD
        assert_eq!(cost, 42_050);

        let traversal = SAMPLE.replace("/v1/tools/search", "/v1/../secret");
        assert!(Catalog::from_toml(&traversal).is_err());

        let bad_url = format!("{SAMPLE}\n").replace(
            "protocol = \"agnes_chat_completions\"",
            "protocol = \"agnes_chat_completions\"\nbase_url = \"http://insecure.example/v1\"",
        );
        assert!(Catalog::from_toml(&bad_url).is_err());

        let good_url = format!("{SAMPLE}\n").replace(
            "protocol = \"agnes_chat_completions\"",
            "protocol = \"agnes_chat_completions\"\nbase_url = \"https://api.agnes-ai.cn/v1\"",
        );
        assert!(Catalog::from_toml(&good_url).is_ok());
    }
}

pub mod conversation;
pub mod cursor;
pub mod memory;
pub mod skills;

//! Shared configuration and policy primitives. No networking or credential storage.
pub mod catalog_edit;
pub mod dream_schedule;
pub mod enrollment_qr;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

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

/// The protocol names an adapter implementation, not merely a vendor.
#[derive(Debug, Clone, Deserialize, Serialize)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<String>,
    pub protocol: String,
    pub capabilities: BTreeSet<Capability>,
    pub input: BTreeSet<Modality>,
    pub output: BTreeSet<Modality>,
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

impl Catalog {
    pub fn from_toml(input: &str) -> Result<Self, String> {
        let catalog: Self = toml::from_str(input).map_err(|e| e.to_string())?;
        catalog.validate()?;
        Ok(catalog)
    }

    pub fn validate(&self) -> Result<(), String> {
        for (id, model) in &self.models {
            if id.trim().is_empty()
                || [&model.name, &model.provider, &model.protocol]
                    .iter()
                    .any(|v| v.trim().is_empty())
            {
                return Err(format!("model {id:?} has an empty required field"));
            }
            match model.kind {
                ModelKind::Model if model.model_id.trim().is_empty() => {
                    return Err(format!("model {id:?} has no model ID"));
                }
                ModelKind::Tool
                    if model.endpoint.as_ref().is_none_or(|path| {
                        !path.starts_with('/')
                            || path.starts_with("//")
                            || path.contains(['?', '#', '\\'])
                    }) =>
                {
                    return Err(format!("tool {id:?} needs a relative endpoint path"));
                }
                _ => {}
            }
            if model.capabilities.is_empty() || model.input.is_empty() || model.output.is_empty() {
                return Err(format!(
                    "model {id:?} must declare capabilities, input and output"
                ));
            }
        }
        for (usage, route) in &self.routes {
            if usage.trim().is_empty() {
                return Err("empty usage name".into());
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionMode {
    Byok,
    Server,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
}

pub mod conversation;
pub mod cursor;
pub mod memory;
pub mod skills;

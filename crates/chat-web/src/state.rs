//! Reactive application state for Apichat Web (Leptos CSR).
use crate::i18n::{format_usd, t};
use crate::images::Images;
#[cfg(target_arch = "wasm32")]
use crate::passkey::Session;
#[cfg(target_arch = "wasm32")]
use crate::server_models::{Balance, Quote};
#[cfg(target_arch = "wasm32")]
use crate::storage_idb::{self, LocalConvMeta};
use crate::themes::Theme;
#[cfg(target_arch = "wasm32")]
use chat_core::Catalog;
use chat_core::{
    AnswerLanguage, ConnectionMode, Modality, Model, Storage,
    conversation::{Content, Conversation, Role},
    cursor::ConversationCursor,
    memory::MemoryStore,
    skills::SkillLibrary,
};
use futures_util::future::AbortHandle;
use leptos::{prelude::*, reactive::owner::LocalStorage};
use uuid::Uuid;
#[cfg(target_arch = "wasm32")]
use zeroize::Zeroizing;

pub(crate) const DEFAULT_CATALOG_TOML: &str = include_str!("../../../config/models.example.toml");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingsTab {
    General,
    Models,
    KeysBudget,
    Memory,
    Skills,
    AccountSecurity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolTab {
    Search,
    Ocr,
    ImageGen,
    AsrTts,
    Live,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActiveModal {
    None,
    Settings(SettingsTab),
    Tools(ToolTab),
    Share,
}

#[derive(Clone)]
pub(crate) struct StreamPreview {
    pub(crate) conversation: Uuid,
    pub(crate) leaf: Uuid,
    pub(crate) text: String,
    pub(crate) refusal: String,
}

#[derive(Clone)]
pub(crate) struct GeneratedImageItem {
    pub(crate) url: String,
    pub(crate) mime_type: String,
    pub(crate) bytes: Vec<u8>,
    pub(crate) name: String,
    pub(crate) cost_microusd: i64,
}

#[derive(Clone)]
pub(crate) struct SearchResultItem {
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) snippet: String,
}

#[derive(Clone)]
pub(crate) struct PivCredentialItem {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) subject_cn: String,
    pub(crate) active: bool,
}

#[cfg(target_arch = "wasm32")]
#[derive(Clone)]
pub(crate) struct AsrAudio {
    pub(crate) name: String,
    pub(crate) format: Option<chat_providers::openai_transcription::AudioFormat>,
    pub(crate) bytes: std::sync::Arc<Zeroizing<Vec<u8>>>,
}

#[derive(Clone)]
pub(crate) struct AsrResult {
    pub(crate) text: String,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) languages: Vec<String>,
}

#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy)]
pub(crate) struct AppState {
    // UI preferences
    pub(crate) chinese: RwSignal<bool>,
    pub(crate) theme: RwSignal<Theme>,
    pub(crate) font_size: RwSignal<u16>,
    pub(crate) answer_language: RwSignal<AnswerLanguage>,
    pub(crate) tts_language: RwSignal<AnswerLanguage>,
    pub(crate) sidebar_open: RwSignal<bool>,
    pub(crate) active_modal: RwSignal<ActiveModal>,
    pub(crate) status: RwSignal<String>,

    // Connection & auth
    pub(crate) mode: RwSignal<ConnectionMode>,
    pub(crate) signed_in: RwSignal<bool>,
    #[cfg(target_arch = "wasm32")]
    pub(crate) session: StoredValue<Option<Session>, LocalStorage>,
    #[cfg(target_arch = "wasm32")]
    pub(crate) server_quotes: RwSignal<Vec<Quote>>,
    #[cfg(target_arch = "wasm32")]
    pub(crate) server_budget: RwSignal<Option<(Balance, Balance)>>,
    pub(crate) server_usage: RwSignal<String>,
    pub(crate) streaming: RwSignal<bool>,

    // Single per-provider key vault (in-memory only; never written in plaintext to storage)
    pub(crate) openai_key: RwSignal<String>,
    pub(crate) deepseek_key: RwSignal<String>,
    pub(crate) gemini_key: RwSignal<String>,
    pub(crate) agnes_key: RwSignal<String>,
    pub(crate) custom_key: RwSignal<String>,

    // Hot-pluggable catalog & routing
    #[cfg(target_arch = "wasm32")]
    pub(crate) catalog: StoredValue<Catalog, LocalStorage>,
    pub(crate) catalog_source: RwSignal<String>,
    pub(crate) catalog_revision: RwSignal<u64>,
    pub(crate) selected_model: RwSignal<String>,
    pub(crate) catalog_capability_filter: RwSignal<String>,

    // Workspace & conversation tree
    #[cfg(target_arch = "wasm32")]
    pub(crate) conversations: RwSignal<Vec<LocalConvMeta>>,
    pub(crate) search_query: RwSignal<String>,
    pub(crate) conversation: RwSignal<Conversation>,
    pub(crate) cursor: RwSignal<ConversationCursor>,
    pub(crate) storage: RwSignal<Storage>,
    pub(crate) images: RwSignal<Images>,
    pub(crate) draft: RwSignal<String>,
    pub(crate) editing: RwSignal<Option<Uuid>>,
    pub(crate) pending: RwSignal<bool>,
    pub(crate) image_job: RwSignal<Option<Uuid>>,
    pub(crate) stream_preview: RwSignal<Option<StreamPreview>>,
    pub(crate) stream_abort: StoredValue<Option<AbortHandle>, LocalStorage>,
    #[cfg(target_arch = "wasm32")]
    pub(crate) server_stream_abort: StoredValue<Option<web_sys::AbortController>, LocalStorage>,
    pub(crate) open_media_ids: RwSignal<std::collections::BTreeSet<String>>,

    // BYOK Spend Ledger ($ USD, unlimited by default)
    pub(crate) spent_microusd: RwSignal<i64>,
    pub(crate) limit_microusd: RwSignal<Option<i64>>,
    pub(crate) limit_input_usd: RwSignal<String>,

    // Two-tier L1/L2 Memory & Dreaming
    pub(crate) memory: RwSignal<MemoryStore>,
    pub(crate) conv_mem_read: RwSignal<bool>,
    pub(crate) conv_mem_write: RwSignal<bool>,
    pub(crate) prompt_mem_read: RwSignal<bool>,
    pub(crate) prompt_mem_write: RwSignal<bool>,
    pub(crate) fact_edit_id: RwSignal<Option<Uuid>>,
    pub(crate) fact_category: RwSignal<String>,
    pub(crate) fact_text: RwSignal<String>,
    pub(crate) fact_tags: RwSignal<String>,
    pub(crate) dream_interval_secs: RwSignal<i64>,
    pub(crate) dream_busy: RwSignal<bool>,
    pub(crate) dream_status: RwSignal<String>,
    pub(crate) mem_passphrase: RwSignal<String>,
    pub(crate) mem_passphrase_confirm: RwSignal<String>,
    pub(crate) mem_import_pending: RwSignal<Option<MemoryStore>>,

    // Skills (custom prompt injectors)
    pub(crate) skills: RwSignal<SkillLibrary>,
    pub(crate) active_skills: RwSignal<Vec<String>>,
    pub(crate) skill_selected: RwSignal<String>,
    pub(crate) skill_name: RwSignal<String>,
    pub(crate) skill_prompt: RwSignal<String>,
    pub(crate) skill_collab_goal: RwSignal<String>,

    // Export / Import passphrase & preview
    pub(crate) archive_passphrase: RwSignal<String>,
    pub(crate) archive_confirm: RwSignal<String>,
    pub(crate) archive_busy: RwSignal<bool>,

    // Tools: Search & Fetch
    pub(crate) search_input: RwSignal<String>,
    pub(crate) search_fetch_url: RwSignal<String>,
    pub(crate) search_results: RwSignal<Vec<SearchResultItem>>,
    pub(crate) fetched_page: RwSignal<Option<(String, String)>>,
    pub(crate) search_busy: RwSignal<bool>,

    // Tools: OCR
    #[cfg(target_arch = "wasm32")]
    pub(crate) ocr_file: StoredValue<Option<web_sys::File>, LocalStorage>,
    pub(crate) ocr_file_name: RwSignal<String>,
    pub(crate) ocr_purpose: RwSignal<String>,
    pub(crate) ocr_pages: RwSignal<Vec<(u32, String)>>,
    pub(crate) ocr_busy: RwSignal<bool>,

    // Tools: Image Generation & Edit
    pub(crate) img_prompt: RwSignal<String>,
    pub(crate) img_size: RwSignal<String>,
    pub(crate) img_edit_draft: RwSignal<bool>,
    pub(crate) img_results: RwSignal<Vec<GeneratedImageItem>>,
    pub(crate) img_busy: RwSignal<bool>,

    // Tools: ASR & TTS (Read Aloud)
    #[cfg(target_arch = "wasm32")]
    pub(crate) asr_audio: StoredValue<Option<AsrAudio>, LocalStorage>,
    pub(crate) asr_file_name: RwSignal<String>,
    pub(crate) asr_result: RwSignal<Option<AsrResult>>,
    pub(crate) asr_busy: RwSignal<bool>,
    pub(crate) tts_voice: RwSignal<String>,
    pub(crate) tts_url: RwSignal<String>,
    pub(crate) tts_playing_id: RwSignal<Option<Uuid>>,
    pub(crate) tts_abort: StoredValue<Option<AbortHandle>, LocalStorage>,

    // Tools: Live Voice & Live Translation
    pub(crate) realtime_request: RwSignal<Option<Uuid>>,
    pub(crate) realtime_muted: RwSignal<bool>,
    pub(crate) realtime_transcript: RwSignal<String>,
    pub(crate) realtime_voice: RwSignal<String>,
    pub(crate) live_target_lang: RwSignal<String>,
    pub(crate) live_is_translation: RwSignal<bool>,
    pub(crate) live_abort: StoredValue<Option<AbortHandle>, LocalStorage>,

    // Server PIV credentials & optimistic concurrency revisions
    pub(crate) piv_items: RwSignal<Vec<PivCredentialItem>>,
    pub(crate) piv_label: RwSignal<String>,
    pub(crate) piv_cert_pem: RwSignal<String>,
    pub(crate) piv_totp: RwSignal<String>,
    pub(crate) piv_busy: RwSignal<bool>,
    pub(crate) memory_revision: RwSignal<Option<i64>>,
    pub(crate) skills_revision: RwSignal<Option<i64>>,
}

#[cfg(target_arch = "wasm32")]
impl AppState {
    pub(crate) fn new() -> Self {
        let initial_catalog_toml = storage_idb::storage_get("chat.catalog.toml.v1")
            .and_then(|s| {
                Catalog::from_toml(&s).ok()?;
                Some(s)
            })
            .unwrap_or_else(|| DEFAULT_CATALOG_TOML.to_owned());
        let catalog = Catalog::from_toml(&initial_catalog_toml)
            .or_else(|_| Catalog::from_toml(DEFAULT_CATALOG_TOML))
            .expect("bundled default catalog must be valid");
        let default_model = catalog
            .routes
            .get("conversation")
            .map(|r| r.model.clone())
            .or_else(|| catalog.models.keys().next().cloned())
            .unwrap_or_default();

        let initial_chinese = storage_idb::storage_get("chat.ui.lang.v1")
            .map(|v| v != "en")
            .unwrap_or(true);
        let initial_theme = storage_idb::storage_get("chat.ui.theme.v1")
            .and_then(|s| Theme::from_slug(&s))
            .unwrap_or(Theme::Dark);
        let initial_font = storage_idb::storage_get("chat.ui.font_size.v1")
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(15)
            .clamp(12, 24);
        let initial_answer_lang = storage_idb::storage_get("chat.answer_lang.v1")
            .and_then(|s| AnswerLanguage::from_key(&s))
            .unwrap_or(AnswerLanguage::Auto);
        let initial_tts_lang = storage_idb::storage_get("chat.tts_lang.v1")
            .and_then(|s| AnswerLanguage::from_key(&s))
            .unwrap_or(AnswerLanguage::Auto);
        let initial_mode = match storage_idb::storage_get("chat.connection_mode.v1").as_deref() {
            Some("server") => ConnectionMode::Server,
            _ => ConnectionMode::Byok,
        };
        let initial_storage = match storage_idb::storage_get("chat.storage_mode.v1").as_deref() {
            Some("local") => Storage::Local,
            Some("temporary") => Storage::Temporary,
            _ => Storage::Synced,
        };

        let initial_skills = storage_idb::storage_get("chat.skills.toml.v1")
            .and_then(|s| SkillLibrary::from_toml(&s).ok())
            .unwrap_or_default();

        crate::themes::apply_theme(initial_theme);
        crate::themes::apply_font_size(initial_font);

        let initial_title = t(initial_chinese, "新对话", "New Chat");
        let conv = Conversation::new(initial_title);
        let cursor = ConversationCursor::new(&conv);

        Self {
            chinese: RwSignal::new(initial_chinese),
            theme: RwSignal::new(initial_theme),
            font_size: RwSignal::new(initial_font),
            answer_language: RwSignal::new(initial_answer_lang),
            tts_language: RwSignal::new(initial_tts_lang),
            sidebar_open: RwSignal::new(false),
            active_modal: RwSignal::new(ActiveModal::None),
            status: RwSignal::new(String::new()),

            mode: RwSignal::new(initial_mode),
            signed_in: RwSignal::new(false),
            session: StoredValue::new_local(None),
            server_quotes: RwSignal::new(Vec::new()),
            server_budget: RwSignal::new(None),
            server_usage: RwSignal::new("conversation".to_owned()),
            streaming: RwSignal::new(true),

            openai_key: RwSignal::new(String::new()),
            deepseek_key: RwSignal::new(String::new()),
            gemini_key: RwSignal::new(String::new()),
            agnes_key: RwSignal::new(String::new()),
            custom_key: RwSignal::new(String::new()),

            catalog: StoredValue::new_local(catalog),
            catalog_source: RwSignal::new(initial_catalog_toml),
            catalog_revision: RwSignal::new(0),
            selected_model: RwSignal::new(default_model),
            catalog_capability_filter: RwSignal::new("all".to_owned()),

            conversations: RwSignal::new(Vec::new()),
            search_query: RwSignal::new(String::new()),
            conversation: RwSignal::new(conv),
            cursor: RwSignal::new(cursor),
            storage: RwSignal::new(initial_storage),
            images: RwSignal::new(Images::default()),
            draft: RwSignal::new(String::new()),
            editing: RwSignal::new(None),
            pending: RwSignal::new(false),
            image_job: RwSignal::new(None),
            stream_preview: RwSignal::new(None),
            stream_abort: StoredValue::new_local(None),
            server_stream_abort: StoredValue::new_local(None),
            open_media_ids: RwSignal::new(Default::default()),

            spent_microusd: RwSignal::new(0),
            limit_microusd: RwSignal::new(None),
            limit_input_usd: RwSignal::new(String::new()),

            memory: RwSignal::new(MemoryStore::new(Uuid::new_v4())),
            conv_mem_read: RwSignal::new(false),
            conv_mem_write: RwSignal::new(false),
            prompt_mem_read: RwSignal::new(false),
            prompt_mem_write: RwSignal::new(false),
            fact_edit_id: RwSignal::new(None),
            fact_category: RwSignal::new("preference".to_owned()),
            fact_text: RwSignal::new(String::new()),
            fact_tags: RwSignal::new(String::new()),
            dream_interval_secs: RwSignal::new(3600),
            dream_busy: RwSignal::new(false),
            dream_status: RwSignal::new(String::new()),
            mem_passphrase: RwSignal::new(String::new()),
            mem_passphrase_confirm: RwSignal::new(String::new()),
            mem_import_pending: RwSignal::new(None),

            skills: RwSignal::new(initial_skills),
            active_skills: RwSignal::new(Vec::new()),
            skill_selected: RwSignal::new(String::new()),
            skill_name: RwSignal::new(String::new()),
            skill_prompt: RwSignal::new(String::new()),
            skill_collab_goal: RwSignal::new(String::new()),

            archive_passphrase: RwSignal::new(String::new()),
            archive_confirm: RwSignal::new(String::new()),
            archive_busy: RwSignal::new(false),

            search_input: RwSignal::new(String::new()),
            search_fetch_url: RwSignal::new(String::new()),
            search_results: RwSignal::new(Vec::new()),
            fetched_page: RwSignal::new(None),
            search_busy: RwSignal::new(false),

            ocr_file: StoredValue::new_local(None),
            ocr_file_name: RwSignal::new(String::new()),
            ocr_purpose: RwSignal::new("rich_layout_recognition".to_owned()),
            ocr_pages: RwSignal::new(Vec::new()),
            ocr_busy: RwSignal::new(false),

            img_prompt: RwSignal::new(String::new()),
            img_size: RwSignal::new("1024x1024".to_owned()),
            img_edit_draft: RwSignal::new(false),
            img_results: RwSignal::new(Vec::new()),
            img_busy: RwSignal::new(false),

            asr_audio: StoredValue::new_local(None),
            asr_file_name: RwSignal::new(String::new()),
            asr_result: RwSignal::new(None),
            asr_busy: RwSignal::new(false),
            tts_voice: RwSignal::new("stella".to_owned()),
            tts_url: RwSignal::new(String::new()),
            tts_playing_id: RwSignal::new(None),
            tts_abort: StoredValue::new_local(None),

            realtime_request: RwSignal::new(None),
            realtime_muted: RwSignal::new(false),
            realtime_transcript: RwSignal::new(String::new()),
            realtime_voice: RwSignal::new("marin".to_owned()),
            live_target_lang: RwSignal::new("zh-CN".to_owned()),
            live_is_translation: RwSignal::new(false),
            live_abort: StoredValue::new_local(None),

            piv_items: RwSignal::new(Vec::new()),
            piv_label: RwSignal::new("Web browser PIV".to_owned()),
            piv_cert_pem: RwSignal::new(String::new()),
            piv_totp: RwSignal::new(String::new()),
            piv_busy: RwSignal::new(false),
            memory_revision: RwSignal::new(None),
            skills_revision: RwSignal::new(None),
        }
    }

    /// Look up the single API key configured for a provider.
    pub(crate) fn key_for_provider(self, provider: &str) -> String {
        let normalized = provider.trim().to_ascii_lowercase();
        let val = if normalized.contains("openai") {
            self.openai_key.get_untracked()
        } else if normalized.contains("deepseek") {
            self.deepseek_key.get_untracked()
        } else if normalized.contains("gemini") || normalized.contains("google") {
            self.gemini_key.get_untracked()
        } else if normalized.contains("agnes") {
            self.agnes_key.get_untracked()
        } else {
            self.custom_key.get_untracked()
        };
        val.trim().to_owned()
    }

    pub(crate) fn has_key_for_model(self, model: &Model) -> bool {
        !self.key_for_provider(&model.provider).is_empty()
    }

    /// Resolve a catalog model by usage route key (`conversation`, `search`, etc.).
    pub(crate) fn model_for_usage(self, usage_key: &str) -> Option<(String, Model)> {
        self.catalog.with_value(|cat| {
            let route = cat.routes.get(usage_key)?;
            let model = cat.models.get(&route.model)?;
            Some((route.model.clone(), model.clone()))
        })
    }

    /// Resolve active conversation model (composer selection first, fallback to `conversation` route).
    pub(crate) fn active_chat_model(self) -> Option<(String, Model)> {
        let picked = self.selected_model.get_untracked();
        self.catalog.with_value(|cat| {
            if let Some(model) = cat.models.get(&picked) {
                return Some((picked, model.clone()));
            }
            let route = cat.routes.get("conversation")?;
            let model = cat.models.get(&route.model)?;
            Some((route.model.clone(), model.clone()))
        })
    }

    pub(crate) fn model_accepts_images(self) -> bool {
        self.active_chat_model()
            .is_some_and(|(_, m)| m.input.contains(&Modality::Image))
    }

    pub(crate) fn composed_instructions(self) -> Result<Option<String>, String> {
        let lang = self.answer_language.get_untracked();
        let selected = self.active_skills.get_untracked();
        if !selected.is_empty() {
            return self
                .skills
                .with_untracked(|lib| lib.instructions_many(lang, &selected));
        }
        let fallback = self.skill_selected.get_untracked();
        if !fallback.is_empty() {
            return self
                .skills
                .with_untracked(|lib| lib.instructions(lang, Some(&fallback)));
        }
        chat_core::skills::compose_instructions(lang, None)
    }

    pub(crate) fn active_skill_snapshot(self) -> Option<chat_core::conversation::SkillSnapshot> {
        let selected = self.active_skills.get_untracked();
        if selected.is_empty() {
            let one = self.skill_selected.get_untracked();
            if one.is_empty() {
                return None;
            }
            return self.skills.with_untracked(|lib| {
                lib.skills
                    .get(&one)
                    .map(|prompt| chat_core::conversation::SkillSnapshot {
                        name: one,
                        prompt: prompt.clone(),
                    })
            });
        }
        self.skills.with_untracked(|lib| {
            let prompts: Vec<String> = selected
                .iter()
                .filter_map(|name| lib.skills.get(name).cloned())
                .collect();
            if prompts.is_empty() {
                return None;
            }
            let name = selected.join(", ");
            Some(chat_core::conversation::SkillSnapshot {
                name: name.chars().take(128).collect(),
                prompt: prompts.join("\n\n---\n\n"),
            })
        })
    }

    pub(crate) fn budget_pill_text(self) -> String {
        let zh = self.chinese.get();
        if self.mode.get() == ConnectionMode::Server {
            if let Some((_, user)) = self.server_budget.get() {
                return format!("{} / {}", format_usd(user.spent), format_usd(user.limit));
            }
            return t(zh, "服务器", "Server").to_owned();
        }
        let spent = self.spent_microusd.get();
        match self.limit_microusd.get() {
            Some(lim) => format!("{} / {}", format_usd(spent), format_usd(lim)),
            None => format_usd(spent),
        }
    }

    /// Derive a concise title from the first user prompt if title is still default.
    pub(crate) fn derive_title_if_default(conv: &mut Conversation) {
        let is_default = matches!(conv.title.as_str(), "新对话" | "New Chat" | "临时对话" | "Temporary Chat");
        if !is_default {
            return;
        }
        let first = conv.children(None).into_iter().next().and_then(|m| {
            m.content.iter().find_map(|c| match c {
                Content::Text { text } if !text.trim().is_empty() => Some(text.trim().to_owned()),
                _ => None,
            })
        });
        if let Some(first_text) = first.as_deref() {
            let truncated: String = first_text
                .lines()
                .next()
                .unwrap_or(first_text)
                .chars()
                .take(40)
                .collect();
            if !truncated.is_empty() {
                conv.title = truncated;
            }
        }
    }
}

//! Concise bilingual (Chinese / English) localization helpers.
use chat_core::{AnswerLanguage, Capability, ConnectionMode, Storage};

#[inline]
pub(crate) fn t(chinese: bool, zh: &'static str, en: &'static str) -> &'static str {
    if chinese { zh } else { en }
}

pub(crate) fn capability_label(cap: Capability, chinese: bool) -> &'static str {
    match (cap, chinese) {
        (Capability::Chat, true) => "文本与多模态对话",
        (Capability::Chat, false) => "Chat & Reasoning",
        (Capability::ImageGeneration, true) => "图像生成与编辑",
        (Capability::ImageGeneration, false) => "Image Generation",
        (Capability::Ocr, true) => "文档识别 (OCR)",
        (Capability::Ocr, false) => "OCR",
        (Capability::Search, true) => "联网搜索",
        (Capability::Search, false) => "Web Search",
        (Capability::Tts, true) => "语音合成 (TTS)",
        (Capability::Tts, false) => "Text-to-Speech",
        (Capability::Asr, true) => "语音转写 (ASR)",
        (Capability::Asr, false) => "Speech-to-Text",
        (Capability::Live, true) => "实时语音对话",
        (Capability::Live, false) => "Live Voice",
        (Capability::Translation, true) => "实时同传翻译",
        (Capability::Translation, false) => "Live Translation",
    }
}

pub(crate) fn usage_role_label(role: &'static str, chinese: bool) -> &'static str {
    match (role, chinese) {
        ("conversation", true) => "主对话回复",
        ("conversation", false) => "Main conversation",
        ("memory_summary", true) => "L1 记忆总结 (Dreaming)",
        ("memory_summary", false) => "L1 memory dreaming summary",
        ("search", true) => "网页搜索与抓取",
        ("search", false) => "Search & fetch",
        ("ocr", true) => "文档 OCR 解析",
        ("ocr", false) => "Document OCR",
        ("read_aloud", true) => "回答朗读 (TTS)",
        ("read_aloud", false) => "Read aloud (TTS)",
        ("transcription", true) => "音频转写 (ASR)",
        ("transcription", false) => "Audio transcription (ASR)",
        ("live_conversation", true) => "实时语音对话",
        ("live_conversation", false) => "Live voice conversation",
        ("image_generation", true) => "图像生成与编辑",
        ("image_generation", false) => "Image generation & edit",
        ("live_translation", true) => "实时语音同传",
        ("live_translation", false) => "Live voice translation",
        _ => role,
    }
}

pub(crate) fn storage_label(storage: Storage, chinese: bool) -> &'static str {
    match (storage, chinese) {
        (Storage::Synced, true) => "云端同步",
        (Storage::Synced, false) => "Synced",
        (Storage::Local, true) => "仅本机",
        (Storage::Local, false) => "Local",
        (Storage::Temporary, true) => "临时无痕",
        (Storage::Temporary, false) => "Temporary",
    }
}

pub(crate) fn mode_label(mode: ConnectionMode, chinese: bool) -> &'static str {
    match (mode, chinese) {
        (ConnectionMode::Byok, true) => "BYOK 直连模式",
        (ConnectionMode::Byok, false) => "BYOK Direct",
        (ConnectionMode::Server, true) => "服务器模式 (chat.apich.org)",
        (ConnectionMode::Server, false) => "Server Mode (chat.apich.org)",
    }
}

pub(crate) fn answer_language_label(lang: AnswerLanguage, chinese: bool) -> &'static str {
    match (lang, chinese) {
        (AnswerLanguage::Auto, true) => "自动跟随输入",
        (AnswerLanguage::Auto, false) => "Auto (match prompt)",
        (AnswerLanguage::Chinese, true) => "简体中文",
        (AnswerLanguage::Chinese, false) => "Chinese",
        (AnswerLanguage::English, true) => "English",
        (AnswerLanguage::English, false) => "English",
    }
}

pub(crate) fn speech_language_label(lang: AnswerLanguage, chinese: bool) -> &'static str {
    match (lang, chinese) {
        (AnswerLanguage::Auto, true) => "自动识别 / 跟随回复",
        (AnswerLanguage::Auto, false) => "Auto-detect",
        (AnswerLanguage::Chinese, true) => "中文朗读",
        (AnswerLanguage::Chinese, false) => "Chinese",
        (AnswerLanguage::English, true) => "英语朗读",
        (AnswerLanguage::English, false) => "English",
    }
}

pub(crate) fn format_usd(microusd: i64) -> String {
    let neg = microusd < 0;
    let abs = microusd.unsigned_abs();
    let dollars = abs / 1_000_000;
    let rem = abs % 1_000_000;
    let sign = if neg { "-" } else { "" };
    if abs >= 10_000 {
        // Show 2 decimals when >= $0.01 (unless fractional cents exist, keep clean precision)
        let cents = (abs + 5_000) / 10_000;
        let d = cents / 100;
        let c = cents % 100;
        format!("{sign}${d}.{c:02}")
    } else if abs == 0 {
        "$0.00".into()
    } else {
        format!("{sign}${dollars}.{rem:06}")
            .trim_end_matches('0')
            .to_owned()
    }
}

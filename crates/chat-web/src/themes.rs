//! Appearance themes and font scaling applied to the document root.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum Theme {
    System,
    Light,
    #[default]
    Dark,
    Macaron,
    Morandi,
    Monet,
    Earth,
    Candy,
    Retro,
}

impl Theme {
    pub(crate) const ALL: [Self; 9] = [
        Self::System,
        Self::Light,
        Self::Dark,
        Self::Macaron,
        Self::Morandi,
        Self::Monet,
        Self::Earth,
        Self::Candy,
        Self::Retro,
    ];

    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
            Self::Macaron => "macaron",
            Self::Morandi => "morandi",
            Self::Monet => "monet",
            Self::Earth => "earth",
            Self::Candy => "candy",
            Self::Retro => "retro",
        }
    }

    pub(crate) fn from_slug(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.slug() == value.trim())
    }

    pub(crate) fn label(self, chinese: bool) -> &'static str {
        match (self, chinese) {
            (Self::System, true) => "跟随系统",
            (Self::System, false) => "System",
            (Self::Light, true) => "极简亮色",
            (Self::Light, false) => "Minimal Light",
            (Self::Dark, true) => "极简暗色",
            (Self::Dark, false) => "Minimal Dark",
            (Self::Macaron, true) => "马卡龙",
            (Self::Macaron, false) => "Macaron",
            (Self::Morandi, true) => "莫兰迪",
            (Self::Morandi, false) => "Morandi",
            (Self::Monet, true) => "莫奈",
            (Self::Monet, false) => "Monet",
            (Self::Earth, true) => "大地",
            (Self::Earth, false) => "Earth",
            (Self::Candy, true) => "糖果",
            (Self::Candy, false) => "Candy",
            (Self::Retro, true) => "复古",
            (Self::Retro, false) => "Retro",
        }
    }

    /// Preview swatch hex tuple: `(bg, surface, accent)`.
    pub(crate) fn swatches(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::System => ("#161922", "#eceff4", "#5b8af0"),
            Self::Light => ("#f8f9fb", "#ffffff", "#3b6df0"),
            Self::Dark => ("#0e1015", "#171a23", "#6495f5"),
            Self::Macaron => ("#fcf4f7", "#ffffff", "#d95f97"),
            Self::Morandi => ("#f1efe9", "#faf8f4", "#5f7f70"),
            Self::Monet => ("#edf4f1", "#f8fbfa", "#2e7582"),
            Self::Earth => ("#f5f0e6", "#fcf9f2", "#9c5933"),
            Self::Candy => ("#fcf2fa", "#ffffff", "#9d4edd"),
            Self::Retro => ("#f4ebd6", "#fbf5e8", "#9a4b2b"),
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn apply_theme(theme: Theme) {
    if let Some(root) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.document_element())
    {
        let _ = root.set_attribute("data-theme", theme.slug());
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn apply_font_size(px: u16) {
    let clamped = px.clamp(12, 24);
    if let Some(root) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.document_element())
    {
        use wasm_bindgen::JsCast;
        if let Ok(el) = root.dyn_into::<web_sys::HtmlElement>() {
            let _ = el
                .style()
                .set_property("--font-size", &format!("{clamped}px"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_all_nine_themes() {
        assert_eq!(Theme::ALL.len(), 9);
        for theme in Theme::ALL {
            assert_eq!(Theme::from_slug(theme.slug()), Some(theme));
        }
    }
}

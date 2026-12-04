//! Non-secret interface preferences. No conversations or credentials are stored here.
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeChoice {
    System,
    Light,
    Dark,
    Macaron,
    Morandi,
    Monet,
    Earth,
    Candy,
    Retro,
}
impl ThemeChoice {
    pub const ALL: [Self; 9] = [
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
    pub fn iced_theme(self, system: iced::theme::Mode) -> iced::Theme {
        use iced::{Color, Theme, theme::Palette};
        let (name, background, text, primary, success, danger) = match self {
            Self::System => {
                return if system == iced::theme::Mode::Light {
                    Theme::Light
                } else {
                    Theme::Dark
                };
            }
            Self::Light => return Theme::Light,
            Self::Dark => return Theme::Dark,
            Self::Macaron => (
                "Macaron",
                Color::from_rgb8(251, 244, 247),
                Color::from_rgb8(50, 36, 49),
                Color::from_rgb8(156, 77, 142),
                Color::from_rgb8(64, 145, 112),
                Color::from_rgb8(196, 76, 104),
            ),
            Self::Morandi => (
                "Morandi",
                Color::from_rgb8(241, 240, 235),
                Color::from_rgb8(42, 49, 45),
                Color::from_rgb8(82, 110, 97),
                Color::from_rgb8(72, 128, 96),
                Color::from_rgb8(178, 86, 78),
            ),
            Self::Monet => (
                "Monet",
                Color::from_rgb8(237, 244, 241),
                Color::from_rgb8(31, 48, 51),
                Color::from_rgb8(47, 108, 120),
                Color::from_rgb8(52, 136, 118),
                Color::from_rgb8(186, 82, 92),
            ),
            Self::Earth => (
                "Earth",
                Color::from_rgb8(246, 241, 232),
                Color::from_rgb8(51, 38, 29),
                Color::from_rgb8(139, 84, 52),
                Color::from_rgb8(79, 126, 74),
                Color::from_rgb8(184, 68, 52),
            ),
            Self::Candy => (
                "Candy",
                Color::from_rgb8(252, 243, 250),
                Color::from_rgb8(47, 32, 58),
                Color::from_rgb8(139, 78, 176),
                Color::from_rgb8(56, 146, 132),
                Color::from_rgb8(204, 68, 118),
            ),
            Self::Retro => (
                "Retro",
                Color::from_rgb8(245, 237, 219),
                Color::from_rgb8(51, 40, 24),
                Color::from_rgb8(130, 79, 42),
                Color::from_rgb8(76, 122, 72),
                Color::from_rgb8(176, 62, 48),
            ),
        };
        let base = if matches!(self, Self::Dark) {
            Palette::DARK
        } else {
            Palette::LIGHT
        };
        Theme::custom(
            name,
            Palette {
                background,
                text,
                primary,
                success,
                danger,
                ..base
            },
        )
    }
}
impl std::fmt::Display for ThemeChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::System => "跟随系统 / System",
            Self::Light => "亮色 / Light",
            Self::Dark => "暗色 / Dark",
            Self::Macaron => "马卡龙 / Macaron",
            Self::Morandi => "莫兰迪 / Morandi",
            Self::Monet => "莫奈 / Monet",
            Self::Earth => "大地 / Earth",
            Self::Candy => "糖果 / Candy",
            Self::Retro => "复古 / Retro",
        })
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Preferences {
    pub font_size: u16,
    pub chinese: bool,
    #[serde(default)]
    pub answer_language: chat_core::AnswerLanguage,
    #[serde(default)]
    pub tts_language: chat_core::AnswerLanguage,
    pub dark: bool,
    #[serde(default)]
    pub theme: Option<ThemeChoice>,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            font_size: 16,
            chinese: true,
            answer_language: chat_core::AnswerLanguage::Auto,
            tts_language: chat_core::AnswerLanguage::Auto,
            dark: true,
            theme: Some(ThemeChoice::System),
        }
    }
}
impl Preferences {
    pub fn selected_theme(&self) -> ThemeChoice {
        self.theme.unwrap_or(if self.dark {
            ThemeChoice::Dark
        } else {
            ThemeChoice::Light
        })
    }
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .filter(|s| s.len() <= 4096)
            .and_then(|s| toml::from_str::<Self>(&s).ok())
            .filter(|prefs| (12..=24).contains(&prefs.font_size))
            .unwrap_or_default()
    }
    pub fn save(self, path: &Path) -> Result<(), String> {
        if !(12..=24).contains(&self.font_size) {
            return Err("invalid font size".into());
        }
        let parent = path.parent().ok_or("invalid preferences path")?;
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
        let contents = toml::to_string(&self).map_err(|e| e.to_string())?;
        file.write_all(contents.as_bytes())
            .and_then(|_| file.as_file().sync_all())
            .map_err(|e| e.to_string())?;
        file.persist(path).map_err(|e| e.error.to_string())?;
        Ok(())
    }
}
pub fn default_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(target_os = "android")]
    let base = iced_winit::android_internal_data_path();
    #[cfg(not(any(target_os = "windows", target_os = "android")))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| Path::new(p).is_absolute())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")));
    base.map(|path| path.join("chat-rust").join("ui.toml"))
}

pub fn data_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(target_os = "android")]
    let base = iced_winit::android_internal_data_path();
    #[cfg(not(any(target_os = "windows", target_os = "android")))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|p| Path::new(p).is_absolute())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")));
    base.map(|path| path.join("chat-rust").join("snapshots"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn system_mode_and_named_palettes_are_distinct() {
        assert_eq!(
            ThemeChoice::System.iced_theme(iced::theme::Mode::Light),
            iced::Theme::Light
        );
        assert_eq!(
            ThemeChoice::System.iced_theme(iced::theme::Mode::Dark),
            iced::Theme::Dark
        );
        assert_ne!(
            ThemeChoice::Monet
                .iced_theme(iced::theme::Mode::Dark)
                .palette(),
            ThemeChoice::Earth
                .iced_theme(iced::theme::Mode::Dark)
                .palette()
        );
    }
    #[test]
    fn roundtrip_and_invalid_values_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui.toml");
        Preferences {
            font_size: 22,
            chinese: false,
            answer_language: chat_core::AnswerLanguage::English,
            tts_language: chat_core::AnswerLanguage::Chinese,
            dark: false,
            theme: Some(ThemeChoice::Monet),
        }
        .save(&path)
        .unwrap();
        let restored = Preferences::load(&path);
        assert_eq!(restored.font_size, 22);
        assert!(!restored.chinese);
        assert_eq!(restored.answer_language, chat_core::AnswerLanguage::English);
        assert!(!restored.dark);
        assert_eq!(restored.selected_theme(), ThemeChoice::Monet);
        std::fs::write(&path, "font_size = 18\ndark = false").unwrap();
        assert!(Preferences::load(&path).chinese);
        assert_eq!(
            Preferences::load(&path).selected_theme(),
            ThemeChoice::Light
        );
        std::fs::write(&path, "font_size = 900\ndark = false").unwrap();
        assert_eq!(Preferences::load(&path).font_size, 16);
    }
}

//! User-authored prompt snippets, not autonomous agents or executable code.
use crate::AnswerLanguage;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_SKILLS: usize = 100;
pub const MAX_PROMPT_BYTES: usize = 16 * 1024;
pub const MAX_LIBRARY_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillLibrary {
    pub skills: BTreeMap<String, String>,
}
impl SkillLibrary {
    pub fn from_toml(input: &str) -> Result<Self, String> {
        if input.len() > MAX_LIBRARY_BYTES {
            return Err("skill library too large".into());
        }
        let library: Self =
            toml::from_str(input).map_err(|e| format!("invalid skill library: {e}"))?;
        library.validate()?;
        Ok(library)
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.skills.len() > MAX_SKILLS {
            return Err("too many skills".into());
        }
        for (name, prompt) in &self.skills {
            validate_skill(name, prompt)?;
        }
        Ok(())
    }
    pub fn upsert(&mut self, name: String, prompt: String) -> Result<(), String> {
        let mut candidate = self.clone();
        candidate.skills.insert(name, prompt);
        candidate.validate()?;
        if candidate.to_toml()?.len() > MAX_LIBRARY_BYTES {
            return Err("skill library too large".into());
        }
        *self = candidate;
        Ok(())
    }
    pub fn remove(&mut self, name: &str) -> bool {
        self.skills.remove(name).is_some()
    }
    pub fn to_toml(&self) -> Result<String, String> {
        self.validate()?;
        toml::to_string_pretty(self).map_err(|e| e.to_string())
    }
    /// Compose an explicitly selected user-authored skill with language preference.
    /// Missing names fail closed; skills are never silently skipped.
    pub fn instructions(
        &self,
        language: AnswerLanguage,
        selected: Option<&str>,
    ) -> Result<Option<String>, String> {
        let prompt = selected
            .map(|name| {
                self.skills
                    .get(name)
                    .map(String::as_str)
                    .ok_or("selected skill not found")
            })
            .transpose()?;
        compose_instructions(language, prompt)
    }
    /// Compose multiple explicitly selected user-authored skills in order.
    pub fn instructions_many(
        &self,
        language: AnswerLanguage,
        selected: &[String],
    ) -> Result<Option<String>, String> {
        let mut prompts = Vec::with_capacity(selected.len());
        for name in selected {
            let prompt = self
                .skills
                .get(name.as_str())
                .map(String::as_str)
                .ok_or("selected skill not found")?;
            prompts.push(prompt);
        }
        if prompts.is_empty() {
            return compose_instructions(language, None);
        }
        let combined = prompts.join("\n\n---\n\n");
        let mut parts = Vec::new();
        if let Some(instruction) = language.instructions() {
            parts.push(instruction.to_owned());
        }
        parts.push(format!("User-selected skill instructions:\n{combined}"));
        Ok(Some(parts.join("\n\n")))
    }
}

pub fn validate_skill(name: &str, prompt: &str) -> Result<(), String> {
    if name.trim().is_empty()
        || name.len() > 128
        || name.chars().any(char::is_control)
        || prompt.trim().is_empty()
        || prompt.len() > MAX_PROMPT_BYTES
    {
        return Err("invalid skill name or prompt".into());
    }
    Ok(())
}

/// Validate the prompt again at trust boundaries, including server requests.
pub fn compose_instructions(
    language: AnswerLanguage,
    skill: Option<&str>,
) -> Result<Option<String>, String> {
    let mut parts = Vec::new();
    if let Some(instruction) = language.instructions() {
        parts.push(instruction.to_owned());
    }
    if let Some(prompt) = skill {
        if prompt.trim().is_empty() || prompt.len() > MAX_PROMPT_BYTES {
            return Err("invalid skill prompt".into());
        }
        parts.push(format!("User-selected skill instructions:\n{prompt}"));
    }
    Ok((!parts.is_empty()).then(|| parts.join("\n\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn skill_validation_is_atomic_and_instruction_selection_is_explicit() {
        let mut skills = SkillLibrary::default();
        skills.upsert("Review".into(), "Be concise".into()).unwrap();
        assert!(
            skills
                .upsert("Review".into(), "x".repeat(MAX_PROMPT_BYTES + 1))
                .is_err()
        );
        assert_eq!(skills.skills["Review"], "Be concise");
        assert_eq!(
            skills.instructions(AnswerLanguage::Auto, None).unwrap(),
            None
        );
        assert!(
            skills
                .instructions(AnswerLanguage::Auto, Some("missing"))
                .is_err()
        );
        let instruction = skills
            .instructions(AnswerLanguage::Chinese, Some("Review"))
            .unwrap()
            .unwrap();
        assert!(instruction.contains("Simplified Chinese"));
        assert!(instruction.contains("Be concise"));
        assert_eq!(
            SkillLibrary::from_toml(&skills.to_toml().unwrap())
                .unwrap()
                .skills,
            skills.skills
        );
    }
}

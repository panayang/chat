//! Conversation trees and a bounded, validated JSON interchange format.
//!
//! Nodes are immutable: editing a prompt and regenerating an answer create
//! siblings. This module does not load attachments or persist data.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub const EXPORT_VERSION: u32 = 2;
const GEMINI_EXPORT_VERSION: u32 = 3;
pub const MAX_IMPORT_BYTES: usize = 16 * 1024 * 1024;
const MAX_NODES: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

/// The referenced attachment must be managed separately by the storage layer.
/// No path or URL is dereferenced by this module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Content {
    Text {
        text: String,
    },
    Attachment {
        id: Uuid,
        media_type: String,
        name: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryPolicy {
    pub read: bool,
    pub write: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub id: Uuid,
    pub parent: Option<Uuid>,
    pub role: Role,
    pub content: Vec<Content>,
    pub memory: MemoryPolicy,
    /// Explicitly selected skill at prompt creation. Stored with private history;
    /// never forward it implicitly in shared snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<SkillSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillSnapshot {
    pub name: String,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conversation {
    pub id: Uuid,
    pub title: String,
    // Kept private so all mutation passes through validation.
    messages: BTreeMap<Uuid, Message>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    gemini_steps: BTreeMap<Uuid, GeminiSteps>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeminiSteps {
    pub model_id: String,
    pub steps: Vec<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    version: u32,
    conversation: Conversation,
}

impl Conversation {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            title: title.into(),
            messages: BTreeMap::new(),
            gemini_steps: BTreeMap::new(),
        }
    }

    /// Private provider state for replaying an assistant node; never expose in shares.
    pub fn gemini_steps(&self, id: Uuid) -> Option<&GeminiSteps> {
        self.gemini_steps.get(&id)
    }

    pub fn set_gemini_steps(&mut self, id: Uuid, value: GeminiSteps) -> Result<(), String> {
        if self.get(id).is_none_or(|m| m.role != Role::Assistant)
            || value.model_id.trim().is_empty()
            || value.model_id.len() > 256
            || value.steps.is_empty()
            || serde_json::to_vec(&value)
                .map_err(|_| "invalid provider state")?
                .len()
                > 1024 * 1024
        {
            return Err("invalid Gemini provider state".into());
        }
        self.gemini_steps.insert(id, value);
        Ok(())
    }

    pub fn get(&self, id: Uuid) -> Option<&Message> {
        self.messages.get(&id)
    }

    /// Enumerate attachment references across every branch, including branches
    /// that are not currently selected.
    pub fn attachments(&self) -> impl Iterator<Item = (Uuid, &str, &str)> + '_ {
        self.messages
            .values()
            .flat_map(|message| message.content.iter())
            .filter_map(|content| match content {
                Content::Attachment {
                    id,
                    media_type,
                    name,
                } => Some((*id, media_type.as_str(), name.as_str())),
                _ => None,
            })
    }

    pub fn children(&self, parent: Option<Uuid>) -> Vec<&Message> {
        self.messages
            .values()
            .filter(|message| message.parent == parent)
            .collect()
    }

    /// Build once for branch navigation to avoid scanning the whole tree per node.
    pub fn children_index(&self) -> BTreeMap<Option<Uuid>, Vec<Uuid>> {
        let mut index: BTreeMap<Option<Uuid>, Vec<Uuid>> = BTreeMap::new();
        for message in self.messages.values() {
            index.entry(message.parent).or_default().push(message.id);
        }
        index
    }

    /// Adds a new branch. Roots are user prompts; user and assistant alternate.
    pub fn append(
        &mut self,
        parent: Option<Uuid>,
        role: Role,
        content: Vec<Content>,
        memory: MemoryPolicy,
    ) -> Result<Uuid, String> {
        self.append_with_skill(parent, role, content, memory, None)
    }

    pub fn append_with_skill(
        &mut self,
        parent: Option<Uuid>,
        role: Role,
        content: Vec<Content>,
        memory: MemoryPolicy,
        skill: Option<SkillSnapshot>,
    ) -> Result<Uuid, String> {
        if self.messages.len() >= MAX_NODES {
            return Err("conversation node limit reached".into());
        }
        validate_content(&content)?;
        if let Some(skill) = &skill {
            if role != Role::User {
                return Err("skills apply only to user prompts".into());
            }
            crate::skills::validate_skill(&skill.name, &skill.prompt)?;
        }
        self.validate_parent(parent, role)?;
        let id = Uuid::new_v4();
        self.messages.insert(
            id,
            Message {
                id,
                parent,
                role,
                content,
                memory,
                skill,
            },
        );
        Ok(id)
    }

    /// Edits are represented by a new user node with the same parent.
    pub fn edit_prompt(
        &mut self,
        id: Uuid,
        content: Vec<Content>,
        memory: MemoryPolicy,
    ) -> Result<Uuid, String> {
        let original = self.messages.get(&id).ok_or("message not found")?;
        if original.role != Role::User {
            return Err("only user prompts can be edited".into());
        }
        self.append(original.parent, Role::User, content, memory)
    }

    pub fn edit_prompt_with_skill(
        &mut self,
        id: Uuid,
        content: Vec<Content>,
        memory: MemoryPolicy,
        skill: Option<SkillSnapshot>,
    ) -> Result<Uuid, String> {
        let original = self.messages.get(&id).ok_or("message not found")?;
        if original.role != Role::User {
            return Err("only user prompts can be edited".into());
        }
        self.append_with_skill(original.parent, Role::User, content, memory, skill)
    }

    /// Regeneration produces another assistant answer to the same user node.
    pub fn regenerate(
        &mut self,
        id: Uuid,
        content: Vec<Content>,
        memory: MemoryPolicy,
    ) -> Result<Uuid, String> {
        let original = self.messages.get(&id).ok_or("message not found")?;
        if original.role != Role::Assistant {
            return Err("only assistant responses can be regenerated".into());
        }
        self.append(original.parent, Role::Assistant, content, memory)
    }

    /// Returns only the ancestry of a selected message, oldest first.
    pub fn branch(&self, leaf: Uuid) -> Result<Vec<&Message>, String> {
        let mut path = Vec::new();
        let mut cursor = Some(leaf);
        let mut seen = BTreeSet::new();
        while let Some(id) = cursor {
            if !seen.insert(id) {
                return Err("cycle in conversation".into());
            }
            let message = self
                .messages
                .get(&id)
                .ok_or("message or parent not found")?;
            path.push(message);
            cursor = message.parent;
        }
        path.reverse();
        Ok(path)
    }

    /// Produces a standalone snapshot containing only the selected ancestry.
    /// Original IDs are retained so references to selected messages stay stable.
    pub fn branch_snapshot(&self, leaf: Uuid) -> Result<Self, String> {
        let messages: BTreeMap<Uuid, Message> = self
            .branch(leaf)?
            .into_iter()
            .map(|message| (message.id, message.clone()))
            .collect();
        let gemini_steps = self
            .gemini_steps
            .iter()
            .filter(|(id, _)| messages.contains_key(id))
            .map(|(id, steps)| (*id, steps.clone()))
            .collect();
        Ok(Self {
            id: self.id,
            title: self.title.clone(),
            messages,
            gemini_steps,
        })
    }

    /// Remove private request metadata before sharing or forwarding history.
    pub fn without_skills(mut self) -> Self {
        self.gemini_steps.clear();
        for message in self.messages.values_mut() {
            message.skill = None;
        }
        self
    }

    /// Permissions in imported or shared histories belong to their original
    /// owner, so they cannot grant access to the recipient's memory.
    pub fn without_memory_permissions(mut self) -> Self {
        for message in self.messages.values_mut() {
            message.memory = MemoryPolicy {
                read: false,
                write: false,
            };
        }
        self
    }

    pub fn to_json(&self) -> Result<String, String> {
        self.validate()?;
        let json = serde_json::to_string(&Export {
            version: if self.gemini_steps.is_empty() {
                EXPORT_VERSION
            } else {
                GEMINI_EXPORT_VERSION
            },
            conversation: self.clone(),
        })
        .map_err(|e| e.to_string())?;
        if json.len() > MAX_IMPORT_BYTES {
            return Err("export exceeds size limit".into());
        }
        Ok(json)
    }

    pub fn from_json(json: &str) -> Result<Self, String> {
        if json.len() > MAX_IMPORT_BYTES {
            return Err("import exceeds size limit".into());
        }
        let export: Export = serde_json::from_str(json).map_err(|e| e.to_string())?;
        if !matches!(export.version, 1 | EXPORT_VERSION | GEMINI_EXPORT_VERSION) {
            return Err("unsupported export version".into());
        }
        if export.version < GEMINI_EXPORT_VERSION && !export.conversation.gemini_steps.is_empty() {
            return Err("provider state requires export version 3".into());
        }
        export.conversation.validate()?;
        Ok(export.conversation)
    }

    fn validate_parent(&self, parent: Option<Uuid>, role: Role) -> Result<(), String> {
        match (parent, role) {
            (None, Role::User) => Ok(()),
            (None, Role::Assistant) => Err("assistant cannot be a root".into()),
            (Some(id), role) => {
                let parent = self.messages.get(&id).ok_or("parent not found")?;
                if parent.role == role {
                    Err("adjacent messages must have different roles".into())
                } else {
                    Ok(())
                }
            }
        }
    }

    fn validate(&self) -> Result<(), String> {
        if self.messages.len() > MAX_NODES {
            return Err("conversation node limit exceeded".into());
        }
        for (id, message) in &self.messages {
            if *id != message.id {
                return Err("message key and id differ".into());
            }
            validate_content(&message.content)?;
            if let Some(skill) = &message.skill {
                if message.role != Role::User {
                    return Err("skills apply only to user prompts".into());
                }
                crate::skills::validate_skill(&skill.name, &skill.prompt)?;
            }
            self.validate_parent(message.parent, message.role)?;
        }
        for (id, value) in &self.gemini_steps {
            if self.get(*id).is_none_or(|m| m.role != Role::Assistant)
                || value.model_id.trim().is_empty()
                || value.model_id.len() > 256
                || value.steps.is_empty()
                || serde_json::to_vec(value)
                    .map_err(|_| "invalid provider state")?
                    .len()
                    > 1024 * 1024
            {
                return Err("invalid Gemini provider state".into());
            }
        }
        // Visit each node at most twice, even for long histories.
        let mut finished = BTreeSet::new();
        for id in self.messages.keys().copied() {
            let mut active = BTreeSet::new();
            let mut cursor = Some(id);
            while let Some(current) = cursor {
                if finished.contains(&current) {
                    break;
                }
                if !active.insert(current) {
                    return Err("cycle in conversation".into());
                }
                cursor = self
                    .messages
                    .get(&current)
                    .ok_or("parent not found")?
                    .parent;
            }
            finished.extend(active);
        }
        Ok(())
    }
}

fn validate_content(content: &[Content]) -> Result<(), String> {
    if content.is_empty() {
        return Err("message content is empty".into());
    }
    for item in content {
        match item {
            Content::Text { text } if text.is_empty() => return Err("empty text content".into()),
            Content::Attachment {
                media_type, name, ..
            } if media_type.trim().is_empty() || name.trim().is_empty() => {
                return Err("attachment metadata is empty".into());
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn text(s: &str) -> Vec<Content> {
        vec![Content::Text { text: s.into() }]
    }
    fn policy() -> MemoryPolicy {
        MemoryPolicy {
            read: true,
            write: false,
        }
    }

    #[test]
    fn branches_preserve_old_messages_and_round_trip() {
        let mut c = Conversation::new("test");
        let prompt = c.append(None, Role::User, text("first"), policy()).unwrap();
        let reply = c
            .append(Some(prompt), Role::Assistant, text("answer"), policy())
            .unwrap();
        let second = c.regenerate(reply, text("another"), policy()).unwrap();
        let edited = c.edit_prompt(prompt, text("changed"), policy()).unwrap();
        assert_eq!(c.children(Some(prompt)).len(), 2);
        assert_eq!(c.children(None).len(), 2);
        assert_eq!(
            c.branch(second)
                .unwrap()
                .iter()
                .map(|m| m.id)
                .collect::<Vec<_>>(),
            vec![prompt, second]
        );
        assert_eq!(c.get(prompt).unwrap().content, text("first"));
        assert_ne!(prompt, edited);
        assert_eq!(Conversation::from_json(&c.to_json().unwrap()).unwrap(), c);
    }

    #[test]
    fn private_gemini_steps_roundtrip_and_never_enter_shares() {
        let mut c = Conversation::new("chat");
        let root = c
            .append(None, Role::User, text("question"), policy())
            .unwrap();
        let a = c
            .append(Some(root), Role::Assistant, text("answer"), policy())
            .unwrap();
        let b = c.regenerate(a, text("alternative"), policy()).unwrap();
        let value = GeminiSteps {
            model_id: "gemini-4-neon".into(),
            steps: vec![serde_json::json!({"type":"thought", "signature":"private"})],
        };
        assert!(c.set_gemini_steps(root, value.clone()).is_err());
        c.set_gemini_steps(a, value.clone()).unwrap();
        c.set_gemini_steps(b, value.clone()).unwrap();
        let json = c.to_json().unwrap();
        let mut encoded: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(encoded["version"], 3);
        encoded["version"] = serde_json::json!(2);
        assert!(Conversation::from_json(&encoded.to_string()).is_err());
        let shared_json = c.clone().without_skills().to_json().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&shared_json).unwrap()["version"],
            2
        );
        let restored = Conversation::from_json(&json).unwrap();
        assert_eq!(restored.gemini_steps(a), Some(&value));
        let branch = restored.branch_snapshot(a).unwrap();
        assert!(branch.gemini_steps(a).is_some());
        assert!(branch.gemini_steps(b).is_none());
        assert!(branch.without_skills().gemini_steps(a).is_none());
        assert!(restored.without_skills().gemini_steps(a).is_none());
        let oversized = GeminiSteps {
            model_id: "x".into(),
            steps: vec![serde_json::json!("x".repeat(1024 * 1024))],
        };
        assert!(c.set_gemini_steps(a, oversized).is_err());
        assert_eq!(c.gemini_steps(a), Some(&value));
    }

    #[test]
    fn skill_snapshots_roundtrip_and_are_removed_from_shared_copies() {
        let mut c = Conversation::new("skills");
        let skill = SkillSnapshot {
            name: "Review".into(),
            prompt: "Private instruction".into(),
        };
        let prompt = c
            .append_with_skill(
                None,
                Role::User,
                text("question"),
                policy(),
                Some(skill.clone()),
            )
            .unwrap();
        let reply = c
            .append(Some(prompt), Role::Assistant, text("answer"), policy())
            .unwrap();
        assert!(
            c.append_with_skill(
                Some(prompt),
                Role::Assistant,
                text("bad"),
                policy(),
                Some(skill.clone())
            )
            .is_err()
        );
        let edited = c
            .edit_prompt_with_skill(prompt, text("revised"), policy(), None)
            .unwrap();
        assert_eq!(c.get(prompt).unwrap().skill.as_ref(), Some(&skill));
        assert_eq!(c.get(edited).unwrap().skill, None);
        let json = c.to_json().unwrap();
        assert_eq!(Conversation::from_json(&json).unwrap(), c);
        assert_eq!(c.clone().without_skills().get(prompt).unwrap().skill, None);
        assert_eq!(
            c.branch_snapshot(reply)
                .unwrap()
                .without_skills()
                .get(prompt)
                .unwrap()
                .skill,
            None
        );
        let mut old = serde_json::to_value(Export {
            version: 1,
            conversation: c.without_skills(),
        })
        .unwrap();
        old["version"] = serde_json::json!(1);
        assert!(Conversation::from_json(&old.to_string()).is_ok());
    }

    #[test]
    fn oversized_history_is_not_exported_as_an_unimportable_snapshot() {
        let mut conversation = Conversation::new("large");
        conversation
            .append(
                None,
                Role::User,
                text(&"x".repeat(MAX_IMPORT_BYTES)),
                policy(),
            )
            .unwrap();
        assert!(conversation.to_json().is_err());
    }

    #[test]
    fn reject_invalid_import_and_wrong_branch_operations() {
        let mut c = Conversation::new("test");
        assert!(
            c.append(None, Role::Assistant, text("bad"), policy())
                .is_err()
        );
        let root = c
            .append(None, Role::User, text("prompt"), policy())
            .unwrap();
        assert!(
            c.append(Some(root), Role::User, text("bad"), policy())
                .is_err()
        );
        assert!(c.regenerate(root, text("bad"), policy()).is_err());
        let mut export: serde_json::Value = serde_json::from_str(&c.to_json().unwrap()).unwrap();
        export["conversation"]["messages"][root.to_string()]["parent"] = serde_json::json!(root);
        assert!(Conversation::from_json(&export.to_string()).is_err());
        export["version"] = serde_json::json!(3);
        assert!(Conversation::from_json(&export.to_string()).is_err());
        assert!(Conversation::from_json(&" ".repeat(MAX_IMPORT_BYTES + 1)).is_err());
    }
}

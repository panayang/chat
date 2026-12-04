//! Branch navigation shared by client interfaces.
use crate::conversation::{Conversation, Role};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationCursor {
    conversation: Uuid,
    leaf: Option<Uuid>,
    #[serde(with = "preferred_serde")]
    preferred: BTreeMap<Option<Uuid>, Uuid>,
}

mod preferred_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;
    use uuid::Uuid;

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<Option<Uuid>, Uuid>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let pairs: Vec<(Option<Uuid>, Uuid)> = map.iter().map(|(k, v)| (*k, *v)).collect();
        pairs.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<Option<Uuid>, Uuid>, D::Error> {
        let pairs: Vec<(Option<Uuid>, Uuid)> = Vec::deserialize(d)?;
        Ok(pairs.into_iter().collect())
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Siblings {
    pub index: usize,
    pub ids: Vec<Uuid>,
}
impl ConversationCursor {
    pub fn new(conversation: &Conversation) -> Self {
        Self {
            conversation: conversation.id,
            leaf: None,
            preferred: BTreeMap::new(),
        }
    }
    /// Focus the most recent branch in the conversation (falling back to `None` when empty).
    pub fn latest(conversation: &Conversation) -> Self {
        let mut cursor = Self::new(conversation);
        let index = conversation.children_index();
        let mut parent: Option<Uuid> = None;
        let mut leaf: Option<Uuid> = None;
        while let Some(children) = index.get(&parent) {
            let Some(&next) = children.last() else {
                break;
            };
            cursor.preferred.insert(parent, next);
            leaf = Some(next);
            parent = Some(next);
        }
        cursor.leaf = leaf;
        cursor
    }
    /// Re-validate cursor against `conversation`, falling back to `latest` if stale.
    pub fn normalize(&mut self, conversation: &Conversation) {
        if self.conversation != conversation.id {
            *self = Self::latest(conversation);
            return;
        }
        if let Some(leaf) = self.leaf {
            if conversation.get(leaf).is_none() {
                *self = Self::latest(conversation);
            }
        } else if !conversation.children(None).is_empty() {
            *self = Self::latest(conversation);
        }
    }
    pub fn leaf(&self) -> Option<Uuid> {
        self.leaf
    }
    fn ensure(&self, conversation: &Conversation) -> Result<(), &'static str> {
        if self.conversation != conversation.id {
            Err("cursor belongs to another conversation")
        } else {
            Ok(())
        }
    }
    fn remember(&mut self, conversation: &Conversation, leaf: Uuid) -> Result<(), &'static str> {
        self.ensure(conversation)?;
        let branch = conversation.branch(leaf).map_err(|_| "unknown message")?;
        for message in branch {
            self.preferred.insert(message.parent, message.id);
        }
        Ok(())
    }
    /// Focus exactly this node, even if it has descendants. Useful while a new
    /// answer is being generated; old descendant branches remain available.
    pub fn focus(&mut self, conversation: &Conversation, id: Uuid) -> Result<(), &'static str> {
        self.ensure(conversation)?;
        if let Some(old) = self.leaf {
            self.remember(conversation, old)?;
        }
        self.remember(conversation, id)?;
        self.leaf = Some(id);
        Ok(())
    }
    /// Switch branches and restore the most recently viewed descendants, or a
    /// deterministic existing descendant if that branch has not been viewed.
    pub fn select_branch(
        &mut self,
        conversation: &Conversation,
        id: Uuid,
    ) -> Result<(), &'static str> {
        self.focus(conversation, id)?;
        let index = conversation.children_index();
        let mut current = id;
        while let Some(children) = index.get(&Some(current)) {
            let next = self
                .preferred
                .get(&Some(current))
                .filter(|id| children.contains(id))
                .copied()
                .unwrap_or(children[0]);
            self.preferred.insert(Some(current), next);
            current = next;
        }
        self.leaf = Some(current);
        Ok(())
    }
    pub fn siblings(
        &self,
        conversation: &Conversation,
        id: Uuid,
    ) -> Result<Siblings, &'static str> {
        self.ensure(conversation)?;
        let message = conversation.get(id).ok_or("unknown message")?;
        let ids = conversation
            .children(message.parent)
            .into_iter()
            .map(|message| message.id)
            .collect::<Vec<_>>();
        let index = ids
            .iter()
            .position(|candidate| *candidate == id)
            .ok_or("unknown message")?;
        Ok(Siblings { index, ids })
    }
    /// Returns the parent prompt for regeneration without changing the tree.
    pub fn regeneration_prompt(
        &self,
        conversation: &Conversation,
        id: Uuid,
    ) -> Result<Uuid, &'static str> {
        self.ensure(conversation)?;
        let message = conversation.get(id).ok_or("unknown message")?;
        if message.role != Role::Assistant {
            return Err("not an assistant response");
        }
        message.parent.ok_or("missing prompt")
    }
    pub fn preferred_child(
        &self,
        conversation: &Conversation,
        parent: Uuid,
    ) -> Result<Option<Uuid>, &'static str> {
        self.ensure(conversation)?;
        if conversation.get(parent).is_none() {
            return Err("unknown message");
        }
        let children = conversation.children(Some(parent));
        Ok(self
            .preferred
            .get(&Some(parent))
            .and_then(|id| children.iter().find(|child| child.id == *id))
            .copied()
            .or_else(|| children.first().copied())
            .map(|child| child.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{Content, MemoryPolicy};
    fn text(value: &str) -> Vec<Content> {
        vec![Content::Text { text: value.into() }]
    }
    fn policy() -> MemoryPolicy {
        MemoryPolicy {
            read: false,
            write: false,
        }
    }
    #[test]
    fn editing_regeneration_and_branch_navigation_preserve_descendants() {
        let mut tree = Conversation::new("test");
        let prompt = tree
            .append(None, Role::User, text("one"), policy())
            .unwrap();
        let answer = tree
            .append(Some(prompt), Role::Assistant, text("first"), policy())
            .unwrap();
        let followup = tree
            .append(Some(answer), Role::User, text("follow-up"), policy())
            .unwrap();
        let response = tree
            .append(Some(followup), Role::Assistant, text("result"), policy())
            .unwrap();
        let mut cursor = ConversationCursor::new(&tree);
        cursor.focus(&tree, response).unwrap();
        assert_eq!(cursor.regeneration_prompt(&tree, answer).unwrap(), prompt);
        let another = tree
            .regenerate(answer, text("regenerated"), policy())
            .unwrap();
        cursor.focus(&tree, another).unwrap();
        let siblings = cursor.siblings(&tree, another).unwrap();
        assert_eq!(siblings.ids.len(), 2);
        cursor.select_branch(&tree, answer).unwrap();
        assert_eq!(cursor.leaf(), Some(response));
        let edited = tree.edit_prompt(prompt, text("edited"), policy()).unwrap();
        cursor.focus(&tree, edited).unwrap();
        assert_eq!(cursor.siblings(&tree, edited).unwrap().ids.len(), 2);
        cursor.select_branch(&tree, prompt).unwrap();
        assert_eq!(cursor.leaf(), Some(response));
        assert!(
            cursor
                .select_branch(&Conversation::new("other"), prompt)
                .is_err()
        );
    }
}

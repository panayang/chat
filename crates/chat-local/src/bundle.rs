//! Complete bounded conversation snapshots with separately referenced bytes.
//! Serialization is used inside the authenticated password-encrypted archive.
use chat_core::conversation::Conversation;
use std::collections::BTreeMap;
use uuid::Uuid;
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"CHATBL01";
const MAX_ATTACHMENTS: usize = 10_000;
pub const MAX_ATTACHMENT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_BUNDLE_BYTES: usize = 48 * 1024 * 1024;

#[derive(Clone)]
pub struct Bundle {
    conversation: Conversation,
    attachments: BTreeMap<Uuid, Zeroizing<Vec<u8>>>,
}
impl Bundle {
    pub fn new(
        conversation: Conversation,
        attachments: BTreeMap<Uuid, Vec<u8>>,
    ) -> Result<Self, String> {
        let attachments = attachments
            .into_iter()
            .map(|(id, data)| (id, Zeroizing::new(data)))
            .collect();
        let bundle = Self {
            conversation,
            attachments,
        };
        bundle.validate()?;
        Ok(bundle)
    }
    pub fn conversation(&self) -> &Conversation {
        &self.conversation
    }
    pub fn into_parts(self) -> (Conversation, BTreeMap<Uuid, Zeroizing<Vec<u8>>>) {
        (self.conversation, self.attachments)
    }
    pub fn attachment(&self, id: Uuid) -> Option<&[u8]> {
        self.attachments.get(&id).map(|data| data.as_slice())
    }
    fn validate(&self) -> Result<(), String> {
        let _ = self.validate_with_json()?;
        Ok(())
    }
    fn validate_with_json(&self) -> Result<Zeroizing<String>, String> {
        // Validate the tree and size bound before processing any references.
        let json = Zeroizing::new(self.conversation.to_json()?);
        let mut references = BTreeMap::new();
        for (id, media_type, name) in self.conversation.attachments() {
            if let Some((old_type, old_name)) = references.insert(id, (media_type, name))
                && (old_type != media_type || old_name != name)
            {
                return Err("conflicting attachment metadata".into());
            }
            if references.len() > MAX_ATTACHMENTS {
                return Err("too many attachments".into());
            }
        }
        if references.len() > MAX_ATTACHMENTS || references.len() != self.attachments.len() {
            return Err("missing or unexpected attachments".into());
        }
        let mut total = 0usize;
        for id in references.keys() {
            let data = self.attachments.get(id).ok_or("missing attachment bytes")?;
            if data.is_empty() {
                return Err("empty attachment".into());
            }
            total = total
                .checked_add(data.len())
                .ok_or("attachments too large")?;
            if total > MAX_ATTACHMENT_BYTES {
                return Err("attachments too large".into());
            }
        }
        Ok(json)
    }
    /// Encodes a plaintext bundle; callers must protect or clearly label it.
    pub fn encode(&self) -> Result<Zeroizing<Vec<u8>>, String> {
        let json = self.validate_with_json()?;
        let mut total = MAGIC.len() + 4 + json.len() + 4;
        for data in self.attachments.values() {
            total = total
                .checked_add(20)
                .and_then(|n| n.checked_add(data.len()))
                .ok_or("snapshot too large")?;
        }
        if total > MAX_BUNDLE_BYTES {
            return Err("snapshot exceeds size limit".into());
        }
        let mut out = Zeroizing::new(Vec::with_capacity(total));
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(json.len() as u32).to_le_bytes());
        out.extend_from_slice(json.as_bytes());
        out.extend_from_slice(&(self.attachments.len() as u32).to_le_bytes());
        for (id, bytes) in &self.attachments {
            out.extend_from_slice(id.as_bytes());
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
        }
        Ok(out)
    }
    /// Validates and decodes a plaintext bundle from untrusted input.
    pub fn decode(data: &[u8]) -> Result<Self, String> {
        if data.len() > MAX_BUNDLE_BYTES {
            return Err("snapshot exceeds size limit".into());
        }
        let mut input = data;
        fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8], String> {
            if input.len() < n {
                return Err("truncated snapshot".into());
            }
            let (head, rest) = input.split_at(n);
            *input = rest;
            Ok(head)
        }
        fn number(input: &mut &[u8]) -> Result<usize, String> {
            Ok(
                u32::from_le_bytes(take(input, 4)?.try_into().map_err(|_| "invalid snapshot")?)
                    as usize,
            )
        }
        if take(&mut input, 8)? != MAGIC {
            return Err("invalid snapshot".into());
        }
        let json_len = number(&mut input)?;
        let conversation = Conversation::from_json(
            std::str::from_utf8(take(&mut input, json_len)?)
                .map_err(|_| "invalid snapshot encoding")?,
        )?;
        let count = number(&mut input)?;
        if count > MAX_ATTACHMENTS {
            return Err("too many attachments".into());
        }
        let mut attachments = BTreeMap::new();
        let mut total = 0usize;
        for _ in 0..count {
            let id =
                Uuid::from_slice(take(&mut input, 16)?).map_err(|_| "invalid attachment id")?;
            let len = number(&mut input)?;
            total = total.checked_add(len).ok_or("attachments too large")?;
            if total > MAX_ATTACHMENT_BYTES {
                return Err("attachments too large".into());
            }
            let bytes = Zeroizing::new(take(&mut input, len)?.to_vec());
            if attachments.insert(id, bytes).is_some() {
                return Err("duplicate attachment".into());
            }
        }
        if !input.is_empty() {
            return Err("trailing snapshot data".into());
        }
        let bundle = Self {
            conversation,
            attachments,
        };
        bundle.validate()?;
        Ok(bundle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::ArchiveStore;
    use chat_core::{
        Storage,
        conversation::{Content, MemoryPolicy, Role},
    };
    fn tree(first: Uuid, second: Uuid) -> Conversation {
        let mut tree = Conversation::new("Attachments");
        let policy = MemoryPolicy {
            read: false,
            write: false,
        };
        let root = tree
            .append(
                None,
                Role::User,
                vec![
                    Content::Text {
                        text: "image".into(),
                    },
                    Content::Attachment {
                        id: first,
                        media_type: "image/png".into(),
                        name: "one.png".into(),
                    },
                ],
                policy,
            )
            .unwrap();
        let _answer = tree
            .append(
                Some(root),
                Role::Assistant,
                vec![Content::Text {
                    text: "answer".into(),
                }],
                policy,
            )
            .unwrap();
        let answer = tree
            .append(
                Some(root),
                Role::Assistant,
                vec![Content::Text {
                    text: "alternative answer".into(),
                }],
                policy,
            )
            .unwrap();
        tree.append(
            Some(answer),
            Role::User,
            vec![Content::Attachment {
                id: second,
                media_type: "image/jpeg".into(),
                name: "two.jpg".into(),
            }],
            policy,
        )
        .unwrap();
        tree
    }
    fn contents(a: Uuid, b: Uuid) -> BTreeMap<Uuid, Vec<u8>> {
        [
            (a, b"private image one".to_vec()),
            (b, b"private image two".to_vec()),
        ]
        .into_iter()
        .collect()
    }
    #[test]
    fn portable_encrypted_bundle_interoperates_with_desktop_store() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let bundle = Bundle::new(tree(a, b), contents(a, b)).unwrap();
        let password = "A unique long passphrase 437!";
        let directory = tempfile::tempdir().unwrap();
        let archive_path = directory.path().join("private");
        let store = ArchiveStore::new(&archive_path);
        let desktop_id = store
            .save_bundle(Storage::Local, &bundle, password)
            .unwrap();
        let desktop_bytes =
            std::fs::read(archive_path.join(format!("{desktop_id}.bundle"))).unwrap();
        let loaded = crate::archive::decrypt_bundle(desktop_id, &desktop_bytes, password).unwrap();
        assert_eq!(loaded.attachment(a), bundle.attachment(a));
        let (portable_id, portable_bytes) =
            crate::archive::encrypt_bundle(&bundle, password).unwrap();
        std::fs::write(
            archive_path.join(format!("{portable_id}.bundle")),
            &portable_bytes,
        )
        .unwrap();
        let restored = store.load_bundle(portable_id, password).unwrap();
        assert_eq!(restored.conversation(), bundle.conversation());
        assert_eq!(restored.attachment(b), bundle.attachment(b));
        assert!(crate::archive::decrypt_bundle(Uuid::new_v4(), &portable_bytes, password).is_err());
    }
    #[test]
    fn complete_encrypted_snapshot_roundtrips_and_rejects_tampering() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let tree = tree(a, b);
        let bundle = Bundle::new(tree.clone(), contents(a, b)).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let archive_path = directory.path().join("private");
        let archive = ArchiveStore::new(&archive_path);
        let password = "A unique long passphrase 437!";
        assert!(archive.save(Storage::Local, &tree, password).is_err());
        assert!(
            archive
                .save_bundle(Storage::Temporary, &bundle, password)
                .is_err()
        );
        let id = archive
            .save_bundle(Storage::Local, &bundle, password)
            .unwrap();
        assert_eq!(archive.list_bundles().unwrap(), vec![id]);
        assert_eq!(archive.list_conversations().unwrap(), vec![id]);
        assert!(archive.list().unwrap().is_empty());
        let path = archive_path.join(format!("{id}.bundle"));
        let encrypted = std::fs::read(&path).unwrap();
        assert!(
            !encrypted
                .windows(b"private image one".len())
                .any(|part| part == b"private image one")
        );
        assert!(
            archive
                .load_bundle(id, "incorrect passphrase 125!")
                .is_err()
        );
        let loaded = match archive.load_conversation(id, password).unwrap() {
            crate::archive::ConversationSnapshot::Bundle(bundle) => bundle,
            _ => panic!("expected attachment bundle"),
        };
        assert_eq!(loaded.conversation(), &tree);
        assert_eq!(loaded.attachment(a), Some(b"private image one".as_slice()));
        assert_eq!(loaded.attachment(b), Some(b"private image two".as_slice()));
        let mut damaged = encrypted;
        let last = damaged.len() - 1;
        damaged[last] ^= 1;
        std::fs::write(path, damaged).unwrap();
        assert!(archive.load_bundle(id, password).is_err());
    }
    #[test]
    fn rejects_missing_or_extra_data_and_inconsistent_metadata() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let tree = tree(a, b);
        assert!(Bundle::new(tree.clone(), [(a, vec![1])].into_iter().collect()).is_err());
        let mut extra = contents(a, b);
        extra.insert(Uuid::new_v4(), vec![1]);
        assert!(Bundle::new(tree.clone(), extra).is_err());
        let mut empty = contents(a, b);
        empty.insert(a, vec![]);
        assert!(Bundle::new(tree.clone(), empty).is_err());
        let mut conflict = tree.clone();
        conflict
            .append(
                None,
                Role::User,
                vec![Content::Attachment {
                    id: a,
                    media_type: "image/jpeg".into(),
                    name: "different.jpg".into(),
                }],
                MemoryPolicy {
                    read: false,
                    write: false,
                },
            )
            .unwrap();
        assert!(Bundle::new(conflict, contents(a, b)).is_err());
        let mut large = contents(a, b);
        large.insert(a, vec![0; MAX_ATTACHMENT_BYTES]);
        assert!(Bundle::new(tree, large).is_err());
    }
    #[test]
    fn decoder_rejects_truncation_duplicate_ids_and_trailing_bytes() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let bundle = Bundle::new(tree(a, b), contents(a, b)).unwrap();
        let bytes = bundle.encode().unwrap();
        for cut in [0, 7, 8, 11, bytes.len() - 1] {
            assert!(Bundle::decode(&bytes[..cut]).is_err());
        }
        let mut trailing = bytes.to_vec();
        trailing.push(0);
        assert!(Bundle::decode(&trailing).is_err());
        let mut oversized_length = bytes.to_vec();
        oversized_length[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Bundle::decode(&oversized_length).is_err());
        let json_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let first = 12 + json_len + 4;
        let first_size =
            u32::from_le_bytes(bytes[first + 16..first + 20].try_into().unwrap()) as usize;
        let second = first + 20 + first_size;
        let mut duplicate = bytes.to_vec();
        duplicate[second..second + 16].copy_from_slice(&bytes[first..first + 16]);
        assert!(Bundle::decode(&duplicate).is_err());
    }
}

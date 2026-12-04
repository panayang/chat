//! Encrypted local conversation, attachment bundle, cursor, and memory storage.
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use chat_core::{
    Storage,
    conversation::Conversation,
    cursor::ConversationCursor,
    memory::MemoryStore,
};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"CHATLOC1";
const NONCE_SIZE: usize = 24;
const TAG_SIZE: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalBundleMeta {
    pub id: Uuid,
    pub title: String,
    pub updated_unix: i64,
    pub storage: Storage,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LocalBundleIndex {
    entries: Vec<LocalBundleMeta>,
}

#[derive(Serialize, Deserialize)]
struct BundleEnvelope {
    storage: Storage,
    updated_unix: i64,
    cursor: Option<ConversationCursor>,
    bundle_bytes: Vec<u8>,
}

pub struct LoadedLocalBundle {
    pub bundle: crate::bundle::Bundle,
    pub cursor: ConversationCursor,
    pub storage: Storage,
    pub updated_unix: i64,
}

/// The directory must be private to the current user. The key must be generated
/// securely and protected by a platform keystore; a password is not a key.
pub struct LocalStore {
    directory: PathBuf,
    key: Zeroizing<[u8; 32]>,
}

impl LocalStore {
    pub fn new(directory: impl Into<PathBuf>, key: [u8; 32]) -> Self {
        Self {
            directory: directory.into(),
            key: Zeroizing::new(key),
        }
    }

    fn path(&self, id: Uuid) -> PathBuf {
        self.directory.join(format!("{id}.chat"))
    }

    /// Temporary and synced conversations are rejected: the former must never
    /// touch disk, and the latter needs a separate sync implementation.
    pub fn save(&self, storage: Storage, conversation: &Conversation) -> Result<(), String> {
        if storage != Storage::Local {
            return Err("local store only accepts local conversations".into());
        }
        if conversation.attachments().next().is_some() {
            return Err("snapshot format does not include attachment bytes".into());
        }
        let json = Zeroizing::new(conversation.to_json()?);
        self.save_blob(
            &self.path(conversation.id),
            conversation.id.as_bytes(),
            json.as_bytes(),
        )
    }

    pub fn load(&self, id: Uuid) -> Result<Conversation, String> {
        let plaintext = self.load_blob(&self.path(id), id.as_bytes())?;
        let json = std::str::from_utf8(&plaintext).map_err(|_| "invalid snapshot encoding")?;
        let conversation = Conversation::from_json(json)?;
        if conversation.id != id {
            return Err("snapshot id mismatch".into());
        }
        Ok(conversation)
    }

    /// Memory snapshots use distinct authenticated data and an owner-bound name.
    pub fn save_memory(&self, storage: Storage, memory: &MemoryStore) -> Result<(), String> {
        if storage != Storage::Local {
            return Err("local store only accepts local memory".into());
        }
        let json = Zeroizing::new(memory.to_json().map_err(|e| e.to_string())?);
        self.save_blob(
            &self.memory_path(memory.owner()),
            &memory_aad(memory.owner()),
            json.as_bytes(),
        )
    }
    pub fn load_memory(&self, owner: Uuid) -> Result<MemoryStore, String> {
        let plaintext = self.load_blob(&self.memory_path(owner), &memory_aad(owner))?;
        let json = std::str::from_utf8(&plaintext).map_err(|_| "invalid snapshot encoding")?;
        MemoryStore::from_json(owner, json).map_err(|e| e.to_string())
    }
    pub fn delete_memory(&self, owner: Uuid) -> Result<(), String> {
        fs::remove_file(self.memory_path(owner)).map_err(|e| e.to_string())
    }
    fn memory_path(&self, owner: Uuid) -> PathBuf {
        self.directory.join(format!("{owner}.memory"))
    }
    fn bundle_path(&self, id: Uuid) -> PathBuf {
        self.directory.join(format!("{id}.locbundle"))
    }
    fn index_path(&self) -> PathBuf {
        self.directory.join("index.loc")
    }

    /// Persist a full conversation bundle (with attachments, cursor, and storage mode)
    /// and update the encrypted local conversation index. Rejects Temporary mode.
    pub fn save_bundle(
        &self,
        storage: Storage,
        bundle: &crate::bundle::Bundle,
        cursor: Option<&ConversationCursor>,
        updated_unix: i64,
    ) -> Result<(), String> {
        if !storage.persists() {
            return Err("temporary conversations cannot be saved to disk".into());
        }
        let conv = bundle.conversation();
        let encoded = bundle.encode()?;
        let envelope = BundleEnvelope {
            storage,
            updated_unix,
            cursor: cursor.cloned(),
            bundle_bytes: encoded.to_vec(),
        };
        let payload = Zeroizing::new(serde_json::to_vec(&envelope).map_err(|e| e.to_string())?);
        self.save_blob(
            &self.bundle_path(conv.id),
            &bundle_aad(conv.id),
            &payload,
        )?;
        let mut entries = self.list_bundles().unwrap_or_default();
        entries.retain(|e| e.id != conv.id);
        entries.push(LocalBundleMeta {
            id: conv.id,
            title: conv.title.clone(),
            updated_unix,
            storage,
        });
        entries.sort_by(|a, b| b.updated_unix.cmp(&a.updated_unix).then_with(|| a.id.cmp(&b.id)));
        let idx_bytes = Zeroizing::new(
            serde_json::to_vec(&LocalBundleIndex { entries }).map_err(|e| e.to_string())?,
        );
        self.save_blob(&self.index_path(), b"chat-bundle-index-v1", &idx_bytes)
    }

    pub fn load_bundle(&self, id: Uuid) -> Result<LoadedLocalBundle, String> {
        let plaintext = self.load_blob(&self.bundle_path(id), &bundle_aad(id))?;
        let envelope: BundleEnvelope =
            serde_json::from_slice(&plaintext).map_err(|_| "invalid local bundle")?;
        let bundle = crate::bundle::Bundle::decode(&envelope.bundle_bytes)?;
        if bundle.conversation().id != id {
            return Err("bundle id mismatch".into());
        }
        let mut cursor = envelope
            .cursor
            .unwrap_or_else(|| ConversationCursor::latest(bundle.conversation()));
        cursor.normalize(bundle.conversation());
        Ok(LoadedLocalBundle {
            bundle,
            cursor,
            storage: envelope.storage,
            updated_unix: envelope.updated_unix,
        })
    }

    pub fn list_bundles(&self) -> Result<Vec<LocalBundleMeta>, String> {
        let path = self.index_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let plaintext = self.load_blob(&path, b"chat-bundle-index-v1")?;
        let index: LocalBundleIndex =
            serde_json::from_slice(&plaintext).map_err(|_| "invalid local bundle index")?;
        Ok(index.entries)
    }

    pub fn delete_bundle(&self, id: Uuid) -> Result<(), String> {
        let path = self.bundle_path(id);
        if path.exists() {
            fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        let mut entries = self.list_bundles().unwrap_or_default();
        entries.retain(|e| e.id != id);
        if self.directory.exists() {
            let idx_bytes = Zeroizing::new(
                serde_json::to_vec(&LocalBundleIndex { entries }).map_err(|e| e.to_string())?,
            );
            self.save_blob(&self.index_path(), b"chat-bundle-index-v1", &idx_bytes)?;
        }
        Ok(())
    }

    fn save_blob(&self, path: &Path, aad: &[u8], plaintext: &[u8]) -> Result<(), String> {
        let max_plain = crate::bundle::MAX_BUNDLE_BYTES + 64 * 1024;
        if plaintext.len() > max_plain {
            return Err("snapshot exceeds size limit".into());
        }
        let mut nonce = [0u8; NONCE_SIZE];
        OsRng
            .try_fill_bytes(&mut nonce)
            .map_err(|_| "secure randomness unavailable")?;
        let cipher =
            XChaCha20Poly1305::new_from_slice(self.key.as_ref()).map_err(|_| "invalid key")?;
        let encrypted = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| "encryption failed")?;
        ensure_private_dir(&self.directory)?;
        let mut file =
            tempfile::NamedTempFile::new_in(&self.directory).map_err(|e| e.to_string())?;
        file.write_all(MAGIC)
            .and_then(|_| file.write_all(&nonce))
            .and_then(|_| file.write_all(&encrypted))
            .and_then(|_| file.as_file().sync_all())
            .map_err(|e| e.to_string())?;
        file.persist(path).map_err(|e| e.error.to_string())?;
        Ok(())
    }
    fn load_blob(&self, path: &Path, aad: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
        let max_plain = crate::bundle::MAX_BUNDLE_BYTES + 64 * 1024;
        let file = fs::File::open(path).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        file.take((max_plain + MAGIC.len() + NONCE_SIZE + TAG_SIZE + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        let header = MAGIC.len() + NONCE_SIZE;
        if bytes.len() < header + TAG_SIZE
            || bytes.len() > max_plain + header + TAG_SIZE
            || &bytes[..MAGIC.len()] != MAGIC
        {
            return Err("invalid local snapshot".into());
        }
        let cipher =
            XChaCha20Poly1305::new_from_slice(self.key.as_ref()).map_err(|_| "invalid key")?;
        Ok(Zeroizing::new(
            cipher
                .decrypt(
                    XNonce::from_slice(&bytes[MAGIC.len()..header]),
                    Payload {
                        msg: &bytes[header..],
                        aad,
                    },
                )
                .map_err(|_| "snapshot authentication failed")?,
        ))
    }

    pub fn delete(&self, id: Uuid) -> Result<(), String> {
        fs::remove_file(self.path(id)).map_err(|e| e.to_string())
    }
    pub fn directory(&self) -> &Path {
        &self.directory
    }
}

fn memory_aad(owner: Uuid) -> Vec<u8> {
    let mut aad = b"chat-memory-v1:".to_vec();
    aad.extend_from_slice(owner.as_bytes());
    aad
}

fn bundle_aad(id: Uuid) -> Vec<u8> {
    let mut aad = b"chat-bundle-v1:".to_vec();
    aad.extend_from_slice(id.as_bytes());
    aad
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.is_dir()
            && (meta.permissions().mode() & 0o077 != 0)
        {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::conversation::{Content, MemoryPolicy, Role};

    #[test]
    fn memory_is_encrypted_owner_bound_and_never_saved_for_temporary_mode() {
        use chat_core::memory::{FactInput, MemoryStore};
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::new(directory.path(), [7; 32]);
        let owner = Uuid::new_v4();
        let mut memory = MemoryStore::new(owner);
        memory
            .user_upsert(
                None,
                FactInput {
                    category: "preference".into(),
                    text: "private preference".into(),
                    tags: Default::default(),
                },
            )
            .unwrap();
        assert!(store.save_memory(Storage::Temporary, &memory).is_err());
        assert!(!store.memory_path(owner).exists());
        store.save_memory(Storage::Local, &memory).unwrap();
        let bytes = fs::read(store.memory_path(owner)).unwrap();
        assert!(
            !bytes
                .windows(b"private preference".len())
                .any(|window| window == b"private preference")
        );
        assert_eq!(
            store
                .load_memory(owner)
                .unwrap()
                .user_facts()
                .next()
                .unwrap()
                .text,
            "private preference"
        );
        let other = Uuid::new_v4();
        fs::write(store.memory_path(other), &bytes).unwrap();
        assert!(store.load_memory(other).is_err());
        assert!(
            LocalStore::new(directory.path(), [8; 32])
                .load_memory(owner)
                .is_err()
        );
        store.delete_memory(owner).unwrap();
    }

    #[test]
    fn encrypted_roundtrip_rejects_tampering_wrong_key_and_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::new(dir.path(), [7; 32]);
        let mut conversation = Conversation::new("private title");
        conversation
            .append(
                None,
                Role::User,
                vec![Content::Text {
                    text: "private message".into(),
                }],
                MemoryPolicy {
                    read: false,
                    write: false,
                },
            )
            .unwrap();
        assert!(store.save(Storage::Temporary, &conversation).is_err());
        assert!(!store.path(conversation.id).exists());
        store.save(Storage::Local, &conversation).unwrap();
        let bytes = fs::read(store.path(conversation.id)).unwrap();
        assert!(
            !bytes
                .windows(b"private message".len())
                .any(|w| w == b"private message")
        );
        assert_eq!(store.load(conversation.id).unwrap(), conversation);
        assert!(
            LocalStore::new(dir.path(), [8; 32])
                .load(conversation.id)
                .is_err()
        );
        let mut corrupted = bytes;
        *corrupted.last_mut().unwrap() ^= 1;
        fs::write(store.path(conversation.id), corrupted).unwrap();
        assert!(store.load(conversation.id).is_err());
        store.delete(conversation.id).unwrap();
    }

    #[test]
    fn bundle_store_persists_attachments_cursor_and_index_securely() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::new(dir.path(), [9; 32]);
        let img_id = Uuid::new_v4();
        let mut tree = Conversation::new("With image");
        let u = tree
            .append(
                None,
                Role::User,
                vec![
                    Content::Text { text: "see img".into() },
                    Content::Attachment {
                        id: img_id,
                        media_type: "image/png".into(),
                        name: "pic.png".into(),
                    },
                ],
                MemoryPolicy { read: false, write: false },
            )
            .unwrap();
        let a = tree
            .append(
                Some(u),
                Role::Assistant,
                vec![Content::Text { text: "nice".into() }],
                MemoryPolicy { read: false, write: false },
            )
            .unwrap();
        let mut cursor = ConversationCursor::new(&tree);
        cursor.focus(&tree, a).unwrap();
        let bundle = crate::bundle::Bundle::new(
            tree.clone(),
            [(img_id, vec![1, 2, 3, 4])].into_iter().collect(),
        )
        .unwrap();
        assert!(store.save_bundle(Storage::Temporary, &bundle, Some(&cursor), 100).is_err());
        store.save_bundle(Storage::Local, &bundle, Some(&cursor), 100).unwrap();
        let list = store.list_bundles().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "With image");
        let loaded = store.load_bundle(tree.id).unwrap();
        assert_eq!(loaded.cursor.leaf(), Some(a));
        assert_eq!(loaded.bundle.attachment(img_id), Some(&[1, 2, 3, 4][..]));
        store.delete_bundle(tree.id).unwrap();
        assert!(store.list_bundles().unwrap().is_empty());
    }
}

pub mod archive;
pub mod bundle;

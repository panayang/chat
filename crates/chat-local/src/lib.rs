//! Encrypted local conversation and memory snapshots. Key management is the caller's duty.
//! This is not yet a complete application storage system: attachment bytes,
//! search indexes, key rotation, backups, rollback protection and sync are absent.
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use chat_core::{
    Storage,
    conversation::{Conversation, MAX_IMPORT_BYTES},
    memory::MemoryStore,
};
use rand_core::{OsRng, RngCore};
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

    fn save_blob(&self, path: &Path, aad: &[u8], plaintext: &[u8]) -> Result<(), String> {
        if plaintext.len() > MAX_IMPORT_BYTES {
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
        fs::create_dir_all(&self.directory).map_err(|e| e.to_string())?;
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
        let file = fs::File::open(path).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        file.take((MAX_IMPORT_BYTES + MAGIC.len() + NONCE_SIZE + TAG_SIZE + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        let header = MAGIC.len() + NONCE_SIZE;
        if bytes.len() < header + TAG_SIZE
            || bytes.len() > MAX_IMPORT_BYTES + header + TAG_SIZE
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
}

pub mod archive;
pub mod bundle;

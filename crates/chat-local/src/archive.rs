//! Explicit, password-encrypted snapshots; no automatic persistence or sync.
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use chat_core::{
    Storage,
    conversation::Conversation,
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

const MAGIC: &[u8; 8] = b"CHATARC1";
const MEMORY_MAGIC: &[u8; 8] = b"CHATMEM1";
const BUNDLE_MAGIC: &[u8; 8] = b"CHATBND1";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const HEADER_LEN: usize = 8 + SALT_LEN + NONCE_LEN;
const TAG_LEN: usize = 16;

pub struct ArchiveStore {
    directory: PathBuf,
}
#[derive(Clone)]
pub enum ConversationSnapshot {
    Text(Conversation),
    Bundle(crate::bundle::Bundle),
}
impl ArchiveStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            directory: path.into(),
        }
    }
    #[cfg(test)]
    fn path(&self, id: Uuid) -> PathBuf {
        self.directory.join(format!("{id}.archive"))
    }
    /// A snapshot is append-only. A new random identifier prevents an update
    /// from silently overwriting a previous snapshot or changing its password.
    pub fn save(
        &self,
        storage: Storage,
        conversation: &Conversation,
        passphrase: &str,
    ) -> Result<Uuid, String> {
        if storage != Storage::Local {
            return Err("only explicit local snapshots may be saved".into());
        }
        if conversation.attachments().next().is_some() {
            return Err("snapshot format does not include attachment bytes".into());
        }
        let data = Zeroizing::new(conversation.to_json()?);
        self.save_data(MAGIC, "archive", data.as_bytes(), passphrase)
    }
    pub fn load(&self, id: Uuid, passphrase: &str) -> Result<Conversation, String> {
        let data = self.load_data(MAGIC, "archive", id, passphrase)?;
        Conversation::from_json(std::str::from_utf8(&data).map_err(|_| "invalid snapshot")?)
    }
    /// Save a complete conversation and all referenced attachments atomically.
    pub fn save_bundle(
        &self,
        storage: Storage,
        bundle: &crate::bundle::Bundle,
        passphrase: &str,
    ) -> Result<Uuid, String> {
        if storage != Storage::Local {
            return Err("only explicit local snapshots may be saved".into());
        }
        let data = bundle.encode()?;
        self.save_data(BUNDLE_MAGIC, "bundle", &data, passphrase)
    }
    pub fn load_bundle(&self, id: Uuid, passphrase: &str) -> Result<crate::bundle::Bundle, String> {
        let data = self.load_data(BUNDLE_MAGIC, "bundle", id, passphrase)?;
        crate::bundle::Bundle::decode(&data)
    }
    pub fn list_bundles(&self) -> Result<Vec<Uuid>, String> {
        self.list_extension(".bundle")
    }
    /// Load either supported conversation format; reject ambiguous identifiers.
    pub fn load_conversation(
        &self,
        id: Uuid,
        passphrase: &str,
    ) -> Result<ConversationSnapshot, String> {
        let text = self.directory.join(format!("{id}.archive")).exists();
        let bundle = self.directory.join(format!("{id}.bundle")).exists();
        match (text, bundle) {
            (true, false) => self.load(id, passphrase).map(ConversationSnapshot::Text),
            (false, true) => self
                .load_bundle(id, passphrase)
                .map(ConversationSnapshot::Bundle),
            (true, true) => Err("ambiguous snapshot ID".into()),
            (false, false) => Err("snapshot not found".into()),
        }
    }
    pub fn list_conversations(&self) -> Result<Vec<Uuid>, String> {
        let mut ids = self.list()?;
        ids.extend(self.list_bundles()?);
        ids.sort_unstable();
        if ids.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err("ambiguous snapshot ID".into());
        }
        Ok(ids)
    }
    /// A memory archive is explicitly local and contains its owner ID only
    /// inside the authenticated ciphertext. Loading is a deliberate import.
    pub fn save_memory(
        &self,
        storage: Storage,
        memory: &MemoryStore,
        passphrase: &str,
    ) -> Result<Uuid, String> {
        if storage != Storage::Local {
            return Err("only explicit local memory may be saved".into());
        }
        let json = Zeroizing::new(memory.to_json().map_err(|_| "invalid memory")?);
        let mut data = Zeroizing::new(Vec::with_capacity(16 + json.len()));
        data.extend_from_slice(memory.owner().as_bytes());
        data.extend_from_slice(json.as_bytes());
        self.save_data(MEMORY_MAGIC, "memory", &data, passphrase)
    }
    pub fn load_memory(&self, id: Uuid, passphrase: &str) -> Result<MemoryStore, String> {
        let data = self.load_data(MEMORY_MAGIC, "memory", id, passphrase)?;
        if data.len() < 16 {
            return Err("invalid memory snapshot".into());
        }
        let owner = Uuid::from_slice(&data[..16]).map_err(|_| "invalid memory snapshot")?;
        let json = std::str::from_utf8(&data[16..]).map_err(|_| "invalid memory snapshot")?;
        MemoryStore::from_json(owner, json).map_err(|_| "invalid memory snapshot".into())
    }
    fn save_data(
        &self,
        magic: &[u8; 8],
        extension: &str,
        data: &[u8],
        passphrase: &str,
    ) -> Result<Uuid, String> {
        let id = Uuid::new_v4();
        let encrypted = encrypt_data(magic, id, data, passphrase)?;
        create_private_directory(&self.directory)?;
        let mut temp = tempfile::NamedTempFile::new_in(&self.directory)
            .map_err(|_| "cannot create snapshot")?;
        temp.write_all(&encrypted)
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|_| "cannot write snapshot")?;
        temp.persist_noclobber(self.directory.join(format!("{id}.{extension}")))
            .map_err(|_| "cannot commit snapshot")?;
        Ok(id)
    }
    fn load_data(
        &self,
        magic: &[u8; 8],
        extension: &str,
        id: Uuid,
        passphrase: &str,
    ) -> Result<Zeroizing<Vec<u8>>, String> {
        if passphrase.len() > 1024 {
            return Err("invalid passphrase".into());
        }
        let file = fs::File::open(self.directory.join(format!("{id}.{extension}")))
            .map_err(|_| "snapshot not found")?;
        let mut bytes = Vec::new();
        file.take((MAX_ENCRYPTED_SNAPSHOT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| "cannot read snapshot")?;
        decrypt_data(magic, id, &bytes, passphrase)
    }

    pub fn list(&self) -> Result<Vec<Uuid>, String> {
        self.list_extension(".archive")
    }
    pub fn list_memory(&self) -> Result<Vec<Uuid>, String> {
        self.list_extension(".memory")
    }
    pub fn delete(&self, id: Uuid, extension: &str) -> Result<(), String> {
        if !matches!(extension, "archive" | "bundle" | "memory") {
            return Err("unsupported snapshot type".into());
        }
        fs::remove_file(self.directory.join(format!("{id}.{extension}")))
            .map_err(|e| e.to_string())
    }
    fn list_extension(&self, extension: &str) -> Result<Vec<Uuid>, String> {
        let entries = match fs::read_dir(&self.directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err("cannot list snapshots".into()),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|_| "cannot list snapshots")?;
            if !entry
                .file_type()
                .map_err(|_| "cannot list snapshots")?
                .is_file()
            {
                continue;
            }
            let filename = entry.file_name();
            if let Some(id) = filename
                .to_str()
                .and_then(|name| name.strip_suffix(extension))
                .and_then(|name| Uuid::parse_str(name).ok())
            {
                ids.push(id);
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }
}
/// Maximum size of an encrypted archive, including its authentication tag.
pub const MAX_ENCRYPTED_SNAPSHOT_BYTES: usize = crate::bundle::MAX_BUNDLE_BYTES + HEADER_LEN + TAG_LEN;

/// Encrypt an explicitly exported memory snapshot using the desktop .memory format.
pub fn encrypt_memory(memory: &MemoryStore, passphrase: &str) -> Result<(Uuid, Vec<u8>), String> {
    let json = Zeroizing::new(memory.to_json().map_err(|_| "invalid memory")?);
    let mut data = Zeroizing::new(Vec::with_capacity(16 + json.len()));
    data.extend_from_slice(memory.owner().as_bytes());
    data.extend_from_slice(json.as_bytes());
    let id = Uuid::new_v4();
    Ok((id, encrypt_data(MEMORY_MAGIC, id, &data, passphrase)?))
}

/// Open a .memory snapshot. The ID is authenticated and is part of its filename.
pub fn decrypt_memory(id: Uuid, bytes: &[u8], passphrase: &str) -> Result<MemoryStore, String> {
    let data = decrypt_data(MEMORY_MAGIC, id, bytes, passphrase)?;
    if data.len() < 16 {
        return Err("invalid memory snapshot".into());
    }
    let owner = Uuid::from_slice(&data[..16]).map_err(|_| "invalid memory snapshot")?;
    let json = std::str::from_utf8(&data[16..]).map_err(|_| "invalid memory snapshot")?;
    MemoryStore::from_json(owner, json).map_err(|_| "invalid memory snapshot".into())
}

/// Produce a password-encrypted bundle compatible with desktop snapshots.
/// The returned ID is authenticated and must be retained alongside the bytes.
pub fn encrypt_bundle(
    bundle: &crate::bundle::Bundle,
    passphrase: &str,
) -> Result<(Uuid, Vec<u8>), String> {
    let data = bundle.encode()?;
    let id = Uuid::new_v4();
    Ok((id, encrypt_data(BUNDLE_MAGIC, id, &data, passphrase)?))
}

/// Open an encrypted bundle using the original authenticated snapshot ID.
pub fn decrypt_bundle(
    id: Uuid,
    bytes: &[u8],
    passphrase: &str,
) -> Result<crate::bundle::Bundle, String> {
    let data = decrypt_data(BUNDLE_MAGIC, id, bytes, passphrase)?;
    crate::bundle::Bundle::decode(&data)
}

/// Decode either a complete bundle or an older text-only conversation archive.
/// Legacy archives must not contain attachment references without bytes.
pub fn decrypt_conversation_bundle(
    id: Uuid,
    bytes: &[u8],
    passphrase: &str,
) -> Result<crate::bundle::Bundle, String> {
    if bytes.starts_with(BUNDLE_MAGIC) {
        return decrypt_bundle(id, bytes, passphrase);
    }
    if !bytes.starts_with(MAGIC) {
        return Err("invalid snapshot".into());
    }
    let data = decrypt_data(MAGIC, id, bytes, passphrase)?;
    let text = std::str::from_utf8(&data).map_err(|_| "invalid snapshot")?;
    let tree = Conversation::from_json(text)?;
    crate::bundle::Bundle::new(tree, Default::default())
}

fn encrypt_data(
    magic: &[u8; 8],
    id: Uuid,
    data: &[u8],
    passphrase: &str,
) -> Result<Vec<u8>, String> {
    if data.len() > crate::bundle::MAX_BUNDLE_BYTES {
        return Err("snapshot exceeds size limit".into());
    }
    validate_passphrase(passphrase)?;
    let mut salt = [0; SALT_LEN];
    let mut nonce = [0; NONCE_LEN];
    OsRng
        .try_fill_bytes(&mut salt)
        .map_err(|_| "randomness unavailable")?;
    OsRng
        .try_fill_bytes(&mut nonce)
        .map_err(|_| "randomness unavailable")?;
    let key = derive(passphrase, &salt)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| "invalid key")?;
    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(magic);
    header.extend_from_slice(&salt);
    header.extend_from_slice(&nonce);
    let mut aad = header.clone();
    aad.extend_from_slice(id.as_bytes());
    let encrypted = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: data,
                aad: &aad,
            },
        )
        .map_err(|_| "encryption failed")?;
    header.extend_from_slice(&encrypted);
    Ok(header)
}

fn decrypt_data(
    magic: &[u8; 8],
    id: Uuid,
    bytes: &[u8],
    passphrase: &str,
) -> Result<Zeroizing<Vec<u8>>, String> {
    if passphrase.len() > 1024
        || bytes.len() < HEADER_LEN + TAG_LEN
        || bytes.len() > MAX_ENCRYPTED_SNAPSHOT_BYTES
        || &bytes[..8] != magic
    {
        return Err("invalid snapshot".into());
    }
    let salt = &bytes[8..8 + SALT_LEN];
    let nonce = &bytes[8 + SALT_LEN..HEADER_LEN];
    let key = derive(passphrase, salt)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| "invalid key")?;
    let mut aad = bytes[..HEADER_LEN].to_vec();
    aad.extend_from_slice(id.as_bytes());
    Ok(Zeroizing::new(
        cipher
            .decrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: &bytes[HEADER_LEN..],
                    aad: &aad,
                },
            )
            .map_err(|_| "wrong passphrase or damaged snapshot")?,
    ))
}

fn validate_passphrase(value: &str) -> Result<(), String> {
    let count = value.chars().count();
    let unique = value
        .chars()
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    if !(15..=256).contains(&count)
        || value.len() > 1024
        || value.trim() != value
        || value.chars().any(char::is_control)
        || unique < 8
    {
        return Err(
            "passphrase must have 15–256 characters and at least 8 distinct characters".into(),
        );
    }
    Ok(())
}
fn derive(passphrase: &str, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, String> {
    let params = Params::new(65_536, 3, 1, Some(32)).map_err(|_| "invalid key parameters")?;
    let mut key = Zeroizing::new([0; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase.as_bytes(), salt, key.as_mut())
        .map_err(|_| "key derivation failed")?;
    Ok(key)
}
pub fn create_private_directory(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(path)
            .map_err(|_| "cannot create private directory")?;
        let meta = fs::symlink_metadata(path).map_err(|_| "cannot inspect private directory")?;
        if !meta.file_type().is_dir() || meta.permissions().mode() & 0o077 != 0 {
            return Err("snapshot directory must be private".into());
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path).map_err(|_| "cannot create snapshot directory")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::conversation::{Content, MemoryPolicy, Role};

    #[test]
    fn memory_archive_is_encrypted_type_bound_and_disallows_temporary_saves() {
        use chat_core::memory::FactInput;
        let root = tempfile::tempdir().unwrap();
        let store = ArchiveStore::new(root.path().join("private"));
        let mut memory = MemoryStore::new(Uuid::new_v4());
        memory
            .user_upsert(
                None,
                FactInput {
                    category: "preference".into(),
                    text: "private memory phrase".into(),
                    tags: Default::default(),
                },
            )
            .unwrap();
        memory.set_enabled(true).unwrap();
        let passphrase = "This is a unique long passphrase 738!";
        assert!(
            store
                .save_memory(Storage::Temporary, &memory, passphrase)
                .is_err()
        );
        let id = store
            .save_memory(Storage::Local, &memory, passphrase)
            .unwrap();
        let bytes = fs::read(store.directory.join(format!("{id}.memory"))).unwrap();
        assert!(
            !bytes
                .windows(b"private memory phrase".len())
                .any(|part| part == b"private memory phrase")
        );
        let restored = store.load_memory(id, passphrase).unwrap();
        assert_eq!(restored.owner(), memory.owner());
        assert_eq!(
            restored.user_facts().next().unwrap().text,
            "private memory phrase"
        );
        assert!(store.load_memory(id, "incorrect passphrase 378!").is_err());
        assert_eq!(
            decrypt_memory(id, &bytes, passphrase).unwrap().owner(),
            memory.owner()
        );
        assert!(decrypt_memory(Uuid::new_v4(), &bytes, passphrase).is_err());
        let (export_id, exported) = encrypt_memory(&memory, passphrase).unwrap();
        fs::write(
            store.directory.join(format!("{export_id}.memory")),
            &exported,
        )
        .unwrap();
        assert_eq!(
            store
                .load_memory(export_id, passphrase)
                .unwrap()
                .user_facts()
                .next()
                .unwrap()
                .text,
            "private memory phrase"
        );
        fs::remove_file(store.directory.join(format!("{export_id}.memory"))).unwrap();
        fs::copy(store.directory.join(format!("{id}.memory")), store.path(id)).unwrap();
        assert!(store.load(id, passphrase).is_err());
        assert_eq!(store.list_memory().unwrap(), vec![id]);
    }

    #[test]
    fn snapshots_are_explicit_encrypted_and_bound_to_their_identity() {
        let root = tempfile::tempdir().unwrap();
        let store = ArchiveStore::new(root.path().join("private"));
        let mut tree = Conversation::new("private title");
        tree.append(
            None,
            Role::User,
            vec![Content::Text {
                text: "confidential message".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
        let passphrase = "This is a unique long passphrase 738!";
        assert!(store.save(Storage::Temporary, &tree, passphrase).is_err());
        assert!(store.save(Storage::Local, &tree, "short").is_err());
        assert!(store.list().unwrap().is_empty());
        let id = store.save(Storage::Local, &tree, passphrase).unwrap();
        let ciphertext = fs::read(store.path(id)).unwrap();
        assert!(
            !ciphertext
                .windows(b"confidential message".len())
                .any(|part| part == b"confidential message")
        );
        assert_eq!(store.load(id, passphrase).unwrap(), tree);
        assert!(store.load(id, "incorrect passphrase 378!").is_err());
        let other_id = Uuid::new_v4();
        fs::copy(store.path(id), store.path(other_id)).unwrap();
        assert!(store.load(other_id, passphrase).is_err());
        let mut corrupted = ciphertext;
        *corrupted.last_mut().unwrap() ^= 1;
        fs::write(store.path(id), corrupted).unwrap();
        assert!(store.load(id, passphrase).is_err());
    }
    #[test]
    fn portable_import_accepts_legacy_text_but_rejects_missing_attachments() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("private");
        let store = ArchiveStore::new(&path);
        let password = "A unique long passphrase 437!";
        let mut tree = Conversation::new("legacy");
        tree.append(
            None,
            Role::User,
            vec![Content::Text {
                text: "hello".into(),
            }],
            MemoryPolicy {
                read: true,
                write: true,
            },
        )
        .unwrap();
        let id = store.save(Storage::Local, &tree, password).unwrap();
        let encrypted = fs::read(path.join(format!("{id}.archive"))).unwrap();
        let restored = decrypt_conversation_bundle(id, &encrypted, password).unwrap();
        assert_eq!(restored.conversation(), &tree);
        assert!(decrypt_bundle(id, &encrypted, password).is_err());
        let mut forged = Conversation::new("missing bytes");
        forged
            .append(
                None,
                Role::User,
                vec![Content::Attachment {
                    id: Uuid::new_v4(),
                    name: "image.png".into(),
                    media_type: "image/png".into(),
                }],
                MemoryPolicy {
                    read: false,
                    write: false,
                },
            )
            .unwrap();
        let forged_id = Uuid::new_v4();
        let forged_bytes = encrypt_data(
            MAGIC,
            forged_id,
            forged.to_json().unwrap().as_bytes(),
            password,
        )
        .unwrap();
        assert!(decrypt_conversation_bundle(forged_id, &forged_bytes, password).is_err());
    }
}

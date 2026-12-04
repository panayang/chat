//! Encrypted PostgreSQL conversation snapshots and revocable share snapshots.
//! No key management, production HTTP or E2E encryption.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use chat_auth::Registration;
use chat_core::{
    Storage,
    conversation::{Conversation, MAX_IMPORT_BYTES},
};
use chat_local::bundle::Bundle;
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;
use zeroize::Zeroizing;

const NONCE: usize = 24;
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Authentication,
    InvalidInput,
    Conflict,
    NotFound,
    Forbidden,
    Crypto,
    Database,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}

#[derive(Clone)]
pub struct Store {
    pool: PgPool,
    auth: Registration,
    key: Zeroizing<[u8; 32]>,
}
pub struct ConversationInfo {
    pub id: Uuid,
    pub revision: i64,
    pub updated_unix: i64,
}
pub struct VersionedConversation {
    pub revision: i64,
    pub conversation: Conversation,
}
pub struct VersionedBundle {
    pub revision: i64,
    pub bytes: Zeroizing<Vec<u8>>,
}
pub struct ShareInfo {
    pub id: Uuid,
    pub conversation_id: Uuid,
    pub recipient: Option<Uuid>,
    pub expires_unix: i64,
}
pub struct SharePage {
    pub items: Vec<ShareInfo>,
    pub truncated: bool,
}
pub struct Share {
    pub id: Uuid,
    pub token: Zeroizing<String>,
}
/// A private recipient must be an existing active account. None means public.
#[derive(Debug, Clone, Copy)]
pub struct ShareOptions {
    pub revision: i64,
    pub leaf: Option<Uuid>,
    pub recipient: Option<Uuid>,
    pub lifetime_seconds: i64,
}

impl Store {
    pub fn new(pool: PgPool, auth: Registration, key: [u8; 32]) -> Self {
        Self {
            pool,
            auth,
            key: Zeroizing::new(key),
        }
    }
    pub async fn migrate(&self) -> Result<(), Error> {
        sqlx::raw_sql(include_str!("../migrations/0001_sync.sql"))
            .execute(&self.pool)
            .await
            .map_err(|_| Error::Database)?;
        sqlx::raw_sql(include_str!("../migrations/0002_memory_skills.sql"))
            .execute(&self.pool)
            .await
            .map_err(|_| Error::Database)?;
        Ok(())
    }
    fn encrypt(&self, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        if plaintext.len() > MAX_IMPORT_BYTES {
            return Err(Error::InvalidInput);
        }
        let mut nonce = [0u8; NONCE];
        OsRng
            .try_fill_bytes(&mut nonce)
            .map_err(|_| Error::Crypto)?;
        let cipher =
            XChaCha20Poly1305::new_from_slice(self.key.as_ref()).map_err(|_| Error::Crypto)?;
        let ciphertext = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| Error::Crypto)?;
        let mut result = nonce.to_vec();
        result.extend_from_slice(&ciphertext);
        Ok(result)
    }
    fn decrypt(&self, aad: &[u8], ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, Error> {
        if ciphertext.len() < NONCE + 16 || ciphertext.len() > MAX_IMPORT_BYTES + NONCE + 16 {
            return Err(Error::Crypto);
        }
        let cipher =
            XChaCha20Poly1305::new_from_slice(self.key.as_ref()).map_err(|_| Error::Crypto)?;
        Ok(Zeroizing::new(
            cipher
                .decrypt(
                    XNonce::from_slice(&ciphertext[..NONCE]),
                    Payload {
                        msg: &ciphertext[NONCE..],
                        aad,
                    },
                )
                .map_err(|_| Error::Crypto)?,
        ))
    }
    fn decode_bundle(&self, aad: &[u8], ciphertext: &[u8]) -> Result<Bundle, Error> {
        let data = self.decrypt(aad, ciphertext)?;
        if data.starts_with(b"CHATBL01") {
            Bundle::decode(&data).map_err(|_| Error::Crypto)
        } else {
            let text = std::str::from_utf8(&data).map_err(|_| Error::Crypto)?;
            let tree = Conversation::from_json(text).map_err(|_| Error::Crypto)?;
            Bundle::new(tree, Default::default()).map_err(|_| Error::Crypto)
        }
    }

    pub async fn save_memory(
        &self,
        session: &str,
        storage: Storage,
        memory: &chat_core::memory::MemoryStore,
        expected_revision: Option<i64>,
    ) -> Result<i64, Error> {
        if storage != Storage::Synced || expected_revision.is_some_and(|r| r < 0) {
            return Err(Error::InvalidInput);
        }
        let (_, user) = self
            .auth
            .authenticate_session(session)
            .await
            .map_err(|_| Error::Authentication)?;
        let json = Zeroizing::new(memory.to_json().map_err(|_| Error::InvalidInput)?);
        let mut aad = b"chat-memory-v1:".to_vec();
        aad.extend_from_slice(user.as_bytes());
        let ciphertext = self.encrypt(&aad, json.as_bytes())?;
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let current = sqlx::query(
            "SELECT revision FROM stored_memories WHERE owner_id = $1 FOR UPDATE",
        )
        .bind(user)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        let next = match (current, expected_revision) {
            (None, None) => 0,
            (None, Some(_)) => return Err(Error::NotFound),
            (Some(row), Some(expected)) if row.get::<i64, _>("revision") == expected => {
                expected.checked_add(1).ok_or(Error::Conflict)?
            }
            (Some(_), _) => return Err(Error::Conflict),
        };
        sqlx::query(
            "INSERT INTO stored_memories (owner_id, revision, ciphertext) VALUES ($1, $2, $3) \
             ON CONFLICT (owner_id) DO UPDATE SET revision = EXCLUDED.revision, ciphertext = EXCLUDED.ciphertext, updated_at = clock_timestamp()",
        )
        .bind(user)
        .bind(next)
        .bind(ciphertext)
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(next)
    }

    pub async fn load_memory(
        &self,
        session: &str,
    ) -> Result<(i64, chat_core::memory::MemoryStore), Error> {
        let (_, user) = self
            .auth
            .authenticate_session(session)
            .await
            .map_err(|_| Error::Authentication)?;
        let row = sqlx::query(
            "SELECT revision, ciphertext FROM stored_memories WHERE owner_id = $1",
        )
        .bind(user)
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| Error::Database)?
        .ok_or(Error::NotFound)?;
        let revision: i64 = row.get("revision");
        let ciphertext: Vec<u8> = row.get("ciphertext");
        let mut aad = b"chat-memory-v1:".to_vec();
        aad.extend_from_slice(user.as_bytes());
        let plaintext = self.decrypt(&aad, &ciphertext)?;
        let text = std::str::from_utf8(&plaintext).map_err(|_| Error::Crypto)?;
        let memory = chat_core::memory::MemoryStore::from_json(user, text)
            .map_err(|_| Error::Crypto)?;
        Ok((revision, memory))
    }

    pub async fn save_skills(
        &self,
        session: &str,
        skills: &chat_core::skills::SkillLibrary,
        expected_revision: Option<i64>,
    ) -> Result<i64, Error> {
        if expected_revision.is_some_and(|r| r < 0) {
            return Err(Error::InvalidInput);
        }
        let (_, user) = self
            .auth
            .authenticate_session(session)
            .await
            .map_err(|_| Error::Authentication)?;
        let toml = Zeroizing::new(skills.to_toml().map_err(|_| Error::InvalidInput)?);
        let mut aad = b"chat-skills-v1:".to_vec();
        aad.extend_from_slice(user.as_bytes());
        let ciphertext = self.encrypt(&aad, toml.as_bytes())?;
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let current = sqlx::query(
            "SELECT revision FROM stored_skills WHERE owner_id = $1 FOR UPDATE",
        )
        .bind(user)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        let next = match (current, expected_revision) {
            (None, None) => 0,
            (None, Some(_)) => return Err(Error::NotFound),
            (Some(row), Some(expected)) if row.get::<i64, _>("revision") == expected => {
                expected.checked_add(1).ok_or(Error::Conflict)?
            }
            (Some(_), _) => return Err(Error::Conflict),
        };
        sqlx::query(
            "INSERT INTO stored_skills (owner_id, revision, ciphertext) VALUES ($1, $2, $3) \
             ON CONFLICT (owner_id) DO UPDATE SET revision = EXCLUDED.revision, ciphertext = EXCLUDED.ciphertext, updated_at = clock_timestamp()",
        )
        .bind(user)
        .bind(next)
        .bind(ciphertext)
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(next)
    }

    pub async fn load_skills(
        &self,
        session: &str,
    ) -> Result<(i64, chat_core::skills::SkillLibrary), Error> {
        let (_, user) = self
            .auth
            .authenticate_session(session)
            .await
            .map_err(|_| Error::Authentication)?;
        let row = sqlx::query(
            "SELECT revision, ciphertext FROM stored_skills WHERE owner_id = $1",
        )
        .bind(user)
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| Error::Database)?
        .ok_or(Error::NotFound)?;
        let revision: i64 = row.get("revision");
        let ciphertext: Vec<u8> = row.get("ciphertext");
        let mut aad = b"chat-skills-v1:".to_vec();
        aad.extend_from_slice(user.as_bytes());
        let plaintext = self.decrypt(&aad, &ciphertext)?;
        let toml = std::str::from_utf8(&plaintext).map_err(|_| Error::Crypto)?;
        let skills =
            chat_core::skills::SkillLibrary::from_toml(toml).map_err(|_| Error::Crypto)?;
        Ok((revision, skills))
    }

    /// Only synced conversations may reach this method; temporary/local data is
    /// rejected. The client must never send temporary data in the first place.
    pub async fn save(
        &self,
        session: &str,
        storage: Storage,
        conversation: &Conversation,
        expected_revision: Option<i64>,
    ) -> Result<i64, Error> {
        if conversation.attachments().next().is_some() {
            return Err(Error::InvalidInput);
        }
        let json = Zeroizing::new(conversation.to_json().map_err(|_| Error::InvalidInput)?);
        self.save_data(
            session,
            storage,
            conversation.id,
            json.as_bytes(),
            expected_revision,
            true,
        )
        .await
    }
    /// A complete CHATBL01 bundle is authenticated and atomically stored with
    /// its conversation; all attachments must match the tree exactly.
    pub async fn save_bundle(
        &self,
        session: &str,
        storage: Storage,
        id: Uuid,
        bytes: &[u8],
        expected_revision: Option<i64>,
    ) -> Result<i64, Error> {
        let bundle = Bundle::decode(bytes).map_err(|_| Error::InvalidInput)?;
        if bundle.conversation().id != id {
            return Err(Error::InvalidInput);
        }
        self.save_data(session, storage, id, bytes, expected_revision, false)
            .await
    }
    async fn save_data(
        &self,
        session: &str,
        storage: Storage,
        id: Uuid,
        data: &[u8],
        expected_revision: Option<i64>,
        text_only: bool,
    ) -> Result<i64, Error> {
        if storage != Storage::Synced || expected_revision.is_some_and(|n| n < 0) {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, owner) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        // Lock and inspect the old value before a legacy text-only overwrite so
        // that legacy clients cannot accidentally discard stored attachments.
        if text_only && let Some(expected) = expected_revision {
            let old = sqlx::query("SELECT revision,ciphertext FROM stored_conversations WHERE owner_id=$1 AND conversation_id=$2 FOR UPDATE")
                .bind(owner).bind(id).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?.ok_or(Error::Conflict)?;
            if old.get::<i64, _>(0) != expected {
                return Err(Error::Conflict);
            }
            let ciphertext: Vec<u8> = old.get(1);
            let previous = self.decode_bundle(&aad(b"conversation-v1", owner, id), &ciphertext)?;
            if previous.conversation().id != id {
                return Err(Error::Crypto);
            }
            if previous.conversation().attachments().next().is_some() {
                return Err(Error::Conflict);
            }
        }
        let encrypted = self.encrypt(&aad(b"conversation-v1", owner, id), data)?;
        let revision: Option<i64> = match expected_revision {
            None => sqlx::query_scalar("INSERT INTO stored_conversations (owner_id,conversation_id,revision,ciphertext) VALUES ($1,$2,0,$3) ON CONFLICT DO NOTHING RETURNING revision").bind(owner).bind(id).bind(encrypted).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?,
            Some(revision) => sqlx::query_scalar("UPDATE stored_conversations SET revision=revision+1,ciphertext=$1,updated_at=clock_timestamp() WHERE owner_id=$2 AND conversation_id=$3 AND revision=$4 AND revision < 9223372036854775807 RETURNING revision").bind(encrypted).bind(owner).bind(id).bind(revision).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?,
        };
        let revision = revision.ok_or(Error::Conflict)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(revision)
    }
    pub async fn list(&self, session: &str) -> Result<Vec<ConversationInfo>, Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, owner) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        let rows = sqlx::query("SELECT conversation_id,revision,floor(extract(epoch from updated_at))::bigint FROM stored_conversations WHERE owner_id=$1 ORDER BY updated_at DESC LIMIT 10000")
            .bind(owner).fetch_all(&mut *tx).await.map_err(|_| Error::Database)?;
        let items = rows
            .into_iter()
            .map(|row| ConversationInfo {
                id: row.get(0),
                revision: row.get(1),
                updated_unix: row.get(2),
            })
            .collect();
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(items)
    }

    pub async fn get(&self, session: &str, id: Uuid) -> Result<VersionedConversation, Error> {
        let result = self.get_bundle(session, id).await?;
        let bundle = Bundle::decode(&result.bytes).map_err(|_| Error::Crypto)?;
        if bundle.conversation().attachments().next().is_some() {
            return Err(Error::Conflict);
        }
        Ok(VersionedConversation {
            revision: result.revision,
            conversation: bundle.into_parts().0,
        })
    }
    /// Legacy text records are upgraded in memory into a zero-attachment bundle.
    pub async fn get_bundle(&self, session: &str, id: Uuid) -> Result<VersionedBundle, Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, owner) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        let row = sqlx::query("SELECT revision,ciphertext FROM stored_conversations WHERE owner_id=$1 AND conversation_id=$2").bind(owner).bind(id).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?.ok_or(Error::NotFound)?;
        let revision = row.get(0);
        let ciphertext: Vec<u8> = row.get(1);
        let bundle = self.decode_bundle(&aad(b"conversation-v1", owner, id), &ciphertext)?;
        if bundle.conversation().id != id {
            return Err(Error::Crypto);
        }
        let bytes = bundle.encode().map_err(|_| Error::Crypto)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(VersionedBundle { revision, bytes })
    }
    pub async fn delete(
        &self,
        session: &str,
        id: Uuid,
        expected_revision: i64,
    ) -> Result<(), Error> {
        if expected_revision < 0 {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, owner) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        let count = sqlx::query("DELETE FROM stored_conversations WHERE owner_id=$1 AND conversation_id=$2 AND revision=$3").bind(owner).bind(id).bind(expected_revision).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if count != 1 {
            return Err(Error::Conflict);
        }
        tx.commit().await.map_err(|_| Error::Database)
    }
    pub async fn create_share(
        &self,
        session: &str,
        conversation_id: Uuid,
        options: ShareOptions,
    ) -> Result<Share, Error> {
        if options.revision < 0 || !(60..=2_592_000).contains(&options.lifetime_seconds) {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, owner) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        let owner_generation: i64 =
            sqlx::query_scalar("SELECT share_generation FROM auth_users WHERE id=$1")
                .bind(owner)
                .fetch_one(&mut *tx)
                .await
                .map_err(|_| Error::Database)?;
        let row = sqlx::query("SELECT ciphertext FROM stored_conversations WHERE owner_id=$1 AND conversation_id=$2 AND revision=$3 FOR SHARE").bind(owner).bind(conversation_id).bind(options.revision).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?.ok_or(Error::Conflict)?;
        if let Some(recipient) = options.recipient {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM auth_users WHERE id=$1 AND state='active')",
            )
            .bind(recipient)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
            if !exists {
                return Err(Error::InvalidInput);
            }
        }
        let encrypted: Vec<u8> = row.get(0);
        let bundle =
            self.decode_bundle(&aad(b"conversation-v1", owner, conversation_id), &encrypted)?;
        if bundle.conversation().id != conversation_id {
            return Err(Error::Crypto);
        }
        let (conversation, mut attachments) = bundle.into_parts();
        let selected = match options.leaf {
            Some(leaf) => conversation
                .branch_snapshot(leaf)
                .map_err(|_| Error::InvalidInput)?,
            None => conversation,
        }
        .without_skills()
        .without_memory_permissions();
        let included: std::collections::BTreeSet<_> =
            selected.attachments().map(|(id, _, _)| id).collect();
        attachments.retain(|id, _| included.contains(id));
        let bytes = attachments
            .into_iter()
            .map(|(id, data)| (id, data.to_vec()))
            .collect();
        let snapshot = Bundle::new(selected, bytes)
            .and_then(|b| b.encode())
            .map_err(|_| Error::InvalidInput)?;
        let id = Uuid::new_v4();
        let ciphertext = self.encrypt(&aad(b"share-v1", owner, id), &snapshot)?;
        let mut raw = Zeroizing::new([0u8; 32]);
        OsRng
            .try_fill_bytes(raw.as_mut())
            .map_err(|_| Error::Crypto)?;
        let token = Zeroizing::new(URL_SAFE_NO_PAD.encode(raw.as_ref()));
        let digest = share_digest(&token)?;
        sqlx::query("INSERT INTO conversation_shares (id,owner_id,conversation_id,token_digest,recipient_id,ciphertext,expires_at,owner_generation) VALUES ($1,$2,$3,$4,$5,$6,clock_timestamp()+$7*interval '1 second',$8)")
            .bind(id).bind(owner).bind(conversation_id).bind(digest.as_slice()).bind(options.recipient).bind(ciphertext).bind(options.lifetime_seconds).bind(owner_generation).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(Share { id, token })
    }
    /// List active shares owned by the authenticated account, never their tokens.
    pub async fn list_active_shares(&self, session: &str) -> Result<SharePage, Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, owner) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        let mut rows = sqlx::query("SELECT s.id,s.conversation_id,s.recipient_id,floor(extract(epoch from s.expires_at))::bigint FROM conversation_shares s JOIN auth_users u ON u.id=s.owner_id WHERE s.owner_id=$1 AND s.owner_generation=u.share_generation AND s.revoked_at IS NULL AND s.expires_at > clock_timestamp() ORDER BY s.expires_at DESC,s.id LIMIT 501")
            .bind(owner).fetch_all(&mut *tx).await.map_err(|_| Error::Database)?;
        let truncated = rows.len() > 500;
        rows.truncate(500);
        let items = rows
            .into_iter()
            .map(|row| ShareInfo {
                id: row.get(0),
                conversation_id: row.get(1),
                recipient: row.get(2),
                expires_unix: row.get(3),
            })
            .collect();
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(SharePage { items, truncated })
    }
    pub async fn open_share(
        &self,
        token: &str,
        session: Option<&str>,
    ) -> Result<Conversation, Error> {
        let bytes = self.open_share_bundle(token, session).await?;
        let bundle = Bundle::decode(&bytes).map_err(|_| Error::Crypto)?;
        if bundle.conversation().attachments().next().is_some() {
            return Err(Error::Conflict);
        }
        Ok(bundle.into_parts().0)
    }
    /// Open a complete share snapshot. Legacy JSON shares are upgraded in memory.
    pub async fn open_share_bundle(
        &self,
        token: &str,
        session: Option<&str>,
    ) -> Result<Zeroizing<Vec<u8>>, Error> {
        let digest = share_digest(token).map_err(|_| Error::NotFound)?;
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        // If a session is supplied, acquire its lock first for a consistent
        // lock order with revocation and share creation.
        let viewer = if let Some(session) = session {
            Some(
                self.auth
                    .lock_session(&mut tx, session)
                    .await
                    .map_err(|_| Error::Authentication)?
                    .1,
            )
        } else {
            None
        };
        // The preliminary lookup grants no access. Lock the owner before the
        // share row so an account disable serializes with opening the snapshot.
        let owner: Option<Uuid> =
            sqlx::query_scalar("SELECT owner_id FROM conversation_shares WHERE token_digest=$1")
                .bind(digest.as_slice())
                .fetch_optional(&mut *tx)
                .await
                .map_err(|_| Error::Database)?;
        let owner = owner.ok_or(Error::NotFound)?;
        let generation: Option<i64> = sqlx::query_scalar(
            "SELECT share_generation FROM auth_users WHERE id=$1 AND state='active' FOR SHARE",
        )
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        let generation = generation.ok_or(Error::NotFound)?;
        // Check expiry after obtaining the share lock, since it may expire
        // while another transaction holds that lock.
        sqlx::query(
            "SELECT id FROM conversation_shares WHERE token_digest=$1 AND owner_id=$2 FOR SHARE",
        )
        .bind(digest.as_slice())
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        let row = sqlx::query("SELECT id,owner_id,recipient_id,ciphertext FROM conversation_shares WHERE token_digest=$1 AND owner_id=$2 AND owner_generation=$3 AND revoked_at IS NULL AND expires_at > clock_timestamp()")
            .bind(digest.as_slice()).bind(owner).bind(generation).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?.ok_or(Error::NotFound)?;
        let id: Uuid = row.get(0);
        let owner: Uuid = row.get(1);
        let recipient: Option<Uuid> = row.get(2);
        if recipient.is_some_and(|recipient| viewer != Some(recipient) && viewer != Some(owner)) {
            return Err(Error::NotFound);
        }
        let ciphertext: Vec<u8> = row.get(3);
        let bundle = self.decode_bundle(&aad(b"share-v1", owner, id), &ciphertext)?;
        let bytes = bundle.encode().map_err(|_| Error::Crypto)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(bytes)
    }
    pub async fn revoke_share(&self, session: &str, id: Uuid) -> Result<(), Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, owner) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        let count = sqlx::query("UPDATE conversation_shares SET revoked_at=clock_timestamp() WHERE id=$1 AND owner_id=$2 AND revoked_at IS NULL").bind(id).bind(owner).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if count != 1 {
            return Err(Error::NotFound);
        }
        tx.commit().await.map_err(|_| Error::Database)
    }
}
fn aad(domain: &[u8], owner: Uuid, item: Uuid) -> Vec<u8> {
    let mut bytes = domain.to_vec();
    bytes.extend_from_slice(owner.as_bytes());
    bytes.extend_from_slice(item.as_bytes());
    bytes
}
fn share_digest(token: &str) -> Result<[u8; 32], Error> {
    if token.len() != 43
        || URL_SAFE_NO_PAD
            .decode(token)
            .map_err(|_| Error::InvalidInput)?
            .len()
            != 32
    {
        return Err(Error::InvalidInput);
    }
    let mut hash = Sha256::new();
    hash.update(b"chat-share-token-v1:");
    hash.update(token.as_bytes());
    Ok(hash.finalize().into())
}

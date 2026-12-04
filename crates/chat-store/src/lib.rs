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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DreamConfigRecord {
    pub owner_id: Uuid,
    pub enabled: bool,
    pub interval_seconds: i64,
    pub next_due_unix: Option<i64>,
    pub last_run_unix: Option<i64>,
}

const DEFAULT_DREAM_INTERVAL_SECONDS: i64 = 86_400;
const MIN_DREAM_INTERVAL_SECONDS: i64 = 60;
const MAX_DREAM_INTERVAL_SECONDS: i64 = 31_536_000;

#[derive(Clone, Copy)]
enum OwnerBlobKind {
    Memory,
    Skills,
}

impl OwnerBlobKind {
    fn table(self) -> &'static str {
        match self {
            Self::Memory => "stored_memories",
            Self::Skills => "stored_skills",
        }
    }

    fn aad_prefix(self) -> &'static [u8] {
        match self {
            Self::Memory => b"chat-memory-v1:",
            Self::Skills => b"chat-skills-v1:",
        }
    }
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
        sqlx::raw_sql(include_str!("../migrations/0003_dream_config.sql"))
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

    fn owner_aad(kind: OwnerBlobKind, owner: Uuid) -> Vec<u8> {
        let mut aad = kind.aad_prefix().to_vec();
        aad.extend_from_slice(owner.as_bytes());
        aad
    }

    async fn save_owner_blob_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        kind: OwnerBlobKind,
        owner: Uuid,
        plaintext: &[u8],
        expected_revision: Option<i64>,
    ) -> Result<i64, Error> {
        let table = kind.table();
        let ciphertext = self.encrypt(&Self::owner_aad(kind, owner), plaintext)?;
        let select_sql = format!("SELECT revision FROM {table} WHERE owner_id = $1 FOR UPDATE");
        let current = sqlx::query(&select_sql)
            .bind(owner)
            .fetch_optional(&mut **tx)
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
        let upsert_sql = format!(
            "INSERT INTO {table} (owner_id, revision, ciphertext) VALUES ($1, $2, $3) \
             ON CONFLICT (owner_id) DO UPDATE SET revision = EXCLUDED.revision, ciphertext = EXCLUDED.ciphertext, updated_at = clock_timestamp()"
        );
        sqlx::query(&upsert_sql)
            .bind(owner)
            .bind(next)
            .bind(ciphertext)
            .execute(&mut **tx)
            .await
            .map_err(|_| Error::Database)?;
        Ok(next)
    }

    async fn load_owner_blob_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        kind: OwnerBlobKind,
        owner: Uuid,
    ) -> Result<(i64, Zeroizing<Vec<u8>>), Error> {
        let table = kind.table();
        let select_sql = format!("SELECT revision, ciphertext FROM {table} WHERE owner_id = $1");
        let row = sqlx::query(&select_sql)
            .bind(owner)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| Error::Database)?
            .ok_or(Error::NotFound)?;
        let revision: i64 = row.get("revision");
        let ciphertext: Vec<u8> = row.get("ciphertext");
        let plaintext = self.decrypt(&Self::owner_aad(kind, owner), &ciphertext)?;
        Ok((revision, plaintext))
    }

    async fn delete_owner_blob(
        &self,
        session: &str,
        kind: OwnerBlobKind,
        expected_revision: Option<i64>,
    ) -> Result<(), Error> {
        if expected_revision.is_some_and(|r| r < 0) {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, owner) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        let table = kind.table();
        let select_sql = format!("SELECT revision FROM {table} WHERE owner_id = $1 FOR UPDATE");
        let current = sqlx::query(&select_sql)
            .bind(owner)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Error::Database)?
            .ok_or(Error::NotFound)?;
        if let Some(expected) = expected_revision
            && current.get::<i64, _>("revision") != expected
        {
            return Err(Error::Conflict);
        }
        let delete_sql = format!("DELETE FROM {table} WHERE owner_id = $1");
        let removed = sqlx::query(&delete_sql)
            .bind(owner)
            .execute(&mut *tx)
            .await
            .map_err(|_| Error::Database)?
            .rows_affected();
        if removed != 1 {
            return Err(Error::NotFound);
        }
        tx.commit().await.map_err(|_| Error::Database)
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
        let json = Zeroizing::new(memory.to_json().map_err(|_| Error::InvalidInput)?);
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        chat_core::memory::MemoryStore::from_json(user, &json).map_err(|_| Error::InvalidInput)?;
        let next = self
            .save_owner_blob_in_tx(
                &mut tx,
                OwnerBlobKind::Memory,
                user,
                json.as_bytes(),
                expected_revision,
            )
            .await?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(next)
    }

    pub async fn load_memory(
        &self,
        session: &str,
    ) -> Result<(i64, chat_core::memory::MemoryStore), Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        let (revision, plaintext) = self
            .load_owner_blob_in_tx(&mut tx, OwnerBlobKind::Memory, user)
            .await?;
        let text = std::str::from_utf8(&plaintext).map_err(|_| Error::Crypto)?;
        let memory = chat_core::memory::MemoryStore::from_json(user, text)
            .map_err(|_| Error::Crypto)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok((revision, memory))
    }

    pub async fn delete_memory(
        &self,
        session: &str,
        expected_revision: Option<i64>,
    ) -> Result<(), Error> {
        self.delete_owner_blob(session, OwnerBlobKind::Memory, expected_revision)
            .await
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
        let toml = Zeroizing::new(skills.to_toml().map_err(|_| Error::InvalidInput)?);
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        let next = self
            .save_owner_blob_in_tx(
                &mut tx,
                OwnerBlobKind::Skills,
                user,
                toml.as_bytes(),
                expected_revision,
            )
            .await?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(next)
    }

    pub async fn load_skills(
        &self,
        session: &str,
    ) -> Result<(i64, chat_core::skills::SkillLibrary), Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        let (revision, plaintext) = self
            .load_owner_blob_in_tx(&mut tx, OwnerBlobKind::Skills, user)
            .await?;
        let toml = std::str::from_utf8(&plaintext).map_err(|_| Error::Crypto)?;
        let skills =
            chat_core::skills::SkillLibrary::from_toml(toml).map_err(|_| Error::Crypto)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok((revision, skills))
    }

    pub async fn delete_skills(
        &self,
        session: &str,
        expected_revision: Option<i64>,
    ) -> Result<(), Error> {
        self.delete_owner_blob(session, OwnerBlobKind::Skills, expected_revision)
            .await
    }

    pub async fn get_dream_config(&self, session: &str) -> Result<DreamConfigRecord, Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, owner) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        let row = sqlx::query(
            "SELECT owner_id, enabled, interval_seconds,
                    floor(extract(epoch from next_due_at))::bigint AS next_due_unix,
                    floor(extract(epoch from last_run_at))::bigint AS last_run_unix
             FROM stored_dream_config
             WHERE owner_id = $1",
        )
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(match row {
            Some(row) => dream_config_from_row(&row),
            None => DreamConfigRecord {
                owner_id: owner,
                enabled: false,
                interval_seconds: DEFAULT_DREAM_INTERVAL_SECONDS,
                next_due_unix: None,
                last_run_unix: None,
            },
        })
    }

    pub async fn set_dream_config(
        &self,
        session: &str,
        enabled: bool,
        interval_seconds: i64,
    ) -> Result<DreamConfigRecord, Error> {
        if !(MIN_DREAM_INTERVAL_SECONDS..=MAX_DREAM_INTERVAL_SECONDS).contains(&interval_seconds) {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, owner) = self
            .auth
            .lock_session(&mut tx, session)
            .await
            .map_err(|_| Error::Authentication)?;
        let row = sqlx::query(
            "INSERT INTO stored_dream_config (owner_id, enabled, interval_seconds, next_due_at, last_run_at)
             VALUES (
                 $1,
                 $2,
                 $3,
                 CASE WHEN $2 THEN clock_timestamp() + ($3 * interval '1 second') ELSE NULL END,
                 NULL
             )
             ON CONFLICT (owner_id) DO UPDATE SET
                 enabled = EXCLUDED.enabled,
                 interval_seconds = EXCLUDED.interval_seconds,
                 next_due_at = CASE
                     WHEN EXCLUDED.enabled THEN
                         CASE
                             WHEN stored_dream_config.enabled THEN
                                 COALESCE(stored_dream_config.last_run_at, clock_timestamp()) + ($3 * interval '1 second')
                             ELSE
                                 clock_timestamp() + ($3 * interval '1 second')
                         END
                     ELSE NULL
                 END
             RETURNING owner_id, enabled, interval_seconds,
                 floor(extract(epoch from next_due_at))::bigint AS next_due_unix,
                 floor(extract(epoch from last_run_at))::bigint AS last_run_unix",
        )
        .bind(owner)
        .bind(enabled)
        .bind(interval_seconds)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(dream_config_from_row(&row))
    }

    /// System/internal worker helper: list active owners whose dreaming run is currently due.
    pub async fn list_due_dream_owners(&self, limit: i64) -> Result<Vec<DreamConfigRecord>, Error> {
        if !(1..=1000).contains(&limit) {
            return Err(Error::InvalidInput);
        }
        let rows = sqlx::query(
            "SELECT d.owner_id, d.enabled, d.interval_seconds,
                    floor(extract(epoch from d.next_due_at))::bigint AS next_due_unix,
                    floor(extract(epoch from d.last_run_at))::bigint AS last_run_unix
             FROM stored_dream_config d
             JOIN auth_users u ON u.id = d.owner_id
             WHERE u.state = 'active'
               AND d.enabled = true
               AND d.next_due_at IS NOT NULL
               AND d.next_due_at <= clock_timestamp()
             ORDER BY d.next_due_at ASC, d.owner_id ASC
             LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|_| Error::Database)?;
        Ok(rows.iter().map(dream_config_from_row).collect())
    }

    /// System/internal worker helper: record completion of a dreaming run and
    /// advance `next_due_at` if dreaming remains enabled.
    pub async fn mark_dream_completed(&self, owner_id: Uuid) -> Result<DreamConfigRecord, Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let row = sqlx::query(
            "UPDATE stored_dream_config
             SET last_run_at = clock_timestamp(),
                 next_due_at = CASE
                     WHEN enabled THEN clock_timestamp() + (interval_seconds * interval '1 second')
                     ELSE NULL
                 END
             WHERE owner_id = $1
             RETURNING owner_id, enabled, interval_seconds,
                 floor(extract(epoch from next_due_at))::bigint AS next_due_unix,
                 floor(extract(epoch from last_run_at))::bigint AS last_run_unix",
        )
        .bind(owner_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?
        .ok_or(Error::NotFound)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(dream_config_from_row(&row))
    }

    /// System/internal worker helper: load an active owner's encrypted memory store.
    pub async fn load_memory_for_owner_internal(
        &self,
        owner_id: Uuid,
    ) -> Result<(i64, chat_core::memory::MemoryStore), Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let active: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM auth_users WHERE id = $1 AND state = 'active' FOR SHARE",
        )
        .bind(owner_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        if active.is_none() {
            return Err(Error::NotFound);
        }
        let (revision, plaintext) = self
            .load_owner_blob_in_tx(&mut tx, OwnerBlobKind::Memory, owner_id)
            .await?;
        let text = std::str::from_utf8(&plaintext).map_err(|_| Error::Crypto)?;
        let memory = chat_core::memory::MemoryStore::from_json(owner_id, text)
            .map_err(|_| Error::Crypto)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok((revision, memory))
    }

    /// System/internal worker helper: atomically save an active owner's updated memory store.
    pub async fn save_memory_for_owner_internal(
        &self,
        owner_id: Uuid,
        memory: &chat_core::memory::MemoryStore,
        expected_revision: Option<i64>,
    ) -> Result<i64, Error> {
        if expected_revision.is_some_and(|r| r < 0) {
            return Err(Error::InvalidInput);
        }
        let json = Zeroizing::new(memory.to_json().map_err(|_| Error::InvalidInput)?);
        chat_core::memory::MemoryStore::from_json(owner_id, &json)
            .map_err(|_| Error::InvalidInput)?;
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let active: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM auth_users WHERE id = $1 AND state = 'active' FOR SHARE",
        )
        .bind(owner_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        if active.is_none() {
            return Err(Error::NotFound);
        }
        let next = self
            .save_owner_blob_in_tx(
                &mut tx,
                OwnerBlobKind::Memory,
                owner_id,
                json.as_bytes(),
                expected_revision,
            )
            .await?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(next)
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
fn dream_config_from_row(row: &sqlx::postgres::PgRow) -> DreamConfigRecord {
    DreamConfigRecord {
        owner_id: row.get("owner_id"),
        enabled: row.get("enabled"),
        interval_seconds: row.get("interval_seconds"),
        next_due_unix: row.get("next_due_unix"),
        last_run_unix: row.get("last_run_unix"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn validation_rejects_invalid_revisions_intervals_and_limits_before_db() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
            .unwrap();
        let auth = Registration::new(pool.clone(), [1u8; 32]);
        let store = Store::new(pool, auth, [2u8; 32]);

        assert_eq!(
            store.delete_memory("tok", Some(-1)).await,
            Err(Error::InvalidInput)
        );
        assert_eq!(
            store.delete_skills("tok", Some(-1)).await,
            Err(Error::InvalidInput)
        );
        assert_eq!(
            store.set_dream_config("tok", true, 59).await.err(),
            Some(Error::InvalidInput)
        );
        assert_eq!(
            store.set_dream_config("tok", true, 31_536_001).await.err(),
            Some(Error::InvalidInput)
        );
        assert_eq!(
            store.list_due_dream_owners(0).await.err(),
            Some(Error::InvalidInput)
        );
        assert_eq!(
            store.list_due_dream_owners(1001).await.err(),
            Some(Error::InvalidInput)
        );
    }
}

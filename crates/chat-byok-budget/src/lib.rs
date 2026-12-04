//! Durable, conservative BYOK reservation primitive for native clients.
//!
//! This is not a spending guarantee until every billable request reserves a
//! verified upper bound before network I/O. It cannot police other applications,
//! devices, provider billing changes, local database rollback, or direct API use.
//! No prompt, conversation ID, key, or provider response is stored here.
pub mod dreaming;

use sqlx::{
    Row, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidAmount,
    InvalidTask,
    InvalidPath,
    MissingLimit,
    LimitExceeded,
    Duplicate,
    MissingReservation,
    ConflictingSettlement,
    PolicyChanged,
    RequestActive,
    Database,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}
#[derive(Debug, PartialEq, Eq)]
pub struct Balance {
    pub limit_microusd: i64,
    pub committed_microusd: i64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoBudgetStatus {
    pub enabled: bool,
    pub limit_microusd: i64,
    pub spent_microusd: i64,
    pub reserved_microusd: i64,
    pub period_days: u32,
    pub period_start_unix: i64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoSpendTicket {
    pub request_id: Uuid,
    pub estimated_microusd: i64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub request_id: Uuid,
    pub maximum_microusd: i64,
    pub created_unix: Option<i64>,
}
#[derive(Debug, Clone)]
pub struct ReservationPage {
    pub items: Vec<Reservation>,
    pub next: Option<Uuid>,
}
#[derive(Clone)]
pub struct Ledger {
    pool: SqlitePool,
    lock_directory: PathBuf,
}
/// Keeps the OS lock until the network operation has stopped or this value is dropped.
pub struct RequestLease {
    _file: std::fs::File,
}
fn validate_task(task: &str) -> Result<(), Error> {
    if task.is_empty()
        || task.len() > 64
        || !task
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
    {
        return Err(Error::InvalidTask);
    }
    Ok(())
}
impl Ledger {
    /// `path` must be in an existing private directory controlled by the user.
    /// This does not defend against a malicious local user replacing that directory
    /// or rolling back its files. The ledger contains accounting metadata in cleartext.
    pub async fn open(path: &Path) -> Result<Self, Error> {
        if !path.is_absolute() || path.file_name().is_none() {
            return Err(Error::InvalidPath);
        }
        let parent = path.parent().ok_or(Error::InvalidPath)?;
        if !parent.is_dir() {
            return Err(Error::InvalidPath);
        }
        let lock_directory = parent.join(format!(
            "{}.locks",
            path.file_name()
                .ok_or(Error::InvalidPath)?
                .to_string_lossy()
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&lock_directory) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(Error::Database),
        }
        let lock_meta =
            std::fs::symlink_metadata(&lock_directory).map_err(|_| Error::InvalidPath)?;
        if !lock_meta.file_type().is_dir() {
            return Err(Error::InvalidPath);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if lock_meta.permissions().mode() & 0o077 != 0 {
                return Err(Error::InvalidPath);
            }
        }
        let mut create = std::fs::OpenOptions::new();
        create.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            create.mode(0o600);
        }
        match create.open(path) {
            Ok(file) => {
                file.sync_all().map_err(|_| Error::Database)?;
                #[cfg(unix)]
                std::fs::File::open(parent)
                    .and_then(|directory| directory.sync_all())
                    .map_err(|_| Error::Database)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = std::fs::symlink_metadata(path).map_err(|_| Error::InvalidPath)?;
                if !meta.file_type().is_file() {
                    return Err(Error::InvalidPath);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if meta.permissions().mode() & 0o077 != 0 {
                        return Err(Error::InvalidPath);
                    }
                }
            }
            Err(_) => return Err(Error::Database),
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(false)
            .journal_mode(SqliteJournalMode::Delete)
            .synchronous(SqliteSynchronous::Full)
            .busy_timeout(Duration::from_secs(10));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .map_err(|_| Error::Database)?;
        sqlx::query("CREATE TABLE IF NOT EXISTS budget (id INTEGER PRIMARY KEY CHECK(id=1), limit_micro INTEGER NOT NULL CHECK(limit_micro>=0), committed_micro INTEGER NOT NULL CHECK(committed_micro>=0))").execute(&pool).await.map_err(|_| Error::Database)?;
        sqlx::query("CREATE TABLE IF NOT EXISTS reservations (request_id TEXT PRIMARY KEY NOT NULL, maximum_micro INTEGER NOT NULL CHECK(maximum_micro>0))").execute(&pool).await.map_err(|_| Error::Database)?;
        sqlx::query("CREATE TABLE IF NOT EXISTS image_policy (id INTEGER PRIMARY KEY CHECK(id=1), maximum_micro INTEGER NOT NULL CHECK(maximum_micro>0))").execute(&pool).await.map_err(|_| Error::Database)?;
        sqlx::query("CREATE TABLE IF NOT EXISTS task_policies (task TEXT PRIMARY KEY NOT NULL, maximum_micro INTEGER NOT NULL CHECK(maximum_micro>0))").execute(&pool).await.map_err(|_| Error::Database)?;
        sqlx::query("CREATE TABLE IF NOT EXISTS settlements (request_id TEXT PRIMARY KEY NOT NULL, actual_micro INTEGER NOT NULL CHECK(actual_micro>=0))").execute(&pool).await.map_err(|_| Error::Database)?;
        sqlx::query("CREATE TABLE IF NOT EXISTS reservation_meta (request_id TEXT PRIMARY KEY NOT NULL, created_unix INTEGER NOT NULL)").execute(&pool).await.map_err(|_| Error::Database)?;
        sqlx::query("CREATE TABLE IF NOT EXISTS auto_budget (id INTEGER PRIMARY KEY CHECK(id=1), enabled INTEGER NOT NULL DEFAULT 0, limit_micro INTEGER NOT NULL DEFAULT 0 CHECK(limit_micro>=0), spent_micro INTEGER NOT NULL DEFAULT 0 CHECK(spent_micro>=0), reserved_micro INTEGER NOT NULL DEFAULT 0 CHECK(reserved_micro>=0), period_days INTEGER NOT NULL DEFAULT 30 CHECK(period_days>=0), period_start_unix INTEGER NOT NULL DEFAULT 0)").execute(&pool).await.map_err(|_| Error::Database)?;
        sqlx::query("CREATE TABLE IF NOT EXISTS auto_reservations (request_id TEXT PRIMARY KEY NOT NULL, task TEXT NOT NULL, estimated_micro INTEGER NOT NULL CHECK(estimated_micro>=0), created_unix INTEGER NOT NULL, state TEXT NOT NULL CHECK(state IN ('reserved','settled','released')), actual_micro INTEGER)").execute(&pool).await.map_err(|_| Error::Database)?;
        Ok(Self {
            pool,
            lock_directory,
        })
    }
    fn remove_lock_file(&self, id: Uuid) {
        let path = self.lock_directory.join(format!("{id}.lock"));
        let _ = std::fs::remove_file(path);
    }
    /// Acquire before reserving, and keep the returned lease alive through the
    /// entire network operation. Locks are advisory and do not constrain other
    /// applications that ignore them. Never remove lock files while in use.
    pub fn acquire_request_lease(&self, id: Uuid) -> Result<RequestLease, Error> {
        let path = self.lock_directory.join(format!("{id}.lock"));
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata = std::fs::symlink_metadata(&path).map_err(|_| Error::InvalidPath)?;
                if !metadata.file_type().is_file() {
                    return Err(Error::InvalidPath);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if metadata.permissions().mode() & 0o077 != 0 {
                        return Err(Error::InvalidPath);
                    }
                }
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .map_err(|_| Error::Database)?
            }
            Err(_) => return Err(Error::Database),
        };
        match file.try_lock() {
            Ok(()) => Ok(RequestLease { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => Err(Error::RequestActive),
            Err(std::fs::TryLockError::Error(_)) => Err(Error::Database),
        }
    }
    /// Explicit local configuration. Lowering a limit below committed amounts
    /// is permitted and blocks new requests until the limit is raised.
    pub async fn set_limit(&self, limit_microusd: i64) -> Result<(), Error> {
        if limit_microusd < 0 {
            return Err(Error::InvalidAmount);
        }
        sqlx::query("INSERT INTO budget (id,limit_micro,committed_micro) VALUES (1,?,0) ON CONFLICT(id) DO UPDATE SET limit_micro=excluded.limit_micro").bind(limit_microusd).execute(&self.pool).await.map_err(|_| Error::Database)?;
        Ok(())
    }
    pub async fn balance(&self) -> Result<Balance, Error> {
        let row = sqlx::query("SELECT limit_micro,committed_micro FROM budget WHERE id=1")
            .fetch_optional(&self.pool)
            .await
            .map_err(|_| Error::Database)?
            .ok_or(Error::MissingLimit)?;
        Ok(Balance {
            limit_microusd: row.get(0),
            committed_microusd: row.get(1),
        })
    }
    /// Atomically configure the local limit and user-verified image request bound.
    pub async fn configure_images(&self, limit: i64, maximum: i64) -> Result<(), Error> {
        if limit < 0 || maximum <= 0 {
            return Err(Error::InvalidAmount);
        }
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        sqlx::query("INSERT INTO budget (id,limit_micro,committed_micro) VALUES (1,?,0) ON CONFLICT(id) DO UPDATE SET limit_micro=excluded.limit_micro").bind(limit).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        sqlx::query("INSERT INTO image_policy (id,maximum_micro) VALUES (1,?) ON CONFLICT(id) DO UPDATE SET maximum_micro=excluded.maximum_micro").bind(maximum).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(())
    }
    pub async fn image_settings(&self) -> Result<(Balance, i64), Error> {
        let row = sqlx::query("SELECT budget.limit_micro,budget.committed_micro,image_policy.maximum_micro FROM budget JOIN image_policy ON budget.id=image_policy.id WHERE budget.id=1")
            .fetch_optional(&self.pool).await.map_err(|_| Error::Database)?.ok_or(Error::MissingLimit)?;
        Ok((
            Balance {
                limit_microusd: row.get(0),
                committed_microusd: row.get(1),
            },
            row.get(2),
        ))
    }
    /// Configure an explicit application task under the same total budget as images.
    pub async fn configure_task(&self, task: &str, limit: i64, maximum: i64) -> Result<(), Error> {
        validate_task(task)?;
        if limit < 0 || maximum <= 0 {
            return Err(Error::InvalidAmount);
        }
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        sqlx::query("INSERT INTO budget (id,limit_micro,committed_micro) VALUES (1,?,0) ON CONFLICT(id) DO UPDATE SET limit_micro=excluded.limit_micro").bind(limit).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        sqlx::query("INSERT INTO task_policies (task,maximum_micro) VALUES (?,?) ON CONFLICT(task) DO UPDATE SET maximum_micro=excluded.maximum_micro").bind(task).bind(maximum).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(())
    }
    pub async fn task_settings(&self, task: &str) -> Result<(Balance, i64), Error> {
        validate_task(task)?;
        let row = sqlx::query("SELECT budget.limit_micro,budget.committed_micro,task_policies.maximum_micro FROM budget JOIN task_policies ON budget.id=1 WHERE task_policies.task=?")
            .bind(task).fetch_optional(&self.pool).await.map_err(|_| Error::Database)?.ok_or(Error::MissingLimit)?;
        Ok((
            Balance {
                limit_microusd: row.get(0),
                committed_microusd: row.get(1),
            },
            row.get(2),
        ))
    }
    /// Reserve an entire task, including any tool rounds, under the displayed
    /// limit and upper bound. The caller must verify that bound covers all calls.
    pub async fn reserve_task_checked(
        &self,
        task: &str,
        id: Uuid,
        expected_limit: i64,
        expected_maximum: i64,
    ) -> Result<i64, Error> {
        validate_task(task)?;
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let inserted = sqlx::query("INSERT INTO reservations (request_id,maximum_micro) SELECT ?,maximum_micro FROM task_policies WHERE task=? ON CONFLICT(request_id) DO NOTHING").bind(id.to_string()).bind(task).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if inserted != 1 {
            let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_policies WHERE task=?")
                .bind(task)
                .fetch_one(&mut *tx)
                .await
                .map_err(|_| Error::Database)?;
            tx.rollback().await.map_err(|_| Error::Database)?;
            return Err(if exists == 0 {
                Error::MissingLimit
            } else {
                Error::Duplicate
            });
        }
        let current: Option<(i64, i64)> = sqlx::query_as("SELECT budget.limit_micro,task_policies.maximum_micro FROM budget JOIN task_policies ON budget.id=1 WHERE task_policies.task=?").bind(task).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?;
        if current != Some((expected_limit, expected_maximum)) {
            tx.rollback().await.map_err(|_| Error::Database)?;
            return Err(Error::PolicyChanged);
        }
        let updated = sqlx::query("UPDATE budget SET committed_micro=committed_micro+? WHERE id=1 AND limit_micro>=? AND committed_micro<=limit_micro-?").bind(expected_maximum).bind(expected_maximum).bind(expected_maximum).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if updated != 1 {
            tx.rollback().await.map_err(|_| Error::Database)?;
            return Err(Error::LimitExceeded);
        }
        sqlx::query("INSERT INTO reservation_meta (request_id,created_unix) VALUES (?, CAST(strftime('%s','now') AS INTEGER))").bind(id.to_string()).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(expected_maximum)
    }
    /// Reads the bound and reserves under the same SQLite write transaction.
    pub async fn reserve_image(&self, request_id: Uuid) -> Result<i64, Error> {
        self.reserve_image_inner(request_id, None).await
    }
    /// Reject a request if another client changed the limit or bound after the
    /// caller displayed them for explicit confirmation.
    pub async fn reserve_image_checked(
        &self,
        request_id: Uuid,
        expected_limit: i64,
        expected_maximum: i64,
    ) -> Result<i64, Error> {
        self.reserve_image_inner(request_id, Some((expected_limit, expected_maximum)))
            .await
    }
    async fn reserve_image_inner(
        &self,
        request_id: Uuid,
        expected: Option<(i64, i64)>,
    ) -> Result<i64, Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let inserted = sqlx::query("INSERT INTO reservations (request_id,maximum_micro) SELECT ?,maximum_micro FROM image_policy WHERE id=1 ON CONFLICT(request_id) DO NOTHING").bind(request_id.to_string()).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if inserted != 1 {
            let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM image_policy WHERE id=1")
                .fetch_one(&mut *tx)
                .await
                .map_err(|_| Error::Database)?;
            tx.rollback().await.map_err(|_| Error::Database)?;
            return Err(if exists == 0 {
                Error::MissingLimit
            } else {
                Error::Duplicate
            });
        }
        if let Some((limit, maximum)) = expected {
            let current: Option<(i64, i64)> = sqlx::query_as("SELECT budget.limit_micro,image_policy.maximum_micro FROM budget JOIN image_policy ON budget.id=image_policy.id WHERE budget.id=1").fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?;
            if current != Some((limit, maximum)) {
                tx.rollback().await.map_err(|_| Error::Database)?;
                return Err(Error::PolicyChanged);
            }
        }
        let maximum: i64 =
            sqlx::query_scalar("SELECT maximum_micro FROM reservations WHERE request_id=?")
                .bind(request_id.to_string())
                .fetch_one(&mut *tx)
                .await
                .map_err(|_| Error::Database)?;
        let updated = sqlx::query("UPDATE budget SET committed_micro=committed_micro+? WHERE id=1 AND limit_micro>=? AND committed_micro<=limit_micro-?").bind(maximum).bind(maximum).bind(maximum).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if updated != 1 {
            tx.rollback().await.map_err(|_| Error::Database)?;
            return Err(Error::LimitExceeded);
        }
        sqlx::query("INSERT INTO reservation_meta (request_id,created_unix) VALUES (?, CAST(strftime('%s','now') AS INTEGER))").bind(request_id.to_string()).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(maximum)
    }
    /// Atomically commits a unique request's conservative maximum *before* any
    /// network I/O. A sent request is never automatically released, even on
    /// cancellation or error. This intentionally overcounts until reconciliation
    /// is implemented; callers must not reuse a request ID for another call.
    pub async fn reserve(&self, request_id: Uuid, maximum_microusd: i64) -> Result<(), Error> {
        if maximum_microusd <= 0 {
            return Err(Error::InvalidAmount);
        }
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let inserted = sqlx::query("INSERT INTO reservations (request_id,maximum_micro) VALUES (?,?) ON CONFLICT(request_id) DO NOTHING").bind(request_id.to_string()).bind(maximum_microusd).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if inserted != 1 {
            tx.rollback().await.map_err(|_| Error::Database)?;
            return Err(Error::Duplicate);
        }
        let updated = sqlx::query("UPDATE budget SET committed_micro=committed_micro+? WHERE id=1 AND limit_micro>=? AND committed_micro<=limit_micro-?").bind(maximum_microusd).bind(maximum_microusd).bind(maximum_microusd).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if updated != 1 {
            let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM budget WHERE id=1")
                .fetch_one(&mut *tx)
                .await
                .map_err(|_| Error::Database)?;
            tx.rollback().await.map_err(|_| Error::Database)?;
            return Err(if exists == 0 {
                Error::MissingLimit
            } else {
                Error::LimitExceeded
            });
        }
        sqlx::query("INSERT INTO reservation_meta (request_id,created_unix) VALUES (?, CAST(strftime('%s','now') AS INTEGER))").bind(request_id.to_string()).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(())
    }
    /// Ordered by request UUID, not time; concurrent inserts may require refreshing.
    pub async fn unsettled(
        &self,
        after: Option<Uuid>,
        limit: u32,
    ) -> Result<ReservationPage, Error> {
        if !(1..=100).contains(&limit) {
            return Err(Error::InvalidAmount);
        }
        let rows = sqlx::query("SELECT r.request_id,r.maximum_micro,m.created_unix FROM reservations r LEFT JOIN reservation_meta m ON r.request_id=m.request_id LEFT JOIN settlements s ON r.request_id=s.request_id WHERE s.request_id IS NULL AND r.request_id>? ORDER BY r.request_id LIMIT ?")
            .bind(after.map(|id| id.to_string()).unwrap_or_default()).bind(i64::from(limit) + 1).fetch_all(&self.pool).await.map_err(|_| Error::Database)?;
        let more = rows.len() > limit as usize;
        let mut items = Vec::new();
        for row in rows.into_iter().take(limit as usize) {
            let id: String = row.try_get(0).map_err(|_| Error::Database)?;
            items.push(Reservation {
                request_id: Uuid::parse_str(&id).map_err(|_| Error::Database)?,
                maximum_microusd: row.try_get(1).map_err(|_| Error::Database)?,
                created_unix: row.try_get(2).map_err(|_| Error::Database)?,
            });
        }
        let next = if more {
            items.last().map(|item| item.request_id)
        } else {
            None
        };
        Ok(ReservationPage { items, next })
    }
    /// Record a manually verified final charge. Never infer zero from failure or
    /// cancellation. Actual cost can exceed the reservation and block future use.
    /// Repeating the same settlement is idempotent; conflicting values fail.
    pub async fn settle(&self, id: Uuid, actual: i64) -> Result<(), Error> {
        if actual < 0 {
            return Err(Error::InvalidAmount);
        }
        let lease = self.acquire_request_lease(id)?;
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let inserted = sqlx::query("INSERT INTO settlements (request_id,actual_micro) SELECT request_id,? FROM reservations WHERE request_id=? ON CONFLICT(request_id) DO NOTHING").bind(actual).bind(id.to_string()).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if inserted == 0 {
            let previous: Option<i64> =
                sqlx::query_scalar("SELECT actual_micro FROM settlements WHERE request_id=?")
                    .bind(id.to_string())
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|_| Error::Database)?;
            tx.rollback().await.map_err(|_| Error::Database)?;
            return match previous {
                Some(value) if value == actual => Ok(()),
                Some(_) => Err(Error::ConflictingSettlement),
                None => Err(Error::MissingReservation),
            };
        }
        let maximum: i64 =
            sqlx::query_scalar("SELECT maximum_micro FROM reservations WHERE request_id=?")
                .bind(id.to_string())
                .fetch_one(&mut *tx)
                .await
                .map_err(|_| Error::Database)?;
        let updated = sqlx::query("UPDATE budget SET committed_micro=committed_micro-?+? WHERE id=1 AND committed_micro>=? AND committed_micro-?<=9223372036854775807-?").bind(maximum).bind(actual).bind(maximum).bind(maximum).bind(actual).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if updated != 1 {
            tx.rollback().await.map_err(|_| Error::Database)?;
            return Err(Error::InvalidAmount);
        }
        tx.commit().await.map_err(|_| Error::Database)?;
        drop(lease);
        self.remove_lock_file(id);
        Ok(())
    }

    /// Read automatic USD cap and cumulative/period spend. Never blocks if unconfigured.
    pub async fn auto_policy(&self, now_unix: i64) -> Result<AutoBudgetStatus, Error> {
        let row: Option<(i64, i64, i64, i64, i64, i64)> = sqlx::query_as(
            "SELECT enabled, limit_micro, spent_micro, reserved_micro, period_days, period_start_unix FROM auto_budget WHERE id=1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| Error::Database)?;
        let Some((
            enabled,
            limit_micro,
            mut spent_micro,
            reserved_micro,
            period_days,
            mut period_start_unix,
        )) = row
        else {
            return Ok(AutoBudgetStatus {
                enabled: false,
                limit_microusd: 0,
                spent_microusd: 0,
                reserved_microusd: 0,
                period_days: 30,
                period_start_unix: now_unix,
            });
        };
        if period_days > 0 && period_start_unix > 0 {
            let period_secs = period_days.saturating_mul(86_400);
            if now_unix.saturating_sub(period_start_unix) >= period_secs && reserved_micro == 0 {
                spent_micro = 0;
                period_start_unix = now_unix;
            }
        }
        Ok(AutoBudgetStatus {
            enabled: enabled != 0,
            limit_microusd: limit_micro,
            spent_microusd: spent_micro,
            reserved_microusd: reserved_micro,
            period_days: u32::try_from(period_days).unwrap_or(30),
            period_start_unix,
        })
    }

    pub async fn configure_auto(
        &self,
        enabled: bool,
        limit_microusd: i64,
        period_days: u32,
        now_unix: i64,
    ) -> Result<(), Error> {
        if limit_microusd < 0 {
            return Err(Error::InvalidAmount);
        }
        sqlx::query(
            "INSERT INTO auto_budget (id, enabled, limit_micro, spent_micro, reserved_micro, period_days, period_start_unix)
             VALUES (1, ?, ?, 0, 0, ?, ?)
             ON CONFLICT(id) DO UPDATE SET enabled=excluded.enabled, limit_micro=excluded.limit_micro, period_days=excluded.period_days,
             period_start_unix = CASE WHEN auto_budget.period_start_unix = 0 THEN excluded.period_start_unix ELSE auto_budget.period_start_unix END",
        )
        .bind(i64::from(enabled))
        .bind(limit_microusd)
        .bind(i64::from(period_days))
        .bind(now_unix)
        .execute(&self.pool)
        .await
        .map_err(|_| Error::Database)?;
        Ok(())
    }

    pub async fn reset_auto_period(&self, now_unix: i64) -> Result<(), Error> {
        sqlx::query("UPDATE auto_budget SET spent_micro=0, period_start_unix=? WHERE id=1")
            .bind(now_unix)
            .execute(&self.pool)
            .await
            .map_err(|_| Error::Database)?;
        Ok(())
    }

    /// Precheck and reserve an estimated USD cost before sending. Succeeds immediately
    /// when budget enforcement is disabled; checks cap only when `enabled = true`.
    pub async fn precheck_auto(
        &self,
        request_id: Uuid,
        task: &str,
        estimated_microusd: i64,
        now_unix: i64,
    ) -> Result<AutoSpendTicket, Error> {
        validate_task(task)?;
        if estimated_microusd < 0 {
            return Err(Error::InvalidAmount);
        }
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        sqlx::query(
            "INSERT OR IGNORE INTO auto_budget (id, enabled, limit_micro, spent_micro, reserved_micro, period_days, period_start_unix)
             VALUES (1, 0, 0, 0, 0, 30, ?)",
        )
        .bind(now_unix)
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        let (enabled, limit_micro, mut spent_micro, reserved_micro, period_days, period_start_unix): (
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
        ) = sqlx::query_as(
            "SELECT enabled, limit_micro, spent_micro, reserved_micro, period_days, period_start_unix FROM auto_budget WHERE id=1",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;

        if period_days > 0 && period_start_unix > 0 {
            let period_secs = period_days.saturating_mul(86_400);
            if now_unix.saturating_sub(period_start_unix) >= period_secs && reserved_micro == 0 {
                spent_micro = 0;
                sqlx::query("UPDATE auto_budget SET spent_micro=0, period_start_unix=? WHERE id=1")
                    .bind(now_unix)
                    .execute(&mut *tx)
                    .await
                    .map_err(|_| Error::Database)?;
            }
        }
        if enabled != 0 {
            let projected = spent_micro
                .checked_add(reserved_micro)
                .and_then(|v| v.checked_add(estimated_microusd))
                .ok_or(Error::LimitExceeded)?;
            if projected > limit_micro {
                tx.rollback().await.map_err(|_| Error::Database)?;
                return Err(Error::LimitExceeded);
            }
        }
        let inserted = sqlx::query(
            "INSERT INTO auto_reservations (request_id, task, estimated_micro, created_unix, state) VALUES (?, ?, ?, ?, 'reserved') ON CONFLICT(request_id) DO NOTHING",
        )
        .bind(request_id.to_string())
        .bind(task)
        .bind(estimated_microusd)
        .bind(now_unix)
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Database)?
        .rows_affected();
        if inserted != 1 {
            tx.rollback().await.map_err(|_| Error::Database)?;
            return Err(Error::Duplicate);
        }
        sqlx::query("UPDATE auto_budget SET reserved_micro = reserved_micro + ? WHERE id=1")
            .bind(estimated_microusd)
            .execute(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(AutoSpendTicket {
            request_id,
            estimated_microusd,
        })
    }

    /// Automatically settle a completed request using computed provider cost.
    pub async fn settle_auto(&self, request_id: Uuid, actual_microusd: i64) -> Result<(), Error> {
        if actual_microusd < 0 {
            return Err(Error::InvalidAmount);
        }
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let row: Option<(i64, String, Option<i64>)> = sqlx::query_as(
            "SELECT estimated_micro, state, actual_micro FROM auto_reservations WHERE request_id=?",
        )
        .bind(request_id.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        let Some((estimated, state, prev_actual)) = row else {
            tx.rollback().await.map_err(|_| Error::Database)?;
            return Err(Error::MissingReservation);
        };
        match state.as_str() {
            "settled" if prev_actual == Some(actual_microusd) => {
                tx.rollback().await.map_err(|_| Error::Database)?;
                return Ok(());
            }
            "settled" | "released" => {
                tx.rollback().await.map_err(|_| Error::Database)?;
                return Err(Error::ConflictingSettlement);
            }
            _ => {}
        }
        sqlx::query("UPDATE auto_reservations SET state='settled', actual_micro=? WHERE request_id=?")
            .bind(actual_microusd)
            .bind(request_id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        sqlx::query(
            "UPDATE auto_budget SET reserved_micro = MAX(0, reserved_micro - ?), spent_micro = spent_micro + ? WHERE id=1",
        )
        .bind(estimated)
        .bind(actual_microusd)
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(())
    }

    /// Release an auto-budget reservation when a call failed before any provider dispatch.
    pub async fn release_auto(&self, request_id: Uuid) -> Result<(), Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let row: Option<(i64, String)> = sqlx::query_as(
            "SELECT estimated_micro, state FROM auto_reservations WHERE request_id=?",
        )
        .bind(request_id.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        let Some((estimated, state)) = row else {
            return Ok(());
        };
        if state != "reserved" {
            return Ok(());
        }
        sqlx::query("UPDATE auto_reservations SET state='released', actual_micro=0 WHERE request_id=?")
            .bind(request_id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        sqlx::query("UPDATE auto_budget SET reserved_micro = MAX(0, reserved_micro - ?) WHERE id=1")
            .bind(estimated)
            .execute(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lease_child() {
        let Some(directory) = std::env::var_os("CHAT_BYOK_TEST_LOCK_DIR") else {
            return;
        };
        let directory = std::path::PathBuf::from(directory);
        let id = Uuid::parse_str(&std::env::var("CHAT_BYOK_TEST_LOCK_ID").unwrap()).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let ledger = runtime
            .block_on(Ledger::open(&directory.join("budget.db")))
            .unwrap();
        let _lease = ledger.acquire_request_lease(id).unwrap();
        std::fs::write(directory.join("ready"), b"ready").unwrap();
        for _ in 0..500 {
            if directory.join("release").exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("parent did not release child");
    }
    #[tokio::test]
    async fn another_process_holding_request_lock_blocks_settlement() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("budget.db")).await.unwrap();
        ledger.configure_images(100, 40).await.unwrap();
        let id = Uuid::new_v4();
        ledger.reserve_image(id).await.unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::lease_child", "--nocapture"])
            .env("CHAT_BYOK_TEST_LOCK_DIR", dir.path())
            .env("CHAT_BYOK_TEST_LOCK_ID", id.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..300 {
            if dir.path().join("ready").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !dir.path().join("ready").exists() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child did not acquire lock");
        }
        let result = ledger.settle(id, 0).await;
        std::fs::write(dir.path().join("release"), b"done").unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(result, Err(Error::RequestActive));
        ledger.settle(id, 0).await.unwrap();
    }
    #[tokio::test]
    async fn active_request_cannot_be_settled_from_another_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("budget.db");
        let first = Ledger::open(&path).await.unwrap();
        let second = Ledger::open(&path).await.unwrap();
        first.configure_images(100, 40).await.unwrap();
        let id = Uuid::new_v4();
        let lease = first.acquire_request_lease(id).unwrap();
        first.reserve_image_checked(id, 100, 40).await.unwrap();
        assert_eq!(second.settle(id, 0).await, Err(Error::RequestActive));
        assert_eq!(second.balance().await.unwrap().committed_microusd, 40);
        drop(lease);
        second.settle(id, 10).await.unwrap();
        assert_eq!(second.balance().await.unwrap().committed_microusd, 10);
    }
    #[tokio::test]
    async fn task_and_image_reservations_share_one_atomic_limit() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("budget.db")).await.unwrap();
        ledger.configure_images(100, 30).await.unwrap();
        ledger.configure_task("chat", 100, 40).await.unwrap();
        assert_eq!(
            ledger.configure_task("../bad", 100, 1).await,
            Err(Error::InvalidTask)
        );
        let id = Uuid::new_v4();
        assert_eq!(
            ledger.reserve_task_checked("chat", id, 100, 41).await,
            Err(Error::PolicyChanged)
        );
        assert_eq!(
            ledger
                .reserve_task_checked("chat", id, 100, 40)
                .await
                .unwrap(),
            40
        );
        assert_eq!(
            ledger
                .reserve_image_checked(Uuid::new_v4(), 100, 30)
                .await
                .unwrap(),
            30
        );
        assert_eq!(
            ledger
                .reserve_task_checked("chat", Uuid::new_v4(), 100, 40)
                .await,
            Err(Error::LimitExceeded)
        );
        assert_eq!(
            ledger
                .reserve_image_checked(Uuid::new_v4(), 100, 30)
                .await
                .unwrap(),
            30
        );
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, 100);
        let (balance, bound) = ledger.task_settings("chat").await.unwrap();
        assert_eq!(balance.limit_microusd, 100);
        assert_eq!(bound, 40);
    }
    #[tokio::test]
    async fn manual_settlement_preserves_overages_and_prevents_double_adjustment() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("budget.db")).await.unwrap();
        ledger.configure_images(100, 40).await.unwrap();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        ledger.reserve_image(a).await.unwrap();
        ledger.reserve_image(b).await.unwrap();
        let page = ledger.unsettled(None, 1).await.unwrap();
        assert_eq!(page.items.len(), 1);
        assert!(page.items[0].created_unix.is_some());
        let page2 = ledger.unsettled(page.next, 1).await.unwrap();
        assert_eq!(page2.items.len(), 1);
        assert_ne!(page.items[0].request_id, page2.items[0].request_id);
        assert!(page2.next.is_none());
        ledger.settle(a, 10).await.unwrap();
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, 50);
        ledger.settle(a, 10).await.unwrap();
        assert_eq!(
            ledger.settle(a, 11).await,
            Err(Error::ConflictingSettlement)
        );
        assert_eq!(
            ledger.settle(Uuid::new_v4(), 0).await,
            Err(Error::MissingReservation)
        );
        ledger.settle(b, 120).await.unwrap();
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, 130);
        assert_eq!(
            ledger.reserve_image(Uuid::new_v4()).await,
            Err(Error::LimitExceeded)
        );
        assert!(ledger.unsettled(None, 50).await.unwrap().items.is_empty());
    }
    #[tokio::test]
    async fn image_policy_requires_configuration_and_reserves_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("budget.db")).await.unwrap();
        let id = Uuid::new_v4();
        assert_eq!(ledger.reserve_image(id).await, Err(Error::MissingLimit));
        ledger.configure_images(100, 40).await.unwrap();
        assert_eq!(
            ledger.reserve_image_checked(id, 100, 41).await,
            Err(Error::PolicyChanged)
        );
        assert_eq!(ledger.reserve_image_checked(id, 100, 40).await.unwrap(), 40);
        assert_eq!(ledger.reserve_image(id).await, Err(Error::Duplicate));
        assert_eq!(ledger.reserve_image(Uuid::new_v4()).await.unwrap(), 40);
        assert_eq!(
            ledger.reserve_image(Uuid::new_v4()).await,
            Err(Error::LimitExceeded)
        );
        let (balance, bound) = ledger.image_settings().await.unwrap();
        assert_eq!(balance.committed_microusd, 80);
        assert_eq!(bound, 40);
        ledger.configure_images(100, 20).await.unwrap();
        assert_eq!(ledger.reserve_image(Uuid::new_v4()).await.unwrap(), 20);
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, 100);
    }
    #[tokio::test]
    async fn reservations_are_concurrent_durable_and_duplicate_safe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("budget.sqlite3");
        let ledger = Ledger::open(&path).await.unwrap();
        assert_eq!(
            ledger.reserve(Uuid::new_v4(), 1).await,
            Err(Error::MissingLimit)
        );
        ledger.set_limit(100).await.unwrap();
        let second = Ledger::open(&path).await.unwrap();
        let request = Uuid::new_v4();
        ledger.reserve(request, 10).await.unwrap();
        assert_eq!(ledger.reserve(request, 10).await, Err(Error::Duplicate));
        let mut tasks = Vec::new();
        for n in 0..20 {
            let ledger = if n % 2 == 0 {
                ledger.clone()
            } else {
                second.clone()
            };
            tasks.push(tokio::spawn(async move {
                ledger.reserve(Uuid::new_v4(), 10).await
            }));
        }
        let mut accepted = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(()) => accepted += 1,
                Err(Error::LimitExceeded) => {}
                other => panic!("unexpected: {other:?}"),
            }
        }
        assert_eq!(accepted, 9);
        assert_eq!(
            ledger.balance().await.unwrap(),
            Balance {
                limit_microusd: 100,
                committed_microusd: 100
            }
        );
        drop(ledger);
        drop(second);
        let reopened = Ledger::open(&path).await.unwrap();
        assert_eq!(reopened.reserve(request, 10).await, Err(Error::Duplicate));
        assert_eq!(
            reopened.reserve(Uuid::new_v4(), 1).await,
            Err(Error::LimitExceeded)
        );
        reopened.set_limit(50).await.unwrap();
        assert_eq!(
            reopened.balance().await.unwrap(),
            Balance {
                limit_microusd: 50,
                committed_microusd: 100
            }
        );
    }
    #[tokio::test]
    async fn invalid_amount_does_not_consume_request_and_overflow_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("budget.db")).await.unwrap();
        ledger.set_limit(i64::MAX).await.unwrap();
        let id = Uuid::new_v4();
        assert_eq!(ledger.reserve(id, 0).await, Err(Error::InvalidAmount));
        ledger.reserve(id, i64::MAX).await.unwrap();
        assert_eq!(
            ledger.reserve(Uuid::new_v4(), 1).await,
            Err(Error::LimitExceeded)
        );
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, i64::MAX);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_symlinks_and_insecure_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, b"").unwrap();
        let link = dir.path().join("link");
        symlink(&target, &link).unwrap();
        assert!(matches!(Ledger::open(&link).await, Err(Error::InvalidPath)));
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            Ledger::open(&target).await,
            Err(Error::InvalidPath)
        ));
    }

    #[tokio::test]
    async fn auto_budget_is_non_blocking_by_default_and_auto_settles_with_period_rollover() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("auto.db")).await.unwrap();
        let r1 = Uuid::new_v4();
        let t1 = ledger.precheck_auto(r1, "chat", 5_000, 1_000).await.unwrap();
        assert_eq!(t1.estimated_microusd, 5_000);
        ledger.settle_auto(r1, 2_500).await.unwrap();
        let status = ledger.auto_policy(1_000).await.unwrap();
        assert!(!status.enabled);
        assert_eq!(status.spent_microusd, 2_500);
        assert_eq!(status.reserved_microusd, 0);

        ledger.configure_auto(true, 10_000, 30, 1_000).await.unwrap();
        let r2 = Uuid::new_v4();
        ledger.precheck_auto(r2, "chat", 7_000, 1_100).await.unwrap();
        let r3 = Uuid::new_v4();
        assert_eq!(
            ledger.precheck_auto(r3, "chat", 1_000, 1_100).await,
            Err(Error::LimitExceeded)
        );
        ledger.release_auto(r2).await.unwrap();
        assert_eq!(ledger.auto_policy(1_100).await.unwrap().reserved_microusd, 0);

        // After 30 days, spent resets automatically.
        let r4 = Uuid::new_v4();
        ledger
            .precheck_auto(r4, "chat", 9_000, 1_000 + 30 * 86_400 + 1)
            .await
            .unwrap();
        ledger.settle_auto(r4, 9_000).await.unwrap();
        assert_eq!(
            ledger
                .auto_policy(1_000 + 30 * 86_400 + 1)
                .await
                .unwrap()
                .spent_microusd,
            9_000
        );
    }
}

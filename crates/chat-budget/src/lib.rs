//! PostgreSQL-backed concurrent monetary reservation ledger.
//!
//! This is an accounting primitive, not an integrated spending guarantee. The
//! trusted caller must compute conservative upper bounds and route every paid
//! call through the ledger. Unknown outcomes remain reserved for reconciliation.
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

const SERVICE: &str = "service";
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidAmount,
    MissingAccount,
    LimitExceeded,
    DuplicateRequest,
    PromptUnsettled,
    MissingReservation,
    InvalidState,
    ConflictingSettlement,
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
    pub spent_microusd: i64,
    pub reserved_microusd: i64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingReservation {
    pub request_id: Uuid,
    pub conversation_id: Option<Uuid>,
    pub leaf_id: Option<Uuid>,
    pub state: String,
    pub reserved_microusd: i64,
    pub created_unix: i64,
}
pub struct PendingPage {
    pub items: Vec<PendingReservation>,
    pub next: Option<Uuid>,
}
#[derive(Clone)]
pub struct Ledger {
    pool: PgPool,
}
impl Ledger {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
    /// Call in controlled migration setup, not on untrusted requests.
    pub async fn migrate(&self) -> Result<(), Error> {
        sqlx::raw_sql(include_str!("../migrations/0001_budget.sql"))
            .execute(&self.pool)
            .await
            .map_err(|_| Error::Database)?;
        Ok(())
    }
    /// Local administration only. Lowering a limit below current commitments is
    /// permitted, and prevents further reservations until usage fits again.
    pub async fn set_service_limit(&self, limit: i64) -> Result<(), Error> {
        self.set_limit(SERVICE, limit).await
    }
    pub async fn set_user_limit(&self, user: Uuid, limit: i64) -> Result<(), Error> {
        self.set_limit(&user_account(user), limit).await
    }
    async fn set_limit(&self, account: &str, limit: i64) -> Result<(), Error> {
        if limit < 0 {
            return Err(Error::InvalidAmount);
        }
        sqlx::query("INSERT INTO budget_accounts (account_id, limit_microusd) VALUES ($1, $2) ON CONFLICT (account_id) DO UPDATE SET limit_microusd = EXCLUDED.limit_microusd")
            .bind(account).bind(limit).execute(&self.pool).await.map_err(|_| Error::Database)?;
        Ok(())
    }
    pub async fn service_balance(&self) -> Result<Balance, Error> {
        self.balance(SERVICE).await
    }
    pub async fn user_balance(&self, user: Uuid) -> Result<Balance, Error> {
        self.balance(&user_account(user)).await
    }
    /// Read both accounts under the same locks used by reservations so the
    /// displayed commitments correspond to one transactional view.
    pub async fn balances(&self, user: Uuid) -> Result<(Balance, Balance), Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        lock_accounts(&mut tx, user).await?;
        let mut balances = Vec::with_capacity(2);
        for account in [SERVICE.to_owned(), user_account(user)] {
            let row = sqlx::query("SELECT limit_microusd, spent_microusd, reserved_microusd FROM budget_accounts WHERE account_id=$1")
                .bind(account).fetch_one(&mut *tx).await.map_err(|_| Error::Database)?;
            balances.push(Balance {
                limit_microusd: row.get(0),
                spent_microusd: row.get(1),
                reserved_microusd: row.get(2),
            });
        }
        tx.commit().await.map_err(|_| Error::Database)?;
        let user = balances.pop().ok_or(Error::Database)?;
        let service = balances.pop().ok_or(Error::Database)?;
        Ok((service, user))
    }
    async fn balance(&self, account: &str) -> Result<Balance, Error> {
        let row = sqlx::query("SELECT limit_microusd, spent_microusd, reserved_microusd FROM budget_accounts WHERE account_id = $1").bind(account).fetch_optional(&self.pool).await.map_err(|_| Error::Database)?.ok_or(Error::MissingAccount)?;
        Ok(Balance {
            limit_microusd: row.get(0),
            spent_microusd: row.get(1),
            reserved_microusd: row.get(2),
        })
    }
    /// The caller must pass a unique request ID and a verified upper bound.
    /// A duplicate ID is rejected; it must never trigger a second provider call.
    pub async fn reserve(&self, request: Uuid, user: Uuid, max_microusd: i64) -> Result<(), Error> {
        self.reserve_inner(request, user, max_microusd, None).await
    }
    pub async fn reserve_for_prompt(
        &self,
        request: Uuid,
        user: Uuid,
        max_microusd: i64,
        conversation: Uuid,
        leaf: Uuid,
    ) -> Result<(), Error> {
        self.reserve_inner(request, user, max_microusd, Some((conversation, leaf)))
            .await
    }
    async fn reserve_inner(
        &self,
        request: Uuid,
        user: Uuid,
        max_microusd: i64,
        prompt: Option<(Uuid, Uuid)>,
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        Self::reserve_in_transaction(&mut tx, request, user, max_microusd, prompt).await?;
        tx.commit().await.map_err(|_| Error::Database)
    }
    /// Begin a short transaction shared with the caller's authorization check.
    pub async fn begin_transaction(&self) -> Result<Transaction<'_, Postgres>, Error> {
        self.pool.begin().await.map_err(|_| Error::Database)
    }
    /// Reserve and mark a prompt in flight in the caller's transaction. The
    /// caller must commit before contacting the provider and must never hold
    /// the transaction across a network call.
    pub async fn reserve_and_mark_prompt(
        tx: &mut Transaction<'_, Postgres>,
        request: Uuid,
        user: Uuid,
        max_microusd: i64,
        conversation: Uuid,
        leaf: Uuid,
    ) -> Result<(), Error> {
        Self::reserve_in_transaction(tx, request, user, max_microusd, Some((conversation, leaf)))
            .await?;
        let changed = sqlx::query("UPDATE budget_reservations SET state='in_flight', updated_at=clock_timestamp() WHERE request_id=$1 AND user_id=$2 AND state='reserved'")
            .bind(request).bind(user).execute(&mut **tx).await.map_err(|_| Error::Database)?.rows_affected();
        if changed != 1 {
            return Err(Error::InvalidState);
        }
        Ok(())
    }
    /// Atomically reserve a non-chat operation and mark it in flight.
    pub async fn reserve_and_mark_tool(
        tx: &mut Transaction<'_, Postgres>,
        request: Uuid,
        user: Uuid,
        max_microusd: i64,
    ) -> Result<(), Error> {
        Self::reserve_in_transaction(tx, request, user, max_microusd, None).await?;
        let changed = sqlx::query("UPDATE budget_reservations SET state='in_flight', updated_at=clock_timestamp() WHERE request_id=$1 AND user_id=$2 AND state='reserved'")
            .bind(request).bind(user).execute(&mut **tx).await.map_err(|_| Error::Database)?.rows_affected();
        if changed != 1 {
            return Err(Error::InvalidState);
        }
        Ok(())
    }
    async fn reserve_in_transaction(
        tx: &mut Transaction<'_, Postgres>,
        request: Uuid,
        user: Uuid,
        max_microusd: i64,
        prompt: Option<(Uuid, Uuid)>,
    ) -> Result<(), Error> {
        if max_microusd <= 0 {
            return Err(Error::InvalidAmount);
        }
        lock_accounts(tx, user).await?;
        if sqlx::query("SELECT 1 FROM budget_reservations WHERE request_id = $1")
            .bind(request)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| Error::Database)?
            .is_some()
        {
            return Err(Error::DuplicateRequest);
        }
        if let Some((conversation, leaf)) = prompt {
            let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM budget_reservations WHERE user_id=$1 AND conversation_id=$2 AND leaf_id=$3 AND state IN ('reserved','in_flight'))")
                .bind(user).bind(conversation).bind(leaf).fetch_one(&mut **tx).await.map_err(|_| Error::Database)?;
            if exists {
                return Err(Error::PromptUnsettled);
            }
        }
        // Check both locked accounts before modifying either. A caller of the
        // shared-transaction API may still commit after an ordinary denial;
        // such a commit must not leave an orphaned service reservation.
        for account in [SERVICE.to_owned(), user_account(user)] {
            let allowed: bool = sqlx::query_scalar("SELECT (spent_microusd::numeric + reserved_microusd + $1) <= limit_microusd::numeric FROM budget_accounts WHERE account_id=$2")
                .bind(max_microusd).bind(account).fetch_one(&mut **tx).await.map_err(|_| Error::Database)?;
            if !allowed {
                return Err(Error::LimitExceeded);
            }
        }
        for account in [SERVICE.to_owned(), user_account(user)] {
            sqlx::query("UPDATE budget_accounts SET reserved_microusd = reserved_microusd + $1 WHERE account_id = $2")
                .bind(max_microusd).bind(account).execute(&mut **tx).await.map_err(|_| Error::Database)?;
        }
        sqlx::query("INSERT INTO budget_reservations (request_id, user_id, reserved_microusd, state, conversation_id, leaf_id) VALUES ($1, $2, $3, 'reserved', $4, $5)")
            .bind(request).bind(user).bind(max_microusd).bind(prompt.map(|p| p.0)).bind(prompt.map(|p| p.1)).execute(&mut **tx).await.map_err(|_| Error::Database)?;
        Ok(())
    }
    /// Cursor is a request UUID; data remains scoped to the authenticated user.
    pub async fn pending_page(
        &self,
        user: Uuid,
        after: Option<Uuid>,
    ) -> Result<PendingPage, Error> {
        let mut rows = sqlx::query("SELECT request_id, conversation_id, leaf_id, state, reserved_microusd, floor(extract(epoch from created_at))::bigint FROM budget_reservations WHERE user_id=$1 AND state IN ('reserved','in_flight') AND ($2::uuid IS NULL OR request_id > $2) ORDER BY request_id LIMIT 101")
            .bind(user).bind(after).fetch_all(&self.pool).await.map_err(|_| Error::Database)?;
        let more = rows.len() > 100;
        rows.truncate(100);
        let items: Vec<PendingReservation> = rows
            .into_iter()
            .map(|row| PendingReservation {
                request_id: row.get(0),
                conversation_id: row.get(1),
                leaf_id: row.get(2),
                state: row.get(3),
                reserved_microusd: row.get(4),
                created_unix: row.get(5),
            })
            .collect();
        let next = if more {
            items.last().map(|item| item.request_id)
        } else {
            None
        };
        Ok(PendingPage { items, next })
    }
    /// Look up only the caller's unresolved request for a conversation node.
    pub async fn pending_for_prompt(
        &self,
        user: Uuid,
        conversation: Uuid,
        leaf: Uuid,
    ) -> Result<Option<Uuid>, Error> {
        sqlx::query_scalar("SELECT request_id FROM budget_reservations WHERE user_id=$1 AND conversation_id=$2 AND leaf_id=$3 AND state IN ('reserved','in_flight')")
            .bind(user).bind(conversation).bind(leaf).fetch_optional(&self.pool).await.map_err(|_| Error::Database)
    }
    /// Must succeed before network dispatch; only one concurrent caller wins.
    /// A crash after this point leaves funds reserved until reconciliation.
    pub async fn mark_dispatched(&self, request: Uuid, user: Uuid) -> Result<(), Error> {
        let count = sqlx::query("UPDATE budget_reservations SET state = 'in_flight', updated_at = now() WHERE request_id = $1 AND user_id = $2 AND state = 'reserved'")
            .bind(request).bind(user).execute(&self.pool).await.map_err(|_| Error::Database)?.rows_affected();
        if count == 1 {
            Ok(())
        } else {
            Err(Error::InvalidState)
        }
    }
    /// Only call before dispatch, once the caller knows no paid call was made.
    pub async fn release_before_dispatch(&self, request: Uuid, user: Uuid) -> Result<(), Error> {
        self.finish(request, user, None).await
    }
    /// Reconcile confirmed cost. A cost above the bound is still recorded: the
    /// account can exceed its limit and future reservations are then denied.
    pub async fn settle(
        &self,
        request: Uuid,
        user: Uuid,
        actual_microusd: i64,
    ) -> Result<(), Error> {
        if actual_microusd < 0 {
            return Err(Error::InvalidAmount);
        }
        self.finish(request, user, Some(actual_microusd)).await
    }
    async fn finish(&self, request: Uuid, user: Uuid, actual: Option<i64>) -> Result<(), Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        // Every operation acquiring both account rows uses this same order.
        lock_accounts(&mut tx, user).await?;
        let row = sqlx::query("SELECT state, reserved_microusd, actual_microusd FROM budget_reservations WHERE request_id = $1 AND user_id = $2 FOR UPDATE")
            .bind(request).bind(user).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?.ok_or(Error::MissingReservation)?;
        let state: String = row.get(0);
        let reserved: i64 = row.get(1);
        let previous: Option<i64> = row.get(2);
        if state == "settled" && actual.is_some() {
            return if previous == actual {
                Ok(())
            } else {
                Err(Error::ConflictingSettlement)
            };
        }
        if (actual.is_some() && state != "in_flight") || (actual.is_none() && state != "reserved") {
            return Err(Error::InvalidState);
        }
        for account in [SERVICE.to_owned(), user_account(user)] {
            let changed = sqlx::query("UPDATE budget_accounts SET reserved_microusd = reserved_microusd - $1, spent_microusd = spent_microusd + $2 WHERE account_id = $3 AND reserved_microusd >= $1")
                .bind(reserved).bind(actual.unwrap_or(0)).bind(account).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
            if changed != 1 {
                return Err(Error::Database);
            }
        }
        let new_state = if actual.is_some() {
            "settled"
        } else {
            "released"
        };
        sqlx::query("UPDATE budget_reservations SET state = $1, actual_microusd = $2, updated_at = now() WHERE request_id = $3")
            .bind(new_state).bind(actual).bind(request).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)
    }
}
fn user_account(user: Uuid) -> String {
    format!("user:{user}")
}
async fn lock_accounts(tx: &mut Transaction<'_, Postgres>, user: Uuid) -> Result<(), Error> {
    for id in [SERVICE.to_owned(), user_account(user)] {
        if sqlx::query("SELECT account_id FROM budget_accounts WHERE account_id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| Error::Database)?
            .is_none()
        {
            return Err(Error::MissingAccount);
        }
    }
    Ok(())
}

/// The result of a paid provider call. An unknown outcome includes timeouts,
/// cancellations, malformed usage and any case where billing is not proven.
pub enum DispatchOutcome<T> {
    Confirmed { value: T, actual_microusd: i64 },
    Unknown,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DispatchError {
    Reservation(Error),
    DispatchMark(Error),
    UnknownOutcome,
    Settlement(Error),
}

impl Ledger {
    /// Orchestrate one call using an independently verified upper bound.
    /// The closure is never invoked unless reservation and dispatch marking
    /// succeed. Once marked, every uncertain outcome keeps the reservation.
    /// A duplicate request ID never triggers a second provider call.
    pub async fn dispatch<T, F, Fut>(
        &self,
        request: Uuid,
        user: Uuid,
        verified_upper_bound_microusd: i64,
        call: F,
    ) -> Result<T, DispatchError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = DispatchOutcome<T>>,
    {
        self.reserve(request, user, verified_upper_bound_microusd)
            .await
            .map_err(DispatchError::Reservation)?;
        self.mark_dispatched(request, user)
            .await
            .map_err(DispatchError::DispatchMark)?;
        match call().await {
            DispatchOutcome::Unknown => Err(DispatchError::UnknownOutcome),
            DispatchOutcome::Confirmed {
                value,
                actual_microusd,
            } => {
                self.settle(request, user, actual_microusd)
                    .await
                    .map_err(DispatchError::Settlement)?;
                Ok(value)
            }
        }
    }
}

impl Ledger {
    /// Return a completed provider result while retaining its full reservation.
    /// Only external, confirmed billing evidence may later settle it. Errors,
    /// cancellation and lost responses also leave the reservation in flight.
    pub async fn dispatch_unsettled<T, F, Fut>(
        &self,
        request: Uuid,
        user: Uuid,
        verified_upper_bound_microusd: i64,
        conversation: Uuid,
        leaf: Uuid,
        call: F,
    ) -> Result<T, DispatchError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, ()>>,
    {
        self.reserve_for_prompt(
            request,
            user,
            verified_upper_bound_microusd,
            conversation,
            leaf,
        )
        .await
        .map_err(DispatchError::Reservation)?;
        self.mark_dispatched(request, user)
            .await
            .map_err(DispatchError::DispatchMark)?;
        call().await.map_err(|_| DispatchError::UnknownOutcome)
    }
}

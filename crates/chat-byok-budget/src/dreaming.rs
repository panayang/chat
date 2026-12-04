//! Persistent native Dreaming schedule and reservation in one SQLite transaction.
//!
//! This component does not schedule timers, store memory, make provider calls,
//! or determine prices. Run only after the user has enabled scheduling and
//! verified an upper bound covering the full request. The SQLite database stores
//! memory owner UUIDs and scheduling/accounting metadata in plaintext. Like the
//! rest of the ledger it cannot protect against rollback or non-cooperating apps.
use crate::{Error as BudgetError, Ledger, RequestLease};
use chat_core::dream_schedule::{DreamRun, DreamSchedule, Due, ScheduleError};
use sqlx::{Sqlite, Transaction};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Budget(BudgetError),
    Schedule(ScheduleError),
    MissingSchedule,
    InvalidOwner,
    Database,
}
impl From<BudgetError> for Error {
    fn from(value: BudgetError) -> Self {
        Self::Budget(value)
    }
}
impl From<ScheduleError> for Error {
    fn from(value: ScheduleError) -> Self {
        Self::Schedule(value)
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}

#[derive(Clone)]
pub struct DreamLedger {
    ledger: Ledger,
}
/// Retain this value through the provider request and until the result has been
/// persisted. Dropping it releases the advisory request lock, not the budget.
pub struct RunLease {
    pub owner: Uuid,
    pub run: DreamRun,
    _request: RequestLease,
}
/// Configuration reviewed by the user for one scheduled run.
#[derive(Clone, Copy, Debug)]
pub struct RunPolicy {
    pub owner: Uuid,
    pub started_unix: i64,
    pub expected_limit: i64,
    pub expected_maximum: i64,
}
/// A provider adapter must report `NotSent` only if it can prove no network
/// request was dispatched. Timeouts, cancellation, and malformed/incomplete
/// provider responses must use `Unknown` instead.
pub enum ProviderOutcome<T, E> {
    Completed(T),
    NotSent(E),
    Unknown(E),
}
/// Every variant leaves the accounting reservation in place for reconciliation.
/// `ScheduleUnresolved` means the output may have been stored, but the schedule
/// could not be durably advanced and will require inspection before retrying.
#[derive(Debug)]
pub enum Execution<E, C> {
    Saved { run: DreamRun },
    NotSent { run: DreamRun, error: E },
    Unknown { run: DreamRun, error: E },
    CommitFailed { run: DreamRun, error: C },
    ScheduleUnresolved { run: DreamRun, error: Error },
}

impl DreamLedger {
    pub async fn open(ledger: Ledger) -> Result<Self, Error> {
        sqlx::query("CREATE TABLE IF NOT EXISTS dream_schedules (owner TEXT PRIMARY KEY NOT NULL, state TEXT NOT NULL)")
            .execute(&ledger.pool).await.map_err(|_| Error::Database)?;
        Ok(Self { ledger })
    }
    fn owner(owner: Uuid) -> Result<String, Error> {
        if owner.is_nil() {
            return Err(Error::InvalidOwner);
        }
        Ok(owner.to_string())
    }
    async fn writable(&self) -> Result<Transaction<'_, Sqlite>, Error> {
        let mut tx = self
            .ledger
            .pool
            .begin()
            .await
            .map_err(|_| Error::Database)?;
        // Obtain the SQLite write lock before reading state, serializing all
        // schedule transitions with other ledger writers across processes.
        sqlx::query("UPDATE dream_schedules SET state=state WHERE 0")
            .execute(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        Ok(tx)
    }
    async fn read(
        tx: &mut Transaction<'_, Sqlite>,
        owner: &str,
    ) -> Result<Option<DreamSchedule>, Error> {
        let value: Option<String> =
            sqlx::query_scalar("SELECT state FROM dream_schedules WHERE owner=?")
                .bind(owner)
                .fetch_optional(&mut **tx)
                .await
                .map_err(|_| Error::Database)?;
        value
            .map(|s| DreamSchedule::from_json(&s).map_err(Error::from))
            .transpose()
    }
    async fn save(
        tx: &mut Transaction<'_, Sqlite>,
        owner: &str,
        schedule: &DreamSchedule,
    ) -> Result<(), Error> {
        let value = schedule.to_json()?;
        sqlx::query("INSERT INTO dream_schedules(owner,state) VALUES(?,?) ON CONFLICT(owner) DO UPDATE SET state=excluded.state")
            .bind(owner).bind(value).execute(&mut **tx).await.map_err(|_| Error::Database)?;
        Ok(())
    }
    /// Enables/disables scheduling and sets a fresh first deadline. Settings
    /// cannot change while the result of a previous run remains unresolved.
    pub async fn configure(
        &self,
        owner: Uuid,
        enabled: bool,
        interval: u64,
        retry: u64,
        now: i64,
    ) -> Result<(), Error> {
        let owner = Self::owner(owner)?;
        let mut tx = self.writable().await?;
        let mut schedule = match Self::read(&mut tx, &owner).await? {
            Some(v) => v,
            None => DreamSchedule::new(interval, retry, now)?,
        };
        schedule.configure(enabled, interval, retry, now)?;
        Self::save(&mut tx, &owner, &schedule).await?;
        tx.commit().await.map_err(|_| Error::Database)
    }
    /// Resume a previously enabled schedule without resetting its deadline. A
    /// changed interval starts a fresh deadline; an unresolved run is never
    /// bypassed by re-enabling or changing the interval.
    pub async fn enable_or_resume(
        &self,
        owner: Uuid,
        interval: u64,
        retry: u64,
        now: i64,
    ) -> Result<Due, Error> {
        let owner = Self::owner(owner)?;
        let mut tx = self.writable().await?;
        let mut schedule = match Self::read(&mut tx, &owner).await? {
            Some(value) => value,
            None => DreamSchedule::new(interval, retry, now)?,
        };
        let due = schedule.due(now)?;
        if matches!(due, Due::InFlight(_) | Due::ClockBackwards { .. }) {
            tx.commit().await.map_err(|_| Error::Database)?;
            return Ok(due);
        }
        if !schedule.enabled()
            || schedule.interval_seconds() != interval
            || schedule.retry_seconds() != retry
        {
            schedule.configure(true, interval, retry, now)?;
            Self::save(&mut tx, &owner, &schedule).await?;
        }
        let due = schedule.due(now)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(due)
    }
    pub async fn inspect(&self, owner: Uuid, now: i64) -> Result<Due, Error> {
        let owner = Self::owner(owner)?;
        let value: Option<String> =
            sqlx::query_scalar("SELECT state FROM dream_schedules WHERE owner=?")
                .bind(owner)
                .fetch_optional(&self.ledger.pool)
                .await
                .map_err(|_| Error::Database)?;
        Ok(DreamSchedule::from_json(&value.ok_or(Error::MissingSchedule)?)?.due(now)?)
    }
    /// The caller must retain the returned lease until the request has stopped.
    /// Both the in-flight marker and reservation are committed before return.
    /// No network call must happen unless this function succeeds.
    pub async fn begin(
        &self,
        owner: Uuid,
        now: i64,
        expected_limit: i64,
        expected_maximum: i64,
    ) -> Result<RunLease, Error> {
        let key = Self::owner(owner)?;
        if expected_limit < 0 || expected_maximum <= 0 {
            return Err(BudgetError::InvalidAmount.into());
        }
        let mut tx = self.writable().await?;
        let mut schedule = Self::read(&mut tx, &key)
            .await?
            .ok_or(Error::MissingSchedule)?;
        let run = schedule.begin(now)?;
        let request = self.ledger.acquire_request_lease(run.id)?;
        let settings: Option<(i64, i64)> = sqlx::query_as("SELECT budget.limit_micro, task_policies.maximum_micro FROM budget JOIN task_policies ON budget.id=1 WHERE task_policies.task='memory_summary'")
            .fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?;
        match settings {
            None => return Err(BudgetError::MissingLimit.into()),
            Some(v) if v != (expected_limit, expected_maximum) => {
                return Err(BudgetError::PolicyChanged.into());
            }
            _ => {}
        }
        let inserted = sqlx::query("INSERT INTO reservations(request_id,maximum_micro) VALUES(?,?) ON CONFLICT(request_id) DO NOTHING")
            .bind(run.id.to_string()).bind(expected_maximum).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if inserted != 1 {
            return Err(BudgetError::Duplicate.into());
        }
        let updated = sqlx::query("UPDATE budget SET committed_micro=committed_micro+? WHERE id=1 AND limit_micro>=? AND committed_micro<=limit_micro-?")
            .bind(expected_maximum).bind(expected_maximum).bind(expected_maximum).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if updated != 1 {
            return Err(BudgetError::LimitExceeded.into());
        }
        sqlx::query("INSERT INTO reservation_meta(request_id,created_unix) VALUES(?, CAST(strftime('%s','now') AS INTEGER))").bind(run.id.to_string()).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        Self::save(&mut tx, &key, &schedule).await?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(RunLease {
            owner,
            run,
            _request: request,
        })
    }
    /// Claim a due job, reserve its bound, invoke one provider operation, then
    /// durably commit its result before advancing the schedule. The closures
    /// must keep the actual network operation within their future rather than
    /// spawning it independently. Dropping this future at any await point
    /// after claiming leaves the persisted run unresolved and its reservation
    /// intact. A model failure or a failed memory commit is never retried here.
    /// `finish_now` must return the actual completion time in Unix seconds.
    pub async fn execute_due<T, E, C, Request, RequestFuture, Commit, CommitFuture, Clock>(
        &self,
        policy: RunPolicy,
        request: Request,
        commit: Commit,
        finish_now: Clock,
    ) -> Result<Execution<E, C>, Error>
    where
        Request: FnOnce(DreamRun) -> RequestFuture,
        RequestFuture: std::future::Future<Output = ProviderOutcome<T, E>>,
        Commit: FnOnce(T) -> CommitFuture,
        CommitFuture: std::future::Future<Output = Result<(), C>>,
        Clock: FnOnce() -> i64,
    {
        let lease = self
            .begin(
                policy.owner,
                policy.started_unix,
                policy.expected_limit,
                policy.expected_maximum,
            )
            .await?;
        let run = lease.run;
        match request(run).await {
            ProviderOutcome::NotSent(error) => match self.not_sent(&lease, finish_now()).await {
                Ok(()) => Ok(Execution::NotSent { run, error }),
                Err(error) => Ok(Execution::ScheduleUnresolved { run, error }),
            },
            ProviderOutcome::Unknown(error) => Ok(Execution::Unknown { run, error }),
            ProviderOutcome::Completed(output) => match commit(output).await {
                Err(error) => Ok(Execution::CommitFailed { run, error }),
                Ok(()) => match self.succeeded(&lease, finish_now()).await {
                    Ok(()) => Ok(Execution::Saved { run }),
                    Err(error) => Ok(Execution::ScheduleUnresolved { run, error }),
                },
            },
        }
    }
    /// Call only after a completed summary has been successfully committed and
    /// durably persisted to the intended memory snapshot. This does not settle
    /// the provider charge; reconcile the reservation separately after release.
    pub async fn succeeded(&self, lease: &RunLease, now: i64) -> Result<(), Error> {
        self.transition(lease.owner, lease.run.id, now, true).await
    }
    /// Only when the caller can prove no network request was dispatched.
    /// The reservation remains until separately reconciled.
    pub async fn not_sent(&self, lease: &RunLease, now: i64) -> Result<(), Error> {
        self.transition(lease.owner, lease.run.id, now, false).await
    }
    async fn transition(
        &self,
        owner: Uuid,
        run: Uuid,
        now: i64,
        success: bool,
    ) -> Result<(), Error> {
        let owner = Self::owner(owner)?;
        let mut tx = self.writable().await?;
        let mut schedule = Self::read(&mut tx, &owner)
            .await?
            .ok_or(Error::MissingSchedule)?;
        if success {
            schedule.succeeded(run, now)?;
        } else {
            schedule.not_sent(run, now)?;
        }
        Self::save(&mut tx, &owner, &schedule).await?;
        tx.commit().await.map_err(|_| Error::Database)
    }
    /// Used after a crash or unknown outcome only after the caller has reviewed
    /// the provider result. It cannot run while a cooperating process holds the
    /// lease. It does not settle the associated reservation.
    pub async fn reconcile_for_retry(&self, owner: Uuid, run: Uuid, now: i64) -> Result<(), Error> {
        let _request = self.ledger.acquire_request_lease(run)?;
        self.transition(owner, run, now, false).await
    }
    pub async fn rebase_clock(&self, owner: Uuid, now: i64) -> Result<(), Error> {
        let owner = Self::owner(owner)?;
        let mut tx = self.writable().await?;
        let mut schedule = Self::read(&mut tx, &owner)
            .await?
            .ok_or(Error::MissingSchedule)?;
        schedule.rebase_clock(now)?;
        Self::save(&mut tx, &owner, &schedule).await?;
        tx.commit().await.map_err(|_| Error::Database)
    }
    pub async fn force_rebase_clock(&self, owner: Uuid, now: i64) -> Result<(), Error> {
        let owner = Self::owner(owner)?;
        let mut tx = self.writable().await?;
        let mut schedule = Self::read(&mut tx, &owner)
            .await?
            .ok_or(Error::MissingSchedule)?;
        schedule.force_rebase_clock(now)?;
        Self::save(&mut tx, &owner, &schedule).await?;
        tx.commit().await.map_err(|_| Error::Database)
    }
    pub async fn begin_manual_auto(&self, owner: Uuid, now: i64, estimated_microusd: i64) -> Result<DreamRun, Error> {
        let key = Self::owner(owner)?;
        let mut tx = self.writable().await?;
        let mut schedule = match Self::read(&mut tx, &key).await? {
            Some(s) => s,
            None => {
                let mut s = DreamSchedule::new(86_400, 300, now)?;
                s.configure(true, 86_400, 300, now)?;
                s
            }
        };
        if !schedule.enabled() {
            schedule.configure(true, schedule.interval_seconds(), schedule.retry_seconds(), now)?;
        }
        let run = schedule.begin_manual(now)?;
        Self::save(&mut tx, &key, &schedule).await?;
        tx.commit().await.map_err(|_| Error::Database)?;
        if let Err(err) = self.ledger.precheck_auto(run.id, "memory_summary", estimated_microusd, now).await {
            let _ = self.transition(owner, run.id, now, false).await;
            return Err(err.into());
        }
        Ok(run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn enable_or_resume_retains_deadline_and_unresolved_run() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("ledger.db")).await.unwrap();
        ledger
            .configure_task("memory_summary", 100, 40)
            .await
            .unwrap();
        let dream = DreamLedger::open(ledger).await.unwrap();
        let owner = Uuid::new_v4();
        assert_eq!(
            dream.enable_or_resume(owner, 60, 60, 10).await.unwrap(),
            Due::Waiting { until_unix: 70 }
        );
        assert_eq!(
            dream.enable_or_resume(owner, 60, 60, 50).await.unwrap(),
            Due::Waiting { until_unix: 70 }
        );
        assert_eq!(
            dream.enable_or_resume(owner, 60, 60, 70).await.unwrap(),
            Due::Ready
        );
        let lease = dream.begin(owner, 70, 100, 40).await.unwrap();
        let run = lease.run;
        drop(lease);
        assert_eq!(
            dream.enable_or_resume(owner, 120, 60, 80).await.unwrap(),
            Due::InFlight(run)
        );
    }
    #[tokio::test]
    async fn executor_commits_then_advances_and_preserves_charge() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("ledger.db")).await.unwrap();
        ledger
            .configure_task("memory_summary", 100, 40)
            .await
            .unwrap();
        let dream = DreamLedger::open(ledger.clone()).await.unwrap();
        let owner = Uuid::new_v4();
        dream.configure(owner, true, 60, 60, 10).await.unwrap();
        let stored = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let target = stored.clone();
        let result = dream
            .execute_due(
                RunPolicy {
                    owner,
                    started_unix: 70,
                    expected_limit: 100,
                    expected_maximum: 40,
                },
                |run| async move {
                    assert!(!run.id.is_nil());
                    ProviderOutcome::<_, ()>::Completed("summary")
                },
                move |summary| async move {
                    *target.lock().unwrap() = summary.to_owned();
                    Ok::<_, ()>(())
                },
                || 75,
            )
            .await
            .unwrap();
        assert!(matches!(result, Execution::Saved { .. }));
        assert_eq!(&*stored.lock().unwrap(), "summary");
        assert_eq!(
            dream.inspect(owner, 134).await.unwrap(),
            Due::Waiting { until_unix: 135 }
        );
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, 40);
    }

    #[tokio::test]
    async fn executor_keeps_unknown_and_commit_failures_unresolved() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("ledger.db")).await.unwrap();
        ledger
            .configure_task("memory_summary", 100, 10)
            .await
            .unwrap();
        let dream = DreamLedger::open(ledger.clone()).await.unwrap();
        let owner = Uuid::new_v4();
        dream.configure(owner, true, 60, 60, 10).await.unwrap();
        let result = dream
            .execute_due(
                RunPolicy {
                    owner,
                    started_unix: 70,
                    expected_limit: 100,
                    expected_maximum: 10,
                },
                |_| async { ProviderOutcome::<(), _>::Unknown("timeout") },
                |_| async { Ok::<_, ()>(()) },
                || 71,
            )
            .await
            .unwrap();
        let id = match result {
            Execution::Unknown {
                run,
                error: "timeout",
            } => run.id,
            _ => panic!("expected uncertain outcome"),
        };
        assert!(
            matches!(dream.inspect(owner, 71).await.unwrap(), Due::InFlight(run) if run.id == id)
        );
        dream.reconcile_for_retry(owner, id, 71).await.unwrap();
        let result = dream
            .execute_due(
                RunPolicy {
                    owner,
                    started_unix: 131,
                    expected_limit: 100,
                    expected_maximum: 10,
                },
                |_| async { ProviderOutcome::<_, ()>::Completed("result") },
                |_| async { Err::<(), _>("disk full") },
                || 132,
            )
            .await
            .unwrap();
        let id = match result {
            Execution::CommitFailed {
                run,
                error: "disk full",
            } => run.id,
            _ => panic!("expected commit failure"),
        };
        assert!(
            matches!(dream.inspect(owner, 132).await.unwrap(), Due::InFlight(run) if run.id == id)
        );
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, 20);
    }

    #[tokio::test]
    async fn dropping_executor_during_request_or_commit_leaves_recoverable_run() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("ledger.db")).await.unwrap();
        ledger
            .configure_task("memory_summary", 100, 10)
            .await
            .unwrap();
        let dream = DreamLedger::open(ledger.clone()).await.unwrap();
        let owner = Uuid::new_v4();
        dream.configure(owner, true, 60, 60, 10).await.unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            dream.execute_due(
                RunPolicy {
                    owner,
                    started_unix: 70,
                    expected_limit: 100,
                    expected_maximum: 10,
                },
                |_| std::future::pending::<ProviderOutcome<(), ()>>(),
                |_| async { Ok::<_, ()>(()) },
                || 71,
            ),
        )
        .await;
        assert!(result.is_err());
        let id = match dream.inspect(owner, 71).await.unwrap() {
            Due::InFlight(run) => run.id,
            _ => panic!("run must remain in flight"),
        };
        dream.reconcile_for_retry(owner, id, 71).await.unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            dream.execute_due(
                RunPolicy {
                    owner,
                    started_unix: 131,
                    expected_limit: 100,
                    expected_maximum: 10,
                },
                |_| async { ProviderOutcome::<_, ()>::Completed(()) },
                |_| std::future::pending::<Result<(), ()>>(),
                || 132,
            ),
        )
        .await;
        assert!(result.is_err());
        assert!(matches!(
            dream.inspect(owner, 132).await.unwrap(),
            Due::InFlight(_)
        ));
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, 20);
    }

    #[tokio::test]
    async fn executor_known_not_sent_retries_after_delay() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("ledger.db")).await.unwrap();
        ledger
            .configure_task("memory_summary", 100, 10)
            .await
            .unwrap();
        let dream = DreamLedger::open(ledger.clone()).await.unwrap();
        let owner = Uuid::new_v4();
        dream.configure(owner, true, 60, 60, 10).await.unwrap();
        let result = dream
            .execute_due(
                RunPolicy {
                    owner,
                    started_unix: 70,
                    expected_limit: 100,
                    expected_maximum: 10,
                },
                |_| async { ProviderOutcome::<(), _>::NotSent("local validation") },
                |_| async { Ok::<_, ()>(()) },
                || 71,
            )
            .await
            .unwrap();
        assert!(matches!(
            result,
            Execution::NotSent {
                error: "local validation",
                ..
            }
        ));
        assert_eq!(
            dream.inspect(owner, 130).await.unwrap(),
            Due::Waiting { until_unix: 131 }
        );
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, 10);
    }

    #[test]
    fn dream_child() {
        let Some(dir) = std::env::var_os("CHAT_DREAM_TEST_DIRECTORY") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        let owner = Uuid::parse_str(&std::env::var("CHAT_DREAM_TEST_OWNER").unwrap()).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let ledger = runtime
            .block_on(Ledger::open(&dir.join("ledger.db")))
            .unwrap();
        let dream = runtime.block_on(DreamLedger::open(ledger)).unwrap();
        let lease = runtime.block_on(dream.begin(owner, 70, 100, 40)).unwrap();
        std::fs::write(dir.join("child-ready"), lease.run.id.to_string()).unwrap();
        for _ in 0..500 {
            if dir.join("child-release").exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("parent did not release child");
    }

    #[tokio::test]
    async fn another_process_cannot_duplicate_or_reconcile_active_dream() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("ledger.db")).await.unwrap();
        ledger
            .configure_task("memory_summary", 100, 40)
            .await
            .unwrap();
        let dream = DreamLedger::open(ledger.clone()).await.unwrap();
        let owner = Uuid::new_v4();
        dream.configure(owner, true, 60, 60, 10).await.unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "dreaming::tests::dream_child", "--nocapture"])
            .env("CHAT_DREAM_TEST_DIRECTORY", dir.path())
            .env("CHAT_DREAM_TEST_OWNER", owner.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..300 {
            if dir.path().join("child-ready").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let ready = std::fs::read_to_string(dir.path().join("child-ready"));
        if ready.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child did not claim dream");
        }
        let id = Uuid::parse_str(&ready.unwrap()).unwrap();
        let duplicate = dream.begin(owner, 70, 100, 40).await;
        let reconciliation = dream.reconcile_for_retry(owner, id, 71).await;
        let settlement = ledger.settle(id, 0).await;
        std::fs::write(dir.path().join("child-release"), b"done").unwrap();
        assert!(child.wait().unwrap().success());
        assert!(matches!(
            duplicate,
            Err(Error::Schedule(ScheduleError::Busy))
        ));
        assert_eq!(
            reconciliation,
            Err(Error::Budget(BudgetError::RequestActive))
        );
        assert_eq!(settlement, Err(BudgetError::RequestActive));
        dream.reconcile_for_retry(owner, id, 71).await.unwrap();
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, 40);
    }

    #[tokio::test]
    async fn concurrent_runners_reserve_once_and_recover_unknown_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.db");
        let a = Ledger::open(&path).await.unwrap();
        a.configure_task("memory_summary", 100, 40).await.unwrap();
        let b = Ledger::open(&path).await.unwrap();
        let first = DreamLedger::open(a.clone()).await.unwrap();
        let second = DreamLedger::open(b.clone()).await.unwrap();
        let owner = Uuid::new_v4();
        first.configure(owner, true, 60, 60, 10).await.unwrap();
        assert_eq!(
            first.inspect(owner, 69).await.unwrap(),
            Due::Waiting { until_unix: 70 }
        );
        let (one, two) = tokio::join!(
            first.begin(owner, 70, 100, 40),
            second.begin(owner, 70, 100, 40)
        );
        let lease = match (one, two) {
            (Ok(lease), Err(Error::Schedule(ScheduleError::Busy)))
            | (Err(Error::Schedule(ScheduleError::Busy)), Ok(lease)) => lease,
            _ => panic!("exactly one runner must claim the schedule"),
        };
        let id = lease.run.id;
        assert_eq!(a.balance().await.unwrap().committed_microusd, 40);
        assert_eq!(a.settle(id, 0).await, Err(BudgetError::RequestActive));
        assert_eq!(
            second.reconcile_for_retry(owner, id, 71).await,
            Err(Error::Budget(BudgetError::RequestActive))
        );
        drop(lease);
        drop(first);
        drop(second);
        let reopened = DreamLedger::open(Ledger::open(&path).await.unwrap())
            .await
            .unwrap();
        assert!(
            matches!(reopened.inspect(owner, 72).await.unwrap(), Due::InFlight(run) if run.id == id)
        );
        assert_eq!(
            reopened.configure(owner, false, 60, 60, 72).await,
            Err(Error::Schedule(ScheduleError::Busy))
        );
        reopened.reconcile_for_retry(owner, id, 72).await.unwrap();
        assert_eq!(
            reopened.inspect(owner, 131).await.unwrap(),
            Due::Waiting { until_unix: 132 }
        );
        assert_eq!(a.balance().await.unwrap().committed_microusd, 40);
        a.settle(id, 35).await.unwrap();
        assert_eq!(a.balance().await.unwrap().committed_microusd, 35);
    }

    #[tokio::test]
    async fn failed_reservation_is_atomic_and_success_requires_a_valid_lease() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("ledger.db")).await.unwrap();
        ledger
            .configure_task("memory_summary", 100, 40)
            .await
            .unwrap();
        let dream = DreamLedger::open(ledger.clone()).await.unwrap();
        let owner = Uuid::new_v4();
        dream.configure(owner, true, 60, 60, 100).await.unwrap();
        assert!(matches!(
            dream.begin(owner, 160, 100, 41).await,
            Err(Error::Budget(BudgetError::PolicyChanged))
        ));
        assert_eq!(dream.inspect(owner, 160).await.unwrap(), Due::Ready);
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, 0);
        ledger
            .configure_task("memory_summary", 39, 40)
            .await
            .unwrap();
        assert!(matches!(
            dream.begin(owner, 160, 39, 40).await,
            Err(Error::Budget(BudgetError::LimitExceeded))
        ));
        assert_eq!(dream.inspect(owner, 160).await.unwrap(), Due::Ready);
        ledger
            .configure_task("memory_summary", 100, 40)
            .await
            .unwrap();
        let lease = dream.begin(owner, 160, 100, 40).await.unwrap();
        dream.succeeded(&lease, 161).await.unwrap();
        assert_eq!(
            dream.inspect(owner, 220).await.unwrap(),
            Due::Waiting { until_unix: 221 }
        );
        assert_eq!(
            dream.succeeded(&lease, 162).await,
            Err(Error::Schedule(ScheduleError::WrongRun))
        );
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, 40);
    }

    #[tokio::test]
    async fn no_send_retry_and_clock_rebase_do_not_settle_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("ledger.db")).await.unwrap();
        ledger
            .configure_task("memory_summary", 100, 10)
            .await
            .unwrap();
        let dream = DreamLedger::open(ledger.clone()).await.unwrap();
        let owner = Uuid::new_v4();
        dream.configure(owner, true, 60, 60, 100).await.unwrap();
        let lease = dream.begin(owner, 160, 100, 10).await.unwrap();
        assert_eq!(
            dream.rebase_clock(owner, 10).await,
            Err(Error::Schedule(ScheduleError::Busy))
        );
        dream.not_sent(&lease, 161).await.unwrap();
        drop(lease);
        assert!(matches!(
            dream.inspect(owner, 150).await.unwrap(),
            Due::ClockBackwards { .. }
        ));
        dream.rebase_clock(owner, 150).await.unwrap();
        assert_eq!(
            dream.inspect(owner, 150).await.unwrap(),
            Due::Waiting { until_unix: 210 }
        );
        assert_eq!(ledger.balance().await.unwrap().committed_microusd, 10);
    }
}

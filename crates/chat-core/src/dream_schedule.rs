//! Durable scheduling state for offline memory summaries.
//!
//! This module does not run tasks, persist state, hold credentials, or enforce
//! a spending limit. Callers must acquire an exclusive per-memory lock, reload
//! the latest state, and atomically persist every mutation before releasing the
//! lock. In particular, persist `begin` before dispatching a paid request.
//! Keep the lock across both operations where another process may otherwise
//! start the same job. A persisted in-flight job deliberately remains blocked
//! after restart; its provider outcome may be unknown and require reconciliation.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const MIN_INTERVAL_SECONDS: u64 = 60;
pub const MAX_INTERVAL_SECONDS: u64 = 365 * 24 * 60 * 60;
const MAX_JSON_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleError {
    InvalidConfiguration,
    InvalidTime,
    ClockBackwards,
    Busy,
    NotDue,
    WrongRun,
    InvalidSnapshot,
}

/// The lock is provided by the caller, not by this value. Never treat cloned
/// state as a cross-process lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DreamSchedule {
    version: u8,
    enabled: bool,
    interval_seconds: u64,
    retry_seconds: u64,
    last_observed_unix: i64,
    next_due_unix: Option<i64>,
    last_success_unix: Option<i64>,
    in_flight: Option<DreamRun>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DreamRun {
    pub id: Uuid,
    pub started_unix: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Due {
    Disabled,
    Waiting { until_unix: i64 },
    Ready,
    InFlight(DreamRun),
    ClockBackwards { last_observed_unix: i64 },
}

fn valid_interval(seconds: u64) -> bool {
    (MIN_INTERVAL_SECONDS..=MAX_INTERVAL_SECONDS).contains(&seconds)
}
fn add_seconds(now: i64, seconds: u64) -> Result<i64, ScheduleError> {
    if now < 0 {
        return Err(ScheduleError::InvalidTime);
    }
    now.checked_add(i64::try_from(seconds).map_err(|_| ScheduleError::InvalidTime)?)
        .ok_or(ScheduleError::InvalidTime)
}

impl DreamSchedule {
    /// A new schedule starts disabled. Enabling schedules the first run one
    /// full interval later; it does not immediately send a provider request.
    pub fn new(interval_seconds: u64, retry_seconds: u64, now: i64) -> Result<Self, ScheduleError> {
        if !valid_interval(interval_seconds) || !valid_interval(retry_seconds) {
            return Err(ScheduleError::InvalidConfiguration);
        }
        if now < 0 {
            return Err(ScheduleError::InvalidTime);
        }
        Ok(Self {
            version: 1,
            enabled: false,
            interval_seconds,
            retry_seconds,
            last_observed_unix: now,
            next_due_unix: None,
            last_success_unix: None,
            in_flight: None,
        })
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }
    pub fn interval_seconds(&self) -> u64 {
        self.interval_seconds
    }
    pub fn retry_seconds(&self) -> u64 {
        self.retry_seconds
    }
    pub fn last_success_unix(&self) -> Option<i64> {
        self.last_success_unix
    }
    pub fn in_flight(&self) -> Option<DreamRun> {
        self.in_flight
    }

    /// Changing settings resets the next deadline from `now`. Settings cannot
    /// change while an outcome is unresolved.
    pub fn configure(
        &mut self,
        enabled: bool,
        interval_seconds: u64,
        retry_seconds: u64,
        now: i64,
    ) -> Result<(), ScheduleError> {
        if !valid_interval(interval_seconds) || !valid_interval(retry_seconds) {
            return Err(ScheduleError::InvalidConfiguration);
        }
        self.check_time(now)?;
        if self.in_flight.is_some() {
            return Err(ScheduleError::Busy);
        }
        let next = if enabled {
            Some(add_seconds(now, interval_seconds)?)
        } else {
            None
        };
        self.enabled = enabled;
        self.interval_seconds = interval_seconds;
        self.retry_seconds = retry_seconds;
        self.next_due_unix = next;
        self.last_observed_unix = now;
        Ok(())
    }

    /// Inspecting a deadline does not advance the persisted clock watermark.
    pub fn due(&self, now: i64) -> Result<Due, ScheduleError> {
        if now < 0 {
            return Err(ScheduleError::InvalidTime);
        }
        if now < self.last_observed_unix {
            return Ok(Due::ClockBackwards {
                last_observed_unix: self.last_observed_unix,
            });
        }
        if let Some(run) = self.in_flight {
            return Ok(Due::InFlight(run));
        }
        if !self.enabled {
            return Ok(Due::Disabled);
        }
        let next = self.next_due_unix.ok_or(ScheduleError::InvalidSnapshot)?;
        if now < next {
            Ok(Due::Waiting { until_unix: next })
        } else {
            Ok(Due::Ready)
        }
    }

    /// Atomically persist the returned state before dispatching the model call.
    /// The caller must serialize concurrent users of the persisted schedule.
    pub fn begin(&mut self, now: i64) -> Result<DreamRun, ScheduleError> {
        match self.due(now)? {
            Due::Ready => {}
            Due::ClockBackwards { .. } => return Err(ScheduleError::ClockBackwards),
            Due::InFlight(_) => return Err(ScheduleError::Busy),
            Due::Disabled | Due::Waiting { .. } => return Err(ScheduleError::NotDue),
        }
        let run = DreamRun {
            id: Uuid::new_v4(),
            started_unix: now,
        };
        self.in_flight = Some(run);
        self.last_observed_unix = now;
        Ok(run)
    }

    /// Record a successful summary after its L1 commit has succeeded.
    pub fn succeeded(&mut self, id: Uuid, now: i64) -> Result<(), ScheduleError> {
        self.check_run(id, now)?;
        let next = add_seconds(now, self.interval_seconds)?;
        self.in_flight = None;
        self.last_success_unix = Some(now);
        self.last_observed_unix = now;
        self.next_due_unix = Some(next);
        Ok(())
    }

    /// Release a run known not to have reached the provider and delay retry.
    /// Do not use for a timeout, cancellation, crash, or ambiguous response.
    pub fn not_sent(&mut self, id: Uuid, now: i64) -> Result<(), ScheduleError> {
        self.check_run(id, now)?;
        let next = add_seconds(now, self.retry_seconds)?;
        self.in_flight = None;
        self.last_observed_unix = now;
        self.next_due_unix = Some(next);
        Ok(())
    }

    /// After an operator has reconciled an ambiguous request, clear the run and
    /// schedule a retry. This does not settle a separate budget reservation.
    pub fn resolve_unknown_for_retry(&mut self, id: Uuid, now: i64) -> Result<(), ScheduleError> {
        self.not_sent(id, now)
    }

    /// Begin an immediate manual run when enabled and not already in-flight.
    pub fn begin_manual(&mut self, now: i64) -> Result<DreamRun, ScheduleError> {
        if now < 0 {
            return Err(ScheduleError::InvalidTime);
        }
        if now < self.last_observed_unix {
            return Err(ScheduleError::ClockBackwards);
        }
        if self.in_flight.is_some() {
            return Err(ScheduleError::Busy);
        }
        if !self.enabled {
            return Err(ScheduleError::NotDue);
        }
        let run = DreamRun {
            id: Uuid::new_v4(),
            started_unix: now,
        };
        self.in_flight = Some(run);
        self.last_observed_unix = now;
        Ok(run)
    }

    /// Explicit clock correction; no in-flight job can be bypassed this way.
    /// Rebase restarts the full interval and should only be used after the
    /// system clock has been checked by the user or operator.
    pub fn rebase_clock(&mut self, now: i64) -> Result<(), ScheduleError> {
        if self.in_flight.is_some() {
            return Err(ScheduleError::Busy);
        }
        if now < 0 {
            return Err(ScheduleError::InvalidTime);
        }
        let next = if self.enabled {
            Some(add_seconds(now, self.interval_seconds)?)
        } else {
            None
        };
        self.last_observed_unix = now;
        self.last_success_unix = self.last_success_unix.filter(|time| *time <= now);
        self.next_due_unix = next;
        Ok(())
    }

    /// Recover from a backwards clock even while a run is still in-flight,
    /// preserving the in-flight marker so reconciliation cannot be bypassed.
    pub fn force_rebase_clock(&mut self, now: i64) -> Result<(), ScheduleError> {
        if now < 0 {
            return Err(ScheduleError::InvalidTime);
        }
        let next = if self.enabled {
            Some(add_seconds(now, self.interval_seconds)?)
        } else {
            None
        };
        if let Some(ref mut run) = self.in_flight {
            run.started_unix = run.started_unix.min(now);
        }
        self.last_observed_unix = now;
        self.last_success_unix = self.last_success_unix.filter(|time| *time <= now);
        self.next_due_unix = next;
        Ok(())
    }

    pub fn to_json(&self) -> Result<String, ScheduleError> {
        self.validate()?;
        let json = serde_json::to_string(self).map_err(|_| ScheduleError::InvalidSnapshot)?;
        if json.len() > MAX_JSON_BYTES {
            return Err(ScheduleError::InvalidSnapshot);
        }
        Ok(json)
    }
    pub fn from_json(json: &str) -> Result<Self, ScheduleError> {
        if json.len() > MAX_JSON_BYTES {
            return Err(ScheduleError::InvalidSnapshot);
        }
        let value: Self = serde_json::from_str(json).map_err(|_| ScheduleError::InvalidSnapshot)?;
        value.validate()?;
        Ok(value)
    }
    fn validate(&self) -> Result<(), ScheduleError> {
        if self.version != 1
            || !valid_interval(self.interval_seconds)
            || !valid_interval(self.retry_seconds)
            || self.last_observed_unix < 0
            || self.enabled != self.next_due_unix.is_some()
            || self.next_due_unix.is_some_and(|v| v < 0)
            || self
                .last_success_unix
                .is_some_and(|v| v < 0 || v > self.last_observed_unix)
            || self.in_flight.is_some_and(|v| {
                !self.enabled
                    || v.started_unix < 0
                    || v.started_unix > self.last_observed_unix
                    || v.id.is_nil()
            })
        {
            return Err(ScheduleError::InvalidSnapshot);
        }
        Ok(())
    }
    fn check_time(&self, now: i64) -> Result<(), ScheduleError> {
        if now < 0 {
            Err(ScheduleError::InvalidTime)
        } else if now < self.last_observed_unix {
            Err(ScheduleError::ClockBackwards)
        } else {
            Ok(())
        }
    }
    fn check_run(&self, id: Uuid, now: i64) -> Result<(), ScheduleError> {
        self.check_time(now)?;
        if !self.in_flight.is_some_and(|v| v.id == id) {
            return Err(ScheduleError::WrongRun);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_run_waits_then_success_schedules_from_completion() {
        let mut s = DreamSchedule::new(3600, 60, 100).unwrap();
        assert_eq!(s.due(100), Ok(Due::Disabled));
        s.configure(true, 3600, 60, 100).unwrap();
        assert_eq!(s.due(3699), Ok(Due::Waiting { until_unix: 3700 }));
        assert_eq!(s.begin(3699), Err(ScheduleError::NotDue));
        let run = s.begin(3700).unwrap();
        assert_eq!(s.begin(3700), Err(ScheduleError::Busy));
        assert_eq!(
            s.succeeded(Uuid::new_v4(), 3800),
            Err(ScheduleError::WrongRun)
        );
        s.succeeded(run.id, 3800).unwrap();
        assert_eq!(s.last_success_unix(), Some(3800));
        assert_eq!(s.due(7399), Ok(Due::Waiting { until_unix: 7400 }));
        assert_eq!(s.due(7400), Ok(Due::Ready));
    }

    #[test]
    fn restart_preserves_unknown_outcome_and_reconciliation_delays_retry() {
        let mut s = DreamSchedule::new(120, 60, 10).unwrap();
        s.configure(true, 120, 60, 10).unwrap();
        let run = s.begin(130).unwrap();
        let mut recovered = DreamSchedule::from_json(&s.to_json().unwrap()).unwrap();
        assert_eq!(recovered.due(10000), Ok(Due::InFlight(run)));
        assert_eq!(
            recovered.configure(false, 120, 60, 10000),
            Err(ScheduleError::Busy)
        );
        assert_eq!(recovered.rebase_clock(1), Err(ScheduleError::Busy));
        recovered.resolve_unknown_for_retry(run.id, 10000).unwrap();
        assert_eq!(recovered.due(10059), Ok(Due::Waiting { until_unix: 10060 }));
        assert_eq!(recovered.due(10060), Ok(Due::Ready));
    }

    #[test]
    fn backwards_clock_blocks_mutation_until_catchup_or_explicit_rebase() {
        let mut s = DreamSchedule::new(120, 60, 100).unwrap();
        s.configure(true, 120, 60, 100).unwrap();
        assert_eq!(
            s.due(99),
            Ok(Due::ClockBackwards {
                last_observed_unix: 100
            })
        );
        assert_eq!(s.begin(99), Err(ScheduleError::ClockBackwards));
        assert_eq!(
            s.configure(false, 120, 60, 99),
            Err(ScheduleError::ClockBackwards)
        );
        s.rebase_clock(50).unwrap();
        assert_eq!(s.due(169), Ok(Due::Waiting { until_unix: 170 }));
        assert_eq!(s.due(170), Ok(Due::Ready));
    }

    #[test]
    fn validates_persisted_state_and_avoids_partial_mutations_on_overflow() {
        let mut s = DreamSchedule::new(60, 60, 0).unwrap();
        let original = s.clone();
        assert_eq!(
            s.configure(true, 60, 60, i64::MAX),
            Err(ScheduleError::InvalidTime)
        );
        assert_eq!(s, original);
        assert!(DreamSchedule::from_json(r#"{"version":1,"enabled":true,"interval_seconds":60,"retry_seconds":60,"last_observed_unix":0,"next_due_unix":null,"last_success_unix":null,"in_flight":null}"#).is_err());
        assert!(DreamSchedule::new(0, 60, 0).is_err());
        assert!(DreamSchedule::new(60, MAX_INTERVAL_SECONDS + 1, 0).is_err());
        assert!(DreamSchedule::from_json(&" ".repeat(MAX_JSON_BYTES + 1)).is_err());
    }

    #[test]
    fn force_rebase_recovers_backwards_clock_while_in_flight_and_begin_manual_works() {
        let mut s = DreamSchedule::new(3600, 60, 1000).unwrap();
        s.configure(true, 3600, 60, 1000).unwrap();
        let run = s.begin_manual(1010).unwrap();
        assert_eq!(s.begin_manual(1015), Err(ScheduleError::Busy));
        // Clock jumps backward while run is in flight: force_rebase_clock unblocks without losing run.
        s.force_rebase_clock(500).unwrap();
        assert!(s.in_flight().is_some());
        s.succeeded(run.id, 505).unwrap();
        assert!(s.in_flight().is_none());
    }
}

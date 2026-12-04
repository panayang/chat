//! Background and on-demand L2 -> L1 Dreaming summarization worker.
use crate::gateway::{GatewayError, GatewayRegistry};
use chat_core::memory::{MemoryError, MemoryStore};
use chat_store::{Error as StoreError, Store};
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug)]
pub enum DreamError {
    NoRoute,
    NotFound,
    Disabled,
    Memory(MemoryError),
    Store(StoreError),
    Gateway(GatewayError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DreamOutcome {
    pub revision: u64,
    pub store_revision: i64,
    pub actual_microusd: i64,
    pub fact_count: usize,
}

/// Execute one L2 -> L1 compression pass for an active user account.
/// Concurrent user memory writes do not lose facts; concurrent destructive
/// deletes advance `destructive_revision` and cause safe retry/abort.
pub async fn run_dream_for_owner(
    store: &Store,
    gateways: &GatewayRegistry,
    owner_id: Uuid,
) -> Result<DreamOutcome, DreamError> {
    let snapshot = gateways.snapshot().map_err(|_| DreamError::NoRoute)?;
    let gateway = snapshot
        .get("memory_summary")
        .or_else(|| snapshot.get("conversation"))
        .ok_or(DreamError::NoRoute)?
        .clone();

    let (_initial_rev, memory) = store
        .load_memory_for_owner_internal(owner_id)
        .await
        .map_err(|e| match e {
            StoreError::NotFound => DreamError::NotFound,
            other => DreamError::Store(other),
        })?;
    if !memory.enabled() {
        return Err(DreamError::Disabled);
    }
    let job = memory.begin_summary().map_err(DreamError::Memory)?;
    let fact_count = job.facts().len();
    let prompt = MemoryStore::build_dream_prompt(&job, 64 * 1024).map_err(DreamError::Memory)?;
    let request_id = Uuid::new_v4();
    let (summary_text, actual_microusd) = gateway
        .run_internal_dream(owner_id, request_id, &prompt)
        .await
        .map_err(DreamError::Gateway)?;

    // Reload and merge against latest memory state so concurrent non-destructive
    // additions are preserved via tolerant summary commit.
    for attempt in 0..3 {
        let (latest_rev, mut latest_memory) = store
            .load_memory_for_owner_internal(owner_id)
            .await
            .map_err(DreamError::Store)?;
        if !latest_memory.enabled() {
            return Err(DreamError::Disabled);
        }
        latest_memory
            .commit_summary_tolerant(
                latest_memory.begin_summary().map_err(DreamError::Memory)?,
                summary_text.clone(),
            )
            .map_err(DreamError::Memory)?;
        match store
            .save_memory_for_owner_internal(owner_id, &latest_memory, Some(latest_rev))
            .await
        {
            Ok(store_revision) => {
                let _ = store.mark_dream_completed(owner_id).await;
                return Ok(DreamOutcome {
                    revision: latest_memory.revision(),
                    store_revision,
                    actual_microusd,
                    fact_count,
                });
            }
            Err(StoreError::Conflict) if attempt < 2 => continue,
            Err(err) => return Err(DreamError::Store(err)),
        }
    }
    Err(DreamError::Store(StoreError::Conflict))
}

/// Spawn periodic Dreaming scheduler checking due owners once per minute.
pub fn spawn_dreaming_worker(
    store: Store,
    gateways: GatewayRegistry,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate startup burst; run on first periodic tick.
        tick.tick().await;
        loop {
            tick.tick().await;
            let Ok(due) = store.list_due_dream_owners(32).await else {
                continue;
            };
            for record in due {
                match run_dream_for_owner(&store, &gateways, record.owner_id).await {
                    Ok(_) => {}
                    Err(DreamError::NotFound | DreamError::Disabled) => {
                        let _ = store.mark_dream_completed(record.owner_id).await;
                    }
                    Err(_) => {}
                }
            }
        }
    })
}

//! Run against a disposable PostgreSQL database with CHAT_TEST_DATABASE_URL set.
use chat_budget::{Balance, DispatchError, DispatchOutcome, Error, Ledger};
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

async fn isolated_pool() -> sqlx::PgPool {
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let schema = format!("budget_test_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    PgPoolOptions::new()
        .max_connections(24)
        .after_connect(move |connection, _| {
            let statement = format!("SET search_path TO {schema}");
            Box::pin(async move {
                sqlx::query(&statement).execute(connection).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL database"]
async fn reservations_are_concurrent_safe_and_fail_closed() {
    let pool = isolated_pool().await;
    let ledger = Ledger::new(pool);
    ledger.migrate().await.unwrap();
    let user = Uuid::new_v4();
    let other = Uuid::new_v4();
    ledger.set_service_limit(1000).await.unwrap();
    ledger.set_user_limit(user, 1000).await.unwrap();
    ledger.set_user_limit(other, 1000).await.unwrap();

    let mut tasks = Vec::new();
    for _ in 0..24 {
        let ledger = ledger.clone();
        tasks.push(tokio::spawn(async move {
            let id = Uuid::new_v4();
            (id, ledger.reserve(id, user, 100).await)
        }));
    }
    let mut accepted = Vec::new();
    for task in tasks {
        let (id, result) = task.await.unwrap();
        match result {
            Ok(()) => accepted.push(id),
            Err(error) => assert_eq!(error, Error::LimitExceeded),
        }
    }
    assert_eq!(accepted.len(), 10);
    assert_eq!(
        ledger.service_balance().await.unwrap(),
        Balance {
            limit_microusd: 1000,
            spent_microusd: 0,
            reserved_microusd: 1000
        }
    );
    assert_eq!(
        ledger.reserve(Uuid::new_v4(), other, 1).await,
        Err(Error::LimitExceeded)
    );
    assert_eq!(
        ledger.reserve(accepted[0], user, 100).await,
        Err(Error::DuplicateRequest)
    );

    let mut marks = Vec::new();
    for _ in 0..8 {
        let ledger = ledger.clone();
        let id = accepted[0];
        marks.push(tokio::spawn(async move {
            ledger.mark_dispatched(id, user).await
        }));
    }
    let mut successes = 0;
    for mark in marks {
        if mark.await.unwrap().is_ok() {
            successes += 1;
        }
    }
    assert_eq!(successes, 1);
    assert_eq!(
        ledger.release_before_dispatch(accepted[0], user).await,
        Err(Error::InvalidState)
    );
    assert_eq!(
        ledger.user_balance(user).await.unwrap().reserved_microusd,
        1000
    );
    ledger.settle(accepted[0], user, 150).await.unwrap();
    ledger.settle(accepted[0], user, 150).await.unwrap();
    assert_eq!(
        ledger.settle(accepted[0], user, 151).await,
        Err(Error::ConflictingSettlement)
    );
    assert_eq!(
        ledger.reserve(Uuid::new_v4(), other, 1).await,
        Err(Error::LimitExceeded)
    );
    for id in &accepted[1..] {
        ledger.release_before_dispatch(*id, user).await.unwrap();
    }
    assert_eq!(
        ledger.service_balance().await.unwrap(),
        Balance {
            limit_microusd: 1000,
            spent_microusd: 150,
            reserved_microusd: 0
        }
    );
    assert_eq!(
        ledger.user_balance(user).await.unwrap(),
        Balance {
            limit_microusd: 1000,
            spent_microusd: 150,
            reserved_microusd: 0
        }
    );
    ledger.set_user_limit(other, 10).await.unwrap();
    assert_eq!(
        ledger.reserve(Uuid::new_v4(), other, 11).await,
        Err(Error::LimitExceeded)
    );
    assert_eq!(ledger.service_balance().await.unwrap().reserved_microusd, 0);
    let id = Uuid::new_v4();
    ledger.reserve(id, other, 10).await.unwrap();
    assert_eq!(ledger.settle(id, other, 1).await, Err(Error::InvalidState));
    ledger.mark_dispatched(id, other).await.unwrap();
    // An unknown provider outcome retains the reservation rather than releasing it.
    assert_eq!(
        ledger.user_balance(other).await.unwrap().reserved_microusd,
        10
    );
    ledger.settle(id, other, 4).await.unwrap();
    assert_eq!(
        ledger.user_balance(other).await.unwrap(),
        Balance {
            limit_microusd: 10,
            spent_microusd: 4,
            reserved_microusd: 0
        }
    );
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn dispatch_never_sends_after_denial_and_retains_unknown_cost() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let pool = isolated_pool().await;
    let ledger = Ledger::new(pool);
    ledger.migrate().await.unwrap();
    let user = Uuid::new_v4();
    ledger.set_service_limit(100).await.unwrap();
    ledger.set_user_limit(user, 100).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let request = Uuid::new_v4();
    let count = calls.clone();
    let result = ledger
        .dispatch(request, user, 60, move || async move {
            count.fetch_add(1, Ordering::SeqCst);
            DispatchOutcome::<()>::Unknown
        })
        .await;
    assert_eq!(result, Err(DispatchError::UnknownOutcome));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        ledger.service_balance().await.unwrap().reserved_microusd,
        60
    );
    let count = calls.clone();
    let denied = ledger
        .dispatch(Uuid::new_v4(), user, 50, move || async move {
            count.fetch_add(1, Ordering::SeqCst);
            DispatchOutcome::Confirmed {
                value: (),
                actual_microusd: 1,
            }
        })
        .await;
    assert_eq!(
        denied,
        Err(DispatchError::Reservation(Error::LimitExceeded))
    );
    let count = calls.clone();
    let duplicate = ledger
        .dispatch(request, user, 1, move || async move {
            count.fetch_add(1, Ordering::SeqCst);
            DispatchOutcome::Confirmed {
                value: (),
                actual_microusd: 1,
            }
        })
        .await;
    assert_eq!(
        duplicate,
        Err(DispatchError::Reservation(Error::DuplicateRequest))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let value = ledger
        .dispatch(Uuid::new_v4(), user, 40, || async {
            DispatchOutcome::Confirmed {
                value: "ok",
                actual_microusd: 25,
            }
        })
        .await
        .unwrap();
    assert_eq!(value, "ok");
    let balance = ledger.user_balance(user).await.unwrap();
    assert_eq!(balance.reserved_microusd, 60);
    assert_eq!(balance.spent_microusd, 25);
    let (started, observed) = tokio::sync::oneshot::channel();
    let worker_ledger = ledger.clone();
    let task = tokio::spawn(async move {
        worker_ledger
            .dispatch(Uuid::new_v4(), user, 10, || async move {
                let _ = started.send(());
                std::future::pending::<DispatchOutcome<()>>().await
            })
            .await
    });
    observed.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let (service, user_balance) = ledger.balances(user).await.unwrap();
    assert_eq!(service.reserved_microusd, 70);
    assert_eq!(user_balance.reserved_microusd, 70);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL database"]
async fn same_prompt_is_serialized_across_concurrent_requests_until_reconciled() {
    let ledger = Ledger::new(isolated_pool().await);
    ledger.migrate().await.unwrap();
    let user = Uuid::new_v4();
    let conversation = Uuid::new_v4();
    let leaf = Uuid::new_v4();
    ledger.set_service_limit(1000).await.unwrap();
    ledger.set_user_limit(user, 1000).await.unwrap();
    let mut tasks = Vec::new();
    for _ in 0..12 {
        let ledger = ledger.clone();
        tasks.push(tokio::spawn(async move {
            let id = Uuid::new_v4();
            (
                id,
                ledger
                    .reserve_for_prompt(id, user, 10, conversation, leaf)
                    .await,
            )
        }));
    }
    let mut winner = None;
    for task in tasks {
        let (id, result) = task.await.unwrap();
        match result {
            Ok(()) => {
                assert!(winner.replace(id).is_none());
            }
            Err(error) => assert_eq!(error, Error::PromptUnsettled),
        }
    }
    let winner = winner.unwrap();
    assert_eq!(
        ledger
            .pending_for_prompt(user, conversation, leaf)
            .await
            .unwrap(),
        Some(winner)
    );
    assert_eq!(
        ledger
            .pending_for_prompt(Uuid::new_v4(), conversation, leaf)
            .await
            .unwrap(),
        None
    );
    ledger.mark_dispatched(winner, user).await.unwrap();
    ledger.settle(winner, user, 3).await.unwrap();
    assert_eq!(
        ledger
            .pending_for_prompt(user, conversation, leaf)
            .await
            .unwrap(),
        None
    );
    ledger
        .reserve_for_prompt(Uuid::new_v4(), user, 10, conversation, leaf)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn pending_list_is_user_scoped_and_paginated() {
    let ledger = Ledger::new(isolated_pool().await);
    ledger.migrate().await.unwrap();
    let user = Uuid::new_v4();
    let other = Uuid::new_v4();
    ledger.set_service_limit(1000).await.unwrap();
    ledger.set_user_limit(user, 1000).await.unwrap();
    ledger.set_user_limit(other, 1000).await.unwrap();
    for _ in 0..103 {
        ledger.reserve(Uuid::new_v4(), user, 1).await.unwrap();
    }
    let other_request = Uuid::new_v4();
    ledger.reserve(other_request, other, 1).await.unwrap();
    let first = ledger.pending_page(user, None).await.unwrap();
    assert_eq!(first.items.len(), 100);
    assert_eq!(first.next, first.items.last().map(|item| item.request_id));
    let second = ledger.pending_page(user, first.next).await.unwrap();
    assert_eq!(second.items.len(), 3);
    assert_eq!(second.next, None);
    assert!(
        !first
            .items
            .iter()
            .chain(second.items.iter())
            .any(|item| item.request_id == other_request)
    );
    let isolated = ledger.pending_page(other, None).await.unwrap();
    assert_eq!(isolated.items.len(), 1);
    assert_eq!(isolated.items[0].request_id, other_request);
    ledger
        .release_before_dispatch(other_request, other)
        .await
        .unwrap();
    assert!(
        ledger
            .pending_page(other, None)
            .await
            .unwrap()
            .items
            .is_empty()
    );
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn transaction_rolls_back_or_commits_reservation_and_dispatch_together() {
    let ledger = Ledger::new(isolated_pool().await);
    ledger.migrate().await.unwrap();
    let user = Uuid::new_v4();
    let conversation = Uuid::new_v4();
    let leaf = Uuid::new_v4();
    let request = Uuid::new_v4();
    ledger.set_service_limit(100).await.unwrap();
    ledger.set_user_limit(user, 10).await.unwrap();

    // Even an erroneous caller commit after a limit denial must not reserve
    // only the service side of the ledger.
    let mut tx = ledger.begin_transaction().await.unwrap();
    assert_eq!(
        Ledger::reserve_and_mark_prompt(&mut tx, request, user, 30, conversation, leaf).await,
        Err(Error::LimitExceeded)
    );
    tx.commit().await.unwrap();
    let (service, individual) = ledger.balances(user).await.unwrap();
    assert_eq!(service.reserved_microusd, 0);
    assert_eq!(individual.reserved_microusd, 0);
    assert!(
        ledger
            .pending_page(user, None)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    ledger.set_user_limit(user, 100).await.unwrap();

    let mut tx = ledger.begin_transaction().await.unwrap();
    Ledger::reserve_and_mark_prompt(&mut tx, request, user, 30, conversation, leaf)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(
        ledger
            .pending_for_prompt(user, conversation, leaf)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        ledger.user_balance(user).await.unwrap().reserved_microusd,
        0
    );

    let mut tx = ledger.begin_transaction().await.unwrap();
    Ledger::reserve_and_mark_prompt(&mut tx, request, user, 30, conversation, leaf)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let pending = ledger.pending_page(user, None).await.unwrap();
    assert_eq!(pending.items.len(), 1);
    assert_eq!(pending.items[0].state, "in_flight");
    assert_eq!(
        ledger.user_balance(user).await.unwrap().reserved_microusd,
        30
    );
    assert_eq!(
        ledger.release_before_dispatch(request, user).await,
        Err(Error::InvalidState)
    );
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn non_chat_reservation_is_atomic_and_rejects_reuse() {
    let pool = isolated_pool().await;
    let ledger = Ledger::new(pool);
    ledger.migrate().await.unwrap();
    let user = Uuid::new_v4();
    ledger.set_service_limit(1000).await.unwrap();
    ledger.set_user_limit(user, 1000).await.unwrap();
    let id = Uuid::new_v4();
    let mut tx = ledger.begin_transaction().await.unwrap();
    Ledger::reserve_and_mark_tool(&mut tx, id, user, 200)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(ledger.service_balance().await.unwrap().reserved_microusd, 0);
    let mut tx = ledger.begin_transaction().await.unwrap();
    Ledger::reserve_and_mark_tool(&mut tx, id, user, 200)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        ledger.service_balance().await.unwrap().reserved_microusd,
        200
    );
    let page = ledger.pending_page(user, None).await.unwrap();
    assert!(page.items.iter().any(|entry| entry.request_id == id
        && entry.state == "in_flight"
        && entry.conversation_id.is_none()));
    let mut tx = ledger.begin_transaction().await.unwrap();
    assert_eq!(
        Ledger::reserve_and_mark_tool(&mut tx, id, user, 200).await,
        Err(Error::DuplicateRequest)
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn auto_budget_provisioning_period_reset_settle_auto_and_release_on_failure() {
    let pool = isolated_pool().await;
    let ledger = Ledger::new(pool.clone());
    ledger.migrate().await.unwrap();
    ledger.migrate().await.unwrap();

    let user = Uuid::new_v4();
    ledger.set_service_limit(10_000).await.unwrap();
    ledger.set_default_user_limit(500).await.unwrap();
    assert_eq!(ledger.default_user_limit().await.unwrap(), Some(500));

    ledger.ensure_user_account(user, 500).await.unwrap();
    // Second ensure must not overwrite an existing customized user limit.
    ledger.set_user_limit(user, 1_000).await.unwrap();
    ledger.ensure_user_account(user, 200).await.unwrap();
    assert_eq!(ledger.user_balance(user).await.unwrap().limit_microusd, 1_000);

    // release_on_failure works for both 'reserved' and 'in_flight', but never 'settled'.
    let req_reserved = Uuid::new_v4();
    ledger.reserve(req_reserved, user, 400).await.unwrap();
    ledger.release_on_failure(req_reserved, user).await.unwrap();
    assert_eq!(
        ledger.release_on_failure(req_reserved, user).await,
        Err(Error::InvalidState)
    );
    assert_eq!(ledger.user_balance(user).await.unwrap().reserved_microusd, 0);

    let req_inflight = Uuid::new_v4();
    ledger.reserve(req_inflight, user, 400).await.unwrap();
    ledger.mark_dispatched(req_inflight, user).await.unwrap();
    ledger.release_on_failure(req_inflight, user).await.unwrap();
    assert_eq!(ledger.user_balance(user).await.unwrap().reserved_microusd, 0);

    // settle_auto settles both service and user balances atomically.
    let req_settle = Uuid::new_v4();
    ledger.reserve(req_settle, user, 900).await.unwrap();
    ledger.mark_dispatched(req_settle, user).await.unwrap();
    ledger.settle_auto(req_settle, user, 850).await.unwrap();
    assert_eq!(
        ledger.release_on_failure(req_settle, user).await,
        Err(Error::InvalidState)
    );
    assert_eq!(ledger.user_balance(user).await.unwrap().spent_microusd, 850);
    assert_eq!(ledger.service_balance().await.unwrap().spent_microusd, 850);

    // Exhausted user cannot reserve 200 within same period.
    assert_eq!(
        ledger.reserve(Uuid::new_v4(), user, 200).await,
        Err(Error::LimitExceeded)
    );

    // Simulate an open reservation blocking period auto-reset even after 31 days.
    let req_open = Uuid::new_v4();
    ledger.reserve(req_open, user, 100).await.unwrap();
    sqlx::query(
        "UPDATE budget_accounts SET period_start = clock_timestamp() - interval '31 days'",
    )
    .execute(&pool)
    .await
    .unwrap();
    // With an open reservation, spent_microusd must NOT reset.
    assert_eq!(
        ledger.reserve(Uuid::new_v4(), user, 200).await,
        Err(Error::LimitExceeded)
    );
    assert_eq!(ledger.user_balance(user).await.unwrap().spent_microusd, 850);

    // Release the open reservation; now rolling period auto-reset clears spent_microusd on next reserve.
    ledger.release_on_failure(req_open, user).await.unwrap();
    let req_after_reset = Uuid::new_v4();
    ledger.reserve(req_after_reset, user, 200).await.unwrap();
    let (svc, usr) = ledger.balances(user).await.unwrap();
    assert_eq!(svc.spent_microusd, 0);
    assert_eq!(usr.spent_microusd, 0);
    assert_eq!(svc.reserved_microusd, 200);
    assert_eq!(usr.reserved_microusd, 200);
}

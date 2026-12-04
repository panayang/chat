//! Requires a disposable database; inserts synthetic users and sessions.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chat_auth::Registration;
use chat_core::{
    Storage,
    conversation::{Content, Conversation, MemoryPolicy, Role},
};
use chat_store::{Error, ShareOptions, Store};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

async fn account(pool: &PgPool, user: Uuid, byte: u8) -> String {
    let token = URL_SAFE_NO_PAD.encode([byte; 32]);
    let mut hash = Sha256::new();
    hash.update(b"chat-session-v1:");
    hash.update(token.as_bytes());
    let digest: [u8; 32] = hash.finalize().into();
    sqlx::query("INSERT INTO auth_users (id,username,password_hash,state,totp_ciphertext,last_totp_counter) VALUES ($1,$2,'test','active',$3,0)")
        .bind(user).bind(format!("u{}",user.simple())).bind(vec![1u8]).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO auth_sessions (id,user_id,digest,device_label,expires_at) VALUES ($1,$2,$3,'test',clock_timestamp()+interval '1 hour')")
        .bind(Uuid::new_v4()).bind(user).bind(digest.as_slice()).execute(pool).await.unwrap();
    token
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL database"]
async fn encrypted_sync_and_shares_are_owner_scoped_and_revocable() {
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [4; 32]);
    auth.migrate().await.unwrap();
    let store = Store::new(pool.clone(), auth.clone(), [9; 32]);
    store.migrate().await.unwrap();
    let owner = Uuid::new_v4();
    let recipient = Uuid::new_v4();
    let outsider = Uuid::new_v4();
    let owner_token = account(&pool, owner, 1).await;
    let recipient_token = account(&pool, recipient, 2).await;
    let outsider_token = account(&pool, outsider, 3).await;
    let mut missing_bytes = Conversation::new("missing attachment bytes");
    missing_bytes
        .append(
            None,
            Role::User,
            vec![Content::Attachment {
                id: Uuid::new_v4(),
                media_type: "image/png".into(),
                name: "image.png".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    assert_eq!(
        store
            .save(&owner_token, Storage::Synced, &missing_bytes, None)
            .await,
        Err(Error::InvalidInput)
    );
    // Complete binary snapshots are versioned and encrypted atomically.
    let mut image_tree = Conversation::new("private attachment title");
    let image_id = Uuid::new_v4();
    let image_data = b"private image bytes".to_vec();
    image_tree
        .append(
            None,
            Role::User,
            vec![
                Content::Text {
                    text: "private image prompt".into(),
                },
                Content::Attachment {
                    id: image_id,
                    media_type: "image/png".into(),
                    name: "private.png".into(),
                },
            ],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    let text_leaf = image_tree
        .append(
            None,
            Role::User,
            vec![Content::Text {
                text: "other branch".into(),
            }],
            MemoryPolicy {
                read: true,
                write: true,
            },
        )
        .unwrap();
    let bundle = chat_local::bundle::Bundle::new(
        image_tree.clone(),
        [(image_id, image_data.clone())].into_iter().collect(),
    )
    .unwrap();
    let data = bundle.encode().unwrap();
    assert_eq!(
        store
            .save_bundle(&owner_token, Storage::Temporary, image_tree.id, &data, None)
            .await,
        Err(Error::InvalidInput)
    );
    assert_eq!(
        store
            .save_bundle(&owner_token, Storage::Synced, Uuid::new_v4(), &data, None)
            .await,
        Err(Error::InvalidInput)
    );
    assert_eq!(
        store
            .save_bundle(
                &owner_token,
                Storage::Synced,
                image_tree.id,
                &data[..data.len() - 1],
                None
            )
            .await,
        Err(Error::InvalidInput)
    );
    assert_eq!(
        store
            .save_bundle(&owner_token, Storage::Synced, image_tree.id, &data, None)
            .await,
        Ok(0)
    );
    assert_eq!(
        store.get_bundle(&outsider_token, image_tree.id).await.err(),
        Some(Error::NotFound)
    );
    assert_eq!(
        store.get(&owner_token, image_tree.id).await.err(),
        Some(Error::Conflict)
    );
    assert_eq!(
        store
            .save(
                &owner_token,
                Storage::Synced,
                &Conversation::from_json(&image_tree.to_json().unwrap()).unwrap(),
                Some(0)
            )
            .await,
        Err(Error::InvalidInput)
    );
    let text_without_attachments = Conversation::new("legacy overwrite");
    // Same ID can be obtained from a parsed snapshot; its content must never
    // replace a stored attachment through the legacy text endpoint.
    let mut json: serde_json::Value =
        serde_json::from_str(&text_without_attachments.to_json().unwrap()).unwrap();
    json["conversation"]["id"] = serde_json::json!(image_tree.id);
    let legacy_overwrite = Conversation::from_json(&json.to_string()).unwrap();
    assert_eq!(
        store
            .save(&owner_token, Storage::Synced, &legacy_overwrite, Some(0))
            .await,
        Err(Error::Conflict)
    );
    let public_image = store
        .create_share(
            &owner_token,
            image_tree.id,
            ShareOptions {
                revision: 0,
                leaf: None,
                recipient: None,
                lifetime_seconds: 60,
            },
        )
        .await
        .unwrap();
    let private_image = store
        .create_share(
            &owner_token,
            image_tree.id,
            ShareOptions {
                revision: 0,
                leaf: None,
                recipient: Some(recipient),
                lifetime_seconds: 60,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store.open_share(&public_image.token, None).await.err(),
        Some(Error::Conflict)
    );
    let shared = chat_local::bundle::Bundle::decode(
        &store
            .open_share_bundle(&public_image.token, None)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(shared.attachment(image_id), Some(image_data.as_slice()));
    assert_eq!(
        store
            .open_share_bundle(&private_image.token, None)
            .await
            .err(),
        Some(Error::NotFound)
    );
    assert_eq!(
        store
            .open_share_bundle(&private_image.token, Some(&outsider_token))
            .await
            .err(),
        Some(Error::NotFound)
    );
    assert!(
        store
            .open_share_bundle(&private_image.token, Some(&recipient_token))
            .await
            .is_ok()
    );
    let branch = store
        .create_share(
            &owner_token,
            image_tree.id,
            ShareOptions {
                revision: 0,
                leaf: Some(text_leaf),
                recipient: Some(recipient),
                lifetime_seconds: 60,
            },
        )
        .await
        .unwrap();
    let bytes = store
        .open_share_bundle(&branch.token, Some(&recipient_token))
        .await
        .unwrap();
    let branch_bundle = chat_local::bundle::Bundle::decode(&bytes).unwrap();
    assert!(branch_bundle.attachment(image_id).is_none());
    assert!(
        !branch_bundle
            .conversation()
            .get(text_leaf)
            .unwrap()
            .memory
            .read
    );
    assert!(
        !branch_bundle
            .conversation()
            .get(text_leaf)
            .unwrap()
            .memory
            .write
    );

    let loaded = store.get_bundle(&owner_token, image_tree.id).await.unwrap();
    assert_eq!(loaded.revision, 0);
    let decoded = chat_local::bundle::Bundle::decode(&loaded.bytes).unwrap();
    assert_eq!(decoded.conversation(), &image_tree);
    assert_eq!(decoded.attachment(image_id), Some(image_data.as_slice()));
    let ciphertext: Vec<u8> = sqlx::query_scalar(
        "SELECT ciphertext FROM stored_conversations WHERE owner_id=$1 AND conversation_id=$2",
    )
    .bind(owner)
    .bind(image_tree.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !ciphertext
            .windows(image_data.len())
            .any(|window| window == image_data)
    );
    assert!(
        !ciphertext
            .windows(b"private image prompt".len())
            .any(|window| window == b"private image prompt")
    );
    let (a, b) = tokio::join!(
        store.save_bundle(&owner_token, Storage::Synced, image_tree.id, &data, Some(0)),
        store.save_bundle(&owner_token, Storage::Synced, image_tree.id, &data, Some(0))
    );
    assert!(matches!(
        (&a, &b),
        (Ok(1), Err(Error::Conflict)) | (Err(Error::Conflict), Ok(1))
    ));
    assert_eq!(
        store.delete(&owner_token, image_tree.id, 0).await,
        Err(Error::Conflict)
    );
    assert_eq!(store.delete(&owner_token, image_tree.id, 1).await, Ok(()));
    assert_eq!(
        store.get_bundle(&owner_token, image_tree.id).await.err(),
        Some(Error::NotFound)
    );
    let mut conversation = Conversation::new("private title");
    let policy = MemoryPolicy {
        read: true,
        write: true,
    };
    let root = conversation
        .append_with_skill(
            None,
            Role::User,
            vec![Content::Text {
                text: "secret question".into(),
            }],
            policy,
            Some(chat_core::conversation::SkillSnapshot {
                name: "Private".into(),
                prompt: "Do not share this instruction".into(),
            }),
        )
        .unwrap();
    let first = conversation
        .append(
            Some(root),
            Role::Assistant,
            vec![Content::Text {
                text: "first answer".into(),
            }],
            policy,
        )
        .unwrap();
    let second = conversation
        .regenerate(
            first,
            vec![Content::Text {
                text: "other answer".into(),
            }],
            policy,
        )
        .unwrap();
    assert_eq!(
        store
            .save(&owner_token, Storage::Temporary, &conversation, None)
            .await,
        Err(Error::InvalidInput)
    );
    assert_eq!(
        store
            .save(&owner_token, Storage::Synced, &conversation, None)
            .await
            .unwrap(),
        0
    );
    let legacy_bundle = store
        .get_bundle(&owner_token, conversation.id)
        .await
        .unwrap();
    let decoded_legacy = chat_local::bundle::Bundle::decode(&legacy_bundle.bytes).unwrap();
    assert_eq!(decoded_legacy.conversation(), &conversation);
    assert_eq!(legacy_bundle.revision, 0);
    let ciphertext: Vec<u8> = sqlx::query_scalar(
        "SELECT ciphertext FROM stored_conversations WHERE owner_id=$1 AND conversation_id=$2",
    )
    .bind(owner)
    .bind(conversation.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !ciphertext
            .windows(b"secret question".len())
            .any(|w| w == b"secret question")
    );
    assert_eq!(
        store
            .get(&owner_token, conversation.id)
            .await
            .unwrap()
            .conversation,
        conversation
    );
    assert_eq!(
        store.get(&outsider_token, conversation.id).await.err(),
        Some(Error::NotFound)
    );
    assert!(store.list(&outsider_token).await.unwrap().is_empty());
    let (a, b) = tokio::join!(
        store.save(&owner_token, Storage::Synced, &conversation, Some(0)),
        store.save(&owner_token, Storage::Synced, &conversation, Some(0))
    );
    assert!(matches!(
        (&a, &b),
        (Ok(1), Err(Error::Conflict)) | (Err(Error::Conflict), Ok(1))
    ));
    let public = store
        .create_share(
            &owner_token,
            conversation.id,
            ShareOptions {
                revision: 1,
                leaf: Some(first),
                recipient: None,
                lifetime_seconds: 600,
            },
        )
        .await
        .unwrap();
    let branch = store.open_share(&public.token, None).await.unwrap();
    // Simulate upgrading a legacy share table and re-running the migration.
    sqlx::query("ALTER TABLE conversation_shares DROP COLUMN owner_generation")
        .execute(&pool)
        .await
        .unwrap();
    store.migrate().await.unwrap();
    store.migrate().await.unwrap();
    assert!(store.open_share(&public.token, None).await.is_ok());
    assert!(branch.get(first).is_some());
    assert!(branch.get(root).unwrap().skill.is_none());
    assert_eq!(
        branch.get(root).unwrap().memory,
        MemoryPolicy {
            read: false,
            write: false
        }
    );
    assert!(branch.get(second).is_none());
    let private = store
        .create_share(
            &owner_token,
            conversation.id,
            ShareOptions {
                revision: 1,
                leaf: None,
                recipient: Some(recipient),
                lifetime_seconds: 600,
            },
        )
        .await
        .unwrap();
    // An owner disable that commits first must win against a public open.
    let mut disable = pool.begin().await.unwrap();
    sqlx::query("UPDATE auth_users SET state='disabled' WHERE id=$1")
        .bind(owner)
        .execute(&mut *disable)
        .await
        .unwrap();
    let waiting_store = store.clone();
    let waiting_token = public.token.clone();
    let waiting = tokio::spawn(async move { waiting_store.open_share(&waiting_token, None).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%SELECT share_generation FROM auth_users WHERE id=%FOR SHARE%')")
                .fetch_one(&pool).await.unwrap();
            if blocked { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.expect("share access must wait for account update");
    disable.commit().await.unwrap();
    assert_eq!(waiting.await.unwrap().err(), Some(Error::NotFound));
    assert_eq!(
        store.open_share(&public.token, None).await.err(),
        Some(Error::NotFound)
    );
    assert_eq!(
        store
            .open_share(&private.token, Some(&recipient_token))
            .await
            .err(),
        Some(Error::NotFound)
    );
    // Even direct local reactivation cannot make pre-disable links valid again.
    sqlx::query("UPDATE auth_users SET state='active' WHERE id=$1")
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        store.open_share(&public.token, None).await.err(),
        Some(Error::NotFound)
    );
    assert_eq!(
        store
            .open_share(&private.token, Some(&recipient_token))
            .await
            .err(),
        Some(Error::NotFound)
    );
    let public = store
        .create_share(
            &owner_token,
            conversation.id,
            ShareOptions {
                revision: 1,
                leaf: Some(first),
                recipient: None,
                lifetime_seconds: 600,
            },
        )
        .await
        .unwrap();
    let private = store
        .create_share(
            &owner_token,
            conversation.id,
            ShareOptions {
                revision: 1,
                leaf: None,
                recipient: Some(recipient),
                lifetime_seconds: 600,
            },
        )
        .await
        .unwrap();
    assert!(store.open_share(&public.token, None).await.is_ok());
    let page = store.list_active_shares(&owner_token).await.unwrap();
    assert!(!page.truncated);
    assert_eq!(page.items.len(), 2);
    assert!(page.items.iter().any(|item| item.id == private.id
        && item.recipient == Some(recipient)
        && item.conversation_id == conversation.id));
    assert!(
        page.items
            .iter()
            .any(|item| item.id == public.id && item.recipient.is_none())
    );
    assert!(
        store
            .list_active_shares(&recipient_token)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert_eq!(
        store.open_share(&private.token, None).await.err(),
        Some(Error::NotFound)
    );
    assert_eq!(
        store
            .open_share(&private.token, Some(&outsider_token))
            .await
            .err(),
        Some(Error::NotFound)
    );
    assert_eq!(
        store
            .open_share(&private.token, Some(&recipient_token))
            .await
            .unwrap(),
        conversation
            .clone()
            .without_skills()
            .without_memory_permissions()
    );
    assert_eq!(
        store.revoke_share(&outsider_token, private.id).await,
        Err(Error::NotFound)
    );
    store.revoke_share(&owner_token, private.id).await.unwrap();
    assert_eq!(
        store
            .open_share(&private.token, Some(&recipient_token))
            .await
            .err(),
        Some(Error::NotFound)
    );
    assert_eq!(
        store
            .list_active_shares(&owner_token)
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    // A share that expires while an opener waits for its row lock must not be returned.
    sqlx::query("UPDATE conversation_shares SET expires_at=clock_timestamp()+interval '2 seconds' WHERE id=$1").bind(public.id).execute(&pool).await.unwrap();
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM conversation_shares WHERE id=$1 FOR UPDATE")
        .bind(public.id)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let waiting_store = store.clone();
    let waiting_token = public.token.to_string();
    let mut waiting =
        tokio::spawn(async move { waiting_store.open_share(&waiting_token, None).await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(250), &mut waiting)
            .await
            .is_err()
    );
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    blocker.commit().await.unwrap();
    assert_eq!(waiting.await.unwrap().err(), Some(Error::NotFound));
    assert!(
        store
            .list_active_shares(&owner_token)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    let share = store
        .create_share(
            &owner_token,
            conversation.id,
            ShareOptions {
                revision: 1,
                leaf: None,
                recipient: None,
                lifetime_seconds: 600,
            },
        )
        .await
        .unwrap();
    store
        .delete(&owner_token, conversation.id, 1)
        .await
        .unwrap();
    assert_eq!(
        store.open_share(&share.token, None).await.err(),
        Some(Error::NotFound)
    );
    sqlx::query("UPDATE auth_sessions SET revoked_at=clock_timestamp() WHERE user_id=$1")
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        store.list(&owner_token).await.err(),
        Some(Error::Authentication)
    );
    let disabled_owner = Uuid::new_v4();
    let disabled_token = account(&pool, disabled_owner, 4).await;
    let shared_conversation = Conversation::new("disable test");
    store
        .save(&disabled_token, Storage::Synced, &shared_conversation, None)
        .await
        .unwrap();
    let disabled_share = store
        .create_share(
            &disabled_token,
            shared_conversation.id,
            ShareOptions {
                revision: 0,
                leaf: None,
                recipient: None,
                lifetime_seconds: 600,
            },
        )
        .await
        .unwrap();
    assert!(store.open_share(&disabled_share.token, None).await.is_ok());
    auth.disable_user(disabled_owner).await.unwrap();
    assert_eq!(
        store.open_share(&disabled_share.token, None).await.err(),
        Some(Error::NotFound)
    );
    sqlx::query("UPDATE auth_users SET state='active' WHERE id=$1")
        .bind(disabled_owner)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        store.open_share(&disabled_share.token, None).await.err(),
        Some(Error::NotFound)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL database"]
async fn memory_skills_delete_and_dream_config_respect_session_locks_and_due_worker() {
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [14; 32]);
    auth.migrate().await.unwrap();
    let store = Store::new(pool.clone(), auth.clone(), [19; 32]);
    store.migrate().await.unwrap();
    store.migrate().await.unwrap();

    let owner = Uuid::new_v4();
    let token = account(&pool, owner, 9).await;
    let mut mem = chat_core::memory::MemoryStore::new(owner);
    mem.user_upsert(
        None,
        chat_core::memory::FactInput {
            category: "pref".into(),
            text: "dark mode".into(),
            tags: Default::default(),
        },
    )
    .unwrap();
    let rev = store
        .save_memory(&token, Storage::Synced, &mem, None)
        .await
        .unwrap();
    assert_eq!(rev, 0);
    let (loaded_rev, loaded_mem) = store.load_memory(&token).await.unwrap();
    assert_eq!(loaded_rev, 0);
    assert_eq!(loaded_mem.to_json().unwrap(), mem.to_json().unwrap());

    // Internal dreaming worker can load & update active owner memory.
    let (internal_rev, mut internal_mem) = store.load_memory_for_owner_internal(owner).await.unwrap();
    assert_eq!(internal_rev, 0);
    internal_mem
        .user_upsert(
            None,
            chat_core::memory::FactInput {
                category: "note".into(),
                text: "condensed".into(),
                tags: Default::default(),
            },
        )
        .unwrap();
    let next_rev = store
        .save_memory_for_owner_internal(owner, &internal_mem, Some(0))
        .await
        .unwrap();
    assert_eq!(next_rev, 1);

    // Delete memory respects expected_revision and returns NotFound afterward.
    assert_eq!(
        store.delete_memory(&token, Some(0)).await,
        Err(Error::Conflict)
    );
    store.delete_memory(&token, Some(1)).await.unwrap();
    assert_eq!(
        store.delete_memory(&token, None).await,
        Err(Error::NotFound)
    );
    assert_eq!(store.load_memory(&token).await.err(), Some(Error::NotFound));

    // Skills save/load/delete.
    let mut skills = chat_core::skills::SkillLibrary::default();
    skills
        .upsert("concise".into(), "Be concise".into())
        .unwrap();
    let srev = store.save_skills(&token, &skills, None).await.unwrap();
    assert_eq!(srev, 0);
    let (loaded_srev, _) = store.load_skills(&token).await.unwrap();
    assert_eq!(loaded_srev, 0);
    store.delete_skills(&token, Some(0)).await.unwrap();
    assert_eq!(store.load_skills(&token).await.err(), Some(Error::NotFound));

    // Dream config defaults, updates, due listing, and completion.
    let initial_cfg = store.get_dream_config(&token).await.unwrap();
    assert!(!initial_cfg.enabled);
    assert_eq!(initial_cfg.interval_seconds, 86_400);
    assert_eq!(initial_cfg.next_due_unix, None);

    let enabled_cfg = store.set_dream_config(&token, true, 120).await.unwrap();
    assert!(enabled_cfg.enabled);
    assert_eq!(enabled_cfg.interval_seconds, 120);
    assert!(enabled_cfg.next_due_unix.is_some());
    assert!(
        !store
            .list_due_dream_owners(100)
            .await
            .unwrap()
            .iter()
            .any(|d| d.owner_id == owner)
    );

    sqlx::query(
        "UPDATE stored_dream_config SET next_due_at = clock_timestamp() - interval '5 seconds' WHERE owner_id = $1",
    )
    .bind(owner)
    .execute(&pool)
    .await
    .unwrap();
    let due = store.list_due_dream_owners(100).await.unwrap();
    assert!(due.iter().any(|d| d.owner_id == owner));
    let completed = store.mark_dream_completed(owner).await.unwrap();
    assert!(completed.last_run_unix.is_some());
    assert!(completed.next_due_unix.is_some());
    assert!(
        !store
            .list_due_dream_owners(100)
            .await
            .unwrap()
            .iter()
            .any(|d| d.owner_id == owner)
    );

    // Session-auth TOCTOU fix: a disabled account lock blocks load_memory until commit, then fails auth.
    let mut disable = pool.begin().await.unwrap();
    sqlx::query("UPDATE auth_users SET state='disabled' WHERE id=$1")
        .bind(owner)
        .execute(&mut *disable)
        .await
        .unwrap();
    let waiting_store = store.clone();
    let waiting_tok = token.clone();
    let waiting = tokio::spawn(async move { waiting_store.load_memory(&waiting_tok).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%SELECT id FROM auth_users WHERE id=%FOR SHARE%')",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    disable.commit().await.unwrap();
    assert_eq!(waiting.await.unwrap().err(), Some(Error::Authentication));
    assert!(store.list_due_dream_owners(100).await.unwrap().iter().all(|d| d.owner_id != owner));

    pool.close().await;
}

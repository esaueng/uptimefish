//! Accounts, users, sessions and API tokens.

use std::sync::Arc;

use uptimefish_storage::{
    ConflictKind, DEFAULT_ACCOUNT_NAME, NewApiToken, PasswordHash, Role, Storage, StorageError,
    TokenHash, UserUpdate,
};

use crate::harness::{account, new_user, now, suite, ts, user};

suite!(
    default_account_is_created_once,
    users,
    emails_are_unique_ignoring_case,
    first_user_is_created_once,
    the_last_owner_is_kept,
    sessions,
    api_tokens,
);

async fn default_account_is_created_once(store: Arc<dyn Storage>) {
    assert_eq!(store.default_account().await.unwrap(), None);
    let first = store.ensure_default_account(now()).await.unwrap();
    assert_eq!(first.name, DEFAULT_ACCOUNT_NAME);
    let again = store.ensure_default_account(ts(1)).await.unwrap();
    assert_eq!(again, first);
    assert_eq!(store.default_account().await.unwrap(), Some(first.clone()));
    assert_eq!(store.account(first.id).await.unwrap(), first);
    assert!(matches!(
        store.create_account(" ", now()).await,
        Err(StorageError::Invalid(_))
    ));
}

async fn first_user_is_created_once(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    // Concurrent setups with different emails: exactly one wins.
    let attempts = (0..8).map(|i| {
        let store = store.clone();
        tokio::spawn(async move {
            let user = new_user(&format!("owner{i}@example.com"), Role::Owner);
            store.create_first_user(acme.id, &user, now()).await
        })
    });
    let mut created = Vec::new();
    for attempt in attempts.collect::<Vec<_>>() {
        if let Some(user) = attempt.await.unwrap().unwrap() {
            created.push(user);
        }
    }
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].role, Role::Owner);
    assert_eq!(created[0].account, acme.id);
    assert_eq!(store.count_users().await.unwrap(), 1);
    let late = new_user("late@example.com", Role::Owner);
    assert_eq!(
        store
            .create_first_user(acme.id, &late, now())
            .await
            .unwrap(),
        None
    );
    assert_eq!(store.user_by_email("late@example.com").await.unwrap(), None);
}

async fn the_last_owner_is_kept(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let create = |email: &str, role| {
        let store = store.clone();
        let user = new_user(email, role);
        async move { store.create_user(acme.id, &user, now()).await.unwrap() }
    };
    let ada = create("ada@example.com", Role::Owner).await;
    let bob = create("bob@example.com", Role::Admin).await;
    let last_owner = |result: Result<_, StorageError>| {
        assert!(
            matches!(result, Err(StorageError::Conflict(ConflictKind::LastOwner))),
            "{result:?}"
        );
    };

    // Demoting or deleting the only owner changes nothing at all.
    let demote = UserUpdate {
        email: Some("new@example.com".into()),
        password_hash: Some(PasswordHash::new("$argon2id$v=19$changed").unwrap()),
        role: Some(Role::Viewer),
    };
    last_owner(
        store
            .update_user_keeping_owner(acme.id, ada.id, &demote, ts(1))
            .await
            .map(|_| ()),
    );
    last_owner(store.delete_user_keeping_owner(acme.id, ada.id).await);
    assert_eq!(store.user(acme.id, ada.id).await.unwrap(), ada);
    // Other changes go through.
    let renamed = UserUpdate {
        email: Some("ada@acme.example".into()),
        ..UserUpdate::default()
    };
    store
        .update_user_keeping_owner(acme.id, ada.id, &renamed, ts(2))
        .await
        .unwrap();
    store
        .delete_user_keeping_owner(acme.id, bob.id)
        .await
        .unwrap();
    // An account that has no owner is not held to the rule.
    let other = account(&*store, "Other").await;
    let admin = store
        .create_user(
            other.id,
            &new_user("admin@other.example", Role::Admin),
            now(),
        )
        .await
        .unwrap();
    store
        .delete_user_keeping_owner(other.id, admin.id)
        .await
        .unwrap();

    // Many owners stepping down and leaving at once keep exactly one.
    let mut owners = vec![ada.id];
    for i in 0..5 {
        owners.push(
            create(&format!("owner{i}@example.com"), Role::Owner)
                .await
                .id,
        );
    }
    let changes = owners.iter().enumerate().map(|(i, &id)| {
        let store = store.clone();
        tokio::spawn(async move {
            if i % 2 == 0 {
                let update = UserUpdate {
                    role: Some(Role::Admin),
                    ..UserUpdate::default()
                };
                store
                    .update_user_keeping_owner(acme.id, id, &update, ts(3))
                    .await
                    .map(|_| ())
            } else {
                store.delete_user_keeping_owner(acme.id, id).await
            }
        })
    });
    let mut refused = 0;
    for change in changes.collect::<Vec<_>>() {
        match change.await.unwrap() {
            Ok(()) => {}
            Err(StorageError::Conflict(ConflictKind::LastOwner)) => refused += 1,
            Err(error) => panic!("{error}"),
        }
    }
    let left = store.users(acme.id).await.unwrap();
    let owners_left = left.iter().filter(|u| u.role == Role::Owner).count();
    assert_eq!((refused, owners_left), (1, 1), "{left:?}");
}

async fn users(store: Arc<dyn Storage>) {
    assert_eq!(store.count_users().await.unwrap(), 0);
    let acme = account(&*store, "Acme").await;
    let ada = store
        .create_user(acme.id, &new_user("Ada@Example.com", Role::Owner), now())
        .await
        .unwrap();
    assert_eq!(ada.email, "Ada@Example.com");
    assert_eq!(ada.account, acme.id);
    assert_eq!(ada.role, Role::Owner);
    assert_eq!(store.count_users().await.unwrap(), 1);

    assert_eq!(store.user(acme.id, ada.id).await.unwrap(), ada);
    let found = store.user_by_email("ada@EXAMPLE.com").await.unwrap();
    assert_eq!(found, Some(ada.clone()));
    assert_eq!(store.user_by_email("bob@example.com").await.unwrap(), None);
    assert_eq!(store.user_by_email("not an email").await.unwrap(), None);

    let new_hash = PasswordHash::new("$argon2id$v=19$new").unwrap();
    let updated = store
        .update_user(
            acme.id,
            ada.id,
            &UserUpdate {
                email: Some("ada@new.example".into()),
                password_hash: Some(new_hash.clone()),
                role: Some(Role::Viewer),
            },
            ts(5),
        )
        .await
        .unwrap();
    assert_eq!(updated.email, "ada@new.example");
    assert_eq!(updated.password_hash, new_hash);
    assert_eq!(updated.role, Role::Viewer);
    assert_eq!(updated.created_at, ada.created_at);
    assert_eq!(updated.updated_at, ts(5));
    let unchanged = store
        .update_user(acme.id, ada.id, &UserUpdate::default(), ts(6))
        .await
        .unwrap();
    assert_eq!(unchanged.email, "ada@new.example");
    assert_eq!(unchanged.role, Role::Viewer);

    let bob = user(&*store, &acme, "bob@example.com").await;
    let listed = store.users(acme.id).await.unwrap();
    assert_eq!(
        listed.iter().map(|u| u.id).collect::<Vec<_>>(),
        [ada.id, bob.id]
    );

    store.delete_user(acme.id, bob.id).await.unwrap();
    assert!(matches!(
        store.user(acme.id, bob.id).await,
        Err(StorageError::NotFound)
    ));
    assert!(matches!(
        store.delete_user(acme.id, bob.id).await,
        Err(StorageError::NotFound)
    ));
    assert!(matches!(
        store
            .create_user(acme.id, &new_user("no-at-sign", Role::Admin), now())
            .await,
        Err(StorageError::Invalid(_))
    ));
}

async fn emails_are_unique_ignoring_case(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    user(&*store, &acme, "ops@example.com").await;
    for (account, email) in [(acme.id, "OPS@example.com"), (other.id, "ops@Example.COM")] {
        assert!(matches!(
            store
                .create_user(account, &new_user(email, Role::Viewer), now())
                .await,
            Err(StorageError::Conflict(ConflictKind::Email))
        ));
    }
    let dev = user(&*store, &acme, "dev@example.com").await;
    assert!(matches!(
        store
            .update_user(
                acme.id,
                dev.id,
                &UserUpdate {
                    email: Some("Ops@Example.com".into()),
                    ..UserUpdate::default()
                },
                now(),
            )
            .await,
        Err(StorageError::Conflict(ConflictKind::Email))
    ));
}

async fn sessions(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let ada = user(&*store, &acme, "ada@example.com").await;
    let token = TokenHash::of("session-token");
    let session = store
        .create_session(ada.id, &token, ts(1_000), ts(10_000))
        .await
        .unwrap();
    assert_eq!(session.user, ada.id);
    assert_eq!(session.account, acme.id);
    assert_eq!(session.last_seen_at, ts(1_000));

    let (found, found_user) = store.session(&token, ts(2_000)).await.unwrap().unwrap();
    assert_eq!(found, session);
    assert_eq!(found_user, ada);
    assert_eq!(store.session(&token, ts(10_000)).await.unwrap(), None);
    assert_eq!(
        store
            .session(&TokenHash::of("other"), ts(2_000))
            .await
            .unwrap(),
        None
    );

    store
        .touch_session(session.id, ts(9_000), ts(20_000))
        .await
        .unwrap();
    let (touched, _) = store.session(&token, ts(15_000)).await.unwrap().unwrap();
    assert_eq!(touched.last_seen_at, ts(9_000));
    assert_eq!(touched.expires_at, ts(20_000));

    assert!(matches!(
        store.create_session(ada.id, &token, ts(1), ts(2)).await,
        Err(StorageError::Conflict(ConflictKind::Token))
    ));

    assert!(store.delete_session(&token).await.unwrap());
    assert!(!store.delete_session(&token).await.unwrap());

    for (n, expires) in [(1, 5_000), (2, 6_000), (3, 50_000)] {
        store
            .create_session(ada.id, &TokenHash::of(&format!("t{n}")), ts(0), ts(expires))
            .await
            .unwrap();
    }
    assert_eq!(store.prune_sessions(ts(6_000)).await.unwrap(), 2);
    assert_eq!(
        store.delete_user_sessions(acme.id, ada.id).await.unwrap(),
        1
    );
    assert_eq!(
        store.session(&TokenHash::of("t3"), ts(0)).await.unwrap(),
        None
    );

    // Deleting a user ends their sessions.
    store
        .create_session(ada.id, &TokenHash::of("t4"), ts(0), ts(50_000))
        .await
        .unwrap();
    store.delete_user(acme.id, ada.id).await.unwrap();
    assert_eq!(
        store.session(&TokenHash::of("t4"), ts(0)).await.unwrap(),
        None
    );
}

async fn api_tokens(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let ada = user(&*store, &acme, "ada@example.com").await;
    let hash = TokenHash::of("api-token");
    let token = store
        .create_api_token(
            acme.id,
            &NewApiToken {
                user: ada.id,
                name: "CI".into(),
                token_hash: hash,
                read_only: true,
                expires_at: Some(ts(100_000)),
            },
            ts(1_000),
        )
        .await
        .unwrap();
    assert_eq!(token.account, acme.id);
    assert_eq!(token.user, ada.id);
    assert!(token.read_only);
    assert_eq!(token.last_used_at, None);

    let (found, found_user) = store
        .api_token_by_hash(&hash, ts(2_000))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found, token);
    assert_eq!(found_user.id, ada.id);
    assert_eq!(
        store.api_token_by_hash(&hash, ts(100_000)).await.unwrap(),
        None
    );

    store.touch_api_token(token.id, ts(3_000)).await.unwrap();
    let listed = store.api_tokens(acme.id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].last_used_at, Some(ts(3_000)));

    let forever = store
        .create_api_token(
            acme.id,
            &NewApiToken {
                user: ada.id,
                name: "Forever".into(),
                token_hash: TokenHash::of("forever"),
                read_only: false,
                expires_at: None,
            },
            now(),
        )
        .await
        .unwrap();
    assert!(
        store
            .api_token_by_hash(&TokenHash::of("forever"), ts(i64::MAX))
            .await
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        store
            .create_api_token(
                acme.id,
                &NewApiToken {
                    user: ada.id,
                    name: "Dup".into(),
                    token_hash: hash,
                    read_only: false,
                    expires_at: None,
                },
                now(),
            )
            .await,
        Err(StorageError::Conflict(ConflictKind::Token))
    ));

    store.delete_api_token(acme.id, forever.id).await.unwrap();
    assert!(matches!(
        store.delete_api_token(acme.id, forever.id).await,
        Err(StorageError::NotFound)
    ));
    store.delete_user(acme.id, ada.id).await.unwrap();
    assert!(store.api_tokens(acme.id).await.unwrap().is_empty());
}

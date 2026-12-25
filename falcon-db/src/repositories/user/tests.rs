use assert_matches::assert_matches;
use jiff::Timestamp;

use super::*;
use crate::testing::contract_tests;
use crate::types::OidcLink;

/// A local viewer named `username`.
pub(crate) fn user(username: &str) -> User {
    let now = Timestamp::now();
    User {
        id: UserId::new(),
        username: username.into(),
        display_name: None,
        password_hash: Some("$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA".into()),
        role: Role::Viewer,
        all_cameras: false,
        disabled: false,
        oidc: None,
        created_at: now,
        updated_at: now,
    }
}

contract_tests!(
    create_get_and_lookups_round_trip,
    usernames_and_oidc_subjects_are_unique,
    list_orders_by_username_and_paginates,
    update_writes_only_the_changed_columns,
    update_missing_is_not_found,
    delete_removes_and_missing_is_not_found,
    counts_track_accounts_and_active_admins,
    guarded_writes_keep_the_last_active_admin,
    concurrent_guarded_writes_leave_an_admin,
    a_password_change_keeps_a_concurrent_disable,
    an_admin_update_keeps_a_concurrent_password_change,
);

async fn create_get_and_lookups_round_trip(pool: Pool) {
    let repo = SqlxUserRepo::new(pool);
    let mut u = user("alice");
    u.display_name = Some("Alice".into());
    u.role = Role::Operator;
    u.all_cameras = true;
    u.oidc = Some(OidcLink {
        issuer: "https://idp.example".into(),
        subject: "sub-1".into(),
    });
    repo.create(&u).await.unwrap();
    assert_eq!(repo.get(u.id).await.unwrap().as_ref(), Some(&u));
    assert_eq!(
        repo.get_by_username("alice").await.unwrap().as_ref(),
        Some(&u)
    );
    assert_eq!(
        repo.get_by_oidc("https://idp.example", "sub-1")
            .await
            .unwrap()
            .as_ref(),
        Some(&u)
    );
    assert_eq!(repo.get_by_username("bob").await.unwrap(), None);
    assert_eq!(repo.get(UserId::new()).await.unwrap(), None);
}

async fn usernames_and_oidc_subjects_are_unique(pool: Pool) {
    let repo = SqlxUserRepo::new(pool);
    repo.create(&user("alice")).await.unwrap();
    assert_matches!(
        repo.create(&user("alice")).await,
        Err(DbError::Conflict { entity: "user", .. })
    );
    let link = OidcLink {
        issuer: "https://idp.example".into(),
        subject: "s".into(),
    };
    let mut a = user("a");
    a.oidc = Some(link.clone());
    repo.create(&a).await.unwrap();
    let mut b = user("b");
    b.oidc = Some(link);
    assert_matches!(repo.create(&b).await, Err(DbError::Conflict { .. }));
}

async fn list_orders_by_username_and_paginates(pool: Pool) {
    let repo = SqlxUserRepo::new(pool);
    for name in ["carol", "alice", "bob"] {
        repo.create(&user(name)).await.unwrap();
    }
    let names = |v: Vec<User>| v.into_iter().map(|u| u.username).collect::<Vec<_>>();
    assert_eq!(names(repo.list(2, 0).await.unwrap()), ["alice", "bob"]);
    assert_eq!(names(repo.list(2, 2).await.unwrap()), ["carol"]);
}

/// Every subset of the columns: each set one takes its new value, each
/// unset one keeps the stored value, and the row is returned as stored.
async fn update_writes_only_the_changed_columns(pool: Pool) {
    let repo = SqlxUserRepo::new(pool);
    for mask in 0u8..32 {
        let set = |bit: u8| mask & (1 << bit) != 0;
        let mut before = user(&format!("u{mask}"));
        before.display_name = Some("Before".into());
        repo.create(&before).await.unwrap();
        let changes = UserChanges {
            // Cleared, or set when bit 1 is too.
            display_name: set(0).then(|| set(1).then(|| "After".into())),
            password_hash: set(1).then(|| "new hash".into()),
            role: set(2).then_some(Role::Operator),
            all_cameras: set(3).then_some(true),
            disabled: set(4).then_some(true),
        };
        let at = Timestamp::now();
        let expected = User {
            display_name: changes
                .display_name
                .clone()
                .unwrap_or_else(|| before.display_name.clone()),
            password_hash: changes
                .password_hash
                .clone()
                .or_else(|| before.password_hash.clone()),
            role: changes.role.unwrap_or(before.role),
            all_cameras: changes.all_cameras.unwrap_or(before.all_cameras),
            disabled: changes.disabled.unwrap_or(before.disabled),
            updated_at: at,
            ..before.clone()
        };
        let written = repo.update(before.id, &changes, at).await.unwrap();
        assert_eq!(written, expected, "mask {mask:05b}");
        assert_eq!(repo.get(before.id).await.unwrap(), Some(expected));
    }
}

async fn update_missing_is_not_found(pool: Pool) {
    let repo = SqlxUserRepo::new(pool);
    assert_matches!(
        repo.update(UserId::new(), &UserChanges::default(), Timestamp::now())
            .await,
        Err(DbError::NotFound { entity: "user", .. })
    );
}

async fn delete_removes_and_missing_is_not_found(pool: Pool) {
    let repo = SqlxUserRepo::new(pool);
    let u = user("alice");
    repo.create(&u).await.unwrap();
    repo.delete(u.id).await.unwrap();
    assert_eq!(repo.get(u.id).await.unwrap(), None);
    assert_matches!(repo.delete(u.id).await, Err(DbError::NotFound { .. }));
}

async fn counts_track_accounts_and_active_admins(pool: Pool) {
    let repo = SqlxUserRepo::new(pool);
    assert_eq!(repo.count().await.unwrap(), 0);
    let mut admin = user("root");
    admin.role = Role::Admin;
    repo.create(&admin).await.unwrap();
    let mut off = user("old");
    off.role = Role::Admin;
    off.disabled = true;
    repo.create(&off).await.unwrap();
    repo.create(&user("viewer")).await.unwrap();
    assert_eq!(repo.count().await.unwrap(), 3);
    assert_eq!(repo.count_active_admins().await.unwrap(), 1);
}

fn admin(username: &str) -> User {
    User {
        role: Role::Admin,
        ..user(username)
    }
}

async fn guarded_writes_keep_the_last_active_admin(pool: Pool) {
    let repo = SqlxUserRepo::new(pool);
    let root = admin("root");
    repo.create(&root).await.unwrap();
    let mut off = admin("old");
    off.disabled = true;
    repo.create(&off).await.unwrap();
    let viewer = user("viewer");
    repo.create(&viewer).await.unwrap();

    // A disabled admin does not count as the other admin.
    let now = Timestamp::now();
    for change in [
        UserChanges {
            role: Some(Role::Operator),
            ..UserChanges::default()
        },
        UserChanges {
            disabled: Some(true),
            ..UserChanges::default()
        },
    ] {
        assert_eq!(
            repo.update_keeping_an_admin(root.id, &change, now)
                .await
                .unwrap(),
            AdminGuarded::LastAdmin
        );
    }
    assert_eq!(
        repo.delete_keeping_an_admin(root.id).await.unwrap(),
        AdminGuarded::LastAdmin
    );
    assert_eq!(repo.get(root.id).await.unwrap().as_ref(), Some(&root));

    // Writes that keep it an admin, judged on the stored role and state
    // with the changes applied, or touch another row, go through.
    for change in [
        UserChanges {
            display_name: Some(Some("Root".into())),
            password_hash: Some("new hash".into()),
            all_cameras: Some(true),
            ..UserChanges::default()
        },
        UserChanges {
            role: Some(Role::Admin),
            disabled: Some(false),
            ..UserChanges::default()
        },
    ] {
        assert_matches!(
            repo.update_keeping_an_admin(root.id, &change, now)
                .await
                .unwrap(),
            AdminGuarded::Written(User {
                role: Role::Admin,
                disabled: false,
                ..
            })
        );
    }
    assert_eq!(
        repo.delete_keeping_an_admin(off.id).await.unwrap(),
        AdminGuarded::Written(())
    );
    assert_eq!(
        repo.delete_keeping_an_admin(viewer.id).await.unwrap(),
        AdminGuarded::Written(())
    );

    // With a second active admin either may go.
    let second = admin("second");
    repo.create(&second).await.unwrap();
    assert_eq!(
        repo.delete_keeping_an_admin(root.id).await.unwrap(),
        AdminGuarded::Written(())
    );
    assert_matches!(
        repo.delete_keeping_an_admin(root.id).await,
        Err(DbError::NotFound { entity: "user", .. })
    );
    assert_matches!(
        repo.update_keeping_an_admin(UserId::new(), &UserChanges::default(), now)
            .await,
        Err(DbError::NotFound { entity: "user", .. })
    );
    assert_eq!(repo.count_active_admins().await.unwrap(), 1);
}

async fn concurrent_guarded_writes_leave_an_admin(pool: Pool) {
    let repo = SqlxUserRepo::new(pool);
    for round in 0..8 {
        let (a, b) = (admin(&format!("a{round}")), admin(&format!("b{round}")));
        repo.create(&a).await.unwrap();
        repo.create(&b).await.unwrap();
        let demoted = UserChanges {
            role: Some(Role::Viewer),
            ..UserChanges::default()
        };
        let (ra, rb) = tokio::join!(
            repo.delete_keeping_an_admin(a.id),
            repo.update_keeping_an_admin(b.id, &demoted, Timestamp::now())
        );
        let rb = match rb.unwrap() {
            AdminGuarded::Written(_) => AdminGuarded::Written(()),
            AdminGuarded::LastAdmin => AdminGuarded::LastAdmin,
        };
        let mut outcomes = [ra.unwrap(), rb];
        outcomes.sort_by_key(|o| *o == AdminGuarded::LastAdmin);
        assert_eq!(
            outcomes,
            [AdminGuarded::Written(()), AdminGuarded::LastAdmin]
        );
        assert_eq!(repo.count_active_admins().await.unwrap(), 1);
        // Leave no admin behind for the next round.
        for id in [a.id, b.id] {
            if repo.get(id).await.unwrap().is_some() {
                repo.delete(id).await.unwrap();
            }
        }
    }
}

/// `PUT /me/password` reads the row, checks the current password, then
/// writes the new hash. An admin's disable and role change landing in
/// between must survive that write.
async fn a_password_change_keeps_a_concurrent_disable(pool: Pool) {
    let repo = SqlxUserRepo::new(pool);
    repo.create(&admin("root")).await.unwrap();
    let alice = user("alice");
    repo.create(&alice).await.unwrap();

    let read_by_password_change = repo.get(alice.id).await.unwrap().unwrap();
    assert!(!read_by_password_change.disabled);
    let disabled = UserChanges {
        role: Some(Role::Operator),
        disabled: Some(true),
        ..UserChanges::default()
    };
    assert_matches!(
        repo.update_keeping_an_admin(alice.id, &disabled, Timestamp::now())
            .await
            .unwrap(),
        AdminGuarded::Written(_)
    );
    let new_hash = "$argon2id$v=19$m=19456,t=2,p=1$bmV3$bmV3";
    let password_only = UserChanges {
        password_hash: Some(new_hash.into()),
        ..UserChanges::default()
    };
    repo.update(alice.id, &password_only, Timestamp::now())
        .await
        .unwrap();

    let stored = repo.get(alice.id).await.unwrap().unwrap();
    assert!(stored.disabled, "the disable was undone");
    assert_eq!(stored.role, Role::Operator, "the role change was undone");
    assert_eq!(stored.password_hash.as_deref(), Some(new_hash));
}

/// The other order: a password change landing between an admin's read
/// and its write survives an update that sets no password.
async fn an_admin_update_keeps_a_concurrent_password_change(pool: Pool) {
    let repo = SqlxUserRepo::new(pool);
    repo.create(&admin("root")).await.unwrap();
    let alice = user("alice");
    repo.create(&alice).await.unwrap();

    let new_hash = "$argon2id$v=19$m=19456,t=2,p=1$bmV3$bmV3";
    let password_only = UserChanges {
        password_hash: Some(new_hash.into()),
        ..UserChanges::default()
    };
    repo.update(alice.id, &password_only, Timestamp::now())
        .await
        .unwrap();
    let disabled = UserChanges {
        disabled: Some(true),
        ..UserChanges::default()
    };
    assert_matches!(
        repo.update_keeping_an_admin(alice.id, &disabled, Timestamp::now())
            .await
            .unwrap(),
        AdminGuarded::Written(User { disabled: true, ref password_hash, .. })
            if password_hash.as_deref() == Some(new_hash)
    );
}

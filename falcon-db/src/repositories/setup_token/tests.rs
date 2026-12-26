#![allow(clippy::unwrap_used)]

use futures::future::join_all;

use super::*;
use crate::repositories::user::tests::user;
use crate::repositories::{CameraLeaseRepo as _, SqlxCameraLeaseRepo, SqlxUserRepo, UserRepo as _};
use crate::testing::contract_tests;

contract_tests!(
    any_servers_token_creates_the_one_first_admin,
    racing_setups_create_one_admin,
    a_setup_racing_another_account_makes_no_second_first_admin,
    a_lone_server_voids_its_earlier_token,
    old_tokens_of_gone_servers_are_dropped,
);

fn on(pool: &Pool, replica: Option<ReplicaId>) -> SqlxSetupTokenRepo {
    SqlxSetupTokenRepo::new(pool.clone()).as_replica(replica)
}

/// Issue #135: each server takes the other's token; one use voids both.
async fn any_servers_token_creates_the_one_first_admin(pool: Pool) {
    let [a, b] = [(); 2].map(|()| on(&pool, Some(ReplicaId::new())));
    a.issue("a").await.unwrap();
    b.issue("b").await.unwrap();
    for server in [&a, &b] {
        assert!(server.is_issued("a").await.unwrap());
        assert!(server.is_issued("b").await.unwrap());
        assert!(!server.is_issued("c").await.unwrap());
    }
    let guess = a.redeem("c", &user("root")).await.unwrap();
    assert_eq!(guess, Setup::UnknownToken);
    assert_eq!(b.redeem("a", &user("root")).await.unwrap(), Setup::Done);
    let again = a.redeem("b", &user("again")).await.unwrap();
    assert_eq!(again, Setup::AccountExists);
    assert!(!a.is_issued("a").await.unwrap() && !a.is_issued("b").await.unwrap());

    let users = SqlxUserRepo::new(pool.clone());
    assert_eq!(users.count().await.unwrap(), 1);
    // A token issued late, by a server that counted before, is no use.
    a.issue("late").await.unwrap();
    let late = b.redeem("late", &user("late")).await.unwrap();
    assert_eq!(late, Setup::AccountExists);
    b.clear().await.unwrap();
    assert!(!a.is_issued("late").await.unwrap());
}

/// Issue #135: servers racing on first-run setup, each with its own valid
/// token, create one admin between them.
async fn racing_setups_create_one_admin(pool: Pool) {
    let tokens: Vec<String> = (0..4).map(|n| format!("t{n}")).collect();
    for token in &tokens {
        on(&pool, Some(ReplicaId::new()))
            .issue(token)
            .await
            .unwrap();
    }
    let outcomes = join_all(tokens.iter().map(|token| {
        let repo = on(&pool, Some(ReplicaId::new()));
        async move { repo.redeem(token, &user(token)).await.unwrap() }
    }))
    .await;
    let done = outcomes.iter().filter(|o| **o == Setup::Done).count();
    assert_eq!(done, 1, "{outcomes:?}");
    assert_eq!(SqlxUserRepo::new(pool).count().await.unwrap(), 1);
}

/// `falcon admin create` beside a setup: whichever comes second, setup never
/// adds an admin to an account that exists.
async fn a_setup_racing_another_account_makes_no_second_first_admin(pool: Pool) {
    let repo = on(&pool, None);
    repo.issue("t").await.unwrap();
    let users = SqlxUserRepo::new(pool.clone());
    let (cli, root) = (user("cli"), user("root"));
    let (created, setup) = tokio::join!(users.create(&cli), repo.redeem("t", &root));
    created.unwrap();
    let both = users.count().await.unwrap() == 2;
    let root = users.get(root.id).await.unwrap();
    match setup.unwrap() {
        Setup::Done => assert!(both && root.is_some()),
        Setup::AccountExists => assert!(!both && root.is_none()),
        Setup::UnknownToken => unreachable!("the token was issued"),
    }
}

async fn a_lone_server_voids_its_earlier_token(pool: Pool) {
    on(&pool, None).issue("before").await.unwrap();
    let restarted = on(&pool, None);
    restarted.issue("after").await.unwrap();
    assert!(!restarted.is_issued("before").await.unwrap());
    assert!(restarted.is_issued("after").await.unwrap());
}

/// What servers that keep restarting leave behind is bounded, and a running
/// server's token stays good however old.
async fn old_tokens_of_gone_servers_are_dropped(pool: Pool) {
    let running = ReplicaId::new();
    SqlxCameraLeaseRepo::new(pool.clone())
        .heartbeat(running, None, std::time::Duration::from_secs(60))
        .await
        .unwrap();
    on(&pool, Some(running)).issue("running").await.unwrap();
    on(&pool, Some(ReplicaId::new()))
        .issue("gone")
        .await
        .unwrap();
    on_pool!(pool, |p| {
        sqlx::query("UPDATE setup_tokens SET created_at = '2020-01-01T00:00:00.000000000Z'")
            .execute(p)
            .await
            .unwrap()
            .rows_affected()
    });
    let next = on(&pool, Some(ReplicaId::new()));
    next.issue("next").await.unwrap();
    for (token, good) in [("running", true), ("gone", false), ("next", true)] {
        assert_eq!(next.is_issued(token).await.unwrap(), good, "{token}");
    }
}

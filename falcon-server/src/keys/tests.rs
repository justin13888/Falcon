#![allow(clippy::unwrap_used)]

use falcon_core::CameraId;
use falcon_storage::{KeyScope, SecretKey, rotate};
use jiff::civil::date;
use testkit::{FixedKeyVault, TestInfra};

use super::*;

fn envelope_under(key: u8, infra: &TestInfra) -> Envelope {
    Envelope::new(
        Arc::new(FixedKeyVault([key; 32])),
        Arc::new(DbDekStore(infra.repos.data_keys.clone())),
    )
}

/// Data keys made through the database survive a fresh envelope and a
/// master key rotation: what was sealed before opens after, under the new
/// key only, and the rows keep their id, scope and day.
#[tokio::test]
async fn database_data_keys_round_trip_and_rotate() {
    let infra = TestInfra::new().await.unwrap();
    let camera = KeyScope::Camera(CameraId::new());
    let first = date(2026, 12, 7);
    let mut sealed = Vec::new();
    {
        let old = envelope_under(1, &infra);
        for (scope, day) in [
            (camera, first),
            (camera, first.tomorrow().unwrap()),
            (KeyScope::System, first),
        ] {
            sealed.push((
                scope,
                old.seal_on(scope, day, b"footage", b"aad").await.unwrap(),
            ));
        }
        // Same scope and day: the same data key, not another row.
        old.seal_on(camera, first, b"more", b"aad").await.unwrap();
    }
    // The days sealed on, and the day after each scope's last, made ahead.
    let rows = infra.repos.data_keys.list().await.unwrap();
    assert_eq!(rows.len(), 5);

    let reader = envelope_under(1, &infra);
    for (scope, bytes) in &sealed {
        assert_eq!(
            reader.open(*scope, bytes, b"aad").await.unwrap(),
            b"footage"
        );
    }

    let store = DbDekStore(infra.repos.data_keys.clone());
    let rotation = rotate(
        &store,
        &SecretKey::from_slice(&[1; 32]).unwrap(),
        &SecretKey::from_slice(&[2; 32]).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(rotation.rewrapped, 5);
    let rotated = infra.repos.data_keys.list().await.unwrap();
    for (before, after) in rows.iter().zip(&rotated) {
        assert_eq!(
            (&before.id, &before.scope, &before.day),
            (&after.id, &after.scope, &after.day)
        );
        assert_eq!(after.kek_id, rotation.to.to_string());
    }
    let new = envelope_under(2, &infra);
    new.check_store().await.unwrap();
    for (scope, bytes) in &sealed {
        assert_eq!(new.open(*scope, bytes, b"aad").await.unwrap(), b"footage");
    }
    assert!(envelope_under(1, &infra).check_store().await.is_err());
}

/// `falcon keys rotate` against a database file, as an operator runs it
/// after replacing the configured key: a wrong old key moves nothing and
/// reports the keys as foreign; the right one moves every data key, old
/// footage opens under the configured key, and a second run moves nothing.
#[tokio::test]
async fn keys_rotate_rewraps_the_configured_database() {
    let dir = tempfile::tempdir().unwrap();
    let key = |name: &str, byte: u8| {
        let path = dir.path().join(name);
        std::fs::write(&path, [byte; 32]).unwrap();
        path
    };
    let (old_key, new_key, wrong_key) = (key("old", 1), key("new", 2), key("wrong", 3));
    let mut cfg = testkit::ConfigBuilder::in_memory().build();
    cfg.database.url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("falcon.sqlite").display()
    );
    cfg.storage.encryption = falcon_core::EncryptionConfig {
        enabled: true,
        key_vault: falcon_core::KeyVaultConfig::File { path: new_key },
    };
    let pool = falcon_db::Pool::connect(&cfg.database).await.unwrap();
    pool.migrate().await.unwrap();
    let repos = Repositories::from_pool(pool);
    // Sealed by a server that ran under the old key: the day's data key
    // and the next day's.
    let sealed = Envelope::new(
        Arc::new(FixedKeyVault([1; 32])),
        Arc::new(DbDekStore(repos.data_keys.clone())),
    )
    .seal(KeyScope::System, b"footage", b"aad")
    .await
    .unwrap();
    assert!(envelope(&cfg, &repos).check_store().await.is_err());

    let from = |path: &std::path::Path| rotate::RotateArgs {
        old_key_file: Some(path.to_path_buf()),
        old_key_env: None,
    };
    let wrong = rotate::rotate_database(&cfg, &from(&wrong_key))
        .await
        .unwrap();
    assert_eq!((wrong.rewrapped, wrong.foreign.len()), (0, 2));
    assert!(rotate::summary(&wrong).contains("under other master keys"));

    let done = rotate::rotate_database(&cfg, &from(&old_key))
        .await
        .unwrap();
    assert_eq!((done.rewrapped, done.already_current), (2, 0));
    assert!(done.foreign.is_empty());
    let summary = rotate::summary(&done);
    assert!(summary.starts_with("re-wrapped 2 data key(s)"), "{summary}");
    assert!(
        !summary.contains(&hex::encode([2u8; 32])),
        "never the key itself"
    );

    let configured = envelope(&cfg, &repos);
    configured.check_store().await.unwrap();
    assert_eq!(
        configured
            .open(KeyScope::System, &sealed, b"aad")
            .await
            .unwrap(),
        b"footage"
    );

    let again = rotate::rotate_database(&cfg, &from(&old_key))
        .await
        .unwrap();
    assert_eq!((again.rewrapped, again.already_current), (0, 2));
}

/// A provisioning pass on day D stores the data keys of D, D+1 and D+2 for
/// every camera in the database and for `system`. Passes are hourly and not
/// aligned to midnight, so a backup taken early on D+1, before that day's
/// first pass, holds only what D's last pass stored: it must already
/// include D+2 (#112). A second pass the same day stores nothing more, and
/// one the next day adds only the day after next.
#[tokio::test]
async fn provisioning_stores_three_days_for_every_scope() {
    let infra = TestInfra::new().await.unwrap();
    let cameras = [
        infra.insert_camera("front").await.unwrap(),
        infra.insert_camera("back").await.unwrap(),
    ];
    let today = date(2026, 12, 7);
    let tomorrow = today.tomorrow().unwrap();
    let after = tomorrow.tomorrow().unwrap();
    let env = envelope_under(4, &infra);
    let cameras_repo = infra.repos.cameras.clone();
    let scopes = provision::provision_ahead(&env, cameras_repo.as_ref(), today)
        .await
        .unwrap();
    assert_eq!(scopes, 3);
    let expected: Vec<String> = cameras
        .iter()
        .map(ToString::to_string)
        .chain(["system".to_string()])
        .collect();
    let rows = infra.repos.data_keys.list().await.unwrap();
    for scope in &expected {
        for day in [today, tomorrow, after] {
            assert!(
                rows.iter()
                    .any(|r| &r.scope == scope && r.day == day.to_string()),
                "no data key for {scope} on {day}"
            );
        }
    }
    assert_eq!(rows.len(), 9);

    provision::provision_ahead(&env, cameras_repo.as_ref(), today)
        .await
        .unwrap();
    assert_eq!(infra.repos.data_keys.list().await.unwrap().len(), 9);
    // The same long-running process the next day: tomorrow is already its
    // current key, so only the day after next's lookup stores anything,
    // and it adds exactly that day for every scope.
    let third = after.tomorrow().unwrap();
    provision::provision_ahead(&env, cameras_repo.as_ref(), tomorrow)
        .await
        .unwrap();
    let rows = infra.repos.data_keys.list().await.unwrap();
    assert_eq!(rows.len(), 12);
    for scope in &expected {
        assert!(
            rows.iter()
                .any(|r| &r.scope == scope && r.day == third.to_string()),
            "the next day's pass made no data key for {scope} on {third}"
        );
    }
    // A fresh process the day after: the stored keys are found, not
    // remade, and only the day after next is added.
    provision::provision_ahead(&envelope_under(4, &infra), cameras_repo.as_ref(), after)
        .await
        .unwrap();
    assert_eq!(infra.repos.data_keys.list().await.unwrap().len(), 15);
}

/// The old key comes from exactly one place.
#[test]
fn rotate_takes_exactly_one_old_key_source() {
    use clap::Parser as _;

    use crate::cli::Cli;
    let parse = |args: &[&str]| Cli::try_parse_from([&["falcon", "keys", "rotate"], args].concat());
    assert!(parse(&["--old-key-file", "old.key"]).is_ok());
    assert!(parse(&["--old-key-env", "OLD_KEY"]).is_ok());
    assert!(parse(&[]).is_err());
    assert!(parse(&["--old-key-file", "old.key", "--old-key-env", "OLD_KEY"]).is_err());
}

/// A row the envelope cannot read back is a store error naming it, not a
/// panic or a silent miss.
#[tokio::test]
async fn a_malformed_row_is_a_store_error() {
    let infra = TestInfra::new().await.unwrap();
    infra
        .repos
        .data_keys
        .insert_or_get(&DataKey {
            id: "not-hex".into(),
            scope: "system".into(),
            day: "2026-12-07".into(),
            kek_id: "00".into(),
            wrapped: vec![],
            created_at: Timestamp::now(),
        })
        .await
        .unwrap();
    let err = DbDekStore(infra.repos.data_keys.clone())
        .list()
        .await
        .unwrap_err();
    assert!(matches!(err, EncryptionError::KeyStore(_)), "{err}");
}

#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use falcon_core::{CameraId, GracefulShutdown, RESTART_INITIAL};
use falcon_db::{CameraRepo, MockCameraRepo};
use falcon_storage::{KeyScope, KeyVault, MemoryDekStore, SecretKey, rotate};
use jiff::civil::date;
use testkit::{FixedKeyVault, TestClock, TestInfra};
use tokio::task::JoinHandle;

use super::provision::PROVISION_INTERVAL;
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

/// Whether a provisioning pass's camera list answers on its `n`th call
/// (from 0): `Ok` lists the one camera.
type Answer = fn(usize) -> Result<(), DbError>;

fn unavailable() -> Result<(), DbError> {
    Err(DbError::NotFound {
        entity: "camera list",
        id: "unavailable".into(),
    })
}

/// A running provisioner over data keys in memory and a camera list the
/// test answers, on a wall clock the test sets. Nothing here waits on a
/// thread outside the runtime, so a paused tokio clock advances only once
/// every pass in flight has finished.
struct Provisioner {
    camera: CameraId,
    store: Arc<MemoryDekStore>,
    /// Calls to the camera list: one per pass.
    passes: Arc<AtomicUsize>,
    clock: TestClock,
    shutdown: GracefulShutdown,
    handle: JoinHandle<()>,
}

/// Noon UTC on 2026-12-07.
const BOOT: Timestamp = Timestamp::constant(1_796_644_800, 0);

/// A master key whose first read panics; every later read answers it.
#[derive(Default)]
struct PanicsOnceVault(std::sync::atomic::AtomicBool);

#[async_trait]
impl KeyVault for PanicsOnceVault {
    #[allow(clippy::panic)]
    async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
        if !self.0.swap(true, Ordering::SeqCst) {
            panic!("the key vault panicked");
        }
        SecretKey::from_slice(&[5; 32])
    }
}

impl Provisioner {
    fn start(answer: Answer) -> Self {
        Self::start_under(answer, Arc::new(FixedKeyVault([5; 32])))
    }

    fn start_under(answer: Answer, vault: Arc<dyn KeyVault>) -> Self {
        let camera = CameraId::new();
        let passes = Arc::new(AtomicUsize::new(0));
        let mut cameras = MockCameraRepo::new();
        cameras.expect_config_revisions().returning({
            let passes = passes.clone();
            move || {
                let n = passes.fetch_add(1, Ordering::SeqCst);
                answer(n).map(|()| vec![(camera, 1)])
            }
        });
        let store = Arc::new(MemoryDekStore::default());
        let clock = TestClock::starting_at(BOOT);
        let shutdown = GracefulShutdown::new();
        let handle = spawn_provisioner(
            Some(Arc::new(Envelope::new(vault, store.clone()))),
            Arc::new(cameras),
            clock.shared(),
            &shutdown,
        )
        .unwrap();
        Self {
            camera,
            store,
            passes,
            clock,
            shutdown,
            handle,
        }
    }

    fn passes(&self) -> usize {
        self.passes.load(Ordering::SeqCst)
    }

    /// The days `system` and the camera each hold a data key for; the two
    /// must agree.
    async fn days(&self) -> Vec<Date> {
        let keys = self.store.list().await.unwrap();
        let days_of = |scope: KeyScope| {
            let mut days: Vec<Date> = keys
                .iter()
                .filter(|k| k.scope == scope.as_scope_str())
                .map(|k| k.day)
                .collect();
            days.sort();
            days
        };
        let system = days_of(KeyScope::System);
        assert_eq!(system, days_of(KeyScope::Camera(self.camera)));
        assert_eq!(keys.len(), system.len() * 2, "no other scope has keys");
        system
    }
}

fn days(from: Date, count: usize) -> Vec<Date> {
    from.series(jiff::ToSpan::day(1)).take(count).collect()
}

/// The first pass runs at boot, for the injected clock's UTC day; the next
/// waits a whole [`PROVISION_INTERVAL`], and takes its day from the clock
/// again.
#[tokio::test(start_paused = true)]
async fn the_provisioner_passes_at_boot_and_then_hourly() {
    let p = Provisioner::start(|_| Ok(()));
    tokio::time::sleep(PROVISION_INTERVAL - Duration::from_secs(1)).await;
    assert_eq!(p.passes(), 1, "one pass at boot, none before the interval");
    assert_eq!(p.days().await, days(date(2026, 12, 7), 3));

    // The wall clock crossed midnight; the next pass makes the new day after
    // next.
    p.clock.set_now(BOOT + jiff::SignedDuration::from_hours(24));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(p.passes(), 2);
    assert_eq!(p.days().await, days(date(2026, 12, 7), 4));
}

/// A failed pass stores nothing and ends nothing: the task keeps running,
/// does not trip shutdown, and the pass is retried at the next interval,
/// not sooner.
#[tokio::test(start_paused = true)]
async fn a_failed_pass_is_retried_at_the_next_interval() {
    let p = Provisioner::start(|n| if n == 0 { unavailable() } else { Ok(()) });
    tokio::time::sleep(PROVISION_INTERVAL - Duration::from_secs(1)).await;
    assert_eq!(
        p.passes(),
        1,
        "a failure is not retried before the interval"
    );
    assert!(p.days().await.is_empty());
    assert!(!p.handle.is_finished());
    assert!(!p.shutdown.is_shutting_down());

    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(p.passes(), 2);
    assert_eq!(p.days().await, days(date(2026, 12, 7), 3));
}

/// A pass that panics is contained by supervision (adr/0054): the task is
/// made again after the first restart delay, and its fresh interval passes
/// at once, well before the hour.
#[tokio::test(start_paused = true)]
async fn a_panicking_pass_is_restarted_by_its_supervisor() {
    let p = Provisioner::start_under(|_| Ok(()), Arc::new(PanicsOnceVault::default()));
    tokio::time::sleep(RESTART_INITIAL + Duration::from_secs(1)).await;
    assert_eq!(p.passes(), 2, "restarted and passed again");
    assert_eq!(p.days().await, days(date(2026, 12, 7), 3));
    assert!(!p.shutdown.is_shutting_down());
}

/// Shutdown ends the task between passes; no pass runs after it.
#[tokio::test(start_paused = true)]
async fn the_provisioner_exits_on_shutdown() {
    let p = Provisioner::start(|_| Ok(()));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(p.passes(), 1);
    p.shutdown.trigger();
    tokio::time::timeout(Duration::from_secs(1), p.handle)
        .await
        .unwrap() // A provisioner still running after a second times out.
        .unwrap();
    tokio::time::sleep(PROVISION_INTERVAL * 3).await;
    assert_eq!(p.passes.load(Ordering::SeqCst), 1);
}

/// With encryption off the storage stack has no envelope: no task is
/// spawned, and the camera list is never read.
#[tokio::test(start_paused = true)]
async fn no_provisioner_runs_with_encryption_off() {
    let mut cameras = MockCameraRepo::new();
    cameras.expect_config_revisions().never();
    let cameras: Arc<dyn CameraRepo> = Arc::new(cameras);
    let shutdown = GracefulShutdown::new();
    let handle = spawn_provisioner(None, cameras, TestClock::new().shared(), &shutdown);
    assert!(handle.is_none());
    tokio::time::sleep(PROVISION_INTERVAL * 2).await;
}

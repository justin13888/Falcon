use jiff::Timestamp;

use super::*;
use crate::Pool;
use crate::pool::on_pool;
use crate::testing::contract_tests;

contract_tests!(
    create_get_list_round_trip,
    list_paginates_ordered_by_name,
    list_orders_names_bytewise,
    set_state_changes_state,
    update_returns_not_found_for_unknown_id,
    set_state_returns_not_found_for_unknown_id,
    duplicate_id_is_a_conflict,
    zones_round_trip_and_clear,
    masks_round_trip_independently_of_zones,
    recording_settings_round_trip_and_clear,
    zone_ops_on_unknown_camera_are_not_found,
    corrupt_zones_json_is_invalid_row,
    delete_removes_row,
    a_record_round_trips_every_column,
    migration_0024_turns_low_latency_on_and_touches_nothing_else,
    a_plain_row_reads_as_defaults,
    configuration_writes_bump_the_revision_and_state_does_not,
    update_record_of_an_unknown_camera_is_not_found,
    update_record_with_a_stale_revision_is_a_conflict_and_writes_nothing,
    a_name_is_one_cameras_on_every_write,
    names_are_compared_exactly_at_any_length,
    of_two_racing_writes_of_one_name_one_succeeds,
    migration_0035_gives_every_camera_a_name_of_its_own,
    migrate_logs_a_warning_for_each_camera_it_renames,
);

fn make_record(name: &str) -> CameraRecord {
    let settings = CameraSettings {
        substream_url: Some(url::Url::parse("rtsp://cam.lan/sub").unwrap()),
        llhls: true,
        segment_duration_seconds: 4.0,
        ..CameraSettings::default()
    };
    CameraRecord {
        camera: make_camera(name),
        settings,
        zones: vec![ZoneConfig {
            name: "drive".into(),
            polygon: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]],
            ..ZoneConfig::default()
        }],
        masks: vec![MaskConfig {
            name: "tree".into(),
            polygon: vec![[0.0, 0.0], [0.5, 0.0], [0.5, 0.5]],
        }],
        credentials_sealed: Some(vec![1, 0, 255, 7]),
        config_revision: 1,
    }
}

/// The migration ran on the empty database already; it is run again over
/// a camera stored as the old default left it.
async fn migration_0024_turns_low_latency_on_and_touches_nothing_else(pool: Pool) {
    let mut record = make_record("old");
    record.settings.llhls = false;
    let repo = SqlxCameraRepo::new(pool.clone());
    repo.create_record(&record).await.unwrap();
    match pool.inner() {
        crate::pool::Inner::Sqlite(p) => {
            let sql = include_str!("../../../migrations/sqlite/0024_llhls_default.sql");
            sqlx::raw_sql(sql).execute(p).await.unwrap();
        }
        crate::pool::Inner::Postgres(p) => {
            let sql = include_str!("../../../migrations/postgres/0024_llhls_default.sql");
            sqlx::raw_sql(sql).execute(p).await.unwrap();
        }
    }
    record.settings.llhls = true;
    let migrated = repo.get_record(record.camera.id).await.unwrap().unwrap();
    assert_eq!(migrated.settings, record.settings);
    assert_eq!(migrated.zones, record.zones);
}

async fn a_record_round_trips_every_column(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let record = make_record("porch");
    repo.create_record(&record).await.unwrap();
    assert_eq!(
        repo.get_record(record.camera.id).await.unwrap(),
        Some(record.clone())
    );
    assert_eq!(
        repo.get(record.camera.id).await.unwrap(),
        Some(record.camera.clone())
    );
    assert_eq!(
        repo.get_zones(record.camera.id).await.unwrap(),
        Some(record.zones.clone())
    );
    assert!(repo.get_record(CameraId::new()).await.unwrap().is_none());
}

/// A row written before migration 0015, or by `create`, has NULL
/// configuration columns: they read as the defaults, none, anonymous.
async fn a_plain_row_reads_as_defaults(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let cam = make_camera("plain");
    repo.create(&cam).await.unwrap();
    let record = repo.get_record(cam.id).await.unwrap().unwrap();
    assert_eq!(record.settings, CameraSettings::default());
    assert!(record.zones.is_empty() && record.masks.is_empty());
    assert!(record.credentials_sealed.is_none());
    assert_eq!(record.config_revision, 1);
}

async fn configuration_writes_bump_the_revision_and_state_does_not(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let mut record = make_record("yard");
    let id = record.camera.id;
    repo.create_record(&record).await.unwrap();
    let revision = |repo: &SqlxCameraRepo| {
        let repo = repo.clone();
        async move { repo.get_record(id).await.unwrap().unwrap().config_revision }
    };
    repo.set_state(id, CameraState::Healthy, None)
        .await
        .unwrap();
    assert_eq!(
        revision(&repo).await,
        1,
        "a state change is not configuration"
    );

    record.settings.segment_duration_seconds = 3.0;
    record.zones.clear();
    record.credentials_sealed = None;
    assert_eq!(repo.update_record(&record).await.unwrap(), 2);
    let stored = repo.get_record(id).await.unwrap().unwrap();
    assert_eq!(stored.settings.segment_duration_seconds, 3.0);
    assert!(stored.zones.is_empty() && stored.credentials_sealed.is_none());
    assert_eq!(
        stored.camera.state,
        CameraState::Healthy,
        "update_record keeps state"
    );
    assert_eq!(
        repo.get_zones(id).await.unwrap(),
        None,
        "no zones are written as NULL"
    );

    repo.set_zones(id, Some(vec![])).await.unwrap();
    assert_eq!(revision(&repo).await, 3);
    repo.set_masks(id, None).await.unwrap();
    assert_eq!(revision(&repo).await, 4);
    let mut row = repo.get(id).await.unwrap().unwrap();
    row.name = "renamed".into();
    repo.update(&row).await.unwrap();
    assert_eq!(revision(&repo).await, 5);
    repo.set_recording(id, Some(RecordingSettings::keep_forever()))
        .await
        .unwrap();
    assert_eq!(
        revision(&repo).await,
        6,
        "recording settings are configuration"
    );

    let other = make_record("other");
    repo.create_record(&other).await.unwrap();
    let mut revisions = repo.config_revisions().await.unwrap();
    revisions.sort();
    let mut want = vec![(id, 6), (other.camera.id, 1)];
    want.sort();
    assert_eq!(revisions, want);
}

async fn update_record_of_an_unknown_camera_is_not_found(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    assert!(matches!(
        repo.update_record(&make_record("ghost")).await.unwrap_err(),
        DbError::NotFound { .. }
    ));
}

/// `update_record` replaces the whole configuration only while the
/// stored revision is still the one the record was read at: a zones,
/// masks or credentials write in between is never silently undone.
async fn update_record_with_a_stale_revision_is_a_conflict_and_writes_nothing(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let record = make_record("gate");
    let id = record.camera.id;
    repo.create_record(&record).await.unwrap();
    let read = repo.get_record(id).await.unwrap().unwrap();

    // Someone else writes the zones after `read` was taken.
    repo.set_zones(id, None).await.unwrap();

    let mut stale = read.clone();
    stale.camera.name = "renamed".into();
    assert!(matches!(
        repo.update_record(&stale).await.unwrap_err(),
        DbError::Conflict { .. }
    ));
    let stored = repo.get_record(id).await.unwrap().unwrap();
    assert_eq!(stored.camera.name, "gate", "a stale write changes nothing");
    assert!(stored.zones.is_empty(), "the concurrent zones write stands");
    assert_eq!(stored.config_revision, 2);

    let mut fresh = stored.clone();
    fresh.camera.name = "renamed".into();
    assert_eq!(repo.update_record(&fresh).await.unwrap(), 3);
}

fn make_camera(name: &str) -> Camera {
    let now = Timestamp::now();
    Camera {
        id: CameraId::new(),
        name: name.to_string(),
        url: "rtsp://cam.lan/main".into(),
        transport: "tcp".into(),
        state: CameraState::Disabled,
        state_detail: None,
        created_at: now,
        updated_at: now,
    }
}

async fn create_get_list_round_trip(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let cam = make_camera("front");
    repo.create(&cam).await.unwrap();
    let got = repo.get(cam.id).await.unwrap().unwrap();
    assert_eq!(got, cam);
    let listed = repo.list(50, 0).await.unwrap();
    assert_eq!(listed.len(), 1);
}

async fn list_paginates_ordered_by_name(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    for name in ["a", "b", "c", "d"] {
        repo.create(&make_camera(name)).await.unwrap();
    }
    let page = repo.list(2, 0).await.unwrap();
    assert_eq!(
        page.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    let page = repo.list(2, 2).await.unwrap();
    assert_eq!(
        page.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["c", "d"]
    );
}

/// Names sort by byte, as SQLite's `BINARY` collation does, on both
/// backends: uppercase before lowercase, punctuation by code point. A
/// PostgreSQL database with a linguistic default collation would sort
/// these case-insensitively unless the column is `COLLATE "C"`.
async fn list_orders_names_bytewise(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    for name in ["b", "B", "a", "A", "_x", "a-b", "ab"] {
        repo.create(&make_camera(name)).await.unwrap();
    }
    let names: Vec<_> = repo
        .list(10, 0)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert_eq!(names, vec!["A", "B", "_x", "a", "a-b", "ab", "b"]);
}

async fn set_state_changes_state(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let cam = make_camera("back");
    repo.create(&cam).await.unwrap();
    repo.set_state(cam.id, CameraState::Healthy, Some("ok".into()))
        .await
        .unwrap();
    let got = repo.get(cam.id).await.unwrap().unwrap();
    assert_eq!(got.state, CameraState::Healthy);
    assert_eq!(got.state_detail.as_deref(), Some("ok"));
}

async fn update_returns_not_found_for_unknown_id(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let mut cam = make_camera("ghost");
    cam.name = "renamed".into();
    let err = repo.update(&cam).await.unwrap_err();
    assert!(matches!(
        err,
        DbError::NotFound {
            entity: "camera",
            ..
        }
    ));
}

async fn set_state_returns_not_found_for_unknown_id(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let err = repo
        .set_state(CameraId::new(), CameraState::Healthy, None)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        DbError::NotFound {
            entity: "camera",
            ..
        }
    ));
}

async fn duplicate_id_is_a_conflict(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let mut cam = make_camera("x");
    repo.create(&cam).await.unwrap();
    cam.name = "y".into();
    let err = repo.create(&cam).await.unwrap_err();
    assert!(matches!(
        err,
        DbError::Conflict {
            entity: "camera",
            ..
        }
    ));
}

/// Zones round-trip: NULL (none) by default, `Some` after `set_zones`, and
/// NULL again after clearing.
async fn zones_round_trip_and_clear(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let cam = make_camera("zoned");
    repo.create(&cam).await.unwrap();

    assert!(
        repo.get_zones(cam.id).await.unwrap().is_none(),
        "a fresh camera has no zones"
    );

    let zones = vec![ZoneConfig {
        name: "porch".into(),
        polygon: vec![[0.1, 0.1], [0.9, 0.1], [0.9, 0.9]],
        sensitivity: Some(0.03),
        objects: vec!["person".into()],
        min_area: 0.01,
        loitering_seconds: 4.0,
    }];
    repo.set_zones(cam.id, Some(zones.clone())).await.unwrap();
    let got = repo.get_zones(cam.id).await.unwrap().unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].name, "porch");
    assert_eq!(got[0].polygon, zones[0].polygon);
    assert_eq!(got[0].sensitivity, Some(0.03));
    assert_eq!(got, zones, "object filters round-trip through zones_json");

    // The store keeps an empty list apart from NULL, though both mean the
    // camera has no zones.
    repo.set_zones(cam.id, Some(Vec::new())).await.unwrap();
    assert_eq!(repo.get_zones(cam.id).await.unwrap(), Some(Vec::new()));

    repo.set_zones(cam.id, None).await.unwrap();
    assert!(repo.get_zones(cam.id).await.unwrap().is_none());
}

/// Migration 0011: the masks are NULL by default, round-trip, and are
/// independent of the zones.
async fn masks_round_trip_independently_of_zones(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let cam = make_camera("masked");
    repo.create(&cam).await.unwrap();
    assert!(repo.get_masks(cam.id).await.unwrap().is_none());
    let masks = vec![MaskConfig {
        name: "neighbour".into(),
        polygon: vec![[0.0, 0.0], [0.3, 0.0], [0.3, 0.3]],
    }];
    repo.set_masks(cam.id, Some(masks.clone())).await.unwrap();
    assert_eq!(repo.get_masks(cam.id).await.unwrap(), Some(masks));
    assert!(
        repo.get_zones(cam.id).await.unwrap().is_none(),
        "writing masks never writes the zones"
    );
    repo.set_masks(cam.id, None).await.unwrap();
    assert!(repo.get_masks(cam.id).await.unwrap().is_none());
    assert!(matches!(
        repo.set_masks(CameraId::new(), None).await.unwrap_err(),
        DbError::NotFound { .. }
    ));
}

/// Migration 0015: the recording settings are NULL by default, round-trip
/// whole, clear back to NULL, and leave the zones and masks alone.
async fn recording_settings_round_trip_and_clear(pool: Pool) {
    use falcon_core::{
        ClockTime, RecordingMode, RecordingSchedule, ScheduleWindow, UtcOffset, Weekday,
    };
    let repo = SqlxCameraRepo::new(pool);
    let cam = make_camera("recorded");
    repo.create(&cam).await.unwrap();
    assert!(repo.get_recording(cam.id).await.unwrap().is_none());
    let settings = RecordingSettings {
        mode: RecordingMode::Events,
        schedule: RecordingSchedule {
            utc_offset: UtcOffset::from_seconds(-18_000).unwrap(),
            windows: vec![ScheduleWindow {
                days: vec![Weekday::Saturday, Weekday::Sunday],
                start: ClockTime::from_minutes(0).unwrap(),
                end: ClockTime::END_OF_DAY,
                mode: RecordingMode::Continuous,
            }],
        },
        continuous_days: 3,
        event_days: 90,
        quota_bytes: 10 << 30,
        pre_roll_seconds: 5,
        post_roll_seconds: 20,
    };
    repo.set_recording(cam.id, Some(settings.clone()))
        .await
        .unwrap();
    assert_eq!(repo.get_recording(cam.id).await.unwrap(), Some(settings));
    assert!(repo.get_zones(cam.id).await.unwrap().is_none());
    assert!(repo.get_masks(cam.id).await.unwrap().is_none());
    repo.set_recording(cam.id, None).await.unwrap();
    assert!(repo.get_recording(cam.id).await.unwrap().is_none());
    assert!(matches!(
        repo.get_recording(CameraId::new()).await.unwrap_err(),
        DbError::NotFound { .. }
    ));
    assert!(matches!(
        repo.set_recording(CameraId::new(), None).await.unwrap_err(),
        DbError::NotFound { .. }
    ));
}

async fn zone_ops_on_unknown_camera_are_not_found(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let ghost = CameraId::new();
    assert!(matches!(
        repo.get_zones(ghost).await.unwrap_err(),
        DbError::NotFound {
            entity: "camera",
            ..
        }
    ));
    assert!(matches!(
        repo.set_zones(ghost, None).await.unwrap_err(),
        DbError::NotFound {
            entity: "camera",
            ..
        }
    ));
}

/// An out-of-band corrupt `zones_json` is a loud `InvalidRow`, never a
/// silently empty zone list.
async fn corrupt_zones_json_is_invalid_row(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool.clone());
    let cam = make_camera("corrupt");
    repo.create(&cam).await.unwrap();
    on_pool!(pool, |p| sqlx::query(
        "UPDATE cameras SET zones_json = 'not json' WHERE id = $1"
    )
    .bind(cam.id.to_string())
    .execute(p)
    .await
    .unwrap()
    .rows_affected());
    assert!(matches!(
        repo.get_zones(cam.id).await.unwrap_err(),
        DbError::InvalidRow {
            entity: "camera",
            ..
        }
    ));
}

async fn delete_removes_row(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    let cam = make_camera("c");
    repo.create(&cam).await.unwrap();
    repo.delete(cam.id).await.unwrap();
    assert!(repo.get(cam.id).await.unwrap().is_none());
}

/// No write gives a camera another one's name, whichever method makes it;
/// the refusal names the name. A camera keeps its own, and a deleted
/// camera's is free again.
async fn a_name_is_one_cameras_on_every_write(pool: Pool) {
    fn assert_taken(err: &DbError) {
        assert!(err.to_string().contains("named \"gate\""), "{err}");
    }
    let repo = SqlxCameraRepo::new(pool);
    let gate = make_record("gate");
    repo.create_record(&gate).await.unwrap();
    let yard = make_record("yard");
    repo.create_record(&yard).await.unwrap();

    assert_taken(&repo.create_record(&make_record("gate")).await.unwrap_err());
    assert_taken(&repo.create(&make_camera("gate")).await.unwrap_err());
    let mut renamed = repo.get_record(yard.camera.id).await.unwrap().unwrap();
    renamed.camera.name = "gate".into();
    assert_taken(&repo.update_record(&renamed).await.unwrap_err());
    assert_taken(&repo.update(&renamed.camera).await.unwrap_err());
    assert_eq!(
        repo.get_record(yard.camera.id).await.unwrap(),
        Some(yard.clone()),
        "a refused rename changes nothing"
    );

    repo.update_record(&gate).await.unwrap();
    repo.delete(gate.camera.id).await.unwrap();
    repo.update_record(&renamed).await.unwrap();
    assert_eq!(repo.list(10, 0).await.unwrap().len(), 1);
}

/// Case, spaces and Unicode form count, alike on both backends, and a name
/// too long for a PostgreSQL B-tree entry is a name like any other.
async fn names_are_compared_exactly_at_any_length(pool: Pool) {
    use std::fmt::Write as _;

    let repo = SqlxCameraRepo::new(pool);
    // Pseudorandom digits, which PostgreSQL cannot compress to fit.
    let (mut long, mut state) = (String::new(), 1_u64);
    for _ in 0..800 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        write!(long, "{state:016x}").unwrap();
    }
    let longer = format!("{long}x");
    for name in [
        "Door", "door", "Door ", " Door", "TÜR", "tür", "\u{e9}", "e\u{301}", r"a\b", r"a\\b",
        &long, &longer,
    ] {
        repo.create(&make_camera(name)).await.unwrap();
        repo.create(&make_camera(name)).await.unwrap_err();
    }
    assert_eq!(repo.list(100, 0).await.unwrap().len(), 12);
}

/// The database decides, so there is no moment between a check and a write
/// for a second camera to take the name in.
async fn of_two_racing_writes_of_one_name_one_succeeds(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool);
    for round in 0..20 {
        let name = format!("camera {round}");
        let (a, mut b) = (make_record(&name), make_record("yard"));
        b.camera.name = format!("yard {round}");
        repo.create_record(&b).await.unwrap();
        b.camera.name.clone_from(&name);
        let (added, renamed) = tokio::join!(repo.create_record(&a), repo.update_record(&b));
        assert!(added.is_ok() != renamed.is_ok(), "{added:?} {renamed:?}");
    }
}

/// Put `pool` back to before migration 35, so that cameras may share a name.
async fn undo_migration_0035(pool: &Pool) {
    on_pool!(pool, |p| {
        for undo in [
            "DROP INDEX idx_cameras_name",
            "DELETE FROM _sqlx_migrations WHERE version = 35",
        ] {
            sqlx::query(undo).execute(p).await.unwrap();
        }
    });
}

/// Migration 35 over cameras that share names, as an upgrade runs it: the
/// oldest keeps the name, the others get the lowest free number, and what it
/// did is in the audit log and handed to `migrate` to log, once.
async fn migration_0035_gives_every_camera_a_name_of_its_own(pool: Pool) {
    let repo = SqlxCameraRepo::new(pool.clone());
    undo_migration_0035(&pool).await;
    let long = "ü".repeat(5000);
    // Oldest first but for the last, whose creation time makes it the oldest;
    // the two that share a time go by their ids.
    let cameras: Vec<(&str, i64, String)> = vec![
        ("Door", 2, "Door 3".into()),
        ("Door", 2, "Door 4".into()),
        ("Door 2", 3, "Door 2".into()),
        ("Door 2", 4, "Door 2 2".into()),
        ("door", 5, "door".into()),
        ("Door ", 6, "Door ".into()),
        ("Tür \"\\ 1", 7, "Tür \"\\ 1".into()),
        ("Tür \"\\ 1", 8, "Tür \"\\ 1 2".into()),
        (&long, 9, long.clone()),
        (&long, 10, format!("{long} 2")),
        ("Door", 1, "Door".into()),
    ];
    let mut wanted = Vec::new();
    for (i, (name, created, new_name)) in cameras.iter().enumerate() {
        let mut record = make_record(name);
        record.camera.id =
            CameraId::from_uuid(uuid::Uuid::from_u128(0xa0 + u128::try_from(i).unwrap()));
        record.camera.created_at = Timestamp::from_second(*created).unwrap();
        repo.create_record(&record).await.unwrap();
        wanted.push((record, new_name.clone()));
    }

    let renames = pool.apply_migrations().await.unwrap();

    let mut expected = Vec::new();
    for (mut record, new_name) in wanted {
        let id = record.camera.id;
        let stored = repo.get_record(id).await.unwrap().unwrap();
        if new_name != record.camera.name {
            let old_name = std::mem::replace(&mut record.camera.name, new_name.clone());
            expected.push((id.to_string(), old_name, new_name));
            assert!(stored.camera.updated_at > record.camera.updated_at);
            record.camera.updated_at = stored.camera.updated_at;
            record.config_revision = 2;
        }
        assert_eq!(stored, record, "only the name changes");
    }
    let renames: Vec<_> = renames
        .into_iter()
        .map(|r| (r.camera_id, r.from, r.to))
        .collect();
    assert_eq!(renames, expected);
    let audit = crate::repositories::SqlxAuditRepo::new(pool.clone());
    let entries = crate::repositories::AuditRepo::list(&audit, None, Some("camera".into()), 50, 0)
        .await
        .unwrap();
    assert_eq!(entries.len(), expected.len());
    assert!(entries.iter().all(|e| e.action == "camera.rename"));

    repo.create(&make_camera("Door")).await.unwrap_err();
    assert_eq!(pool.apply_migrations().await.unwrap(), [], "said once");
}

/// `migrate` itself warns of each rename, with the camera's id and both
/// names, and of none the next time.
async fn migrate_logs_a_warning_for_each_camera_it_renames(pool: Pool) {
    undo_migration_0035(&pool).await;
    let repo = SqlxCameraRepo::new(pool.clone());
    let mut wanted = Vec::new();
    for (second, name, new_name) in [
        (1, "Door", None),
        (2, "Door", Some("Door 2")),
        (3, "Tür \"1", None),
        (4, "Tür \"1", Some("Tür \"1 2")),
        (5, "Yard", None),
    ] {
        let mut camera = make_camera(name);
        camera.created_at = Timestamp::from_second(second).unwrap();
        repo.create(&camera).await.unwrap();
        if let Some(new_name) = new_name {
            wanted.push([camera.id.to_string(), name.into(), new_name.into()]);
        }
    }
    wanted.sort();

    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::WARN)
        .with_writer(std::sync::Arc::new(log.reopen().unwrap()))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    pool.migrate().await.unwrap();
    pool.migrate().await.unwrap();

    let logged = std::fs::read_to_string(log.path()).unwrap();
    let mut warned: Vec<[String; 3]> = logged
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["target"] == "falcon_db::pool::camera_renames")
        .map(|event| {
            assert_eq!(event["level"], "WARN");
            ["camera_id", "from", "to"]
                .map(|field| event["fields"][field].as_str().unwrap().to_owned())
        })
        .collect();
    warned.sort();
    assert_eq!(warned, wanted, "{logged}");
}

mod upgrade_beside_an_old_server {
    mod postgres {
        use std::time::Duration;

        use sqlx::PgConnection;
        use tokio::task::JoinHandle;

        use super::super::*;
        use crate::pool::Inner;
        use crate::testing::TestDb;

        /// Return once a transaction of this database waits for a lock on
        /// `table`, or `call` has finished without doing so.
        async fn until_one_waits_for<T>(
            table: &str,
            watcher: &mut PgConnection,
            call: &JoinHandle<T>,
        ) {
            let waits = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
                         AND relation = to_regclass($1) AND database =
                         (SELECT oid FROM pg_database WHERE datname = current_database()))";
            let waiting = async {
                while !call.is_finished()
                    && !sqlx::query_scalar::<_, bool>(waits)
                        .bind(table)
                        .fetch_one(&mut *watcher)
                        .await
                        .unwrap()
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(30), waiting)
                .await
                .expect("it neither finished nor waited for the lock");
        }

        /// A server of the old version may add a camera while migration 35
        /// runs. The migration is held between choosing the new names and
        /// adding the index, by a lock on the audit log it writes in between:
        /// a second `Door` added then has to wait, and is refused. Were it
        /// stored, the index could not be added and the upgrade would fail.
        #[tokio::test]
        async fn a_camera_added_during_the_renames_waits_for_the_index() {
            let db = TestDb::postgres().await;
            undo_migration_0035(&db.pool).await;
            let repo = SqlxCameraRepo::new(db.pool.clone());
            repo.create(&make_camera("Door")).await.unwrap();

            let Inner::Postgres(pool) = db.pool.inner() else {
                panic!("not a PostgreSQL pool");
            };
            let mut holder = pool.begin().await.unwrap();
            sqlx::query("LOCK TABLE audit_log IN SHARE MODE")
                .execute(&mut *holder)
                .await
                .unwrap();
            let migration = tokio::spawn({
                let pool = db.pool.clone();
                async move { pool.migrate().await }
            });
            until_one_waits_for("audit_log", &mut holder, &migration).await;
            assert!(!migration.is_finished(), "the migration was not held");

            let added = tokio::spawn(async move { repo.create(&make_camera("Door")).await });
            until_one_waits_for("cameras", &mut holder, &added).await;
            holder.rollback().await.unwrap();

            migration.await.unwrap().unwrap();
            let refused = added.await.unwrap().unwrap_err();
            assert!(refused.to_string().contains("named \"Door\""), "{refused}");
        }
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

    /// Whatever cameras an SQLite database holds, the migration ends with
    /// distinct names, and changes none that was one camera's alone.
    #[test]
    fn migration_0035_never_picks_a_name_in_use(
        names in proptest::collection::vec("(a|b)( [2-4]){0,2}", 0..14),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let pool = Pool::connect_in_memory_for_tests().await.unwrap();
            undo_migration_0035(&pool).await;
            let repo = SqlxCameraRepo::new(pool.clone());
            for name in &names {
                repo.create(&make_camera(name)).await.unwrap();
            }
            pool.migrate().await.unwrap();
            let after: std::collections::BTreeSet<_> = repo
                .list(50, 0).await.unwrap().into_iter().map(|c| c.name).collect();
            assert_eq!(after.len(), names.len());
            assert!(names.iter().all(|name| after.contains(name)));
        });
    }
}

#![allow(clippy::unwrap_used)]

use testkit::{TestInfra, credential_sealer};

use super::*;

const KEY: [u8; 32] = [4; 32];

const FILE: &str = r#"
    # A whole legacy configuration: the bootstrap sections are ignored.
    [server]
    bind = "0.0.0.0:3000"
    [storage.primary]
    kind = "memory"

    [detection]
    enabled = false
    [ingest]
    read_timeout = "20s"

    [cameras.gate]
    id = "0192f7b8-7c80-7000-8000-0000000000a1"
    name = "Gate"
    url = "rtsp://gate.lan/main"
    substream_url = "rtsp://gate.lan/sub"
    username = "viewer"
    password_env = "GATE_PASSWORD"
    recording = { mode = "motion", continuous_days = 9 }

    [cameras.yard]
    id = "0192f7b8-7c80-7000-8000-0000000000a2"
    name = "Yard"
    url = "synthetic://yard/stream"
    [[cameras.yard.zones]]
    name = "lawn"
    polygon = [[0.1, 0.1], [0.9, 0.1], [0.9, 0.9]]
"#;

fn env(name: &str) -> Option<String> {
    (name == "GATE_PASSWORD").then(|| "s3cret-gate".to_owned())
}

/// An old single-file configuration imports as it is: settings merged over
/// the stored ones, cameras created with their settings and zones, the
/// password read from its variable and sealed. Importing again updates in
/// place, keeping each camera's state.
#[tokio::test]
async fn a_legacy_file_imports_and_reimports_in_place() {
    let infra = TestInfra::new().await.unwrap();
    let sealer = credential_sealer(Some(KEY));
    let import = ConfigImport::from_toml_str(FILE).unwrap();

    let imported = import_into(&infra.repos, &sealer, &import, &env)
        .await
        .unwrap();
    assert_eq!(
        imported,
        Imported {
            created: 2,
            updated: 0,
            settings_revision: Some(1),
        }
    );
    let stored = infra.repos.settings.get().await.unwrap();
    assert!(!stored.settings.detection.enabled);
    assert_eq!(
        stored.settings.ingest.read_timeout,
        std::time::Duration::from_secs(20)
    );

    let gate = import.cameras["gate"].id;
    let record = infra.repos.cameras.get_record(gate).await.unwrap().unwrap();
    let recording = infra
        .repos
        .cameras
        .get_recording(record.camera.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recording.mode, falcon_core::RecordingMode::Motion);
    assert_eq!(recording.continuous_days, 9);
    assert_eq!(
        record.settings.substream_url.unwrap().as_str(),
        "rtsp://gate.lan/sub"
    );
    let sealed = record.credentials_sealed.unwrap();
    assert!(!sealed.windows(11).any(|w| w == b"s3cret-gate"));
    let opened = sealer.open(gate, &sealed).await.unwrap();
    assert_eq!(opened.username, "viewer");
    assert_eq!(opened.password.expose(), "s3cret-gate");
    let yard = import.cameras["yard"].id;
    let record = infra.repos.cameras.get_record(yard).await.unwrap().unwrap();
    assert_eq!(record.zones[0].name, "lawn");
    assert!(record.credentials_sealed.is_none());

    infra
        .repos
        .cameras
        .set_state(yard, CameraState::Healthy, None)
        .await
        .unwrap();
    let again = import_into(&infra.repos, &sealer, &import, &env)
        .await
        .unwrap();
    assert_eq!((again.created, again.updated), (0, 2));
    let record = infra.repos.cameras.get_record(yard).await.unwrap().unwrap();
    assert_eq!(record.camera.state, CameraState::Healthy, "state is kept");
    assert_eq!(
        record.config_revision, 3,
        "created, its recording settings written, then updated once"
    );
}

/// Every refusal comes before any write: an unset password variable, a
/// URL carrying credentials, or credentials without a readable key.
#[tokio::test]
async fn nothing_is_written_unless_everything_checks() {
    let infra = TestInfra::new().await.unwrap();
    let import = ConfigImport::from_toml_str(FILE).unwrap();
    let nothing = |_: &str| None;
    let err = import_into(
        &infra.repos,
        &credential_sealer(Some(KEY)),
        &import,
        &nothing,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("GATE_PASSWORD"), "{err}");

    let err = import_into(&infra.repos, &credential_sealer(None), &import, &env)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("master key"), "{err:#}");

    let userinfo = ConfigImport::from_toml_str(
        r#"
            [cameras.bad]
            id = "0192f7b8-7c80-7000-8000-0000000000b1"
            name = "Bad"
            url = "rtsp://admin:pw@bad.lan/main"
        "#,
    )
    .unwrap();
    let err = import_into(&infra.repos, &credential_sealer(Some(KEY)), &userinfo, &env)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("carries credentials"), "{err}");

    assert!(infra.repos.cameras.list(10, 0).await.unwrap().is_empty());
    assert_eq!(infra.repos.settings.revision().await.unwrap(), 0);
}

const GATE: &str = "0192f7b8-7c80-7000-8000-0000000000a1";
const YARD: &str = "0192f7b8-7c80-7000-8000-0000000000a2";
const SHED: &str = "0192f7b8-7c80-7000-8000-0000000000a3";

/// A file of `(label, id, name)` cameras, and a settings section.
fn cameras_file(cameras: &[(&str, &str, &str)]) -> ConfigImport {
    use std::fmt::Write as _;

    let mut file = String::from("[detection]\nenabled = false\n");
    for (label, id, name) in cameras {
        write!(
            file,
            "[cameras.{label}]\nid = \"{id}\"\nname = \"{name}\"\nurl = \"synthetic://a/b\"\n"
        )
        .unwrap();
    }
    ConfigImport::from_toml_str(&file).unwrap()
}

/// A name two cameras would share is found before anything is written,
/// whether both are in the file or one is only in the database.
async fn shared_names_are_refused(repos: &Repositories) {
    let sealer = credential_sealer(Some(KEY));
    let twice = cameras_file(&[("a", GATE, "Gate"), ("b", YARD, "Gate")]);
    let err = import_into(repos, &sealer, &twice, &env)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("cameras.a") && err.contains("cameras.b") && err.contains("Gate"),
        "{err}"
    );
    assert!(repos.cameras.list(10, 0).await.unwrap().is_empty());

    let import = cameras_file(&[("shed", SHED, "Shed")]);
    import_into(repos, &sealer, &import, &env).await.unwrap();
    let revision = repos.settings.revision().await.unwrap();
    let taken = cameras_file(&[("a", GATE, "Gate"), ("b", YARD, "Shed")]);
    let err = import_into(repos, &sealer, &taken, &env)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("cameras.b") && err.contains(SHED), "{err}");
    assert_eq!(repos.cameras.list(10, 0).await.unwrap().len(), 1);
    assert_eq!(repos.settings.revision().await.unwrap(), revision);
}

/// Names are compared as the file leaves them: its cameras may trade names,
/// or one take the name another gives up.
async fn names_are_traded(repos: &Repositories) {
    let sealer = credential_sealer(Some(KEY));
    for (gate, yard) in [("One", "Two"), ("Two", "One"), ("One", "Three")] {
        let file = cameras_file(&[("a", GATE, gate), ("b", YARD, yard)]);
        import_into(repos, &sealer, &file, &env).await.unwrap();
        let stored = repos.cameras.list(10, 0).await.unwrap();
        let mut names: Vec<_> = stored
            .iter()
            .map(|c| (c.id.to_string(), c.name.as_str()))
            .collect();
        names.sort();
        assert_eq!(
            names,
            [(GATE.to_owned(), gate), (YARD.to_owned(), yard)],
            "each keeps its id"
        );
    }
}

#[tokio::test]
async fn a_name_two_cameras_would_share_is_refused_before_any_write() {
    shared_names_are_refused(&TestInfra::new().await.unwrap().repos).await;
}

#[tokio::test]
async fn cameras_of_a_file_may_trade_names() {
    names_are_traded(&TestInfra::new().await.unwrap().repos).await;
}

mod postgres {
    use falcon_core::DatabaseConfig;
    use falcon_db::Pool;
    use testkit::PostgresDatabase;

    use super::*;

    async fn repos(database: &PostgresDatabase) -> Repositories {
        let config = DatabaseConfig {
            url: database.url(),
            ..DatabaseConfig::default()
        };
        let pool = Pool::connect(&config).await.unwrap();
        pool.migrate().await.unwrap();
        Repositories::from_pool(pool)
    }

    #[tokio::test]
    async fn a_name_two_cameras_would_share_is_refused_before_any_write() {
        let database = PostgresDatabase::create().await;
        shared_names_are_refused(&repos(&database).await).await;
    }

    #[tokio::test]
    async fn cameras_of_a_file_may_trade_names() {
        let database = PostgresDatabase::create().await;
        names_are_traded(&repos(&database).await).await;
    }
}

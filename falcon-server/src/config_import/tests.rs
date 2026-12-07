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

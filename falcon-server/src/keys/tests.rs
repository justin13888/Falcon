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
            sealed.push(old.seal_on(scope, day, b"footage", b"aad").await.unwrap());
        }
        // Same scope and day: the same data key, not another row.
        old.seal_on(camera, first, b"more", b"aad").await.unwrap();
    }
    let rows = infra.repos.data_keys.list().await.unwrap();
    assert_eq!(rows.len(), 3);

    let reader = envelope_under(1, &infra);
    for bytes in &sealed {
        assert_eq!(reader.open(bytes, b"aad").await.unwrap(), b"footage");
    }

    let store = DbDekStore(infra.repos.data_keys.clone());
    let rotation = rotate(
        &store,
        &SecretKey::from_slice(&[1; 32]).unwrap(),
        &SecretKey::from_slice(&[2; 32]).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(rotation.rewrapped, 3);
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
    for bytes in &sealed {
        assert_eq!(new.open(bytes, b"aad").await.unwrap(), b"footage");
    }
    assert!(envelope_under(1, &infra).check_store().await.is_err());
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

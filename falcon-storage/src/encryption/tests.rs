#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use assert_matches::assert_matches;
use async_trait::async_trait;
use falcon_core::CameraId;
use jiff::civil::{Date, date};
use proptest::prelude::*;

use super::*;
use crate::key_vault::{KeyVault, SecretKey};

/// A fixed master key that counts how often it is read.
struct CountingVault {
    key: [u8; 32],
    reads: AtomicUsize,
}

#[async_trait]
impl KeyVault for CountingVault {
    async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        SecretKey::from_slice(&self.key)
    }
}

fn vault(key: u8) -> Arc<CountingVault> {
    Arc::new(CountingVault {
        key: [key; 32],
        reads: AtomicUsize::new(0),
    })
}

fn envelope(key: u8, store: &Arc<MemoryDekStore>) -> Envelope {
    Envelope::new(vault(key), store.clone())
}

fn kek(key: u8) -> SecretKey {
    SecretKey::from_slice(&[key; 32]).unwrap()
}

/// The associated data a chunk store binds a fragment to.
fn fragment_aad(chunk: &str, offset: u64) -> Vec<u8> {
    let mut aad = chunk.as_bytes().to_vec();
    aad.extend_from_slice(&offset.to_be_bytes());
    aad
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(f)
}

const DAY: Date = date(2026, 12, 7);

/// A payload as sealed: its scope, its bytes, its associated data, and the
/// plaintext it must open to.
type Sealed = (KeyScope, Vec<u8>, Vec<u8>, Vec<u8>);

fn dek_id_of(sealed: &[u8]) -> [u8; 16] {
    sealed[1..17].try_into().unwrap()
}

proptest! {
    /// Fragments sealed one after another into one chunk each open alone
    /// from their own byte range, with nothing else of the chunk read.
    #[test]
    fn each_fragment_opens_alone_from_its_byte_range(
        fragments in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..300), 1..10),
    ) {
        let store = Arc::new(MemoryDekStore::default());
        let env = envelope(1, &store);
        let camera = KeyScope::Camera(CameraId::new());
        let (chunk, ranges) = block_on(async {
            let mut chunk = Vec::new();
            let mut ranges = Vec::new();
            for fragment in &fragments {
                let offset = chunk.len();
                let aad = fragment_aad("chunk-1", offset as u64);
                let sealed = env.seal_on(camera, DAY, fragment, &aad).await.unwrap();
                assert_eq!(sealed.len(), fragment.len() + ENVELOPE_OVERHEAD);
                chunk.extend_from_slice(&sealed);
                ranges.push(offset..chunk.len());
            }
            (chunk, ranges)
        });
        // A fresh envelope over the same store: nothing cached.
        let reader = envelope(1, &store);
        for (fragment, range) in fragments.iter().zip(ranges) {
            let aad = fragment_aad("chunk-1", range.start as u64);
            let opened = block_on(reader.open(camera, &chunk[range], &aad)).unwrap();
            prop_assert_eq!(&opened, fragment);
        }
    }

    /// A payload read for another scope than it was sealed for is refused
    /// on the scope alone: the bytes and the associated data are exactly
    /// the sealer's, and only the reader's camera differs.
    #[test]
    fn a_payload_read_for_another_camera_is_refused_on_its_scope(
        payload in prop::collection::vec(any::<u8>(), 0..200),
        aad in prop::collection::vec(any::<u8>(), 0..64),
        system_reader in any::<bool>(),
    ) {
        let store = Arc::new(MemoryDekStore::default());
        let env = envelope(16, &store);
        let owner = KeyScope::Camera(CameraId::new());
        let reader = if system_reader { KeyScope::System } else { KeyScope::Camera(CameraId::new()) };
        block_on(async {
            let sealed = env.seal_on(owner, DAY, &payload, &aad).await.unwrap();
            // A fresh envelope too, so the refusal does not rest on a cache.
            for env in [&env, &envelope(16, &store)] {
                assert_matches!(
                    env.open(reader, &sealed, &aad).await,
                    Err(EncryptionError::WrongScope { .. })
                );
                assert_eq!(env.open(owner, &sealed, &aad).await.unwrap(), payload);
            }
        });
    }

    /// A fragment does not open anywhere but where it was sealed: not at
    /// another offset, not in another chunk, not swapped with its
    /// neighbour, and not relabelled with another camera's key.
    #[test]
    fn a_moved_or_swapped_fragment_fails_authentication(
        first in prop::collection::vec(any::<u8>(), 0..200),
        second in prop::collection::vec(any::<u8>(), 0..200),
        offset in 0u64..1_000_000,
        shift in 1u64..1_000_000,
    ) {
        let store = Arc::new(MemoryDekStore::default());
        let env = envelope(2, &store);
        let a = KeyScope::Camera(CameraId::new());
        let b = KeyScope::Camera(CameraId::new());
        block_on(async {
            let here = fragment_aad("cam-a/chunk-1", offset);
            let next = fragment_aad("cam-a/chunk-1", offset + shift);
            let sealed = env.seal_on(a, DAY, &first, &here).await.unwrap();
            let neighbour = env.seal_on(a, DAY, &second, &next).await.unwrap();
            assert_eq!(env.open(a, &sealed, &here).await.unwrap(), first);
            assert_matches!(env.open(a, &sealed, &next).await, Err(EncryptionError::OpenFailed));
            assert_matches!(env.open(a, &neighbour, &here).await, Err(EncryptionError::OpenFailed));
            assert_matches!(
                env.open(a, &sealed, &fragment_aad("cam-a/chunk-2", offset)).await,
                Err(EncryptionError::OpenFailed)
            );
            // Camera B's DEK id written over camera A's in the header.
            let other = env.seal_on(b, DAY, b"x", &here).await.unwrap();
            let mut relabelled = sealed.clone();
            relabelled[1..17].copy_from_slice(&dek_id_of(&other));
            // Read for camera A it is refused on the scope; read for
            // camera B, whose key it now names, it fails authentication.
            assert_matches!(env.open(a, &relabelled, &here).await, Err(EncryptionError::WrongScope { .. }));
            assert_matches!(env.open(b, &relabelled, &here).await, Err(EncryptionError::OpenFailed));
        });
    }

    /// Rotation re-wraps every DEK, under the new master key and nothing
    /// else, and every payload sealed before it opens after it unchanged;
    /// the old key no longer opens anything, and a second run moves
    /// nothing.
    #[test]
    fn rotation_rewraps_every_dek_and_old_payloads_still_open(
        days in prop::collection::vec(0i32..40, 1..8),
        payloads in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..64), 1..8),
    ) {
        let store = Arc::new(MemoryDekStore::default());
        let cameras = [KeyScope::Camera(CameraId::new()), KeyScope::System];
        let sealed: Vec<Sealed> = block_on(async {
            let env = envelope(3, &store);
            let mut sealed = Vec::new();
            for (i, payload) in payloads.iter().enumerate() {
                let day = DAY.checked_add(jiff::Span::new().days(days[i % days.len()])).unwrap();
                let aad = format!("object-{i}").into_bytes();
                let scope = cameras[i % cameras.len()];
                sealed.push((scope, env.seal_on(scope, day, payload, &aad).await.unwrap(), aad, payload.clone()));
            }
            sealed
        });
        let before = block_on(store.list()).unwrap();
        let rotation = block_on(rotate(store.as_ref(), &kek(3), &kek(4))).unwrap();
        prop_assert_eq!(rotation.rewrapped, before.len());
        prop_assert_eq!(rotation.already_current, 0);
        prop_assert!(rotation.foreign.is_empty());
        let after = block_on(store.list()).unwrap();
        prop_assert_eq!(after.len(), before.len());
        for (old, new) in before.iter().zip(&after) {
            prop_assert_eq!((old.id, &old.scope, old.day), (new.id, &new.scope, new.day));
            prop_assert_eq!(new.kek_id, KekId::of(&kek(4)));
            prop_assert_ne!(&old.wrapped, &new.wrapped);
        }
        let rotated = envelope(4, &store);
        let stale = envelope(3, &store);
        for (scope, bytes, aad, payload) in &sealed {
            prop_assert_eq!(&block_on(rotated.open(*scope, bytes, aad)).unwrap(), payload);
            let refused = matches!(
                block_on(stale.open(*scope, bytes, aad)),
                Err(EncryptionError::ForeignKek { .. })
            );
            prop_assert!(refused, "the old master key must no longer open footage");
        }
        let again = block_on(rotate(store.as_ref(), &kek(3), &kek(4))).unwrap();
        prop_assert_eq!(again.rewrapped, 0);
        prop_assert_eq!(again.already_current, before.len());
    }
}

/// The master key is read once, however many seals and opens follow.
#[tokio::test]
async fn the_master_key_is_read_once() {
    let store = Arc::new(MemoryDekStore::default());
    let vault = vault(5);
    let env = Envelope::new(vault.clone(), store);
    for i in 0..20u8 {
        let scope = if i % 2 == 0 {
            KeyScope::System
        } else {
            KeyScope::Camera(CameraId::new())
        };
        let sealed = env.seal(scope, &[i], b"aad").await.unwrap();
        assert_eq!(env.open(scope, &sealed, b"aad").await.unwrap(), [i]);
    }
    assert_eq!(vault.reads.load(Ordering::SeqCst), 1);
}

proptest! {
    /// Whenever a scope seals on a day, the store already holds that
    /// scope's DEK for the next day: a database backup taken any time
    /// after a scope's first seal of a day can open what it seals the next
    /// day, so restoring it loses none of that footage.
    #[test]
    fn a_seal_leaves_the_next_days_dek_in_the_store(
        days in prop::collection::vec(0i32..40, 1..6),
        system in any::<bool>(),
    ) {
        let store = Arc::new(MemoryDekStore::default());
        let env = envelope(17, &store);
        let scope = if system { KeyScope::System } else { KeyScope::Camera(CameraId::new()) };
        block_on(async {
            for offset in &days {
                let day = DAY.checked_add(jiff::Span::new().days(*offset)).unwrap();
                env.seal_on(scope, day, b"footage", b"").await.unwrap();
                let next = day.tomorrow().unwrap();
                let held = store.find(&scope.as_scope_str(), next).await.unwrap();
                assert!(held.is_some(), "no data key for {next} after a seal on {day}");
            }
        });
    }
}

/// One DEK per scope and day: shared by that day's seals, distinct across
/// days and scopes.
#[tokio::test]
async fn one_dek_per_scope_and_day() {
    let store = Arc::new(MemoryDekStore::default());
    let env = envelope(6, &store);
    let camera = KeyScope::Camera(CameraId::new());
    let seal = |scope, day| {
        let env = &env;
        async move { dek_id_of(&env.seal_on(scope, day, b"p", b"").await.unwrap()) }
    };
    let today = seal(camera, DAY).await;
    assert_eq!(seal(camera, DAY).await, today);
    assert_ne!(seal(camera, DAY.tomorrow().unwrap()).await, today);
    assert_ne!(seal(KeyScope::System, DAY).await, today);
    assert_ne!(seal(KeyScope::Camera(CameraId::new()), DAY).await, today);
    // Each scope's days, and the day after its last: the camera's three,
    // two each for the system and the other camera.
    assert_eq!(store.list().await.unwrap().len(), 7);
}

/// Provisioning a scope's day stores that day's DEK and the next day's,
/// once however often it runs, and seals that day and the next use them.
#[tokio::test]
async fn provision_stores_the_day_and_the_next_and_seals_use_them() {
    let store = Arc::new(MemoryDekStore::default());
    let env = envelope(18, &store);
    let camera = KeyScope::Camera(CameraId::new());
    let today = env.provision(camera, DAY).await.unwrap();
    assert_eq!(env.provision(camera, DAY).await.unwrap(), today);
    let held = store.list().await.unwrap();
    assert_eq!(held.len(), 2);
    let tomorrow = held.iter().find(|k| k.day != DAY).unwrap();
    assert_eq!(tomorrow.day, DAY.tomorrow().unwrap());
    // Another process, as after a restore, seals under the stored keys.
    let other = envelope(18, &store);
    let sealed = other.seal_on(camera, DAY, b"p", b"").await.unwrap();
    assert_eq!(dek_id_of(&sealed), *today.as_bytes());
    let sealed = other
        .seal_on(camera, DAY.tomorrow().unwrap(), b"p", b"")
        .await
        .unwrap();
    assert_eq!(dek_id_of(&sealed), *tomorrow.id.as_bytes());
}

/// Two envelopes over one store, as two replicas, agree on the day's DEK.
#[tokio::test]
async fn envelopes_sharing_a_store_share_the_days_dek() {
    let store = Arc::new(MemoryDekStore::default());
    let camera = KeyScope::Camera(CameraId::new());
    let first = envelope(7, &store);
    let second = envelope(7, &store);
    let tasks: Vec<_> = (0..8)
        .map(|i| {
            let env = if i % 2 == 0 { &first } else { &second };
            env.seal_on(camera, DAY, b"p", b"")
        })
        .collect();
    let sealed = futures::future::try_join_all(tasks).await.unwrap();
    assert!(sealed.iter().all(|s| dek_id_of(s) == dek_id_of(&sealed[0])));
    // The day's, and the next day's made ahead.
    assert_eq!(store.list().await.unwrap().len(), 2);
}

/// A stored DEK edited onto another day or scope does not unwrap.
#[tokio::test]
async fn a_dek_moved_to_another_day_or_scope_does_not_unwrap() {
    let store = Arc::new(MemoryDekStore::default());
    let sealed = envelope(8, &store)
        .seal_on(KeyScope::System, DAY, b"p", b"")
        .await
        .unwrap();
    let original = store
        .find(&KeyScope::System.as_scope_str(), DAY)
        .await
        .unwrap()
        .unwrap();
    for edit in [
        WrappedDek {
            day: DAY.tomorrow().unwrap(),
            ..original.clone()
        },
        WrappedDek {
            scope: CameraId::new().to_string(),
            ..original.clone()
        },
    ] {
        let tampered = Arc::new(MemoryDekStore::default());
        tampered.insert_or_get(&edit).await.unwrap();
        assert_matches!(
            envelope(8, &tampered)
                .open(KeyScope::System, &sealed, b"")
                .await,
            Err(EncryptionError::OpenFailed)
        );
    }
}

#[tokio::test]
async fn bytes_this_build_did_not_seal_are_refused() {
    let store = Arc::new(MemoryDekStore::default());
    let env = envelope(9, &store);
    let mut sealed = env.seal(KeyScope::System, b"p", b"").await.unwrap();
    assert_matches!(
        env.open(KeyScope::System, &sealed[..10], b"").await,
        Err(EncryptionError::PayloadTooShort { .. })
    );
    // A payload naming a DEK no store holds.
    let mut unknown = sealed.clone();
    unknown[1..17].copy_from_slice(&[0xAB; 16]);
    assert_matches!(
        env.open(KeyScope::System, &unknown, b"").await,
        Err(EncryptionError::UnknownDek(_))
    );
    // The pre-envelope format: a bare nonce with no version byte.
    sealed[0] = 0x5A;
    assert_matches!(
        env.open(KeyScope::System, &sealed, b"").await,
        Err(EncryptionError::UnknownFormat(0x5A))
    );
}

#[tokio::test]
async fn a_flipped_bit_fails_to_open() {
    let store = Arc::new(MemoryDekStore::default());
    let env = envelope(10, &store);
    let sealed = env.seal(KeyScope::System, b"payload", b"").await.unwrap();
    for i in [17, 40, sealed.len() - 1] {
        let mut tampered = sealed.clone();
        tampered[i] ^= 1;
        assert_matches!(
            env.open(KeyScope::System, &tampered, b"").await,
            Err(EncryptionError::OpenFailed)
        );
    }
}

/// A replaced master key is caught by the boot check, and named.
#[tokio::test]
async fn deks_under_another_master_key_fail_the_store_check() {
    let store = Arc::new(MemoryDekStore::default());
    let old = envelope(11, &store);
    old.seal(KeyScope::System, b"p", b"").await.unwrap();
    old.check_store().await.unwrap();
    let err = envelope(12, &store).check_store().await.unwrap_err();
    assert_matches!(&err, EncryptionError::ForeignKek { .. });
    assert!(err.to_string().contains("falcon keys rotate"), "{err}");
}

#[tokio::test]
async fn rotation_refuses_one_key_and_leaves_a_third_keys_deks() {
    let store = Arc::new(MemoryDekStore::default());
    assert_matches!(
        rotate(store.as_ref(), &kek(13), &kek(13)).await,
        Err(EncryptionError::SameKek(_))
    );
    envelope(13, &store)
        .seal(KeyScope::System, b"p", b"")
        .await
        .unwrap();
    envelope(14, &store)
        .seal(KeyScope::Camera(CameraId::new()), b"p", b"")
        .await
        .unwrap();
    let rotation = rotate(store.as_ref(), &kek(13), &kek(15)).await.unwrap();
    // Each seal stored its day's DEK and the next day's.
    assert_eq!(rotation.rewrapped, 2);
    assert_eq!(rotation.foreign.len(), 2);
    assert!(
        rotation
            .foreign
            .iter()
            .all(|(_, kek_id)| *kek_id == KekId::of(&kek(14)))
    );
}

/// What a concurrent writer does to a DEK between `rotate` listing it and
/// `rotate`'s compare-and-set on it.
#[derive(Clone, Copy)]
enum Race {
    /// Another rotation moves it to the same new key first.
    SameMove,
    /// Something moves it to a third key first.
    ThirdKey(KekId),
    /// It is deleted first.
    Deleted,
}

/// A store over which `rotate` loses every compare-and-set: the race
/// happens just before it, so the set finds the key no longer under the
/// old master key and reports it was not.
struct LosingStore {
    inner: MemoryDekStore,
    race: Race,
    deleted: std::sync::Mutex<Vec<DekId>>,
}

#[async_trait]
impl DekStore for LosingStore {
    async fn get(&self, id: DekId) -> Result<Option<WrappedDek>, EncryptionError> {
        if self.deleted.lock().unwrap().contains(&id) {
            return Ok(None);
        }
        self.inner.get(id).await
    }

    async fn find(&self, scope: &str, day: Date) -> Result<Option<WrappedDek>, EncryptionError> {
        self.inner.find(scope, day).await
    }

    async fn insert_or_get(&self, dek: &WrappedDek) -> Result<WrappedDek, EncryptionError> {
        self.inner.insert_or_get(dek).await
    }

    async fn list(&self) -> Result<Vec<WrappedDek>, EncryptionError> {
        self.inner.list().await
    }

    async fn rewrap(
        &self,
        id: DekId,
        from: KekId,
        to: KekId,
        wrapped: &[u8],
    ) -> Result<bool, EncryptionError> {
        match self.race {
            Race::SameMove => assert!(self.inner.rewrap(id, from, to, wrapped).await?),
            Race::ThirdKey(third) => assert!(self.inner.rewrap(id, from, third, b"x").await?),
            Race::Deleted => self.deleted.lock().unwrap().push(id),
        }
        Ok(false)
    }
}

/// `rotate` that loses its compare-and-set re-reads the key and counts it
/// by where the winner left it: under the new key it is already current,
/// under a third key it is foreign, and a deleted key is neither. It is
/// never counted as re-wrapped.
#[tokio::test]
async fn rotation_that_loses_a_race_counts_the_key_where_the_winner_left_it() {
    let third = KekId::of(&kek(21));
    for race in [Race::SameMove, Race::ThirdKey(third), Race::Deleted] {
        let store = Arc::new(LosingStore {
            inner: MemoryDekStore::default(),
            race,
            deleted: std::sync::Mutex::default(),
        });
        Envelope::new(vault(19), store.clone())
            .seal_on(KeyScope::System, DAY, b"p", b"")
            .await
            .unwrap();
        let held = store.list().await.unwrap().len();
        let rotation = rotate(store.as_ref(), &kek(19), &kek(20)).await.unwrap();
        assert_eq!(rotation.rewrapped, 0);
        match race {
            Race::SameMove => {
                assert_eq!(rotation.already_current, held);
                assert!(rotation.foreign.is_empty());
            }
            Race::ThirdKey(third) => {
                assert_eq!(rotation.already_current, 0);
                assert_eq!(rotation.foreign.len(), held);
                assert!(rotation.foreign.iter().all(|(_, kek_id)| *kek_id == third));
            }
            Race::Deleted => {
                assert_eq!(rotation.already_current, 0);
                assert!(rotation.foreign.is_empty());
            }
        }
    }
}

#[tokio::test]
async fn without_a_master_key_nothing_seals() {
    struct NoVault;
    #[async_trait]
    impl KeyVault for NoVault {
        async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
            Err(EncryptionError::KeyVault("unset".into()))
        }
    }
    let env = Envelope::new(Arc::new(NoVault), Arc::new(MemoryDekStore::default()));
    assert_matches!(env.check_key().await, Err(EncryptionError::KeyVault(_)));
    assert_matches!(
        env.seal(KeyScope::System, b"p", b"").await,
        Err(EncryptionError::KeyVault(_))
    );
}

proptest! {
    /// Whatever is sealed is told from the pictures stored in the clear.
    #[test]
    fn a_sealed_payload_is_told_from_a_picture(
        body in prop::collection::vec(any::<u8>(), 0..300),
    ) {
        let env = envelope(1, &Arc::new(MemoryDekStore::default()));
        let sealed = block_on(env.seal(KeyScope::System, &body, b"key")).unwrap();
        prop_assert!(Envelope::is_sealed(&sealed));
        prop_assert!(!Envelope::is_sealed(&sealed[..ENVELOPE_OVERHEAD - 1]));
        let jpeg = [&[0xFF, 0xD8, 0xFF], body.as_slice()].concat();
        prop_assert!(!Envelope::is_sealed(&jpeg));
    }
}

//! XChaCha20-Poly1305 seal/open throughput at segment sizes
//! ([operations/benchmarks](../../docs/operations/benchmarks.md)): every
//! recorded byte passes through `seal` once (and `open` on playback), so this
//! bounds per-camera recording overhead when encryption is enabled.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::sync::Arc;

use bytes::Bytes;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use falcon_storage::{
    ChaCha20Encryption, EncryptionError, KeyVault, SecretKey, SegmentEncryption as _,
};

/// Fixed-key vault so the bench measures the cipher, not key sourcing.
#[derive(Debug)]
struct StaticVault;

#[async_trait::async_trait]
impl KeyVault for StaticVault {
    async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
        SecretKey::from_slice(&[7u8; 32])
    }
}

const AAD: &[u8] = b"cameras/bench/segments/recording-bench/seg-00000000.m4s";

fn encryption_benches(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let enc = ChaCha20Encryption::new(Arc::new(StaticVault));

    let mut group = c.benchmark_group("encryption");
    for mib in [1u64, 4, 8] {
        let plaintext = Bytes::from(vec![0x42u8; usize::try_from(mib).unwrap() * 1024 * 1024]);
        group.throughput(Throughput::Bytes(plaintext.len() as u64));
        group.bench_with_input(
            BenchmarkId::new("seal", format!("{mib}MiB")),
            &mib,
            |b, _| {
                b.iter(|| {
                    rt.block_on(enc.seal(black_box(plaintext.clone()), AAD))
                        .unwrap()
                });
            },
        );
        let sealed = rt.block_on(enc.seal(plaintext, AAD)).unwrap();
        group.bench_with_input(
            BenchmarkId::new("open", format!("{mib}MiB")),
            &mib,
            |b, _| {
                b.iter(|| {
                    rt.block_on(enc.open(black_box(sealed.clone()), AAD))
                        .unwrap()
                });
            },
        );
    }
    group.finish();
}

criterion_group!(benches, encryption_benches);
criterion_main!(benches);

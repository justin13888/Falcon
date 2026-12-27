//! Writer claims: which open chunks and active recordings a writer in this
//! process holds, so a sweep of what crashes left leaves them be.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// What is claimed in this process, by name, with a holder count. Clones
/// share one registry.
#[derive(Debug, Clone, Default)]
pub(crate) struct Claims(Arc<Mutex<HashMap<String, usize>>>);

impl Claims {
    /// Every critical section leaves the map consistent, so a panic in
    /// another holder does not make it unusable.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, usize>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn claim(&self, key: &str) -> Claim {
        *self.lock().entry(key.to_string()).or_default() += 1;
        Claim {
            key: key.to_string(),
            claims: self.clone(),
        }
    }

    pub(crate) fn is_claimed(&self, key: &str) -> bool {
        self.lock().contains_key(key)
    }
}

/// A hold on one name, until it is dropped.
#[derive(Debug)]
pub(crate) struct Claim {
    key: String,
    claims: Claims,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut claims = self.claims.lock();
        if let Some(holders) = claims.get_mut(&self.key) {
            *holders -= 1;
            if *holders == 0 {
                claims.remove(&self.key);
            }
        }
    }
}

/// A writer's hold on an open chunk
/// ([`ChunkStore::claim`](super::ChunkStore::claim)). While it lives the
/// chunk is the writer's alone, and a sweep of open chunks leaves it be;
/// dropping it (a seal that failed, a writer that died) hands the chunk to
/// the sweep.
#[derive(Debug)]
pub struct ChunkClaim(#[expect(dead_code, reason = "held for its drop")] pub(super) Claim);

/// A recorder's hold on an active recording
/// ([`ChunkStore::claim_recording`](super::ChunkStore::claim_recording)).
/// Dropping it, as a recorder that panics does, hands the recording to the
/// sweep, which ends it as failed (adr/0092).
#[derive(Debug)]
pub struct RecordingClaim(#[expect(dead_code, reason = "held for its drop")] pub(super) Claim);

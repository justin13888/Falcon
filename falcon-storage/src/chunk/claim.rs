//! Writer claims: which open chunks a writer in this process holds, so a
//! sweep of open chunks leaves them be.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Open chunks claimed in this process, with a holder count. Clones share
/// one registry.
#[derive(Debug, Clone, Default)]
pub(crate) struct Claims(Arc<Mutex<HashMap<String, usize>>>);

impl Claims {
    /// Every critical section leaves the map consistent, so a panic in
    /// another holder does not make it unusable.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, usize>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn claim(&self, key: &str) -> ChunkClaim {
        *self.lock().entry(key.to_string()).or_default() += 1;
        ChunkClaim {
            key: key.to_string(),
            claims: self.clone(),
        }
    }

    pub(crate) fn is_claimed(&self, key: &str) -> bool {
        self.lock().contains_key(key)
    }
}

/// A writer's hold on an open chunk
/// ([`ChunkStore::claim`](super::ChunkStore::claim)). While it lives the
/// chunk is the writer's alone, and a sweep of open chunks leaves it be;
/// dropping it (a seal that failed, a writer that died) hands the chunk to
/// the sweep.
#[derive(Debug)]
pub struct ChunkClaim {
    key: String,
    claims: Claims,
}

impl Drop for ChunkClaim {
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

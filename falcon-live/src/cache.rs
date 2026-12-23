//! Decrypted fragments of recorded footage, held in memory for the next
//! viewer of the same moment: several people opening one event, or one
//! scrubbing back and forth over it, read and decrypt it once.

use std::collections::{BTreeMap, HashMap};

use bytes::Bytes;
use falcon_core::RecordingId;

/// A fragment: its recording and its sequence within it.
type Key = (RecordingId, u64);

/// A least-recently-used cache bounded by the bytes it holds.
///
/// It answers only for bytes. Whether a fragment may still be served is the
/// index row's to say, which a caller reads first.
#[derive(Debug)]
pub struct FragmentCache {
    capacity: usize,
    entries: parking_lot::Mutex<Entries>,
}

#[derive(Debug, Default)]
struct Entries {
    /// Each fragment with the tick it was last used at.
    by_key: HashMap<Key, (u64, Bytes)>,
    /// The same fragments, least recently used first.
    by_age: BTreeMap<u64, Key>,
    tick: u64,
    bytes: usize,
}

impl Entries {
    fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    fn remove(&mut self, key: &Key) {
        if let Some((tick, bytes)) = self.by_key.remove(key) {
            self.by_age.remove(&tick);
            self.bytes -= bytes.len();
        }
    }
}

impl FragmentCache {
    /// A cache of at most `capacity` bytes; `0` caches nothing.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: parking_lot::Mutex::default(),
        }
    }

    /// The bytes held now.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.entries.lock().bytes
    }

    pub(crate) fn get(&self, recording: RecordingId, sequence: u64) -> Option<Bytes> {
        let key = (recording, sequence);
        let mut entries = self.entries.lock();
        let now = entries.next_tick();
        let found = entries.by_key.get_mut(&key).map(|(tick, bytes)| {
            let before = std::mem::replace(tick, now);
            (before, bytes.clone())
        });
        let outcome = if found.is_some() { "hit" } else { "miss" };
        metrics::counter!("falcon_fragment_cache_requests_total", "outcome" => outcome)
            .increment(1);
        let (before, bytes) = found?;
        entries.by_age.remove(&before);
        entries.by_age.insert(now, key);
        Some(bytes)
    }

    /// Hold `bytes`, evicting what was used longest ago to make room. A
    /// fragment larger than the whole cache is not held.
    pub(crate) fn insert(&self, recording: RecordingId, sequence: u64, bytes: Bytes) {
        if bytes.len() > self.capacity {
            return;
        }
        let key = (recording, sequence);
        let mut entries = self.entries.lock();
        entries.remove(&key);
        while entries.bytes + bytes.len() > self.capacity {
            let Some(oldest) = entries.by_age.first_key_value().map(|(_, key)| *key) else {
                break;
            };
            entries.remove(&oldest);
        }
        let now = entries.next_tick();
        entries.bytes += bytes.len();
        entries.by_age.insert(now, key);
        entries.by_key.insert(key, (now, bytes));
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_fragment_cache_bytes").set(entries.bytes as f64);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// Against a plain list kept in use order: the same fragments are
        /// held, the same bytes come back, and the bound is never passed.
        #[test]
        fn it_is_an_lru_bounded_by_bytes(
            capacity in 0usize..64,
            ops in prop::collection::vec((any::<bool>(), 0u64..8, 0usize..40), 0..200),
        ) {
            let recording = RecordingId::new();
            let cache = FragmentCache::new(capacity);
            let mut model: Vec<(u64, Bytes)> = Vec::new();
            for (insert, sequence, len) in ops {
                let at = model.iter().position(|(s, _)| *s == sequence);
                if insert {
                    let bytes = Bytes::from(vec![0u8; len]);
                    cache.insert(recording, sequence, bytes.clone());
                    if len <= capacity {
                        if let Some(at) = at {
                            model.remove(at);
                        }
                        model.push((sequence, bytes));
                        while model.iter().map(|(_, b)| b.len()).sum::<usize>() > capacity {
                            model.remove(0);
                        }
                    }
                } else {
                    let expected = at.map(|at| {
                        let entry = model.remove(at);
                        model.push(entry.clone());
                        entry.1
                    });
                    prop_assert_eq!(cache.get(recording, sequence), expected);
                }
                let held: usize = model.iter().map(|(_, b)| b.len()).sum();
                prop_assert_eq!(cache.bytes(), held);
                prop_assert!(held <= capacity);
            }
        }
    }

    /// Sequences restart per recording, so equal ones never collide.
    #[test]
    fn recordings_do_not_share_sequences() {
        let cache = FragmentCache::new(16);
        let (a, b) = (RecordingId::new(), RecordingId::new());
        cache.insert(a, 0, Bytes::from_static(b"a"));
        assert_eq!(cache.get(b, 0), None);
        assert_eq!(cache.get(a, 0).unwrap(), "a");
    }
}

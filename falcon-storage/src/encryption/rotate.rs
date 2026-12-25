//! Master key rotation: re-wrap every DEK from the old master key to the
//! new one, touching no sealed payload (adr/0052).

use super::{DekId, DekStore, unwrap, wrap};
use crate::error::EncryptionError;
use crate::key_vault::{KekId, SecretKey};

/// What [`rotate`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rotation {
    /// The old master key's id.
    pub from: KekId,
    /// The new master key's id.
    pub to: KekId,
    /// DEKs moved from `from` to `to`.
    pub rewrapped: usize,
    /// DEKs already under `to`: an earlier, interrupted or concurrent run
    /// moved them, or they were made under the new key.
    pub already_current: usize,
    /// DEKs under neither key, left alone: they need a third key.
    pub foreign: Vec<(DekId, KekId)>,
}

/// Re-wrap every DEK in `store` under `old` so it is under `new`. Each DEK
/// moves alone, by compare-and-set, so a run that stops part-way is
/// finished by running it again.
///
/// # Errors
///
/// [`EncryptionError::SameKek`] when `old` and `new` are one key,
/// [`EncryptionError::OpenFailed`] when a DEK labelled with the old key's
/// id does not unwrap under it, and the store's error. DEKs moved before
/// an error stay moved.
pub async fn rotate(
    store: &dyn DekStore,
    old: &SecretKey,
    new: &SecretKey,
) -> Result<Rotation, EncryptionError> {
    let from = KekId::of(old);
    let to = KekId::of(new);
    if from == to {
        return Err(EncryptionError::SameKek(to.to_string()));
    }
    let mut rotation = Rotation {
        from,
        to,
        rewrapped: 0,
        already_current: 0,
        foreign: Vec::new(),
    };
    for stored in store.list().await? {
        if stored.kek_id == to {
            rotation.already_current += 1;
            continue;
        }
        if stored.kek_id != from {
            rotation.foreign.push((stored.id, stored.kek_id));
            continue;
        }
        let dek = unwrap(old, &stored)?;
        let wrapped = wrap(new, to, stored.id, &stored.scope, stored.day, &dek)?;
        if store.rewrap(stored.id, from, to, &wrapped).await? {
            rotation.rewrapped += 1;
        } else {
            // Someone else moved it between the list and here.
            match store.get(stored.id).await? {
                Some(now) if now.kek_id == to => rotation.already_current += 1,
                Some(now) => rotation.foreign.push((now.id, now.kek_id)),
                None => {}
            }
        }
    }
    Ok(rotation)
}

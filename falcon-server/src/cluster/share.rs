//! Which cameras are this replica's.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use falcon_core::CameraId;
use url::Url;

/// What this server records now, and who records the rest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Share {
    /// Whether it knows its place: it renewed in time. One that is out of
    /// touch with the database records nothing.
    pub(crate) current: bool,
    /// Whether it does what only one server should, such as eviction.
    pub(crate) leads: bool,
    /// The cameras to record; `None` is all of them.
    pub(super) owned: Option<BTreeSet<CameraId>>,
    /// Cameras it still holds and no longer records, to be given back.
    pub(super) surplus: BTreeSet<CameraId>,
    pub(super) elsewhere: HashMap<CameraId, Option<Url>>,
    /// Counts the changes to stored cameras other servers told of.
    pub(super) changes: u64,
}

/// Who records a camera, to the server asking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Owner {
    Me,
    /// Another server, reached at the address it gave, if it gave one.
    Peer(Option<Url>),
    /// Nobody at the moment, or nobody this server knows of.
    Nobody,
}

impl Share {
    pub(crate) fn owns(&self, id: CameraId) -> bool {
        self.owned.as_ref().is_none_or(|owned| owned.contains(&id))
    }

    /// How many cameras are this server's to record; `None` is all of them.
    pub(crate) fn owned(&self) -> Option<usize> {
        self.owned.as_ref().map(BTreeSet::len)
    }

    pub(crate) fn surplus(&self) -> impl Iterator<Item = CameraId> + '_ {
        self.surplus.iter().copied()
    }

    /// The other servers this one can reach, and the cameras each records.
    pub(crate) fn peers(&self) -> BTreeMap<Url, BTreeSet<CameraId>> {
        let mut peers = BTreeMap::<_, BTreeSet<_>>::new();
        for (id, address) in &self.elsewhere {
            if let Some(address) = address {
                peers.entry(address.clone()).or_default().insert(*id);
            }
        }
        peers
    }

    pub(crate) fn owner(&self, id: CameraId) -> Owner {
        if self.owns(id) {
            return Owner::Me;
        }
        self.elsewhere
            .get(&id)
            .map_or(Owner::Nobody, |address| Owner::Peer(address.clone()))
    }
}

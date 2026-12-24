//! Which of the stored cameras this server records (adr/0075).
//!
//! Alone on a SQLite database, all of them. On PostgreSQL, the ones it holds
//! a lease on: [`Cluster::run`] renews its leases three times within their
//! length, takes cameras nobody holds up to its fair share, and gives back
//! what it holds beyond it. What it may record is its [`Share`].
//!
//! No camera is recorded twice as long as every server stops in time. A
//! lease this server could not renew leaves its share a margin before the
//! database would let another take it, whatever the renewal is waiting for;
//! a camera it gives back is released only once its chain has stopped.
//!
//! Leases outlast a runtime generation (adr/0046): new settings stop every
//! chain for a moment, and the cameras stay this server's meanwhile.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use falcon_core::{CameraId, HealthSignal, ReplicaId};
use falcon_db::{CameraLeaseRepo, DbError, Pool, Signal};
use tokio::sync::{Mutex, Notify, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use url::Url;

pub(crate) mod relay;

/// The least time between two beats, so a lease about to end elsewhere is
/// not asked about in a tight loop.
const MIN_PAUSE: Duration = Duration::from_millis(50);

/// What this server records now, and who records the rest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Share {
    /// Whether it knows its place: it renewed in time. One that is out of
    /// touch with the database records nothing.
    pub(crate) current: bool,
    /// Whether it does what only one server should, such as eviction.
    pub(crate) leads: bool,
    /// The cameras to record; `None` is all of them.
    owned: Option<BTreeSet<CameraId>>,
    /// Cameras it still holds and no longer records, to be given back.
    surplus: BTreeSet<CameraId>,
    elsewhere: HashMap<CameraId, Option<Url>>,
    /// Counts the changes to stored cameras other servers told of.
    changes: u64,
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

    pub(crate) fn owner(&self, id: CameraId) -> Owner {
        if self.owns(id) {
            return Owner::Me;
        }
        self.elsewhere
            .get(&id)
            .map_or(Owner::Nobody, |address| Owner::Peer(address.clone()))
    }
}

/// How a server takes part in the leases.
struct Member {
    leases: Arc<dyn CameraLeaseRepo>,
    me: ReplicaId,
    /// Where the others reach this server.
    address: Option<Url>,
    ttl: Duration,
}

/// This server's place among the servers on its database.
pub(crate) struct Cluster {
    /// `None` on a server that is alone.
    member: Option<Member>,
    share: watch::Sender<Share>,
    /// When what this server holds stops being its own to record, unless
    /// renewed; `None` out of touch. Never held over a wait, so nothing
    /// keeps [`Self::fence`] from acting in time.
    until: parking_lot::Mutex<Option<Instant>>,
    /// Held while leases change, so two changes never cross.
    turn: Mutex<()>,
    /// Beat now rather than when next due.
    wake: Notify,
    /// Another server journaled an event.
    journaled: Arc<Notify>,
}

impl std::fmt::Debug for Cluster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cluster")
            .field("me", &self.member.as_ref().map(|member| member.me))
            .field("share", &*self.share.borrow())
            .finish_non_exhaustive()
    }
}

impl Cluster {
    /// The one server of its database: every camera is its own.
    pub(crate) fn alone() -> Arc<Self> {
        Self::with(
            None,
            Share {
                current: true,
                leads: true,
                ..Share::default()
            },
        )
    }

    /// One of several servers, known to the others as `me`. It owns nothing
    /// until [`Self::run`].
    pub(crate) fn shared(
        leases: Arc<dyn CameraLeaseRepo>,
        me: ReplicaId,
        address: Option<Url>,
        ttl: Duration,
    ) -> Arc<Self> {
        let member = Member {
            leases,
            me,
            address,
            ttl,
        };
        let nothing = Share {
            owned: Some(BTreeSet::new()),
            ..Share::default()
        };
        Self::with(Some(member), nothing)
    }

    fn with(member: Option<Member>, share: Share) -> Arc<Self> {
        Arc::new(Self {
            member,
            share: watch::Sender::new(share),
            until: parking_lot::Mutex::new(None),
            turn: Mutex::new(()),
            wake: Notify::new(),
            journaled: Arc::default(),
        })
    }

    pub(crate) fn is_shared(&self) -> bool {
        self.member.is_some()
    }

    pub(crate) fn share(&self) -> watch::Ref<'_, Share> {
        self.share.borrow()
    }

    /// Hear of every change to the share from now on.
    pub(crate) fn watch(&self) -> watch::Receiver<Share> {
        self.share.subscribe()
    }

    /// Notified when another server may have journaled an event.
    pub(crate) fn journaled(&self) -> Arc<Notify> {
        self.journaled.clone()
    }

    /// Hold this server's place until `leaving` fires, then give it up. The
    /// caller fires it once every chain has stopped. Once `closing` fires,
    /// no more cameras are taken.
    pub(crate) async fn run(
        &self,
        health: Arc<HealthSignal>,
        closing: CancellationToken,
        leaving: CancellationToken,
    ) {
        let Some(member) = &self.member else {
            return leaving.cancelled().await;
        };
        let retry = member.ttl / 10;
        loop {
            // Out of touch, a beat may take as long as a lease; in touch, no
            // longer than what this server holds is its own.
            let limit = self.until().unwrap_or_else(|| Instant::now() + member.ttl);
            let beat = self.beat(member, closing.is_cancelled());
            let pause = match tokio::time::timeout_at(limit, beat).await {
                Ok(Ok(pause)) => {
                    health.recover("holding this server's camera leases");
                    pause
                }
                Ok(Err(e)) => {
                    warn!(error = %e, "could not renew the camera leases; retrying");
                    retry
                }
                Err(_) => {
                    warn!("renewing the camera leases took too long; retrying");
                    retry
                }
            };
            let until = self.until();
            let next = Instant::now() + pause;
            tokio::select! {
                () = leaving.cancelled() => break,
                () = self.wake.notified() => {}
                () = tokio::time::sleep_until(until.map_or(next, |until| next.min(until))) => {}
            }
            if until.is_some_and(|until| until <= Instant::now()) {
                health.degrade(
                    "the database did not renew this server's camera leases in time; it records \
                     nothing until it does",
                );
                self.fence();
            }
        }
        match tokio::time::timeout(member.ttl, member.leases.leave(member.me)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                warn!(error = %e, "could not give the camera leases up; they end by themselves");
            }
            Err(_) => warn!("giving the camera leases up took too long; they end by themselves"),
        }
    }

    fn until(&self) -> Option<Instant> {
        *self.until.lock()
    }

    /// Own nothing: another server may be about to.
    fn fence(&self) {
        let mut until = self.until.lock();
        warn!("out of touch with the database; this server's cameras stop until it is back");
        *until = None;
        self.share.send_modify(|share| {
            *share = Share {
                owned: Some(BTreeSet::new()),
                changes: share.changes,
                ..Share::default()
            };
        });
    }

    /// Renew, take or mark for giving back, and publish the outcome. Returns
    /// how long until the next beat is due.
    async fn beat(&self, member: &Member, closing: bool) -> Result<Duration, DbError> {
        let Member {
            leases,
            me,
            address,
            ttl,
        } = member;
        let _turn = self.turn.lock().await;
        // Before asking, so never later than the database counts from.
        let asked = Instant::now();
        let address = address.as_ref().map(Url::to_string);
        let mut held: BTreeSet<CameraId> = leases
            .heartbeat(*me, address, *ttl)
            .await?
            .into_iter()
            .collect();
        let view = leases.view(*me).await?;
        let fair = usize::try_from(view.cameras.div_ceil(view.replicas.max(1))).unwrap_or(0);
        let mut unowned = view.unowned;
        let room = fair.saturating_sub(held.len());
        if room > 0 && view.unowned > 0 && !closing {
            let limit = u32::try_from(room).unwrap_or(u32::MAX);
            let taken = leases.acquire(*me, *ttl, limit).await?;
            if !taken.is_empty() {
                info!(cameras = taken.len(), "took cameras nobody recorded");
            }
            unowned = unowned.saturating_sub(u32::try_from(taken.len()).unwrap_or(u32::MAX));
            held.extend(taken);
        }
        let surplus: BTreeSet<CameraId> = held.iter().skip(fair).copied().collect();
        let owned = held.difference(&surplus).copied().collect();
        metrics::gauge!("falcon_cluster_replicas").set(f64::from(view.replicas));
        metrics::gauge!("falcon_cluster_cameras_unowned").set(f64::from(unowned));
        let elsewhere = view
            .elsewhere
            .into_iter()
            .map(|(id, address)| (id, address.and_then(|raw| Url::parse(&raw).ok())))
            .collect();
        let mut until = self.until.lock();
        self.share.send_if_modified(|share| {
            let next = Share {
                current: true,
                leads: view.leader == Some(*me),
                owned: Some(owned),
                surplus,
                elsewhere,
                changes: share.changes,
            };
            let changed = *share != next;
            *share = next;
            changed
        });
        *until = Some(asked + usable(*ttl));
        drop(until);
        let due = view
            .next_expiry
            .map_or(*ttl / 3, |next| (next + MIN_PAUSE).min(*ttl / 3));
        Ok(due.max(MIN_PAUSE))
    }

    /// Record `id` here if it is this server's or nobody's and it has room.
    /// Returns whether it is this server's now.
    pub(crate) async fn take(&self, id: CameraId) -> Result<bool, DbError> {
        let Some(member) = &self.member else {
            return Ok(true);
        };
        let _turn = self.turn.lock().await;
        if self.share().owns(id) {
            return Ok(true);
        }
        let view = member.leases.view(member.me).await?;
        let held = {
            let share = self.share();
            share.owned().unwrap_or(0) + share.surplus.len()
        };
        let fair = usize::try_from(view.cameras.div_ceil(view.replicas.max(1))).unwrap_or(0);
        if held >= fair || !member.leases.claim(member.me, member.ttl, id).await? {
            return Ok(false);
        }
        // Out of touch meanwhile, it records nothing; the next beat finds the
        // lease. In touch, the new lease outlasts the ones before it.
        let until = self.until.lock();
        if until.is_none() {
            return Ok(false);
        }
        self.share.send_modify(|share| {
            share.elsewhere.remove(&id);
            // It may still have been waiting to be given back.
            share.surplus.remove(&id);
            if let Some(owned) = &mut share.owned {
                owned.insert(id);
            }
        });
        Ok(true)
    }

    /// Release a camera of [`Share::surplus`] whose chain has stopped.
    pub(crate) async fn give_back(&self, id: CameraId) -> Result<(), DbError> {
        let Some(member) = &self.member else {
            return Ok(());
        };
        let _turn = self.turn.lock().await;
        // A beat meanwhile may have made it this server's again.
        if !self.share().surplus.contains(&id) {
            return Ok(());
        }
        member.leases.release(member.me, id).await?;
        info!(camera_id = %id, "gave a camera to the other servers");
        self.share.send_modify(|share| {
            share.surplus.remove(&id);
        });
        Ok(())
    }

    /// Tell the other servers that a stored camera changed. One that does
    /// not hear finds out on its poll.
    pub(crate) async fn announce_cameras(&self) {
        if let Some(member) = &self.member
            && let Err(e) = member.leases.announce_cameras().await
        {
            warn!(error = %e, "could not tell the other servers of a camera change");
        }
    }

    /// Pass on what the other servers signal, until the connection fails.
    pub(crate) async fn listen(
        &self,
        pool: Pool,
        cancel: CancellationToken,
    ) -> Result<(), DbError> {
        let Some(mut signals) = pool.listen().await? else {
            cancel.cancelled().await;
            return Ok(());
        };
        // Whatever was signalled before this connection was not heard.
        self.heard(Signal::Resync);
        loop {
            let signal = tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                signal = signals.next() => signal?,
            };
            self.heard(signal);
        }
    }

    fn heard(&self, signal: Signal) {
        if matches!(signal, Signal::Journal | Signal::Resync) {
            self.journaled.notify_one();
        }
        if matches!(signal, Signal::Leases | Signal::Cameras | Signal::Resync) {
            self.wake.notify_one();
        }
        if matches!(signal, Signal::Cameras | Signal::Resync) {
            self.share
                .send_modify(|share| share.changes = share.changes.wrapping_add(1));
        }
    }
}

/// How much of a lease a server may use. The rest is for its chains to stop
/// in, before another server may take the cameras.
fn usable(ttl: Duration) -> Duration {
    ttl - ttl / 5
}

#[cfg(test)]
mod tests;

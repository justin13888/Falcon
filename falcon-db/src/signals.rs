//! What replicas tell each other at once, over PostgreSQL's `LISTEN` and
//! `NOTIFY` (adr/0075).
//!
//! A signal only says where to look: it carries nothing, and what it is
//! about is read from the tables. One that is lost therefore costs a delay
//! and no more, because every table a signal names is also polled.

use sqlx::postgres::{PgListener, PgPoolOptions};
use tracing::instrument;

use crate::error::DbError;
use crate::pool::{Inner, Pool};

/// Something another replica, or this one, just changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// The event journal has a new entry.
    Journal,
    /// A stored camera was added, changed or removed.
    Cameras,
    /// A camera lease was given up.
    Leases,
    /// Signals may have been lost: any of the others may have happened.
    Resync,
}

impl Signal {
    /// What a listener listens to.
    const HEARD: [Self; 3] = [Self::Journal, Self::Cameras, Self::Leases];

    /// The `NOTIFY` channel; [`Signal::Resync`] is never sent.
    pub(crate) fn channel(self) -> &'static str {
        match self {
            Self::Journal => "falcon_journal",
            Self::Cameras => "falcon_cameras",
            Self::Leases => "falcon_leases",
            Self::Resync => "falcon_resync",
        }
    }

    fn heard(channel: &str) -> Self {
        Self::HEARD
            .into_iter()
            .find(|signal| signal.channel() == channel)
            .unwrap_or(Self::Resync)
    }
}

/// The signals sent from the moment [`Pool::listen`] returned.
#[derive(Debug)]
pub struct Signals {
    listener: PgListener,
}

impl Signals {
    /// The next signal, however long it takes. A connection lost and made
    /// again is a [`Signal::Resync`].
    ///
    /// # Errors
    ///
    /// The connection was lost and could not be made again.
    pub async fn next(&mut self) -> Result<Signal, DbError> {
        Ok(self
            .listener
            .try_recv()
            .await?
            .map_or(Signal::Resync, |sent| Signal::heard(sent.channel())))
    }
}

impl Pool {
    /// Hear what the replicas on this database signal, on a connection of
    /// its own beside the pool's. `None` on SQLite, which one process has
    /// to itself.
    ///
    /// # Errors
    ///
    /// The connection could not be made.
    #[instrument(skip(self))]
    pub async fn listen(&self) -> Result<Option<Signals>, DbError> {
        let Inner::Postgres(pool) = self.inner() else {
            return Ok(None);
        };
        // A listener keeps the connection it takes, and one from the pool
        // would be one fewer for queries: with `max_connections = 1`, none.
        let own = PgPoolOptions::new()
            .max_connections(1)
            .max_lifetime(None)
            .idle_timeout(None)
            .connect_with(pool.connect_options().as_ref().clone())
            .await
            .map_err(DbError::Connect)?;
        let mut listener = PgListener::connect_with(&own).await?;
        listener
            .listen_all(Signal::HEARD.map(Signal::channel))
            .await?;
        Ok(Some(Signals { listener }))
    }
}

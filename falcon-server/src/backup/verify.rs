//! `falcon backup verify`: compare each replica with the database.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, WrapErr as _};
use falcon_core::{FalconConfig, RecordingId};
use falcon_db::{ChunkFootage, Repositories};
use falcon_storage::{ChunkStore, Envelope, FragmentRange, StorageKey, StoreRole};
use jiff::{SignedDuration, Timestamp};

use super::archive::Archive;
use super::index::{ANOTHERS, Indexed, read_index};
use super::{Reached, Report, VerifyArgs, footage_store};

/// Rows and objects read at a time.
const PAGE: u32 = 1000;
/// Where recordings are stored.
const FOOTAGE_PREFIX: &str = "cameras/";
/// Problems printed per replica; the rest are counted.
const SHOWN: usize = 20;
/// How far a snapshot's time may be off beyond the schedule: what storing
/// and copying one may take, or two hosts' clocks differ by.
const SLACK: SignedDuration = SignedDuration::from_mins(15);

/// Check every configured replica.
pub(super) async fn run(
    cfg: &FalconConfig,
    repos: &Repositories,
    args: &VerifyArgs,
) -> Result<Report> {
    let envelope = crate::keys::envelope(cfg, repos);
    let mut report = Report {
        lines: Vec::new(),
        complete: true,
    };
    if cfg.storage.replicas.is_empty() {
        report.complete = false;
        report.lines.push("no replica is configured".to_string());
    }
    for backend in &cfg.storage.replicas {
        let replica = Reached::new(cfg, backend, StoreRole::Replica, repos)?;
        let location = replica.location.clone();
        let mut check = Check {
            cfg,
            repos,
            envelope: &envelope,
            replica,
            notes: Vec::new(),
            problems: Vec::new(),
        };
        if let Err(e) = check.run(args.read).await {
            check.problems.push(format!("not checked: {e:#}"));
        }
        let verdict = if check.problems.is_empty() {
            "complete".to_string()
        } else {
            report.complete = false;
            format!("{} problem(s)", check.problems.len())
        };
        report.lines.push(format!("replica {location}: {verdict}"));
        let hidden = check.problems.len().saturating_sub(SHOWN);
        let lines = check
            .notes
            .into_iter()
            .chain(check.problems.into_iter().take(SHOWN));
        report.lines.extend(lines.map(|line| format!("  {line}")));
        if hidden > 0 {
            report.lines.push(format!("  and {hidden} more"));
        }
    }
    Ok(report)
}

/// One replica being checked.
struct Check<'a> {
    cfg: &'a FalconConfig,
    repos: &'a Repositories,
    envelope: &'a Arc<Envelope>,
    replica: Reached,
    notes: Vec<String>,
    problems: Vec<String>,
}

impl Check<'_> {
    async fn run(&mut self, read: bool) -> Result<()> {
        if let Some(identity) = &self.replica.identity
            && let Err(e) = identity.inspect().await
        {
            self.problems.push(e.to_string());
        }
        self.snapshot().await?;
        let stored = self.listing().await?;
        let mut held = 0_u64;
        let mut after = String::new();
        loop {
            let page = self.repos.replication.sealed_chunks(&after, PAGE).await?;
            let Some((last, _)) = page.last() else { break };
            after.clone_from(last);
            for (key, size) in page {
                let matched =
                    stored.get(&key) == Some(&size) || self.settled_since(&key, Some(size)).await?;
                held += u64::from(matched);
                if matched && read {
                    self.read_chunk(&key, size).await?;
                }
            }
        }
        self.notes.push(format!("{held} chunk(s) held"));
        for key in self.repos.replication.init_segments().await? {
            let matched = stored.contains_key(&key) || self.settled_since(&key, None).await?;
            if matched && read {
                self.read_init(&key).await?;
            }
        }
        let status = self
            .repos
            .replication
            .status(&self.replica.location)
            .await?;
        if let Some(oldest) = status.oldest_queued_at {
            self.notes.push(format!(
                "{} object(s) still queued, the oldest since {oldest}",
                status.copies + status.deletes
            ));
        }
        Ok(())
    }

    /// Every footage object in the replica, with its size.
    async fn listing(&self) -> Result<HashMap<String, u64>> {
        let mut stored = HashMap::new();
        let mut after = None;
        loop {
            let page = self
                .replica
                .storage
                .list(FOOTAGE_PREFIX.to_string(), after, PAGE as usize)
                .await
                .wrap_err("listing the replica")?;
            let Some(last) = page.last() else { break };
            after = Some(last.key.as_str().to_string());
            stored.extend(page.into_iter().map(|o| (o.key.into_string(), o.size)));
        }
        Ok(stored)
    }

    /// Settle an object the listing did not show as the database has it. The
    /// server may be running, so the listing is already old: the object may
    /// be queued, have arrived, or have been deleted. Otherwise it is a
    /// problem. Returns whether the replica holds it.
    async fn settled_since(&mut self, key: &str, size: Option<u64>) -> Result<bool> {
        let target = &self.replica.location;
        if self.repos.replication.owed(target, key).await?.is_some() {
            return Ok(false);
        }
        let found = self.replica.storage.head(&StorageKey::new(key)?).await?;
        let problem = match (found, size) {
            (Some(found), Some(size)) if found.size != size => {
                format!("{key} is {} bytes, not {size}", found.size)
            }
            (Some(_), _) => return Ok(true),
            (None, Some(_)) if self.repos.chunks.get(key).await?.is_none() => return Ok(false),
            (None, _) => format!("{key} is missing"),
        };
        self.problems.push(problem);
        Ok(false)
    }

    /// Open the replica's newest snapshot in full, and check that it covers
    /// the footage recorded up to two snapshot intervals ago.
    async fn snapshot(&mut self) -> Result<()> {
        if !self.cfg.storage.snapshots.enabled {
            self.notes
                .push("database snapshots are off: back the database up yourself".to_string());
            return Ok(());
        }
        if self.cfg.database.sqlite_path().is_none() {
            self.notes.push(
                "no database snapshot: only SQLite files have them, back PostgreSQL up with its \
                 own tools"
                    .to_string(),
            );
            return Ok(());
        }
        let archive = Archive::new(self.replica.storage.clone(), self.envelope.clone());
        let checked = async {
            let Some(newest) = archive.newest().await? else {
                return Ok(None);
            };
            archive.extract(&newest, &mut tokio::io::sink()).await?;
            Ok::<_, eyre::Report>(Some(newest))
        };
        match checked.await {
            Ok(Some(newest)) => {
                let taken = newest.manifest.created_at;
                self.notes.push(format!(
                    "database snapshot {} opens, taken {taken}",
                    newest.name
                ));
                let recorded = self.repos.replication.last_chunk_started_at().await?;
                let interval = self.cfg.storage.snapshots.interval;
                self.problems
                    .extend(outdated(taken, recorded, Timestamp::now(), interval));
            }
            Ok(None) => self
                .problems
                .push("it holds no whole database snapshot".to_string()),
            Err(e) => self.problems.push(format!("{e:#}")),
        }
        Ok(())
    }

    /// The replica as playback would read it.
    fn media(&self) -> ChunkStore {
        footage_store(self.cfg, self.replica.storage.clone(), self.envelope)
    }

    async fn read_chunk(&mut self, key: &str, size: u64) -> Result<()> {
        let media = self.media();
        let stored = StorageKey::new(key)?;
        let fragments = self.repos.segments.list_for_chunk(key).await?;
        let refused = match read_index(&media, &stored, size).await {
            Ok(Indexed::Footage(footage)) => self.conflict(&footage).await?,
            Ok(Indexed::Keyless) => Some("its index has a data key this database lacks".into()),
            Ok(Indexed::Damaged(why)) => Some(why),
            // A chunk of an earlier version has none, which is no loss: this
            // database lists it. One that is gone does not read below.
            Ok(Indexed::Absent | Indexed::Gone) => None,
            Err(e) => Some(format!("{e:#}")),
        };
        if let Some(why) = refused {
            self.problems.push(format!("{key}: {why}"));
        }
        for fragment in fragments {
            let range = FragmentRange {
                offset: fragment.byte_offset,
                len: fragment.size_bytes,
            };
            if let Err(e) = media
                .read_fragment(&stored, fragment.camera_id, range)
                .await
            {
                self.problems
                    .push(format!("{key} does not read at {}: {e}", range.offset));
            }
        }
        Ok(())
    }

    /// Whether an index names a fragment of another chunk, which a restore
    /// finds when it adds the rows.
    async fn conflict(&self, footage: &ChunkFootage) -> Result<Option<String>> {
        let segments = &self.repos.segments;
        for named in &footage.segments {
            let same_id = segments.get(named.id).await?;
            let same_place = segments
                .get_by_recording_and_sequence(named.recording_id, named.sequence)
                .await?;
            let mut rows = same_id.iter().chain(&same_place);
            if rows.any(|row| row.storage_key != named.storage_key) {
                return Ok(Some(ANOTHERS.to_string()));
            }
        }
        Ok(None)
    }

    async fn read_init(&mut self, key: &str) -> Result<()> {
        let recording: Option<RecordingId> = falcon_record::recording_of_key(key);
        let Some(recording) = recording else {
            return Ok(());
        };
        let Some(recording) = self.repos.recordings.get(recording).await? else {
            return Ok(());
        };
        if let Err(e) = self
            .media()
            .get_object(&StorageKey::new(key)?, recording.camera_id)
            .await
        {
            self.problems.push(format!("{key} does not read: {e}"));
        }
        Ok(())
    }
}

/// What is wrong with the age of the newest snapshot, `taken` when the newest
/// chunk began at `recorded`. It is measured against the footage, not `now`:
/// a server that is off, or was just restored, has nothing newer to back up.
fn outdated(
    taken: Timestamp,
    recorded: Option<Timestamp>,
    now: Timestamp,
    interval: Duration,
) -> Option<String> {
    if taken.duration_since(now) > SLACK {
        return Some(format!(
            "the newest database snapshot is dated {taken}, ahead of the clock: a restore takes \
             it first, however old it is"
        ));
    }
    let behind = recorded?.duration_since(taken);
    let interval = SignedDuration::try_from(interval).unwrap_or(SignedDuration::MAX);
    let allowed = interval.saturating_mul(2).saturating_add(SLACK);
    (behind > allowed).then(|| {
        format!(
            "the newest database snapshot is {:#} older than the newest footage, though one is \
             due every {interval:#} (storage.snapshots.interval)",
            SignedDuration::from_mins(behind.as_mins())
        )
    })
}

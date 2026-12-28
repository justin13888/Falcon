//! Whose an active recording is, and where one that was cut short ends
//! (adr/0092).

use std::time::Duration;

use falcon_core::{CameraState, SegmentId};

use super::*;
use crate::repositories::camera::{CameraRepo as _, SqlxCameraRepo};
use crate::repositories::camera_lease::{CameraLeaseRepo as _, SqlxCameraLeaseRepo};
use crate::repositories::chunk::{ChunkRepo as _, SqlxChunkRepo};
use crate::repositories::segment::{INSERT, SegmentRepo as _, SqlxSegmentRepo};
use crate::testing::contract_tests;
use crate::types::{Camera, Chunk, ChunkState, ChunkTier, Segment};

contract_tests!(
    only_what_no_running_server_writes_is_abandoned,
    a_server_alone_owns_every_active_recording,
    a_row_of_an_older_version_goes_by_the_cameras_lease,
    an_abandoned_recording_ends_with_its_last_segment,
    ending_judges_the_writer_again,
    a_late_segment_moves_the_end_and_the_writers_word_stands,
    a_segment_being_added_is_waited_for,
    a_segment_added_during_the_ending_moves_the_end,
    dropping_lost_segments_moves_the_end_with_them,
    footage_deleted_since_was_still_recorded,
    lost_segments_stay_until_the_end_can_follow,
    a_drop_during_the_ending_moves_the_end,
    a_drop_waits_for_a_segment_being_added,
    a_writer_never_ends_its_recording_before_a_segment,
    an_end_is_past_every_segment_not_only_the_newest,
);

const TTL: Duration = Duration::from_secs(60);

struct Rig {
    pool: Pool,
    leases: SqlxCameraLeaseRepo,
    segments: SqlxSegmentRepo,
    start: Timestamp,
}

impl Rig {
    fn new(pool: Pool) -> Self {
        Self {
            leases: SqlxCameraLeaseRepo::new(pool.clone()),
            segments: SqlxSegmentRepo::new(pool.clone()),
            pool,
            start: Timestamp::from_second(1_700_000_000).unwrap(),
        }
    }

    async fn camera(&self) -> CameraId {
        let id = CameraId::new();
        let camera = Camera {
            id,
            name: id.to_string(),
            url: "rtsp://".into(),
            transport: "tcp".into(),
            state: CameraState::Disabled,
            state_detail: None,
            created_at: self.start,
            updated_at: self.start,
        };
        let cameras = SqlxCameraRepo::new(self.pool.clone());
        cameras.create(&camera).await.unwrap();
        id
    }

    fn server(&self, writer: Option<ReplicaId>) -> SqlxRecordingRepo {
        SqlxRecordingRepo::new(self.pool.clone()).with_writer(writer)
    }

    async fn running(&self) -> ReplicaId {
        let id = ReplicaId::new();
        self.leases.heartbeat(id, None, TTL).await.unwrap();
        id
    }

    /// A recording by `writer`, with an open chunk.
    async fn recording(&self, camera: CameraId, writer: Option<ReplicaId>) -> RecordingId {
        let id = self.server(writer).start(camera, self.start).await;
        let id = id.unwrap().id;
        self.open(&id.to_string(), camera, id, writer, self.start)
            .await;
        id
    }

    async fn open(
        &self,
        key: &str,
        camera: CameraId,
        recording: RecordingId,
        writer: Option<ReplicaId>,
        started_at: Timestamp,
    ) {
        let chunk = Chunk {
            storage_key: key.into(),
            recording_id: recording,
            camera_id: camera,
            started_at,
            ended_at: started_at,
            size_bytes: 0,
            state: ChunkState::Open,
            motion: false,
            tier: ChunkTier::Pending,
        };
        let chunks = SqlxChunkRepo::new(self.pool.clone()).with_writer(writer);
        chunks.open(&chunk).await.unwrap();
    }

    /// The end of segment `sequence`, each 2.5 s long and right after the
    /// one before.
    fn end_of(&self, sequence: u64) -> Timestamp {
        self.start + SignedDuration::from_millis(2_500 * (sequence as i64 + 1))
    }

    fn segment(&self, camera: CameraId, recording: RecordingId, sequence: u64) -> Segment {
        Segment {
            id: SegmentId::new(),
            recording_id: recording,
            camera_id: camera,
            sequence,
            started_at: self.end_of(sequence) - SignedDuration::from_millis(2_500),
            duration_seconds: 2.5,
            size_bytes: 10,
            storage_key: recording.to_string(),
            byte_offset: 10 * sequence,
            content_type: "video/iso.segment".into(),
            is_keyframe_aligned: true,
        }
    }

    async fn write(&self, camera: CameraId, recording: RecordingId, sequence: u64) {
        let segment = self.segment(camera, recording, sequence);
        self.segments.insert(&segment).await.unwrap();
    }

    async fn state(&self, id: RecordingId) -> (RecordingStatus, Option<Timestamp>) {
        let recording = self.server(None).get(id).await.unwrap().unwrap();
        (recording.status, recording.ended_at)
    }
}

const ACTIVE: (RecordingStatus, Option<Timestamp>) = (RecordingStatus::Active, None);

fn failed_at(end: Timestamp) -> (RecordingStatus, Option<Timestamp>) {
    (RecordingStatus::Failed, Some(end))
}

async fn only_what_no_running_server_writes_is_abandoned(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let (me, peer) = (rig.running().await, rig.running().await);
    let mine = rig.recording(camera, Some(me)).await;
    let theirs = rig.recording(camera, Some(peer)).await;
    let gone = rig.recording(camera, Some(ReplicaId::new())).await;
    let done = rig.recording(camera, Some(me)).await;
    let me = rig.server(Some(me));
    me.end(done, rig.start, RecordingStatus::Completed)
        .await
        .unwrap();

    let listed = async || {
        let mut listed = me.list_abandoned().await.unwrap();
        listed.sort();
        listed
    };
    let sorted = |mut ids: Vec<RecordingId>| {
        ids.sort();
        ids
    };
    assert_eq!(listed().await, sorted(vec![mine, gone]));
    // Whoever holds the camera's lease, the writer decides.
    rig.leases.claim(peer, TTL, camera).await.unwrap();
    assert_eq!(listed().await, sorted(vec![mine, gone]));
    rig.leases.leave(peer).await.unwrap();
    assert_eq!(listed().await, sorted(vec![mine, theirs, gone]));
}

async fn a_server_alone_owns_every_active_recording(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let old = rig.recording(camera, Some(ReplicaId::new())).await;
    let own = rig.recording(camera, None).await;
    let alone = rig.server(None);
    let listed = alone.list_abandoned().await.unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.contains(&old) && listed.contains(&own));
    assert!(alone.fail_abandoned(own).await.unwrap());
    assert_eq!(alone.list_abandoned().await.unwrap(), [old]);
}

/// During a rolling upgrade a server of the version before may be writing a
/// recording that names nobody: it then holds the camera.
async fn a_row_of_an_older_version_goes_by_the_cameras_lease(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let (me, old) = (rig.running().await, rig.running().await);
    let recording = rig.recording(camera, None).await;
    let new = rig.server(Some(me));

    rig.leases.claim(old, TTL, camera).await.unwrap();
    assert_eq!(new.list_abandoned().await.unwrap(), []);
    assert!(!new.fail_abandoned(recording).await.unwrap());
    assert_eq!(rig.state(recording).await, ACTIVE);

    // It gives the camera up, or its lease ends.
    rig.leases.release(old, camera).await.unwrap();
    assert_eq!(new.list_abandoned().await.unwrap(), [recording]);
    rig.leases.claim(me, TTL, camera).await.unwrap();
    assert_eq!(new.list_abandoned().await.unwrap(), [recording]);
    assert!(new.fail_abandoned(recording).await.unwrap());
}

async fn an_abandoned_recording_ends_with_its_last_segment(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let me = rig.server(Some(rig.running().await));
    let gone = Some(ReplicaId::new());
    let (empty, whole) = (
        rig.recording(camera, gone).await,
        rig.recording(camera, gone).await,
    );
    for sequence in 0..3 {
        rig.write(camera, whole, sequence).await;
    }
    for id in [empty, whole] {
        assert!(me.fail_abandoned(id).await.unwrap());
        assert!(!me.fail_abandoned(id).await.unwrap(), "it is ended once");
    }
    assert_eq!(rig.state(empty).await, failed_at(rig.start));
    assert_eq!(rig.state(whole).await, failed_at(rig.end_of(2)));
}

/// What was listed may have changed by the time it is ended.
async fn ending_judges_the_writer_again(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let me = rig.server(Some(rig.running().await));
    let writer = ReplicaId::new();
    let (back, done) = (
        rig.recording(camera, Some(writer)).await,
        rig.recording(camera, Some(writer)).await,
    );
    assert_eq!(me.list_abandoned().await.unwrap().len(), 2);
    rig.leases.heartbeat(writer, None, TTL).await.unwrap();
    rig.server(Some(writer))
        .end(done, rig.end_of(0), RecordingStatus::Completed)
        .await
        .unwrap();
    rig.leases.leave(writer).await.unwrap();
    assert!(!me.fail_abandoned(done).await.unwrap());
    rig.leases.heartbeat(writer, None, TTL).await.unwrap();
    assert!(!me.fail_abandoned(back).await.unwrap());

    assert_eq!(rig.state(back).await, ACTIVE);
    let completed = (RecordingStatus::Completed, Some(rig.end_of(0)));
    assert_eq!(rig.state(done).await, completed);
}

/// A server that lost its lease counts as gone and may still write.
async fn a_late_segment_moves_the_end_and_the_writers_word_stands(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let writer = Some(ReplicaId::new());
    let recording = rig.recording(camera, writer).await;
    rig.write(camera, recording, 0).await;
    let me = rig.server(Some(rig.running().await));
    assert!(me.fail_abandoned(recording).await.unwrap());

    rig.write(camera, recording, 2).await;
    assert_eq!(rig.state(recording).await, failed_at(rig.end_of(2)));
    rig.write(camera, recording, 1).await;
    assert_eq!(rig.state(recording).await, failed_at(rig.end_of(2)));

    let end = rig.end_of(3);
    rig.server(writer)
        .end(recording, end, RecordingStatus::Completed)
        .await
        .unwrap();
    let completed = (RecordingStatus::Completed, Some(end));
    assert_eq!(rig.state(recording).await, completed);
    assert!(!me.fail_abandoned(recording).await.unwrap());
    assert_eq!(rig.state(recording).await, completed);
}

/// What `SegmentRepo::insert` runs, without its commit.
macro_rules! insert_uncommitted {
    ($tx:expr, $segment:expr) => {
        let segment: &Segment = $segment;
        sqlx::query(INSERT)
            .bind(segment.id.to_string())
            .bind(segment.recording_id.to_string())
            .bind(segment.camera_id.to_string())
            .bind(segment.sequence as i64)
            .bind(SqlTimestamp(segment.started_at))
            .bind(segment.duration_seconds)
            .bind(segment.size_bytes as i64)
            .bind(&segment.storage_key)
            .bind(segment.byte_offset as i64)
            .bind(&segment.content_type)
            .bind(segment.is_keyframe_aligned)
            .execute(&mut *$tx)
            .await
            .unwrap();
        let ended_at = segment_end(segment.started_at, segment.duration_seconds);
        sqlx::query(EXTEND_FAILED)
            .bind(segment.recording_id.to_string())
            .bind(SqlTimestamp(ended_at))
            .execute(&mut *$tx)
            .await
            .unwrap();
    };
}

/// A segment whose transaction is open while another server ends its
/// recording is counted: the ending waits for it.
async fn a_segment_being_added_is_waited_for(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let recording = rig.recording(camera, Some(ReplicaId::new())).await;
    let me = rig.server(Some(rig.running().await));
    let segment = rig.segment(camera, recording, 0);

    on_pool!(rig.pool, |p| {
        let mut tx = p.begin().await.unwrap();
        insert_uncommitted!(tx, &segment);
        let mut ending = Box::pin(me.fail_abandoned(recording));
        let early = tokio::time::timeout(Duration::from_millis(300), &mut ending).await;
        assert!(early.is_err(), "it did not wait: {early:?}");
        tx.commit().await.unwrap();
        assert!(ending.await.unwrap());
    });
    assert_eq!(rig.state(recording).await, failed_at(rig.end_of(0)));
}

/// The other way round: a segment that arrives while the recording is being
/// ended waits for it, and moves the end.
async fn a_segment_added_during_the_ending_moves_the_end(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let recording = rig.recording(camera, Some(ReplicaId::new())).await;
    let segment = rig.segment(camera, recording, 0);

    on_clock!(rig.pool, |p| {
        let mut tx = p.begin().await.unwrap();
        // The first statement of `fail_abandoned`, held before its commit.
        sqlx::query(concat!(
            "WITH mine AS MATERIALIZED (SELECT id FROM recordings WHERE id = $2 AND ",
            abandoned!(now!()),
            for_update!(),
            ") UPDATE recordings SET status = 'failed', ended_at = started_at \
             WHERE id IN (SELECT id FROM mine) AND ",
            abandoned!(now!()),
        ))
        .bind(ReplicaId::new().to_string())
        .bind(recording.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
        let mut adding = Box::pin(rig.segments.insert(&segment));
        let early = tokio::time::timeout(Duration::from_millis(300), &mut adding).await;
        assert!(early.is_err(), "it did not wait: {early:?}");
        tx.commit().await.unwrap();
        adding.await.unwrap();
    });
    assert_eq!(rig.state(recording).await, failed_at(rig.end_of(0)));
}

/// The end is right the moment the lost segments are gone: nothing is left
/// to do that a crash or a database error could lose.
async fn dropping_lost_segments_moves_the_end_with_them(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let gone = Some(ReplicaId::new());
    let mut recordings = Vec::new();
    for _ in 0..4 {
        let id = rig.recording(camera, gone).await;
        for sequence in 0..3 {
            rig.write(camera, id, sequence).await;
        }
        recordings.push(id);
    }
    let me = rig.server(Some(rig.running().await));
    let (failed, active) = (recordings[0], recordings[1]);
    assert!(me.fail_abandoned(failed).await.unwrap());
    // Ended by their writer, some time after their last segment.
    let end = rig.end_of(9);
    let ended = [
        (recordings[2], RecordingStatus::Completed),
        (recordings[3], RecordingStatus::Failed),
    ];
    for (id, status) in ended {
        me.end(id, end, status).await.unwrap();
    }

    let drop_from = async |id: RecordingId, offset| {
        let key = id.to_string();
        let dropped = rig.segments.delete_for_chunk_from(&key, offset).await;
        dropped.unwrap()
    };
    assert_eq!(drop_from(failed, 30).await, 0);
    assert_eq!(rig.state(failed).await, failed_at(rig.end_of(2)));
    assert_eq!(drop_from(failed, 10).await, 2);
    assert_eq!(rig.state(failed).await, failed_at(rig.end_of(0)));
    // The rest is gone too, though it was recorded.
    assert_eq!(drop_from(failed, 0).await, 1);
    assert_eq!(rig.state(failed).await, failed_at(rig.end_of(0)));

    assert_eq!(drop_from(active, 10).await, 2);
    assert_eq!(rig.state(active).await, ACTIVE);
    assert!(me.fail_abandoned(active).await.unwrap());
    assert_eq!(rig.state(active).await, failed_at(rig.end_of(0)));

    for (id, status) in ended {
        assert_eq!(drop_from(id, 10).await, 2);
        assert_eq!(rig.state(id).await, (status, Some(end)));
    }
}

/// Retention may have deleted chunks around one whose segments turn out to
/// be lost. The end moves back no further than that chunk's own start, and
/// not at all when a later chunk was recorded.
async fn footage_deleted_since_was_still_recorded(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let gone = Some(ReplicaId::new());
    let me = rig.server(Some(rig.running().await));
    let chunks = SqlxChunkRepo::new(rig.pool.clone());

    // The first chunk was kept, and hours of others deleted, before the
    // last one is given up. Its first segment came a moment after it began.
    let long = rig.recording(camera, gone).await;
    rig.write(camera, long, 0).await;
    let began = rig.end_of(5_000) - SignedDuration::from_millis(1);
    rig.open("last", camera, long, gone, began).await;
    for (offset, sequence) in [(0, 5_001), (10, 5_002)] {
        let segment = Segment {
            storage_key: "last".into(),
            byte_offset: offset,
            ..rig.segment(camera, long, sequence)
        };
        rig.segments.insert(&segment).await.unwrap();
    }
    assert!(me.fail_abandoned(long).await.unwrap());
    assert_eq!(rig.state(long).await, failed_at(rig.end_of(5_002)));
    rig.segments.delete_for_chunk_from("last", 0).await.unwrap();
    assert_eq!(rig.state(long).await, failed_at(began));

    // The chunk after the one given up was sealed, and deleted since.
    let short = rig.recording(camera, gone).await;
    rig.write(camera, short, 0).await;
    rig.write(camera, short, 1).await;
    rig.open("later", camera, short, gone, rig.end_of(1)).await;
    let later = Segment {
        storage_key: "later".into(),
        ..rig.segment(camera, short, 2)
    };
    rig.segments.insert(&later).await.unwrap();
    assert!(me.fail_abandoned(short).await.unwrap());
    chunks.delete("later", None).await.unwrap();
    let key = short.to_string();
    rig.segments.delete_for_chunk_from(&key, 10).await.unwrap();
    assert_eq!(rig.state(short).await, failed_at(rig.end_of(2)));
}

/// An end that cannot be written keeps the segments indexed, so the chunk is
/// recovered again and the end with it.
async fn lost_segments_stay_until_the_end_can_follow(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let recording = rig.recording(camera, Some(ReplicaId::new())).await;
    for sequence in 0..3 {
        rig.write(camera, recording, sequence).await;
    }
    let me = rig.server(Some(rig.running().await));
    assert!(me.fail_abandoned(recording).await.unwrap());
    let (refuse, allow) = match rig.pool.inner() {
        crate::pool::Inner::Sqlite(_) => (
            "CREATE TRIGGER refuse BEFORE UPDATE ON recordings \
             WHEN NEW.ended_at < OLD.ended_at BEGIN SELECT RAISE(ABORT, 'refused'); END",
            "DROP TRIGGER refuse",
        ),
        crate::pool::Inner::Postgres(_) => (
            "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
             CREATE TRIGGER refuse BEFORE UPDATE ON recordings FOR EACH ROW \
             WHEN (NEW.ended_at < OLD.ended_at) EXECUTE FUNCTION refuse()",
            "DROP TRIGGER refuse ON recordings",
        ),
    };
    let run = async |sql: &'static str| {
        on_pool!(rig.pool, |p| {
            sqlx::raw_sql(sql).execute(p).await.unwrap();
        });
    };
    let key = recording.to_string();

    run(refuse).await;
    let refused = rig.segments.delete_for_chunk_from(&key, 10).await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(rig.segments.list_for_chunk(&key).await.unwrap().len(), 3);
    assert_eq!(rig.state(recording).await, failed_at(rig.end_of(2)));

    run(allow).await;
    let dropped = rig.segments.delete_for_chunk_from(&key, 10).await;
    assert_eq!(dropped.unwrap(), 2);
    assert_eq!(rig.state(recording).await, failed_at(rig.end_of(0)));
}

/// Segments dropped while another server ends their recording, which has
/// already read them: the drop waits, and moves the end.
async fn a_drop_during_the_ending_moves_the_end(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let recording = rig.recording(camera, Some(ReplicaId::new())).await;
    rig.write(camera, recording, 0).await;
    rig.write(camera, recording, 1).await;
    let key = recording.to_string();

    on_clock!(rig.pool, |p| {
        let mut tx = p.begin().await.unwrap();
        // What `fail_abandoned` comes to, held before its commit.
        sqlx::query(concat!(
            "WITH mine AS MATERIALIZED (SELECT id FROM recordings WHERE id = $1",
            for_update!(),
            ") UPDATE recordings SET status = 'failed', ended_at = $2 \
             WHERE id IN (SELECT id FROM mine)",
        ))
        .bind(&key)
        .bind(SqlTimestamp(rig.end_of(1)))
        .execute(&mut *tx)
        .await
        .unwrap();
        let mut dropping = Box::pin(rig.segments.delete_for_chunk_from(&key, 10));
        let early = tokio::time::timeout(Duration::from_millis(300), &mut dropping).await;
        assert!(early.is_err(), "it did not wait: {early:?}");
        tx.commit().await.unwrap();
        assert_eq!(dropping.await.unwrap(), 1);
    });
    assert_eq!(rig.state(recording).await, failed_at(rig.end_of(0)));
}

/// A writer that hung adds a segment while another drops the ones after it:
/// the end is that of the segment added.
async fn a_drop_waits_for_a_segment_being_added(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let recording = rig.recording(camera, Some(ReplicaId::new())).await;
    rig.write(camera, recording, 0).await;
    rig.write(camera, recording, 2).await;
    let me = rig.server(Some(rig.running().await));
    assert!(me.fail_abandoned(recording).await.unwrap());
    let segment = rig.segment(camera, recording, 1);
    let key = recording.to_string();

    on_pool!(rig.pool, |p| {
        let mut tx = p.begin().await.unwrap();
        insert_uncommitted!(tx, &segment);
        let mut dropping = Box::pin(rig.segments.delete_for_chunk_from(&key, 20));
        let early = tokio::time::timeout(Duration::from_millis(300), &mut dropping).await;
        assert!(early.is_err(), "it did not wait: {early:?}");
        tx.commit().await.unwrap();
        assert_eq!(dropping.await.unwrap(), 1);
    });
    assert_eq!(rig.state(recording).await, failed_at(rig.end_of(1)));
}

/// Frames that arrive faster than they play, or a clock set back, have a
/// writer end its recording before the end of what it recorded.
async fn a_writer_never_ends_its_recording_before_a_segment(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let writer = Some(rig.running().await);
    let me = rig.server(writer);
    for status in [RecordingStatus::Completed, RecordingStatus::Failed] {
        let id = rig.recording(camera, writer).await;
        rig.write(camera, id, 0).await;
        rig.write(camera, id, 1).await;
        me.end(id, rig.end_of(0), status).await.unwrap();
        assert_eq!(rig.state(id).await, (status, Some(rig.end_of(1))));
        // Once nothing is past it, the time the writer gives is the end.
        let after = rig.end_of(1) + SignedDuration::from_nanos(1);
        me.end(id, after, status).await.unwrap();
        assert_eq!(rig.state(id).await, (status, Some(after)));
    }

    // The end that followed a segment goes back with it.
    let id = rig.recording(camera, writer).await;
    rig.write(camera, id, 0).await;
    rig.write(camera, id, 1).await;
    let failed = RecordingStatus::Failed;
    me.end(id, rig.start, failed).await.unwrap();
    let key = id.to_string();
    let dropped = rig.segments.delete_for_chunk_from(&key, 10);
    assert_eq!(dropped.await.unwrap(), 1);
    assert_eq!(rig.state(id).await, failed_at(rig.end_of(0)));
}

/// The newest segment may end before an older one: it is the short tail of
/// a burst, or the clock was set back before it.
async fn an_end_is_past_every_segment_not_only_the_newest(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let me = rig.server(Some(rig.running().await));
    let tail = SignedDuration::from_millis(10);
    for newest_start in [rig.start + tail, rig.start - SignedDuration::from_hours(1)] {
        let mut ids = Vec::new();
        for _ in 0..3 {
            let id = rig.recording(camera, Some(ReplicaId::new())).await;
            rig.write(camera, id, 0).await;
            let newest = Segment {
                started_at: newest_start,
                duration_seconds: 0.5,
                ..rig.segment(camera, id, 1)
            };
            rig.segments.insert(&newest).await.unwrap();
            ids.push(id);
        }
        let expected = failed_at(rig.end_of(0));
        assert!(me.fail_abandoned(ids[0]).await.unwrap());
        assert_eq!(rig.state(ids[0]).await, expected);
        let failed = RecordingStatus::Failed;
        me.end(ids[1], rig.start, failed).await.unwrap();
        assert_eq!(rig.state(ids[1]).await, expected);

        // Nor does dropping a lost one move the end before another.
        rig.write(camera, ids[2], 2).await;
        assert!(me.fail_abandoned(ids[2]).await.unwrap());
        let key = ids[2].to_string();
        rig.segments.delete_for_chunk_from(&key, 20).await.unwrap();
        assert_eq!(rig.state(ids[2]).await, expected);
    }
}

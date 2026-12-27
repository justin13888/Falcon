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
    the_end_is_settled_by_what_recovery_kept,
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
        let chunk = Chunk {
            storage_key: id.to_string(),
            recording_id: id,
            camera_id: camera,
            started_at: self.start,
            ended_at: self.start,
            size_bytes: 0,
            state: ChunkState::Open,
            motion: false,
            tier: ChunkTier::Pending,
        };
        let chunks = SqlxChunkRepo::new(self.pool.clone()).with_writer(writer);
        chunks.open(&chunk).await.unwrap();
        id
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
        // What `SegmentRepo::insert` runs, held before its commit.
        sqlx::query(INSERT)
            .bind(segment.id.to_string())
            .bind(recording.to_string())
            .bind(camera.to_string())
            .bind(0_i64)
            .bind(SqlTimestamp(segment.started_at))
            .bind(segment.duration_seconds)
            .bind(10_i64)
            .bind(&segment.storage_key)
            .bind(0_i64)
            .bind(&segment.content_type)
            .bind(true)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(EXTEND_FAILED)
            .bind(recording.to_string())
            .bind(SqlTimestamp(rig.end_of(0)))
            .execute(&mut *tx)
            .await
            .unwrap();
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

async fn the_end_is_settled_by_what_recovery_kept(pool: Pool) {
    let rig = Rig::new(pool);
    let camera = rig.camera().await;
    let gone = Some(ReplicaId::new());
    let recording = rig.recording(camera, gone).await;
    let going = rig.recording(camera, gone).await;
    for sequence in 0..3 {
        rig.write(camera, recording, sequence).await;
        rig.write(camera, going, sequence).await;
    }
    let me = rig.server(Some(rig.running().await));
    assert!(me.fail_abandoned(recording).await.unwrap());
    let key = recording.to_string();

    rig.segments.delete_for_chunk_from(&key, 10).await.unwrap();
    me.settle_end(recording).await.unwrap();
    assert_eq!(rig.state(recording).await, failed_at(rig.end_of(0)));
    // The rest is gone too, though it was recorded.
    rig.segments.delete_for_chunk_from(&key, 0).await.unwrap();
    me.settle_end(recording).await.unwrap();
    assert_eq!(rig.state(recording).await, failed_at(rig.end_of(0)));

    // Neither an active recording nor one its writer ended is touched.
    me.settle_end(going).await.unwrap();
    assert_eq!(rig.state(going).await, ACTIVE);
    let end = rig.end_of(9);
    me.end(going, end, RecordingStatus::Completed)
        .await
        .unwrap();
    me.settle_end(going).await.unwrap();
    let completed = (RecordingStatus::Completed, Some(end));
    assert_eq!(rig.state(going).await, completed);
}

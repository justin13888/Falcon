//! Which init segment a recording ends up with, whatever its stores do
//! while its session waits for a keyframe (adr/0090).

use falcon_storage::{
    BackendError, ContentType, ObjectMetadata, RedundantStorage, ReplicaOutbox, StorageError,
};
use parking_lot::Mutex;

use super::*;

/// A store that refuses the init segments it is told to, counted from 1,
/// and answers everything else.
struct Refusing {
    inner: OpendalStorage,
    refuses: fn(usize) -> bool,
    inits: std::sync::atomic::AtomicUsize,
}

impl Refusing {
    fn new(refuses: fn(usize) -> bool) -> Arc<Self> {
        Arc::new(Self {
            inner: OpendalStorage::memory().unwrap(),
            refuses,
            inits: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn inits(&self) -> usize {
        self.inits.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn objects(&self) -> usize {
        self.list(String::new(), None, 100).await.unwrap().len()
    }
}

#[async_trait::async_trait]
impl Storage for Refusing {
    fn name(&self) -> &str {
        "refusing"
    }
    async fn put(
        &self,
        key: &StorageKey,
        body: Bytes,
        content_type: ContentType,
    ) -> Result<(), StorageError> {
        if key.as_str().ends_with("/init.m4s") {
            let nth = 1 + self.inits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if (self.refuses)(nth) {
                return Err(StorageError::Backend {
                    backend: "refusing".into(),
                    source: BackendError::Io(std::io::Error::other("refused")),
                });
            }
        }
        self.inner.put(key, body, content_type).await
    }
    async fn get(&self, key: &StorageKey) -> Result<Bytes, StorageError> {
        self.inner.get(key).await
    }
    async fn get_range(
        &self,
        key: &StorageKey,
        offset: u64,
        len: u64,
    ) -> Result<Bytes, StorageError> {
        self.inner.get_range(key, offset, len).await
    }
    async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.inner.delete(key).await
    }
    async fn head(&self, key: &StorageKey) -> Result<Option<ObjectMetadata>, StorageError> {
        self.inner.head(key).await
    }
    async fn list(
        &self,
        prefix: String,
        after: Option<String>,
        limit: usize,
    ) -> Result<Vec<ObjectMetadata>, StorageError> {
        self.inner.list(prefix, after, limit).await
    }
}

/// The keys replicas are owed a copy of, in the order they were owed.
#[derive(Default)]
struct Owed(Mutex<Vec<String>>);

#[async_trait::async_trait]
impl ReplicaOutbox for Owed {
    async fn copy(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.0.lock().push(key.as_str().to_string());
        Ok(())
    }
    async fn delete(&self, _key: &StorageKey) -> Result<(), StorageError> {
        Ok(())
    }
}

/// A primary with a fallback, as reads prefer it.
fn redundant(primary: Arc<Refusing>, owed: Arc<Owed>) -> Arc<dyn Storage> {
    let fallback: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
    let stores = RedundantStorage::new(primary, vec![fallback], Duration::from_mins(1));
    Arc::new(stores.with_outbox(owed))
}

/// A primary that misses one write of an init segment and answers again
/// later must not serve another one than the recording's: reads prefer it to
/// the fallback that took the write.
#[tokio::test]
async fn a_primary_that_misses_a_write_never_serves_other_parameter_sets() {
    let missed: [fn(usize) -> bool; 3] = [|_| false, |nth| nth == 1, |nth| nth == 2];
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        for refuses in missed {
            let primary = Refusing::new(refuses);
            let rig = Rig::with_stores(redundant(primary, Arc::default())).await;
            let stored = rig
                .record(params(codec, false), changed_session(codec, 25, 130))
                .await;
            assert_eq!(samples(&stored), 105);

            let init = rig.init(&rig.recordings().await[0]).await;
            assert!(!holds(&init, &params(codec, false)), "{codec:?}: old sets");
            assert!(holds(&init, &changed(codec)), "{codec:?}: new sets");
        }
    }
}

/// A recording's init segment is written once, so no store and no replica
/// can hold an older one: at the first keyframe, after the wait for one, and
/// when the session ends before either.
#[tokio::test]
async fn an_init_segment_is_written_and_owed_to_replicas_once() {
    let codec = VideoCodec::H264;
    for (first_keyframe, count) in [(0, 130), (25, 130), (u64::MAX, 130), (100, 40)] {
        let primary = Refusing::new(|_| false);
        let owed = Arc::new(Owed::default());
        let rig = Rig::with_stores(redundant(primary.clone(), owed.clone())).await;
        rig.run(
            params(codec, false),
            changed_session(codec, first_keyframe, count),
        )
        .await
        .unwrap();
        assert_eq!(primary.inits(), 1, "first keyframe {first_keyframe}");
        let key = rig.recordings().await.remove(0).init_storage_key.unwrap();
        assert_eq!(owed.0.lock().iter().filter(|k| **k == key).count(), 1);
    }
}

/// Without a store for its init segment a recording fails wherever it
/// starts, and holds no footage that nothing could play.
#[tokio::test]
async fn a_recording_whose_init_segment_is_refused_fails_without_footage() {
    let codec = VideoCodec::H264;
    for (first_keyframe, count) in [(0, 130), (25, 130), (u64::MAX, 130), (100, 40)] {
        let store = Refusing::new(|_| true);
        let rig = Rig::with_stores(store.clone()).await;
        rig.run(
            params(codec, false),
            session(codec, Timestamp::now(), first_keyframe, count),
        )
        .await
        .unwrap_err();
        let recordings = rig.recordings().await;
        assert_eq!(recordings.len(), 1);
        assert_eq!(recordings[0].status, RecordingStatus::Failed);
        assert_eq!(recordings[0].init_storage_key, None);
        assert!(rig.stored(recordings[0].id).await.is_empty());
        assert_eq!(store.objects().await, 0);
    }
}

/// A server that dies while the session waits for a keyframe leaves a
/// recording that says it is empty; one that dies after it, a recording
/// whose init segment is the one its footage needs.
#[tokio::test]
async fn a_crash_leaves_no_init_segment_or_the_right_one() {
    use futures::StreamExt as _;

    for codec in [VideoCodec::H264, VideoCodec::H265] {
        for (count, started) in [(25, false), (26, true), (60, true)] {
            let store = Refusing::new(|_| false);
            let rig = Rig::with_stores(store.clone()).await;
            // The recorder asks for the next frame once it is done with
            // these; it never comes.
            let taken = CancellationToken::new();
            let took = taken.clone();
            let frames = changed_session(codec, 25, count);
            let stream: FrameStream =
                Box::pin(futures::stream::iter(frames.into_iter().map(Ok)).chain(
                    futures::stream::once(async move {
                        took.cancel();
                        std::future::pending().await
                    }),
                ));
            let run = rig
                .recorder
                .run(params(codec, false), stream, CancellationToken::new());
            tokio::select! {
                _ = run => panic!("the session is still open"),
                () = taken.cancelled() => {}
            }

            let recording = rig.recordings().await.remove(0);
            assert_eq!(recording.init_storage_key.is_some(), started);
            assert_eq!(store.objects().await, usize::from(started));
            if started {
                let init = rig.init(&recording).await;
                assert!(holds(&init, &changed(codec)), "{codec:?}: new sets");
                assert!(!holds(&init, &params(codec, false)), "{codec:?}: old sets");
            }
        }
    }
}

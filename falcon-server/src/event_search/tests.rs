#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::HashSet;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{GracefulShutdown, ReplicaId, StillKind, StillRow};
use falcon_db::{MockEmbeddingRepo, ThumbnailCursor};
use falcon_storage::MemoryDekStore;
use falcon_vision::CvError;
use jiff::{SignedDuration, Timestamp};
use parking_lot::Mutex;
use testkit::{TestInfra, envelope_over};
use tokio::time::Instant;

use super::worker::{REST, Retries};
use super::*;
use crate::cluster::Cluster;
use crate::stills::MediaStills;

/// Places a picture or a text by its words: one axis for each it knows. A
/// picture's bytes are its words.
struct WordClip {
    model: &'static str,
    /// Pictures it was given, in order.
    seen: Mutex<Vec<String>>,
}

const AXES: [&str; 4] = ["person", "red", "dog", "car"];

fn place(words: &str) -> Vec<f32> {
    let hits = AXES.map(|axis| f32::from(u8::from(words.split(' ').any(|w| w == axis))));
    let length = hits.iter().sum::<f32>().sqrt().max(1.0);
    hits.iter().map(|v| v / length).collect()
}

impl WordClip {
    fn new(model: &'static str) -> Arc<Self> {
        Arc::new(Self {
            model,
            seen: Mutex::default(),
        })
    }
}

#[async_trait]
impl ClipEmbedder for WordClip {
    async fn embed_image(&self, file: Bytes) -> Result<Vec<f32>, CvError> {
        // As with a sealed picture, whose bytes are no picture's.
        let words = String::from_utf8(file.to_vec()).unwrap_or_else(|_| "damaged".into());
        self.seen.lock().push(words.clone());
        if words == "damaged" {
            let error = image::load_from_memory(b"damaged").unwrap_err();
            return Err(CvError::Image(error));
        }
        Ok(place(&words))
    }
    async fn embed_text(&self, text: &str) -> Result<Vec<f32>, CvError> {
        Ok(place(text))
    }
    fn model_id(&self) -> &str {
        self.model
    }
}

fn at(minutes: i64) -> Timestamp {
    Timestamp::from_second(1_800_000_000).unwrap() + SignedDuration::from_mins(minutes)
}

struct Rig {
    infra: TestInfra,
    stills: Arc<MediaStills>,
    envelope: Arc<Envelope>,
}

impl Rig {
    async fn new() -> Self {
        let infra = TestInfra::new().await.unwrap();
        Self {
            stills: Arc::new(MediaStills::new(
                infra.media.clone(),
                infra.repos.stills.clone(),
            )),
            envelope: envelope_over(Some([7; 32]), Arc::new(MemoryDekStore::default())),
            infra,
        }
    }

    fn search(&self, clip: Arc<WordClip>, seal: bool) -> Arc<EventSearch> {
        EventSearch::new(
            clip,
            &self.infra.repos,
            self.stills.clone(),
            self.envelope.clone(),
            seal,
        )
    }

    /// Store a thumbnail of `words`; without them, only its row.
    async fn thumbnail(&self, camera: CameraId, minutes: i64, words: Option<&str>) -> StillRow {
        let id = StillId::new();
        let still = StillRow {
            id,
            camera_id: camera,
            kind: StillKind::Thumbnail,
            review_item_id: None,
            label: Some("person".into()),
            started_at: at(minutes),
            ended_at: at(minutes),
            width: 4,
            height: 4,
            tiles: None,
            storage_key: StillRow::key(camera, id),
            size_bytes: 1,
        };
        match words {
            Some(words) => self
                .stills
                .put(&still, Bytes::from(words.to_owned()))
                .await
                .unwrap(),
            None => self.infra.repos.stills.insert(&still).await.unwrap(),
        }
        still
    }

    async fn stored(&self, model: &str) -> Vec<StillEmbedding> {
        let everything = EmbeddingFilter::default();
        self.infra
            .repos
            .embeddings
            .list(model, &everything, None, 100)
            .await
            .unwrap()
    }

    async fn missing(&self, model: &str) -> HashSet<StillId> {
        let after: Option<ThumbnailCursor> = None;
        let rows = self.infra.repos.embeddings.list_missing(model, after, 100);
        rows.await.unwrap().into_iter().map(|s| s.id).collect()
    }
}

fn query(text: &str) -> EventQuery {
    EventQuery {
        text: text.into(),
        cameras: None,
        since: None,
        until: None,
        limit: 10,
    }
}

async fn found(search: &EventSearch, query: &EventQuery) -> Vec<StillId> {
    let matches = search.search(query).await.unwrap();
    matches.into_iter().map(|m| m.still.id).collect()
}

/// Acceptance of #63: what a thumbnail shows is found by describing it,
/// nearest first, for the cameras and the time asked for.
#[tokio::test]
async fn events_are_found_by_what_their_thumbnails_show() {
    let rig = Rig::new().await;
    let search = rig.search(WordClip::new("a"), false);
    let (porch, yard) = (CameraId::new(), CameraId::new());
    let red = rig.thumbnail(porch, 0, Some("person red")).await.id;
    let plain = rig.thumbnail(yard, 1, Some("person")).await.id;
    let newer = rig.thumbnail(yard, 2, Some("person")).await.id;
    let dog = rig.thumbnail(porch, 3, Some("dog")).await.id;
    let tried = search.embed_page(&mut Retries::default()).await.unwrap();
    assert_eq!(tried, 4);

    let matches = search.search(&query("a person in red")).await.unwrap();
    let order: Vec<StillId> = matches.iter().map(|m| m.still.id).collect();
    assert_eq!(order, [red, newer, plain, dog], "nearest, then newest");
    assert!((matches[0].score - 1.0).abs() < 1e-6);
    assert!(matches[0].score > matches[1].score && matches[2].score > matches[3].score);

    let two = EventQuery {
        limit: 2,
        ..query("person red")
    };
    assert_eq!(found(&search, &two).await, [red, newer]);
    let in_yard = EventQuery {
        cameras: Some(vec![yard]),
        until: Some(at(2)),
        ..query("person red")
    };
    assert_eq!(found(&search, &in_yard).await, [plain]);
    let nowhere = EventQuery {
        cameras: Some(vec![]),
        ..query("person red")
    };
    assert!(found(&search, &nowhere).await.is_empty());
}

/// More embeddings than one page are all ranked: the best is the oldest.
#[tokio::test]
async fn a_search_reads_every_page() {
    let rig = Rig::new().await;
    let search = rig.search(WordClip::new("a"), false);
    let camera = CameraId::new();
    let best = rig.thumbnail(camera, 0, None).await;
    let mut all = vec![(best.id, "dog")];
    for minutes in 1..=i64::from(PAGE) {
        all.push((rig.thumbnail(camera, minutes, None).await.id, "person dog"));
    }
    for (id, words) in all {
        let bytes = encode_embedding(&place(words));
        let put = rig.infra.repos.embeddings.put(id, "a", Some(bytes));
        assert!(put.await.unwrap());
    }
    let first = EventQuery {
        limit: 1,
        ..query("dog")
    };
    assert_eq!(found(&search, &first).await, [best.id]);
}

/// An embedding says what a picture shows, so it is sealed when pictures
/// are, and one stored before encryption was turned on or off is still read.
#[tokio::test]
async fn embeddings_are_sealed_when_pictures_are() {
    let rig = Rig::new().await;
    let camera = CameraId::new();
    let open = rig.thumbnail(camera, 0, Some("person")).await;
    let plainly = rig.search(WordClip::new("a"), false);
    plainly.embed_page(&mut Retries::default()).await.unwrap();
    let sealed = rig.thumbnail(camera, 1, Some("person")).await;
    let sealing = rig.search(WordClip::new("a"), true);
    sealing.embed_page(&mut Retries::default()).await.unwrap();

    let plaintext = encode_embedding(&place("person"));
    let stored = rig.stored("a").await;
    assert_eq!(stored[1].embedding, plaintext);
    let hidden = &stored[0].embedding;
    assert!(
        !hidden
            .windows(plaintext.len())
            .any(|window| window == plaintext),
        "the embedding is readable at rest"
    );
    for search in [&plainly, &sealing] {
        assert_eq!(found(search, &query("person")).await, [sealed.id, open.id]);
    }

    // Passed off as another thumbnail's, it does not open, and the rest of
    // the search stands.
    let moved = rig
        .infra
        .repos
        .embeddings
        .put(open.id, "a", Some(hidden.clone()));
    assert!(moved.await.unwrap());
    assert_eq!(found(&sealing, &query("person")).await, [sealed.id]);
}

/// Embeddings of different models are never compared: another model embeds
/// every thumbnail anew.
#[tokio::test]
async fn another_model_starts_over() {
    let rig = Rig::new().await;
    let still = rig.thumbnail(CameraId::new(), 0, Some("dog")).await;
    let (old, new) = (WordClip::new("a"), WordClip::new("b"));
    let search = rig.search(old, false);
    search.embed_page(&mut Retries::default()).await.unwrap();
    let search = rig.search(new, false);
    assert!(found(&search, &query("dog")).await.is_empty());
    assert_eq!(search.embed_page(&mut Retries::default()).await.unwrap(), 1);
    assert_eq!(found(&search, &query("dog")).await, [still.id]);
    assert!(rig.stored("a").await.is_empty());
}

/// A thumbnail that fails waits its turn while older ones are embedded, and
/// one that does not decode is not tried twice.
#[tokio::test]
async fn a_failure_holds_nothing_up() {
    let rig = Rig::new().await;
    let camera = CameraId::new();
    let clip = WordClip::new("a");
    let search = rig.search(clip.clone(), false);
    let old = rig.thumbnail(camera, 0, Some("dog")).await;
    let damaged = rig.thumbnail(camera, 1, Some("damaged")).await;
    let absent = rig.thumbnail(camera, 2, None).await;

    let mut retries = Retries::default();
    assert_eq!(search.embed_page(&mut retries).await.unwrap(), 3);
    assert_eq!(*clip.seen.lock(), ["damaged", "dog"], "newest first");
    assert_eq!(rig.missing("a").await, HashSet::from([absent.id]));
    assert_eq!(found(&search, &query("dog")).await, [old.id]);
    assert!(!rig.missing("a").await.contains(&damaged.id));

    // Nothing is due: the one that failed waits.
    assert_eq!(search.embed_page(&mut retries).await.unwrap(), 0);
    let new = rig.thumbnail(camera, 3, Some("car")).await;
    assert_eq!(search.embed_page(&mut retries).await.unwrap(), 1);
    assert_eq!(found(&search, &query("car")).await.first(), Some(&new.id));
}

/// A thumbnail stored sealed cannot be read while encryption is off. It
/// waits like any other failure, and is found once encryption is back on.
#[tokio::test]
async fn a_sealed_thumbnail_waits_for_encryption_to_return() {
    let mut rig = Rig::new().await;
    let media = (*rig.infra.media).clone();
    let sealing = Arc::new(MediaStills::new(
        Arc::new(media.with_encryption(rig.envelope.clone())),
        rig.infra.repos.stills.clone(),
    ));
    let plainly = std::mem::replace(&mut rig.stills, sealing.clone());
    let still = rig.thumbnail(CameraId::new(), 0, Some("dog")).await;

    rig.stills = plainly;
    let search = rig.search(WordClip::new("a"), false);
    let mut retries = Retries::default();
    assert_eq!(search.embed_page(&mut retries).await.unwrap(), 1);
    assert_eq!(rig.missing("a").await, HashSet::from([still.id]));
    assert_eq!(
        search.embed_page(&mut retries).await.unwrap(),
        0,
        "it waits"
    );

    rig.stills = sealing;
    let search = rig.search(WordClip::new("a"), true);
    search.embed_page(&mut Retries::default()).await.unwrap();
    assert_eq!(found(&search, &query("dog")).await, [still.id]);
}

/// A picture deleted while it was embedded leaves nothing behind.
#[tokio::test]
async fn a_thumbnail_deleted_meanwhile_is_forgotten() {
    let rig = Rig::new().await;
    let search = rig.search(WordClip::new("a"), false);
    let still = rig.thumbnail(CameraId::new(), 0, Some("dog")).await;
    rig.infra.repos.stills.delete(still.id).await.unwrap();
    let outcome = search.embed(&still).await.unwrap();
    assert_eq!(outcome, super::worker::Outcome::Gone);
    assert!(rig.stored("a").await.is_empty());
}

/// Of two servers on one database only the one that leads embeds, and
/// starting search is all it takes.
#[tokio::test]
async fn only_the_leading_server_embeds() {
    let rig = Rig::new().await;
    let still = rig.thumbnail(CameraId::new(), 0, Some("person")).await.id;
    let member = || {
        let leases = rig.infra.repos.camera_leases.clone();
        Cluster::shared(leases, ReplicaId::new(), None, Duration::from_secs(60))
    };
    let (a, b) = (member(), member());
    a.beat_now().await;
    b.beat_now().await;
    a.beat_now().await;
    let (leading, other) = if a.share().leads { (a, b) } else { (b, a) };
    assert!(leading.share().leads && !other.share().leads);

    let shutdown = GracefulShutdown::new();
    let start = |clip: &Arc<WordClip>, cluster| {
        EventSearch::start(
            clip.clone(),
            &rig.infra.repos,
            rig.stills.clone(),
            rig.envelope.clone(),
            false,
            cluster,
            &shutdown,
        )
    };
    let (idle, busy) = (WordClip::new("a"), WordClip::new("a"));
    let (_, resting) = start(&idle, &other);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(idle.seen.lock().is_empty(), "it does not lead");

    let (search, working) = start(&busy, &leading);
    while rig.stored("a").await.is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(found(&search, &query("person")).await, [still]);
    assert_eq!(*busy.seen.lock(), ["person"]);
    shutdown.trigger();
    resting.await.unwrap();
    working.await.unwrap();
    assert!(idle.seen.lock().is_empty(), "it never led");
}

/// Every picture is one byte: the size its row states.
struct SizeStills;

#[async_trait]
impl StillStore for SizeStills {
    async fn put(&self, _: &StillRow, _: Bytes) -> Result<(), PortError> {
        Ok(())
    }
    async fn open(&self, still: &StillRow) -> Result<Option<Bytes>, PortError> {
        let size = u8::try_from(still.size_bytes).unwrap();
        Ok(Some(Bytes::from(vec![size])))
    }
}

/// Takes as many seconds over a picture as its one byte says, and notes
/// when it began.
#[derive(Default)]
struct SlowClip {
    began: Mutex<Vec<Instant>>,
}

#[async_trait]
impl ClipEmbedder for SlowClip {
    async fn embed_image(&self, file: Bytes) -> Result<Vec<f32>, CvError> {
        self.began.lock().push(Instant::now());
        tokio::time::sleep(Duration::from_secs(file[0].into())).await;
        Ok(place("person"))
    }
    async fn embed_text(&self, text: &str) -> Result<Vec<f32>, CvError> {
        Ok(place(text))
    }
    fn model_id(&self) -> &str {
        "slow"
    }
}

/// adr/0081's quarter of a core: after each thumbnail the worker rests
/// three times as long as that one took.
#[tokio::test]
async fn each_thumbnail_is_followed_by_a_rest() {
    assert_eq!(REST, 3);
    let rig = Rig::new().await;
    let camera = CameraId::new();
    let mut due = Vec::new();
    for (minutes, seconds) in [(0, 2), (1, 5), (2, 1)] {
        let still = rig.thumbnail(camera, minutes, None).await;
        due.push(StillRow {
            size_bytes: seconds,
            ..still
        });
    }
    // Nothing real is waited for, so paused time passes only in sleeps.
    let mut embeddings = MockEmbeddingRepo::new();
    embeddings
        .expect_list_missing()
        .returning(move |_, _, _| Ok(due.clone()));
    embeddings.expect_put().returning(|_, _, _| Ok(true));
    let clip = Arc::new(SlowClip::default());
    let search = EventSearch {
        clip: clip.clone(),
        embeddings: Arc::new(embeddings),
        rows: rig.infra.repos.stills.clone(),
        stills: Arc::new(SizeStills),
        envelope: rig.envelope.clone(),
        seal: false,
        turn: Semaphore::new(1),
    };

    tokio::time::pause();
    let started = Instant::now();
    let tried = search.embed_page(&mut Retries::default()).await.unwrap();
    assert_eq!(tried, 3);
    let began: Vec<u64> = clip
        .began
        .lock()
        .iter()
        .map(|at| at.duration_since(started).as_secs())
        .collect();
    assert_eq!(began, [0, 8, 28]);
    assert_eq!(started.elapsed().as_secs(), 32);
}

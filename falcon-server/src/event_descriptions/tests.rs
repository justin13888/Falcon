#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use falcon_core::StillKind;
use falcon_storage::MemoryDekStore;
use jiff::{SignedDuration, Timestamp};
use parking_lot::Mutex;
use testkit::{TestInfra, envelope_over};

use super::*;
use crate::stills::MediaStills;
use crate::thumbnail_worker::Retries;

/// Says of a picture what its bytes spell.
#[derive(Default)]
struct Spelled {
    /// Pictures it was given, in order.
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl Describer for Spelled {
    async fn describe(&self, file: Bytes) -> Result<Option<String>, CvError> {
        let words = String::from_utf8(file.to_vec()).unwrap();
        self.seen.lock().push(words.clone());
        match words.as_str() {
            "damaged" => Err(CvError::Image(
                image::load_from_memory(b"damaged").unwrap_err(),
            )),
            "failing" => Err(CvError::Scheduler("out of memory".into())),
            "empty" => Ok(None),
            _ => Ok(Some(words)),
        }
    }
}

struct Rig {
    infra: TestInfra,
    stills: Arc<MediaStills>,
    envelope: Arc<Envelope>,
    model: Arc<Spelled>,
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
            model: Arc::default(),
            infra,
        }
    }

    fn describer(&self, seal: bool) -> EventDescriber {
        let rows = self.infra.repos.descriptions.clone();
        EventDescriber {
            model: self.model.clone(),
            descriptions: SealedDescriptions::new(rows, self.envelope.clone(), seal),
            stills: self.stills.clone(),
        }
    }

    /// Store the thumbnail of a new review item, whose picture is `words`.
    async fn event(&self, minutes: i64, words: &'static str) -> StillRow {
        let (id, camera_id) = (StillId::new(), CameraId::new());
        let at =
            Timestamp::from_second(1_800_000_000).unwrap() + SignedDuration::from_mins(minutes);
        let still = StillRow {
            id,
            camera_id,
            kind: StillKind::Thumbnail,
            review_item_id: Some(ReviewItemId::new()),
            label: Some("person".into()),
            started_at: at,
            ended_at: at,
            width: 4,
            height: 4,
            tiles: None,
            storage_key: StillRow::key(camera_id, id),
            size_bytes: 1,
        };
        let jpeg = Bytes::from_static(words.as_bytes());
        self.stills.put(&still, jpeg).await.unwrap();
        still
    }

    async fn stored(&self, still: &StillRow) -> Vec<u8> {
        let item = still.review_item_id.unwrap();
        let rows = self.infra.repos.descriptions.for_items(&[item]).await;
        rows.unwrap().remove(0).description
    }
}

async fn text(describer: &EventDescriber, still: &StillRow) -> Option<String> {
    let item = still.review_item_id.unwrap();
    let mut texts = describer.descriptions.of(&[item]).await.unwrap();
    texts.remove(&item)
}

/// Acceptance of #66: each event gets one description, newest first, and one
/// that cannot be described neither holds others up nor is tried for ever.
#[tokio::test]
async fn every_event_is_described_once() {
    let rig = Rig::new().await;
    let describer = rig.describer(false);
    let old = rig.event(0, "A dog.").await;
    let damaged = rig.event(1, "damaged").await;
    let failing = rig.event(2, "failing").await;
    let empty = rig.event(3, "empty").await;
    let new = rig.event(4, "A person.").await;

    let mut retries = Retries::default();
    assert_eq!(describer.work_page(&mut retries).await.unwrap(), 5);
    let seen = ["A person.", "empty", "failing", "damaged", "A dog."];
    assert_eq!(*rig.model.seen.lock(), seen);
    assert_eq!(text(&describer, &old).await.unwrap(), "A dog.");
    assert_eq!(text(&describer, &new).await.unwrap(), "A person.");
    for none in [&damaged, &failing, &empty] {
        assert_eq!(text(&describer, none).await, None);
    }
    // Only the one that failed is still to do, and it waits.
    let missing = describer.list_missing(None, 10).await.unwrap();
    assert_eq!(missing, [failing]);
    assert_eq!(describer.work_page(&mut retries).await.unwrap(), 0);
}

/// A description says what a picture shows, so it is sealed when pictures
/// are, and one stored before encryption was turned on or off is still read.
#[tokio::test]
async fn descriptions_are_sealed_when_pictures_are() {
    let rig = Rig::new().await;
    let (plainly, sealing) = (rig.describer(false), rig.describer(true));
    let open = rig.event(0, "A dog.").await;
    plainly.work_page(&mut Retries::default()).await.unwrap();
    let sealed = rig.event(1, "A person.").await;
    sealing.work_page(&mut Retries::default()).await.unwrap();

    assert_eq!(rig.stored(&open).await, b"A dog.");
    let hidden = rig.stored(&sealed).await;
    assert!(Envelope::is_sealed(&hidden));
    assert!(!hidden.windows(6).any(|w| w == b"person"));
    for describer in [&plainly, &sealing] {
        assert_eq!(text(describer, &open).await.unwrap(), "A dog.");
        assert_eq!(text(describer, &sealed).await.unwrap(), "A person.");
    }

    // Passed off as another event's, it does not open, and the rest stand.
    let descriptions = &rig.infra.repos.descriptions;
    assert!(descriptions.put(open.id, Some(hidden)).await.unwrap());
    let both = [open, sealed].map(|s| s.review_item_id.unwrap());
    let texts = sealing.descriptions.of(&both).await.unwrap();
    assert_eq!(texts, HashMap::from([(both[1], "A person.".to_owned())]));
}

/// A picture deleted while it was described leaves nothing behind.
#[tokio::test]
async fn a_thumbnail_deleted_meanwhile_is_forgotten() {
    let rig = Rig::new().await;
    let describer = rig.describer(false);
    let still = rig.event(0, "A dog.").await;
    rig.infra.repos.stills.delete(still.id).await.unwrap();
    assert_eq!(describer.work(&still).await.unwrap(), Outcome::Gone);
    assert_eq!(text(&describer, &still).await, None);
}

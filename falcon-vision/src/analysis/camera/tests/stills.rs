//! Still frames of a real stream, through the whole analyzer (adr/0064).

use falcon_core::{StillKind, StillRow};

use super::*;

/// Keeps every still it is given.
#[derive(Default)]
struct MemoryStills(Mutex<Vec<(StillRow, RgbImage)>>);

impl MemoryStills {
    /// The one still of `kind`.
    fn one(&self, kind: StillKind) -> (StillRow, RgbImage) {
        let mut of_kind: Vec<_> = self
            .0
            .lock()
            .iter()
            .filter(|(row, _)| row.kind == kind)
            .cloned()
            .collect();
        assert_eq!(of_kind.len(), 1, "one {}", kind.as_str());
        of_kind.remove(0)
    }
}

#[async_trait]
impl StillStore for MemoryStills {
    async fn put(&self, still: &StillRow, jpeg: Bytes) -> Result<(), PortError> {
        assert_eq!(still.size_bytes, jpeg.len() as u64);
        let image = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        assert_eq!((still.width, still.height), image.dimensions());
        self.0.lock().push((still.clone(), image));
        Ok(())
    }
    async fn open(&self, _still: &StillRow) -> Result<Option<Bytes>, PortError> {
        Ok(None)
    }
}

/// Never finishes storing.
struct StuckStills;

#[async_trait]
impl StillStore for StuckStills {
    async fn put(&self, _still: &StillRow, _jpeg: Bytes) -> Result<(), PortError> {
        std::future::pending().await
    }
    async fn open(&self, _still: &StillRow) -> Result<Option<Bytes>, PortError> {
        Ok(None)
    }
}

fn has_white(image: &RgbImage) -> bool {
    image.pixels().any(|p| p.0.iter().all(|c| *c > 200))
}

fn walking() -> Vec<AnalysisAccessUnit> {
    units(moving_square_stream(320, 192, 12, 24, |i| {
        (i > 0).then(|| (150 + i * 3, 80))
    }))
}

/// One person walking through gives a snapshot of the frame the item opened
/// on, a thumbnail cropped to the person, and a preview, all from the
/// analysis's own frames and naming the item they belong to.
#[tokio::test]
async fn one_visit_leaves_a_snapshot_a_thumbnail_and_a_preview() {
    let stills = Arc::new(MemoryStills::default());
    let camera = CameraId::new();
    let rig = analyse_full(
        walking(),
        Setup {
            camera,
            stills: Some(stills.clone()),
            ..Setup::default()
        },
    )
    .await;
    let item = rig.sink.reviews.lock()[0].id;

    let (row, image) = stills.one(StillKind::Snapshot);
    assert_eq!((row.camera_id, row.review_item_id), (camera, Some(item)));
    assert_eq!(
        image.dimensions(),
        (320, 192),
        "small frames keep their size"
    );
    assert!(has_white(&image));

    let (row, image) = stills.one(StillKind::Thumbnail);
    assert_eq!(row.review_item_id, Some(item));
    assert_eq!(row.label.as_deref(), Some("person"));
    assert!(image.width() < 160 && image.height() < 120, "{row:?}");
    assert!(has_white(&image));

    let (row, _) = stills.one(StillKind::Preview);
    assert_eq!(row.review_item_id, None);
    let tiles = row.tiles.unwrap();
    assert_eq!((tiles.columns, tiles.width, tiles.height), (1, 160, 96));
    assert_eq!(tiles.offsets_ms, [0]);
}

/// Masked pixels are in no still (adr/0047).
#[tokio::test]
async fn masked_pixels_reach_no_still() {
    let stills = Arc::new(MemoryStills::default());
    // The person walks on the right; the left half is masked.
    analyse_full(
        walking(),
        Setup {
            stills: Some(stills.clone()),
            masks: vec![MaskConfig {
                name: "left".into(),
                polygon: vec![[0.0, 0.0], [0.45, 0.0], [0.45, 1.0], [0.0, 1.0]],
            }],
            ..Setup::default()
        },
    )
    .await;
    for kind in [StillKind::Snapshot, StillKind::Preview] {
        let (_, image) = stills.one(kind);
        let visible = image.width() * 2 / 5;
        assert!(
            image
                .enumerate_pixels()
                .filter(|(x, ..)| *x < visible)
                .all(|(.., p)| p.0.iter().all(|c| *c < 30)),
            "{} shows masked pixels",
            kind.as_str()
        );
    }
}

/// A store that hangs costs the stills, not a frame of analysis, and holds
/// up a stopping analyzer only for its grace.
#[tokio::test]
async fn a_stuck_store_never_holds_up_analysis() {
    let started = std::time::Instant::now();
    let rig = analyse_full(
        walking(),
        Setup {
            stills: Some(Arc::new(StuckStills)),
            ..Setup::default()
        },
    )
    .await;
    assert_eq!(rig.sink.detections.lock().len(), 1);
    assert!(rig.sink.reviews.lock()[0].ended_at.is_some());
    assert!(started.elapsed() < Duration::from_secs(20));
}

//! The task that turns picked frames into stored JPEGs, and the preview
//! sheet it fills meanwhile.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use falcon_core::{CameraId, PreviewTiles, ReviewItemId, StillId, StillKind, StillRow, StillStore};
use image::{RgbImage, imageops};
use jiff::Timestamp;
use metrics::counter;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::jpeg::{encode, framed, scaled, shrink};
use super::{Job, What, dropped};
use crate::error::CvError;

/// The longest side of a snapshot.
const SNAPSHOT_SIDE: u32 = 1280;
/// The longest side of a thumbnail.
const THUMBNAIL_SIDE: u32 = 320;
/// The width of a preview's tiles; their height follows the frame's shape.
const TILE_WIDTH: u32 = 160;
/// Tiles across a preview sheet.
const COLUMNS: usize = 6;
/// Tiles on a full sheet.
const TILES: usize = 30;
/// The longest time one sheet covers, however few tiles it has.
const SHEET_SPAN: Duration = Duration::from_secs(300);
const QUALITY: u8 = 80;

/// The preview being filled.
struct Sheet {
    started_at: Timestamp,
    ended_at: Timestamp,
    /// When it is stored even if no further tile comes: a camera whose
    /// analysis is gated on motion may stay quiet for hours.
    due: Instant,
    /// Of one size.
    tiles: Vec<RgbImage>,
    offsets_ms: Vec<u32>,
}

impl Sheet {
    fn new(at: Timestamp, tile: RgbImage) -> Self {
        Self {
            started_at: at,
            ended_at: at,
            due: Instant::now() + SHEET_SPAN,
            tiles: vec![tile],
            offsets_ms: vec![0],
        }
    }

    /// Add `tile`, or hand it back when it does not belong here: it is of
    /// another size, past the sheet's span, or the clock was set back.
    fn push(&mut self, at: Timestamp, tile: RgbImage) -> Result<(), RgbImage> {
        let offset = Duration::try_from(at.duration_since(self.started_at)).ok();
        let same_size = self
            .tiles
            .first()
            .is_some_and(|t| t.dimensions() == tile.dimensions());
        match offset {
            Some(offset) if offset < SHEET_SPAN && at >= self.ended_at && same_size => {
                self.offsets_ms
                    .push(u32::try_from(offset.as_millis()).unwrap_or(u32::MAX));
                self.tiles.push(tile);
                self.ended_at = at;
                Ok(())
            }
            _ => Err(tile),
        }
    }

    fn is_full(&self) -> bool {
        self.tiles.len() >= TILES
    }

    /// The tiles laid out row by row, and how.
    fn compose(self) -> (RgbImage, PreviewTiles) {
        let (width, height) = self.tiles.first().map_or((1, 1), RgbImage::dimensions);
        let columns = self.tiles.len().clamp(1, COLUMNS);
        let rows = self.tiles.len().div_ceil(columns).max(1);
        let mut image = RgbImage::new(width * columns as u32, height * rows as u32);
        for (i, tile) in self.tiles.iter().enumerate() {
            let (x, y) = (
                (i % columns) as i64 * i64::from(width),
                (i / columns) as i64 * i64::from(height),
            );
            imageops::replace(&mut image, tile, x, y);
        }
        let tiles = PreviewTiles {
            columns: columns as u32,
            width,
            height,
            offsets_ms: self.offsets_ms,
        };
        (image, tiles)
    }
}

/// An encoded still and what its row says of it.
struct Encoded {
    kind: StillKind,
    item: Option<ReviewItemId>,
    label: Option<String>,
    covers: (Timestamp, Timestamp),
    size: (u32, u32),
    tiles: Option<PreviewTiles>,
    jpeg: Vec<u8>,
}

/// What encoding one job led to.
enum Made {
    Still(Encoded),
    Tile(Timestamp, RgbImage),
}

/// Convert, scale and encode one job. Blocking.
fn make(job: Job) -> Result<Made, CvError> {
    let Job { frame, at, what } = job;
    let kind = what.kind();
    let (item, label, image) = match what {
        What::Tile => {
            let height = scaled(frame.height(), TILE_WIDTH, frame.width());
            let tile = imageops::thumbnail(&frame.to_rgb(), TILE_WIDTH, height);
            return Ok(Made::Tile(at, tile));
        }
        What::Snapshot(item) => (
            item,
            None,
            shrink(&frame.to_rgb(), SNAPSHOT_SIDE).into_owned(),
        ),
        What::Thumbnail {
            item,
            label,
            object,
        } => {
            let crop = frame.crop_rgb(framed(object, frame.width(), frame.height()));
            let small = shrink(&crop, THUMBNAIL_SIDE).into_owned();
            (item, Some(label), small)
        }
    };
    Ok(Made::Still(Encoded {
        kind,
        item: Some(item),
        label,
        covers: (at, at),
        size: image.dimensions(),
        tiles: None,
        jpeg: encode(&image, QUALITY)?,
    }))
}

fn make_preview(sheet: Sheet) -> Result<Encoded, CvError> {
    let covers = (sheet.started_at, sheet.ended_at);
    let (image, tiles) = sheet.compose();
    Ok(Encoded {
        kind: StillKind::Preview,
        item: None,
        label: None,
        covers,
        size: image.dimensions(),
        tiles: Some(tiles),
        jpeg: encode(&image, QUALITY)?,
    })
}

/// Run `work` on a blocking thread.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, CvError> + Send + 'static,
) -> Result<T, CvError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| CvError::Scheduler(format!("still frame task failed: {e}")))?
}

pub(super) struct Writer {
    camera_id: CameraId,
    store: Arc<dyn StillStore>,
    sheet: Option<Sheet>,
}

impl Writer {
    pub(super) fn new(camera_id: CameraId, store: Arc<dyn StillStore>) -> Self {
        Self {
            camera_id,
            store,
            sheet: None,
        }
    }

    /// Store every job until the queue closes, then the open sheet.
    pub(super) async fn run(mut self, mut jobs: mpsc::Receiver<Job>) {
        loop {
            let due = self.sheet.as_ref().map(|s| s.due);
            let job = tokio::select! {
                biased;
                job = jobs.recv() => job,
                () = async {
                    match due {
                        Some(due) => tokio::time::sleep_until(due).await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.store_sheet().await;
                    continue;
                }
            };
            let Some(job) = job else { break };
            let kind = job.what.kind();
            match blocking(move || make(job)).await {
                Ok(Made::Still(still)) => self.store(still).await,
                Ok(Made::Tile(at, tile)) => self.add_tile(at, tile).await,
                Err(e) => dropped(self.camera_id, kind, &e),
            }
        }
        self.store_sheet().await;
    }

    async fn add_tile(&mut self, at: Timestamp, tile: RgbImage) {
        let refused = match &mut self.sheet {
            Some(sheet) => sheet.push(at, tile).err(),
            None => Some(tile),
        };
        if let Some(tile) = refused {
            self.store_sheet().await;
            self.sheet = Some(Sheet::new(at, tile));
        }
        if self.sheet.as_ref().is_some_and(Sheet::is_full) {
            self.store_sheet().await;
        }
    }

    async fn store_sheet(&mut self) {
        let Some(sheet) = self.sheet.take() else {
            return;
        };
        match blocking(move || make_preview(sheet)).await {
            Ok(preview) => self.store(preview).await,
            Err(e) => dropped(self.camera_id, StillKind::Preview, &e),
        }
    }

    async fn store(&self, still: Encoded) {
        let id = StillId::new();
        let row = StillRow {
            id,
            camera_id: self.camera_id,
            kind: still.kind,
            review_item_id: still.item,
            label: still.label,
            started_at: still.covers.0,
            ended_at: still.covers.1,
            width: still.size.0,
            height: still.size.1,
            tiles: still.tiles,
            storage_key: StillRow::key(self.camera_id, id),
            size_bytes: still.jpeg.len() as u64,
        };
        match self.store.put(&row, Bytes::from(still.jpeg)).await {
            Ok(()) => {
                counter!("falcon_vision_stills_total", "kind" => row.kind.as_str()).increment(1);
            }
            Err(e) => dropped(self.camera_id, row.kind, &e),
        }
    }
}

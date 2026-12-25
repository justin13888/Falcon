//! Review items (adr/0038): one camera's tracked objects grouped into one
//! event, and a reviewer's acknowledge, bookmark and false-positive marks.

mod filter;
mod rows;
mod store;

use async_trait::async_trait;
use falcon_core::{CameraId, ReviewItemId, ReviewItemRow, UserId};
use jiff::Timestamp;
use jiff::civil::Date;

pub use self::filter::ReviewFilter;
pub(super) use self::filter::push_any_of;
use crate::error::DbError;

pub use store::SqlxReviewRepo;

/// Where a page of [`ReviewRepo::search`] ended: its last item's place in
/// the order, neither part of which ever changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewCursor {
    pub started_at: Timestamp,
    pub id: ReviewItemId,
}

/// A review item as one user sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewedItem {
    pub item: ReviewItemRow,
    /// When [`ReviewFilter::viewer`] marked it reviewed.
    pub reviewed_at: Option<Timestamp>,
}

/// How many review items started on one day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewDay {
    pub day: Date,
    pub alerts: u64,
    pub detections: u64,
}

/// A reviewer's mark on a review item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewMark {
    Acknowledged,
    Bookmarked,
    FalsePositive,
}

impl ReviewMark {
    fn column(self) -> &'static str {
        match self {
            Self::Acknowledged => "acknowledged_at",
            Self::Bookmarked => "bookmarked_at",
            Self::FalsePositive => "false_positive_at",
        }
    }

    fn update(self) -> &'static str {
        match self {
            Self::Acknowledged => "UPDATE review_items SET acknowledged_at = $1 WHERE id = $2",
            Self::Bookmarked => "UPDATE review_items SET bookmarked_at = $1 WHERE id = $2",
            Self::FalsePositive => "UPDATE review_items SET false_positive_at = $1 WHERE id = $2",
        }
    }
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait ReviewRepo: Send + Sync + 'static {
    /// Insert the item, or replace the columns analysis owns (severity,
    /// end, labels and their scores, zones) of an existing one; the marks
    /// are never touched.
    async fn upsert(&self, item: &ReviewItemRow) -> Result<(), DbError>;
    /// Close every open item, of `camera_id` alone when given, except
    /// `keep`: items whose closing write was lost. Each ends at its last
    /// reported detection, or where it started when it has none. Returns
    /// how many closed.
    async fn close_open(
        &self,
        camera_id: Option<CameraId>,
        keep: Option<ReviewItemId>,
    ) -> Result<u64, DbError>;
    /// [`Self::close_open`] for every camera no replica holds a lease on
    /// (adr/0075): another replica may be adding to the items of the rest.
    /// Without leases, as on SQLite, that is every camera.
    async fn close_unowned(&self) -> Result<u64, DbError>;
    async fn get(&self, id: ReviewItemId) -> Result<Option<ReviewItemRow>, DbError>;
    /// Newest first.
    async fn list(
        &self,
        filter: &ReviewFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<ReviewItemRow>, DbError>;
    /// The items `filter` passes that come after `after`, newest first
    /// (`started_at`, then `id`), each with whether the filter's viewer
    /// reviewed it (adr/0069).
    async fn search(
        &self,
        filter: &ReviewFilter,
        after: Option<ReviewCursor>,
        limit: u32,
    ) -> Result<Vec<ReviewedItem>, DbError>;
    /// The items `filter` passes counted by the day they started on, at
    /// this offset from UTC, newest day first. A day without any is absent.
    async fn summary(
        &self,
        filter: &ReviewFilter,
        utc_offset_minutes: i32,
    ) -> Result<Vec<ReviewDay>, DbError>;
    /// Set (`Some`) or clear (`None`) one user's own reviewed mark. A
    /// missing user or item is `NotFound` when setting it.
    async fn set_reviewed(
        &self,
        user: UserId,
        id: ReviewItemId,
        at: Option<Timestamp>,
    ) -> Result<(), DbError>;
    /// Set (`Some`) or clear (`None`) one mark. A missing item is
    /// `NotFound`.
    async fn set_mark(
        &self,
        id: ReviewItemId,
        mark: ReviewMark,
        at: Option<Timestamp>,
    ) -> Result<(), DbError>;
    /// Whether an item of the camera not marked false positive overlaps
    /// `[from, to]`, an open item reaching to now: what makes footage
    /// event footage for retention (adr/0044).
    async fn overlaps(
        &self,
        camera_id: CameraId,
        from: Timestamp,
        to: Timestamp,
    ) -> Result<bool, DbError>;
}

#[cfg(test)]
mod tests;

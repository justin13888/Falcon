//! Recordings, their segments, a camera's playback timeline and its
//! motion-activity series.

use std::collections::HashMap;
use std::sync::Arc;

use falcon_core::{ActivityBucketRow, CameraId, RecordingId};
use falcon_db::{Segment as DbSegment, SegmentWindow};
use jiff::{SignedDuration, Timestamp};
use kynos::prelude::*;
use uuid::Uuid;

use super::cameras::CameraPath;
use super::{Page, require_camera};
use crate::auth::{CameraAccess, Principal};
use crate::context::ApiContext;
use crate::error::ApiError;
use crate::security::{Caller, View, principal};
use crate::types::{
    ActivityBucket, ActivitySeries, FootageDeletion, PlaybackGap, PlaybackRecording,
    PlaybackSegment, PlaybackTimeline, Recording, Segment,
};

/// What `/recordings/{recording_id}` captures.
#[derive(Debug, Schema, PathParams)]
pub(crate) struct RecordingPath {
    pub recording_id: Uuid,
}

/// A window of a camera's footage, and a page of what is in it.
#[derive(Debug, Schema, QueryParams)]
pub(crate) struct TimelineQuery {
    /// Start of the window, inclusive.
    pub from: Timestamp,
    /// End of the window, exclusive; after `from`.
    pub to: Timestamp,
    /// Entries to return: 50 when absent, at most 500.
    pub limit: Option<u32>,
    /// Entries to skip: 0 when absent.
    pub offset: Option<u32>,
}

/// The range and resolution of an activity series.
#[derive(Debug, Schema, QueryParams)]
pub(crate) struct ActivityQuery {
    /// Start of the range, inclusive.
    pub from: Timestamp,
    /// End of the range, exclusive; after `from`.
    pub to: Timestamp,
    /// Seconds each bucket covers, rounded up to a multiple of 10. When
    /// absent, the finest that needs no more than about 1000 buckets. One
    /// that needs more than 5000 is refused.
    pub resolution: Option<u32>,
}

/// Buckets an activity series aims for when no resolution is requested:
/// about one for each pixel across a screen.
const DEFAULT_ACTIVITY_BUCKETS: i64 = 1000;
/// The most buckets an activity series returns.
const MAX_ACTIVITY_BUCKETS: i64 = 5000;

/// How many stored buckets each returned one covers, for `[from, to)` at
/// `resolution` seconds.
fn activity_width(
    from: Timestamp,
    to: Timestamp,
    resolution: Option<u32>,
) -> Result<u32, ApiError> {
    if from >= to {
        return Err(ApiError::BadRequest(
            "invalid range: from must be before to".into(),
        ));
    }
    let first = ActivityBucketRow::index(from);
    let last = ActivityBucketRow::last_index(to);
    let width = match resolution {
        Some(seconds) => seconds.div_ceil(ActivityBucketRow::SECONDS).max(1),
        // At least one bucket in all of time, so this fits.
        None => u32::try_from((last - first) / DEFAULT_ACTIVITY_BUCKETS + 1).unwrap_or(u32::MAX),
    };
    let returned = last.div_euclid(i64::from(width)) - first.div_euclid(i64::from(width)) + 1;
    if returned > MAX_ACTIVITY_BUCKETS {
        return Err(ApiError::BadRequest(format!(
            "resolution too fine: the range takes {returned} buckets and at most \
             {MAX_ACTIVITY_BUCKETS} are returned"
        )));
    }
    Ok(width)
}

/// A hole must be longer than this to become a [`PlaybackGap`], absorbing
/// the muxer's duration rounding.
const GAP_TOLERANCE_SECONDS: f64 = 1.0;

/// Signed seconds from `a` to `b`, at millisecond resolution.
#[allow(clippy::cast_precision_loss)]
fn seconds_between(a: Timestamp, b: Timestamp) -> f64 {
    b.duration_since(a).as_millis() as f64 / 1000.0
}

/// Wall-clock end of a segment: `started_at + duration_seconds`.
///
/// Total for any row the database can hand back: a corrupt duration (NaN,
/// infinite, or large enough to overflow the date range) clamps to the
/// segment's start with a warning instead of panicking.
fn segment_end(seg: &DbSegment) -> Timestamp {
    // `as` saturates (NaN becomes 0), so `millis` is always well defined.
    #[allow(clippy::cast_possible_truncation)]
    let millis = (seg.duration_seconds * 1000.0).round() as i64;
    seg.started_at
        .checked_add(SignedDuration::from_millis(millis))
        .unwrap_or_else(|_| {
            tracing::warn!(
                segment_id = %seg.id,
                duration_seconds = seg.duration_seconds,
                "corrupt segment duration; clamping segment end to its start"
            );
            seg.started_at
        })
}

/// The gaps over one page of segments (in `started_at` order): between
/// consecutive segments, plus a leading gap when the first starts after
/// `from` and a trailing one when the last ends before `to`. An empty
/// **first** page is one gap over the whole window; an empty later page
/// proves nothing about the window and has no gaps.
fn compute_gaps(
    rows: &[DbSegment],
    from: Timestamp,
    to: Timestamp,
    offset: u32,
) -> Vec<PlaybackGap> {
    let gap = |from: Timestamp, to: Timestamp| PlaybackGap {
        from,
        to,
        duration_seconds: seconds_between(from, to),
    };
    let mut gaps = Vec::new();
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
        if offset == 0 {
            gaps.push(gap(from, to));
        }
        return gaps;
    };
    if seconds_between(from, first.started_at) > GAP_TOLERANCE_SECONDS {
        gaps.push(gap(from, first.started_at));
    }
    for pair in rows.windows(2) {
        if let [prev, next] = pair {
            let prev_end = segment_end(prev);
            if seconds_between(prev_end, next.started_at) > GAP_TOLERANCE_SECONDS {
                gaps.push(gap(prev_end, next.started_at));
            }
        }
    }
    let last_end = segment_end(last);
    if seconds_between(last_end, to) > GAP_TOLERANCE_SECONDS {
        gaps.push(gap(last_end, to));
    }
    gaps
}

/// Lists a camera's recordings, newest first.
#[kynos::get("/cameras/{camera_id}/recordings")]
pub(crate) async fn list_recordings(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<Recording>>, ApiError> {
    require_camera(&principal(caller.into_inner()), path.camera_id.into())?;
    let rows = api
        .repositories
        .recordings
        .list_for_camera(path.camera_id.into(), page.limit(), page.offset())
        .await?;
    Ok(Json(rows.into_iter().map(Recording::from).collect()))
}

/// Reads one recording.
#[kynos::get("/recordings/{recording_id}")]
pub(crate) async fn get_recording(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<RecordingPath>,
) -> Result<Json<Recording>, ApiError> {
    let caller = principal(caller.into_inner());
    let recording = load_visible(&api, &caller, path.recording_id.into()).await?;
    Ok(Json(Recording::from(recording)))
}

/// A recording of a camera the caller may see; any other is a 404.
async fn load_visible(
    api: &ApiContext,
    caller: &Principal,
    id: RecordingId,
) -> Result<falcon_db::Recording, ApiError> {
    api.repositories
        .recordings
        .get(id)
        .await?
        .filter(|r| caller.cameras.allows(r.camera_id))
        .ok_or_else(|| ApiError::NotFound("recording not found".into()))
}

/// Lists a recording's segments in sequence order.
#[kynos::get("/recordings/{recording_id}/segments")]
pub(crate) async fn list_segments(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<RecordingPath>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<Segment>>, ApiError> {
    let caller = principal(caller.into_inner());
    if caller.cameras != CameraAccess::All {
        load_visible(&api, &caller, path.recording_id.into()).await?;
    }
    let rows = api
        .repositories
        .segments
        .list_for_recording(path.recording_id.into(), page.limit(), page.offset())
        .await?;
    Ok(Json(rows.into_iter().map(Segment::from).collect()))
}

/// Lists what was deleted of a camera's footage from `[from, to)`, and why:
/// one entry for each hour of footage and reason, oldest first. Footage
/// lost any other way, as with its disk, is not known here.
#[kynos::get("/cameras/{camera_id}/footage-deletions")]
pub(crate) async fn footage_deletions(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Query(query): Query<TimelineQuery>,
) -> Result<Json<Vec<FootageDeletion>>, ApiError> {
    let camera_id = CameraId::from(path.camera_id);
    require_camera(&principal(caller.into_inner()), camera_id)?;
    let TimelineQuery { from, to, .. } = query;
    if from >= to {
        return Err(ApiError::BadRequest(
            "invalid range: from must be before to".into(),
        ));
    }
    let page = Page {
        limit: query.limit,
        offset: query.offset,
    };
    let rows = api
        .repositories
        .chunks
        .deletions(camera_id, from, to, page.limit(), page.offset())
        .await?;
    Ok(Json(rows.into_iter().map(FootageDeletion::from).collect()))
}

/// What footage a camera has in `[from, to)`: recording boundaries, segment
/// timing and the gaps, read left to right and paged by segment.
#[kynos::get("/cameras/{camera_id}/timeline")]
pub(crate) async fn playback_timeline(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Query(query): Query<TimelineQuery>,
) -> Result<Json<PlaybackTimeline>, ApiError> {
    require_camera(&principal(caller.into_inner()), path.camera_id.into())?;
    let TimelineQuery { from, to, .. } = query;
    if from >= to {
        return Err(ApiError::BadRequest(
            "invalid range: from must be before to".into(),
        ));
    }
    let page = Page {
        limit: query.limit,
        offset: query.offset,
    };
    let (limit, offset) = (page.limit(), page.offset());
    let camera_id = CameraId::from(path.camera_id);
    let rows = api
        .repositories
        .segments
        .list_for_camera_in_window(camera_id, SegmentWindow { from, to }, limit, offset)
        .await?;
    let has_more = rows.len() == limit as usize;
    let segment_count = rows.len() as u64;
    let gaps = compute_gaps(&rows, from, to, offset);

    // Group by recording in first-appearance (chronological) order.
    let mut order: Vec<RecordingId> = Vec::new();
    let mut by_recording: HashMap<RecordingId, Vec<PlaybackSegment>> = HashMap::new();
    for row in &rows {
        let group = by_recording.entry(row.recording_id).or_default();
        if group.is_empty() {
            order.push(row.recording_id);
        }
        group.push(PlaybackSegment::from(row));
    }
    let mut recordings = Vec::with_capacity(order.len());
    for id in order {
        // A recording deleted between the two reads took its segments with
        // it (FK cascade): the group is omitted rather than fabricated.
        let Some(rec) = api.repositories.recordings.get(id).await? else {
            continue;
        };
        let mut segments = by_recording.remove(&id).unwrap_or_default();
        segments.sort_by_key(|s| s.sequence);
        recordings.push(PlaybackRecording {
            recording_id: id.as_uuid(),
            started_at: rec.started_at,
            ended_at: rec.ended_at,
            status: rec.status.into(),
            segments,
        });
    }

    // `Z`-suffixed RFC 3339 keeps the URL free of `+`, which query decoding
    // would read as a space.
    let origin = api.public_origin.as_str().trim_end_matches('/');
    let (token, _) = super::cameras::issue_stream_token(&api, camera_id);
    let vod_playlist_url =
        format!("{origin}/streams/{camera_id}/vod.m3u8?start={from:.3}&end={to:.3}&token={token}");
    Ok(Json(PlaybackTimeline {
        camera_id: path.camera_id,
        from,
        to,
        recordings,
        gaps,
        segment_count,
        has_more,
        vod_playlist_url,
    }))
}

/// How much moved, and which objects were active, over `[from, to)`: each
/// bucket holds the most activity in it, so a coarse series hides nothing.
/// Use `/timeline` for the footage itself.
#[kynos::get("/cameras/{camera_id}/activity")]
pub(crate) async fn camera_activity(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    Query(query): Query<ActivityQuery>,
) -> Result<Json<ActivitySeries>, ApiError> {
    require_camera(&principal(caller.into_inner()), path.camera_id.into())?;
    let ActivityQuery {
        from,
        to,
        resolution,
    } = query;
    let width = activity_width(from, to, resolution)?;
    let rows = api
        .repositories
        .activity
        .series(path.camera_id.into(), from, to, width)
        .await?;
    Ok(Json(ActivitySeries {
        camera_id: path.camera_id,
        from,
        to,
        bucket_seconds: u64::from(width) * u64::from(ActivityBucketRow::SECONDS),
        buckets: rows.into_iter().map(ActivityBucket::from).collect(),
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use falcon_core::SegmentId;

    use super::*;

    fn seg(started_at: Timestamp, duration_seconds: f64) -> DbSegment {
        DbSegment {
            id: SegmentId::new(),
            recording_id: RecordingId::new(),
            camera_id: CameraId::new(),
            sequence: 0,
            started_at,
            duration_seconds,
            size_bytes: 1,
            storage_key: "k".into(),
            byte_offset: 0,
            content_type: "video/mp4".into(),
            is_keyframe_aligned: true,
        }
    }

    /// A corrupt duration must never panic; the end clamps to the start.
    #[test]
    fn segment_end_is_total_over_corrupt_durations() {
        let start = Timestamp::now();
        for corrupt in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1.0e300] {
            assert_eq!(segment_end(&seg(start, corrupt)), start, "{corrupt}");
        }
        let end = segment_end(&seg(start, 2.5));
        assert_eq!(end.duration_since(start), SignedDuration::from_millis(2500));
    }

    #[test]
    fn a_resolution_rounds_up_and_defaults_to_about_a_thousand_buckets() {
        let from = ActivityBucketRow::start(180_000_000);
        let to = |seconds| from + SignedDuration::from_secs(seconds);
        for (seconds, resolution, width) in [
            (60, Some(0), 1),
            (60, Some(10), 1),
            (60, Some(11), 2),
            (60, Some(3600), 360),
            (60, None, 1),
            (10_000, None, 1),
            (10_001, None, 2),
            (86_400, None, 9),
            (50_000, Some(1), 1),
        ] {
            assert_eq!(
                activity_width(from, to(seconds), resolution).unwrap(),
                width,
                "{seconds} s at {resolution:?}"
            );
        }
        assert!(activity_width(from, to(50_001), Some(1)).is_err());
        assert!(activity_width(from, from, None).is_err());
        activity_width(Timestamp::MIN, Timestamp::MAX, None).unwrap();
    }

    #[test]
    fn compute_gaps_survives_a_corrupt_row() {
        let from = Timestamp::now();
        let to = from + SignedDuration::from_secs(60);
        let rows = vec![
            seg(from, f64::INFINITY),
            seg(from + SignedDuration::from_secs(30), 2.0),
        ];
        let gaps = compute_gaps(&rows, from, to, 0);
        assert_eq!(gaps.len(), 2);
        assert_eq!(gaps[0].from, from);
    }

    #[test]
    fn an_empty_first_page_is_one_gap_and_a_later_one_is_none() {
        let from = Timestamp::now();
        let to = from + SignedDuration::from_secs(60);
        let gaps = compute_gaps(&[], from, to, 0);
        assert_eq!(gaps.len(), 1);
        assert!((gaps[0].duration_seconds - 60.0).abs() < f64::EPSILON);
        assert!(compute_gaps(&[], from, to, 50).is_empty());
    }
}

//! Recordings, segments and the playback timeline.

use falcon_db::Segment as DbSegment;
use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Whether a recording is still being written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum RecordingStatus {
    Active,
    Completed,
    Failed,
}

impl From<falcon_db::RecordingStatus> for RecordingStatus {
    fn from(s: falcon_db::RecordingStatus) -> Self {
        match s {
            falcon_db::RecordingStatus::Active => Self::Active,
            falcon_db::RecordingStatus::Completed => Self::Completed,
            falcon_db::RecordingStatus::Failed => Self::Failed,
        }
    }
}

/// One continuous recording session of a camera.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct Recording {
    pub id: Uuid,
    pub camera_id: Uuid,
    pub started_at: Timestamp,
    pub ended_at: Option<Timestamp>,
    pub status: RecordingStatus,
}

impl From<falcon_db::Recording> for Recording {
    fn from(r: falcon_db::Recording) -> Self {
        Self {
            id: r.id.as_uuid(),
            camera_id: r.camera_id.as_uuid(),
            started_at: r.started_at,
            ended_at: r.ended_at,
            status: r.status.into(),
        }
    }
}

/// One stored fMP4 segment of a recording.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct Segment {
    pub id: Uuid,
    pub recording_id: Uuid,
    pub camera_id: Uuid,
    pub sequence: u64,
    pub started_at: Timestamp,
    pub duration_seconds: f64,
    pub size_bytes: u64,
    pub content_type: String,
}

impl From<DbSegment> for Segment {
    fn from(s: DbSegment) -> Self {
        Self {
            id: s.id.as_uuid(),
            recording_id: s.recording_id.as_uuid(),
            camera_id: s.camera_id.as_uuid(),
            sequence: s.sequence,
            started_at: s.started_at,
            duration_seconds: s.duration_seconds,
            size_bytes: s.size_bytes,
            content_type: s.content_type,
        }
    }
}

/// What footage a camera has in a window: the recording boundaries, each
/// segment's timing, and the holes, for drawing a scrub bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct PlaybackTimeline {
    pub camera_id: Uuid,
    /// The requested window, echoed.
    pub from: Timestamp,
    pub to: Timestamp,
    pub recordings: Vec<PlaybackRecording>,
    pub gaps: Vec<PlaybackGap>,
    /// Segments in this page.
    pub segment_count: u64,
    /// A full page was returned; the next one starts at `offset + limit`.
    pub has_more: bool,
    /// The VOD playlist for the whole requested window, not just this page.
    /// It carries a stream token, good for a few minutes.
    pub vod_playlist_url: String,
}

/// One recording's part of the window, its segments in sequence order.
/// Boundaries between recordings are discontinuities in the VOD playlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct PlaybackRecording {
    pub recording_id: Uuid,
    pub started_at: Timestamp,
    pub ended_at: Option<Timestamp>,
    pub status: RecordingStatus,
    pub segments: Vec<PlaybackSegment>,
}

/// A segment's place on the timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct PlaybackSegment {
    pub segment_id: Uuid,
    pub sequence: u64,
    pub started_at: Timestamp,
    pub duration_seconds: f64,
    pub size_bytes: u64,
    pub is_keyframe_aligned: bool,
}

impl From<&DbSegment> for PlaybackSegment {
    fn from(s: &DbSegment) -> Self {
        Self {
            segment_id: s.id.as_uuid(),
            sequence: s.sequence,
            started_at: s.started_at,
            duration_seconds: s.duration_seconds,
            size_bytes: s.size_bytes,
            is_keyframe_aligned: s.is_keyframe_aligned,
        }
    }
}

/// A hole in the timeline. Untyped by cause: retention, a camera outage and
/// a window never recorded look the same in the metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct PlaybackGap {
    pub from: Timestamp,
    pub to: Timestamp,
    pub duration_seconds: f64,
}

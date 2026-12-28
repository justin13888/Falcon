//! Decoding chunk rows.

use falcon_core::{CameraId, RecordingId};
use uuid::Uuid;

use super::{CameraWrites, TierUsage};
use crate::error::DbError;
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{Chunk, ChunkState, ChunkTier, DeletionReason, FootageDeletion};

fn parse_uuid(row: &impl DbRow, column: &str) -> Result<Uuid, DbError> {
    let text: String = row.column(column)?;
    Uuid::parse_str(&text).map_err(|e| DbError::InvalidRow {
        entity: "chunk",
        source: format!("invalid chunk.{column} {text:?}: {e}").into(),
    })
}

fn parse_tier(row: &impl DbRow) -> Result<ChunkTier, DbError> {
    let tier: String = row.column("tier")?;
    ChunkTier::parse(&tier).ok_or_else(|| DbError::InvalidRow {
        entity: "chunk",
        source: format!("invalid chunk.tier {tier:?}").into(),
    })
}

pub(super) fn row_to_usage(row: &impl DbRow) -> Result<TierUsage, DbError> {
    let bytes = |column| -> Result<u64, DbError> {
        let value: i64 = row.column(column)?;
        Ok(u64::try_from(value).unwrap_or(0))
    };
    Ok(TierUsage {
        camera_id: CameraId::from_uuid(parse_uuid(row, "camera_id")?),
        tier: parse_tier(row)?,
        bytes: bytes("bytes")?,
        window_bytes: bytes("window_bytes")?,
        held_bytes: bytes("held_bytes")?,
        oldest_unheld_at: row
            .column::<Option<SqlTimestamp>>("oldest_unheld_at")?
            .map(|t| t.0),
    })
}

pub(super) fn row_to_writes(row: &impl DbRow) -> Result<CameraWrites, DbError> {
    let count = |column| -> Result<u64, DbError> {
        let value: i64 = row.column(column)?;
        Ok(u64::try_from(value).unwrap_or(0))
    };
    Ok(CameraWrites {
        camera_id: CameraId::from_uuid(parse_uuid(row, "camera_id")?),
        chunks: count("chunks")?,
        bytes: count("bytes")?,
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        ended_at: row.column::<SqlTimestamp>("ended_at")?.0,
    })
}

pub(super) fn row_to_deletion(row: &impl DbRow) -> Result<FootageDeletion, DbError> {
    let reason: String = row.column("reason")?;
    let count = |column| -> Result<u64, DbError> {
        let value: i64 = row.column(column)?;
        Ok(u64::try_from(value).unwrap_or(0))
    };
    Ok(FootageDeletion {
        camera_id: CameraId::from_uuid(parse_uuid(row, "camera_id")?),
        reason: DeletionReason::parse(&reason).ok_or_else(|| DbError::InvalidRow {
            entity: "footage deletion",
            source: format!("invalid reason {reason:?}").into(),
        })?,
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        ended_at: row.column::<SqlTimestamp>("ended_at")?.0,
        chunks: count("chunks")?,
        size_bytes: count("size_bytes")?,
        deleted_at: row.column::<SqlTimestamp>("deleted_at")?.0,
    })
}

pub(super) fn row_to_chunk(row: &impl DbRow) -> Result<Chunk, DbError> {
    let state: String = row.column("state")?;
    let size_bytes: i64 = row.column("size_bytes")?;
    Ok(Chunk {
        storage_key: row.column("storage_key")?,
        recording_id: RecordingId::from_uuid(parse_uuid(row, "recording_id")?),
        camera_id: CameraId::from_uuid(parse_uuid(row, "camera_id")?),
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        ended_at: row.column::<SqlTimestamp>("ended_at")?.0,
        size_bytes: u64::try_from(size_bytes).unwrap_or(0),
        state: ChunkState::parse(&state).ok_or_else(|| DbError::InvalidRow {
            entity: "chunk",
            source: format!("invalid chunk.state {state:?}").into(),
        })?,
        motion: row.column("motion")?,
        tier: parse_tier(row)?,
    })
}

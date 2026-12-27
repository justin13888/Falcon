//! Ending the recordings a crash cut short (adr/0092).

use falcon_db::RecordingRepo;
use falcon_storage::ChunkStore;
use tracing::{info, instrument, warn};

use crate::error::RecordError;

/// End as failed every active recording nobody is writing: this process's
/// own that no recorder claims ([`ChunkStore::claim_recording`]), and those
/// of servers that are gone. Each ends where the last of its segments
/// does, or at its start when it has none, so this runs after the chunks were
/// reconciled, which drops the segments whose bytes were lost; dropping one
/// later corrects the end itself ([`SegmentRepo::delete_for_chunk_from`]).
/// Returns how many were ended.
///
/// A recording that cannot be ended is logged and left for the next pass.
///
/// # Errors
///
/// When the database cannot list them.
///
/// [`SegmentRepo::delete_for_chunk_from`]: falcon_db::SegmentRepo::delete_for_chunk_from
#[instrument(skip_all)]
pub async fn fail_abandoned_recordings(
    media: &ChunkStore,
    recordings: &dyn RecordingRepo,
) -> Result<u64, RecordError> {
    let mut ended = 0;
    // Listed before the claims are asked for: a recording is claimed before
    // its row exists, so one listed and not claimed never will be.
    for id in recordings.list_abandoned().await? {
        if media.is_recording(id) {
            continue;
        }
        match recordings.fail_abandoned(id).await {
            Ok(true) => {
                info!(recording_id = %id, "ended a recording that was cut short");
                ended += 1;
            }
            Ok(false) => {}
            Err(e) => warn!(recording_id = %id, error = %e,
                "could not end a recording that was cut short; retrying at the next pass"),
        }
    }
    Ok(ended)
}

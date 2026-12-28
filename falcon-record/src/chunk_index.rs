//! The index each sealed chunk carries (adr/0087): the rows a database needs
//! to play it, so one restored from before the chunk was recorded can take
//! it back in ([`footage_of_index`]).

use std::collections::HashSet;
use std::time::Duration;

use bytes::Bytes;
use falcon_core::{CameraId, RecordingId, SegmentId};
use falcon_db::{
    Chunk, ChunkFootage, ChunkRepo, ChunkState, ChunkTier, Recording, RecordingStatus, Segment,
};
use falcon_storage::{ChunkStore, StorageKey};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::error::RecordError;
use crate::orphan::recording_of_key;
use crate::recovery::fragment_end;

/// An index as stored, in JSON. Part of the chunk format: a field may be
/// added with a default, and none changed or removed.
#[derive(Debug, Serialize, Deserialize)]
struct Index {
    camera: CameraId,
    recording: RecordingId,
    recording_started_at: Timestamp,
    init_key: Option<String>,
    /// In byte order. Bytes between them are of a fragment without a row.
    fragments: Vec<Fragment>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Fragment {
    id: SegmentId,
    sequence: u64,
    started_at: Timestamp,
    seconds: f64,
    offset: u64,
    size: u64,
    content_type: String,
    keyframe: bool,
}

/// Why a chunk's index is not taken in.
#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("its index does not parse: {0}")]
    Malformed(#[from] serde_json::Error),
    #[error("its index contradicts the chunk: {0}")]
    Contradicts(&'static str),
}

/// What the index of `footage` says. `None` when no fragment is indexed.
fn encode(footage: &ChunkFootage) -> Result<Option<Bytes>, serde_json::Error> {
    if footage.segments.is_empty() {
        return Ok(None);
    }
    let fragments = footage.segments.iter().map(|segment| Fragment {
        id: segment.id,
        sequence: segment.sequence,
        started_at: segment.started_at,
        seconds: segment.duration_seconds,
        offset: segment.byte_offset,
        size: segment.size_bytes,
        content_type: segment.content_type.clone(),
        keyframe: segment.is_keyframe_aligned,
    });
    serde_json::to_vec(&Index {
        camera: footage.chunk.camera_id,
        recording: footage.recording.id,
        recording_started_at: footage.recording.started_at,
        init_key: footage.recording.init_storage_key.clone(),
        fragments: fragments.collect(),
    })
    .map(|json| Some(Bytes::from(json)))
}

/// Seal `camera`'s chunk `key` with the index the database has of it, and
/// return its size.
pub(crate) async fn seal_indexed(
    media: &ChunkStore,
    chunks: &dyn ChunkRepo,
    key: &StorageKey,
    camera: CameraId,
) -> Result<u64, RecordError> {
    if let Some(footage) = chunks.footage(key.as_str()).await?
        && let Some(index) = encode(&footage)?
    {
        return Ok(media.seal_with_index(key, camera, index).await?);
    }
    Ok(media.seal(key).await?)
}

/// The rows of `camera`'s chunk `key`, stored in `size` bytes, from the
/// `index` it carries.
///
/// What only the lost database knew is settled for keeping the footage: the
/// chunk counts as having motion and as event footage, the tier kept
/// longest and evicted last. Its recording, unless the database still has
/// it, is one that was cut short.
///
/// # Errors
///
/// When the index is not one, or names another camera or recording than the
/// chunk's key does, an init segment that is not that recording's, or
/// fragments the chunk cannot have. A store without encryption
/// authenticates nothing, so nothing here is taken on trust that the
/// database or a later restore would trip over.
pub fn footage_of_index(
    key: &StorageKey,
    camera: CameraId,
    size: u64,
    index: &[u8],
) -> Result<ChunkFootage, IndexError> {
    let index: Index = serde_json::from_slice(index)?;
    if index.camera != camera {
        return Err(IndexError::Contradicts("it names another camera"));
    }
    if recording_of_key(key.as_str()) != Some(index.recording) {
        return Err(IndexError::Contradicts("it names another recording"));
    }
    // The recorder puts a recording's init segment beside its chunks, so
    // this is also a key a store takes.
    let dir = key.as_str().rsplit_once('/').map(|(dir, _)| dir);
    if let Some(init) = &index.init_key
        && init.strip_suffix("/init.m4s") != dir
    {
        return Err(IndexError::Contradicts(
            "it names another recording's init segment",
        ));
    }
    let Some(first) = index.fragments.first() else {
        return Err(IndexError::Contradicts("it names no fragment"));
    };
    // A gap is no fault: a fragment whose row could not be written leaves
    // one, and the others play.
    let mut end = 0_u64;
    let (mut ids, mut sequences) = (HashSet::new(), HashSet::new());
    for fragment in &index.fragments {
        if fragment.offset < end || fragment.size == 0 {
            return Err(IndexError::Contradicts("its fragments overlap"));
        }
        end = fragment.offset.saturating_add(fragment.size);
        if !ids.insert(fragment.id) || !sequences.insert(fragment.sequence) {
            return Err(IndexError::Contradicts("it names a fragment twice"));
        }
        if i64::try_from(fragment.sequence).is_err()
            || Duration::try_from_secs_f64(fragment.seconds).is_err()
            || fragment.content_type.contains(char::is_control)
        {
            return Err(IndexError::Contradicts(
                "it gives a fragment an impossible number, length or type",
            ));
        }
    }
    if end > size {
        return Err(IndexError::Contradicts("its fragments are past its end"));
    }
    let started_at = first.started_at;
    let ends = index.fragments.iter();
    let ended_at = ends
        .map(|f| fragment_end(f.started_at, f.seconds))
        .max()
        .unwrap_or(started_at);
    let segments = index.fragments.into_iter().map(|fragment| Segment {
        id: fragment.id,
        recording_id: index.recording,
        camera_id: camera,
        sequence: fragment.sequence,
        started_at: fragment.started_at,
        duration_seconds: fragment.seconds,
        size_bytes: fragment.size,
        storage_key: key.as_str().to_string(),
        byte_offset: fragment.offset,
        content_type: fragment.content_type,
        is_keyframe_aligned: fragment.keyframe,
    });
    Ok(ChunkFootage {
        recording: Recording {
            id: index.recording,
            camera_id: camera,
            started_at: index.recording_started_at,
            ended_at: Some(ended_at),
            status: RecordingStatus::Failed,
            init_storage_key: index.init_key,
        },
        chunk: Chunk {
            storage_key: key.as_str().to_string(),
            recording_id: index.recording,
            camera_id: camera,
            started_at,
            ended_at,
            size_bytes: size,
            state: ChunkState::Sealed,
            motion: true,
            tier: ChunkTier::Event,
        },
        segments: segments.collect(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use assert_matches::assert_matches;
    use proptest::prelude::*;

    use super::*;

    /// A sealed chunk whose fragments have these lengths, in milliseconds
    /// and bytes, each after that many bytes no row names, as the server
    /// that recorded it has it.
    fn recorded(fragments: &[(u32, u64, u64)]) -> ChunkFootage {
        let (camera_id, recording_id) = (CameraId::new(), RecordingId::new());
        let dir = format!("cameras/{camera_id}/segments/recording-{recording_id}");
        let storage_key = format!("{dir}/chunk-00000000.chunk");
        let start = Timestamp::from_second(1_800_000_000).unwrap();
        let (mut at, mut offset) = (start, 0);
        let mut segments = Vec::new();
        for (sequence, &(millis, size, unnamed)) in (7..).zip(fragments) {
            let duration_seconds = f64::from(millis) / 1000.0;
            offset += unnamed;
            segments.push(Segment {
                id: SegmentId::new(),
                recording_id,
                camera_id,
                sequence,
                started_at: at,
                duration_seconds,
                size_bytes: size,
                storage_key: storage_key.clone(),
                byte_offset: offset,
                content_type: "video/iso.segment".into(),
                is_keyframe_aligned: sequence % 2 == 0,
            });
            at = fragment_end(at, duration_seconds);
            offset += size;
        }
        ChunkFootage {
            recording: Recording {
                id: recording_id,
                camera_id,
                started_at: start,
                ended_at: Some(at),
                status: RecordingStatus::Failed,
                init_storage_key: Some(format!("{dir}/init.m4s")),
            },
            chunk: Chunk {
                storage_key,
                recording_id,
                camera_id,
                started_at: start,
                ended_at: at,
                size_bytes: offset + 100,
                state: ChunkState::Sealed,
                motion: true,
                tier: ChunkTier::Event,
            },
            segments,
        }
    }

    fn read_back(footage: &ChunkFootage, size: u64) -> Result<ChunkFootage, IndexError> {
        let index = encode(footage).unwrap().unwrap();
        let key = StorageKey::new(&*footage.chunk.storage_key).unwrap();
        footage_of_index(&key, footage.chunk.camera_id, size, &index)
    }

    /// The index of `footage` after `alter` is refused as contradicting the
    /// chunk it is in.
    fn refused(footage: &ChunkFootage, alter: impl FnOnce(&mut ChunkFootage)) {
        let mut altered = footage.clone();
        alter(&mut altered);
        let index = encode(&altered).unwrap().unwrap();
        let chunk = &footage.chunk;
        let key = StorageKey::new(&*chunk.storage_key).unwrap();
        let read = footage_of_index(&key, chunk.camera_id, chunk.size_bytes, &index);
        assert_matches!(read, Err(IndexError::Contradicts(_)), "{altered:?}");
    }

    /// The chunk's name says whose it is. An index that names another
    /// recording or camera, or an init segment that is not its recording's,
    /// would have the database play one for the other, or hold a key no
    /// store takes, which every later restore stops at.
    #[test]
    fn an_index_that_names_what_its_chunk_does_not_is_refused() {
        let footage = recorded(&[(2000, 10, 0), (2000, 20, 0)]);
        refused(&footage, |f| f.recording.id = RecordingId::new());
        refused(&footage, |f| f.chunk.camera_id = CameraId::new());
        let own = footage.recording.init_storage_key.clone().unwrap();
        let other = recorded(&[(2000, 10, 0)]).recording.init_storage_key;
        for init in [
            String::new(),
            format!("/{own}"),
            format!("{own}\0"),
            own.replace("/init", "/../init"),
            own.replace("init.m4s", "chunk-00000000.chunk"),
            own.replace("cameras/", "stills/"),
            other.unwrap(),
        ] {
            refused(&footage, |f| f.recording.init_storage_key = Some(init));
        }
        let mut none = footage;
        none.recording.init_storage_key = None;
        assert_eq!(read_back(&none, none.chunk.size_bytes).unwrap(), none);
    }

    /// A value no recorder writes could not be stored, or not be played.
    #[test]
    fn an_index_with_values_no_recorder_writes_is_refused() {
        let footage = recorded(&[(2000, 10, 0), (2000, 20, 0)]);
        refused(&footage, |f| f.segments[1].duration_seconds = -1.0);
        refused(&footage, |f| f.segments[1].duration_seconds = 1e300);
        refused(&footage, |f| f.segments[1].content_type = "video\0".into());
        refused(&footage, |f| f.segments[1].sequence = u64::MAX);
    }

    proptest! {
        /// A chunk's index gives back every row of it, to the nanosecond.
        /// Bytes between fragments that no row names are no fault: a
        /// fragment whose row could not be written leaves them, and the
        /// others play.
        #[test]
        fn an_index_gives_its_rows_back(
            fragments in prop::collection::vec(
                (1_u32..10_000, 1_u64..1 << 40, prop_oneof![Just(0), 1_u64..1 << 40]),
                1..40,
            ),
        ) {
            let footage = recorded(&fragments);
            let back = read_back(&footage, footage.chunk.size_bytes).unwrap();
            prop_assert_eq!(back, footage);
        }
    }

    /// An index is checked against the chunk it came with before a row is
    /// made of it: a store without encryption authenticates nothing.
    #[test]
    fn an_index_that_contradicts_its_chunk_is_refused() {
        let footage = recorded(&[(2000, 10, 0), (2000, 20, 0)]);
        assert_matches!(read_back(&footage, 29), Err(IndexError::Contradicts(_)));
        let gap = recorded(&[(2000, 10, 0), (2000, 20, 5)]);
        assert_matches!(read_back(&gap, 34), Err(IndexError::Contradicts(_)));
        let mut overlap = footage.clone();
        overlap.segments[1].byte_offset -= 1;
        assert_matches!(read_back(&overlap, 100), Err(IndexError::Contradicts(_)));
        let mut twice = footage.clone();
        twice.segments[1].id = twice.segments[0].id;
        assert_matches!(read_back(&twice, 100), Err(IndexError::Contradicts(_)));
        twice = footage.clone();
        twice.segments[1].sequence = twice.segments[0].sequence;
        assert_matches!(read_back(&twice, 100), Err(IndexError::Contradicts(_)));
        let index = encode(&footage).unwrap().unwrap();
        let key = StorageKey::new(&*footage.chunk.storage_key).unwrap();
        assert_matches!(
            footage_of_index(&key, CameraId::new(), 100, &index),
            Err(IndexError::Contradicts(_))
        );
        assert_matches!(
            footage_of_index(&key, footage.chunk.camera_id, 100, b"{}"),
            Err(IndexError::Malformed(_))
        );
        let mut empty = footage;
        empty.segments.clear();
        assert!(encode(&empty).unwrap().is_none(), "there is nothing to say");
    }
}

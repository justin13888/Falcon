//! `POST /api/cameras/{camera_id}/talk`: a voice through a camera's speaker
//! (adr/0082).

use std::sync::Arc;

use kynos::extract::body::binary::Binary;
use kynos::http::media::MediaType;
use kynos::prelude::*;

use super::cameras::CameraPath;
use super::{record_audit, require_camera};
use crate::context::{ApiContext, TalkError};
use crate::error::ApiError;
use crate::security::{Caller, Operate, principal};

/// Samples a second, the rate the camera is sent.
const RATE: usize = 8_000;
/// The longest utterance, in seconds. It fits the API's body limit twice.
const MAX_SECONDS: usize = 30;

/// `audio/wav`.
#[derive(Debug)]
pub(crate) struct Wav;

impl MediaType for Wav {
    const MEDIA_TYPE: &'static str = "audio/wav";
}

/// The samples of a WAV file of 16-bit mono PCM at [`RATE`].
fn speech(wav: &[u8]) -> Result<Vec<i16>, String> {
    let mut rest = wav
        .strip_prefix(b"RIFF")
        // The length of the file, which this already has.
        .and_then(|wav| wav.get(4..))
        .and_then(|wav| wav.strip_prefix(b"WAVE"))
        .ok_or("the body is not a WAV file")?;
    let mut playable = false;
    while let Some(([a, b, c, d, len @ ..], tail)) = rest.split_first_chunk::<8>() {
        let len = usize::try_from(u32::from_le_bytes(*len)).unwrap_or(usize::MAX);
        // A file written to a pipe claims more than it has.
        let chunk = tail.get(..len).unwrap_or(tail);
        match &[*a, *b, *c, *d] {
            b"fmt " => {
                // PCM, one channel, the rate, and past what follows from
                // these the bits of a sample.
                playable = chunk.starts_with(&[1, 0, 1, 0, 0x40, 0x1f, 0, 0])
                    && chunk.get(14..16) == Some(&[16, 0]);
            }
            b"data" if !playable => {
                return Err("the audio must be 16-bit mono PCM at 8000 Hz".to_owned());
            }
            b"data" => {
                let (samples, _) = chunk.as_chunks::<2>();
                if samples.is_empty() {
                    break;
                }
                if samples.len() > MAX_SECONDS * RATE {
                    return Err(format!("the audio is longer than {MAX_SECONDS} seconds"));
                }
                return Ok(samples.iter().map(|s| i16::from_le_bytes(*s)).collect());
            }
            _ => {}
        }
        // Chunks start at even places.
        rest = tail.get(len.saturating_add(len % 2)..).unwrap_or_default();
    }
    Err("the WAV file has no audio".to_owned())
}

impl From<TalkError> for ApiError {
    fn from(e: TalkError) -> Self {
        match e {
            TalkError::Busy => Self::Conflict(e.to_string()),
            TalkError::Unsupported(_) => Self::Unprocessable(e.to_string()),
            TalkError::Unreachable | TalkError::Interrupted => Self::Unavailable(e.to_string()),
            TalkError::Internal => Self::Internal,
        }
    }
}

/// Plays a recording through a camera's speaker.
///
/// The body is a WAV file of 16-bit mono PCM at 8000 Hz, at most 30 seconds.
///
/// Experimental: it follows the ONVIF backchannel specification but has not
/// been tried on a real camera. It takes as long as the audio does, and
/// closing the request stops the audio. Nothing said is stored; that
/// somebody spoke is in the audit log.
///
/// Answers 409 while somebody else is talking to the camera, 422 when the
/// camera's `talkback_enabled` is off or it has no speaker Falcon can use,
/// and 503 when it does not answer or ends the audio early.
#[kynos::post("/cameras/{camera_id}/talk")]
pub(crate) async fn talk_to_camera(
    caller: Scoped<Caller, Operate>,
    Inject(api): Inject<Arc<ApiContext>>,
    Path(path): Path<CameraPath>,
    body: Binary<Wav>,
) -> Result<NoContent, ApiError> {
    let user = principal(caller.into_inner());
    let camera_id = path.camera_id.into();
    require_camera(&user, camera_id)?;
    let camera = api
        .repositories
        .cameras
        .get_record(camera_id)
        .await?
        .ok_or_else(|| ApiError::NotFound("camera not found".into()))?;
    if !camera.settings.talkback_enabled {
        return Err(ApiError::Unprocessable(
            "talk-back is off for this camera; its setting talkback_enabled turns it on".into(),
        ));
    }
    let speech = speech(&body.into_inner()).map_err(ApiError::BadRequest)?;
    let talker = api.talkback.open(&camera).await?;
    // Before a word is said, so a talk cut short is on record too.
    record_audit(
        &api,
        &user,
        "camera.talk",
        "camera",
        Some(camera_id.to_string()),
    )
    .await;
    api.shutdown
        .run_until_cancelled(talker.say(&speech))
        .await
        .unwrap_or(Err(TalkError::Interrupted))?;
    Ok(NoContent)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let len = u32::try_from(body.len()).unwrap();
        let mut chunk = [id, &len.to_le_bytes()[..], body].concat();
        if body.len() % 2 == 1 {
            chunk.push(0);
        }
        chunk
    }

    fn format(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
        let frame = channels * bits / 8;
        let mut body = [tag.to_le_bytes(), channels.to_le_bytes()].concat();
        body.extend(rate.to_le_bytes());
        body.extend((rate * u32::from(frame)).to_le_bytes());
        body.extend([frame.to_le_bytes(), bits.to_le_bytes()].concat());
        chunk(b"fmt ", &body)
    }

    fn wav(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body = chunks.concat();
        let len = u32::try_from(body.len() + 4).unwrap();
        [b"RIFF", &len.to_le_bytes()[..], b"WAVE", &body].concat()
    }

    fn data(samples: &[i16]) -> Vec<u8> {
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        chunk(b"data", &bytes)
    }

    #[test]
    fn only_16_bit_mono_pcm_at_8_khz_is_taken() {
        let good = format(1, 1, 8_000, 16);
        assert_eq!(
            speech(&wav(&[good, data(&[1, -2])])).unwrap(),
            [1, -2],
            "the one accepted format"
        );
        for other in [
            format(3, 1, 8_000, 16),
            format(1, 2, 8_000, 16),
            format(1, 1, 16_000, 16),
            format(1, 1, 8_000, 8),
        ] {
            assert!(speech(&wav(&[other, data(&[1])])).is_err());
        }
        assert!(speech(&wav(&[data(&[1])])).is_err(), "no format at all");
    }

    #[test]
    fn audio_has_a_length_between_nothing_and_the_limit() {
        let of = |samples: usize| speech(&wav(&[format(1, 1, 8_000, 16), data(&vec![0; samples])]));
        assert!(of(0).is_err());
        assert_eq!(of(MAX_SECONDS * RATE).unwrap().len(), MAX_SECONDS * RATE);
        assert!(of(MAX_SECONDS * RATE + 1).is_err());
    }

    /// `ffmpeg -f wav -` cannot know the length when it writes the header.
    #[test]
    fn a_file_from_a_pipe_is_read_to_its_end() {
        let mut wav = wav(&[format(1, 1, 8_000, 16), data(&[5, 6])]);
        let len = wav.len();
        wav.splice(len - 8..len - 4, [0xff; 4]);
        assert_eq!(speech(&wav).unwrap(), [5, 6]);
    }

    proptest! {
        #[test]
        fn other_chunks_are_skipped(
            samples in proptest::collection::vec(any::<i16>(), 1..200),
            note in proptest::collection::vec(any::<u8>(), 0..50),
        ) {
            let note = chunk(b"LIST", &note);
            let file = wav(&[note.clone(), format(1, 1, 8_000, 16), note, data(&samples)]);
            prop_assert_eq!(speech(&file).unwrap(), samples);
        }

        /// Whatever is uploaded is answered, not panicked on.
        #[test]
        fn any_bytes_are_survived(
            bytes in proptest::collection::vec(any::<u8>(), 0..300),
            cut in 0usize..60,
        ) {
            let _ = speech(&bytes);
            let _ = speech(&[&b"RIFF\0\0\0\0WAVE"[..], &bytes].concat());
            let file = wav(&[format(1, 1, 8_000, 16), data(&[1, 2, 3])]);
            let _ = speech(&file[..cut.min(file.len())]);
        }
    }
}

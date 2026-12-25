//! The composition root's [`Talkback`]: `POST /api/cameras/{id}/talk` over
//! the ONVIF backchannel (adr/0082).

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use falcon_api::{TalkError, Talkback, Talker};
use falcon_core::{CameraId, IngestConfig};
use falcon_db::CameraRecord;
use falcon_ingest::{Speaker, TalkbackError};
use falcon_storage::CredentialSealer;
use parking_lot::Mutex;
use tracing::{error, warn};

use crate::reconciler::camera_config;

/// Talks to cameras in sessions apart from the ones that record them.
pub(crate) struct CameraTalkback {
    credentials: CredentialSealer,
    ingest: IngestConfig,
    talking: Arc<Mutex<HashSet<CameraId>>>,
}

impl CameraTalkback {
    pub(crate) fn new(credentials: CredentialSealer, ingest: IngestConfig) -> Self {
        Self {
            credentials,
            ingest,
            talking: Arc::default(),
        }
    }
}

/// The right to talk to a camera, given back when dropped.
struct Turn {
    camera_id: CameraId,
    talking: Arc<Mutex<HashSet<CameraId>>>,
}

impl Turn {
    fn take(camera_id: CameraId, talking: &Arc<Mutex<HashSet<CameraId>>>) -> Option<Self> {
        talking.lock().insert(camera_id).then(|| Self {
            camera_id,
            talking: talking.clone(),
        })
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.talking.lock().remove(&self.camera_id);
    }
}

#[async_trait]
impl Talkback for CameraTalkback {
    async fn open(&self, camera: &CameraRecord) -> Result<Box<dyn Talker>, TalkError> {
        let camera_id = camera.camera.id;
        let turn = Turn::take(camera_id, &self.talking).ok_or(TalkError::Busy)?;
        // How it records says nothing about how to talk to it.
        let config = camera_config(camera, None, &self.credentials)
            .await
            .map_err(|e| {
                error!(%camera_id, error = %e, "the stored camera cannot be talked to");
                TalkError::Internal
            })?;
        match Speaker::open(&config, &self.ingest, turn).await {
            Ok(speaker) => Ok(Box::new(CameraTalker { camera_id, speaker })),
            Err(TalkbackError::Unsupported(why)) => Err(TalkError::Unsupported(why.to_owned())),
            Err(TalkbackError::Stream(e)) => {
                warn!(%camera_id, error = %e, "the camera did not open a talk-back session");
                Err(TalkError::Unreachable)
            }
        }
    }
}

struct CameraTalker {
    camera_id: CameraId,
    speaker: Speaker,
}

#[async_trait]
impl Talker for CameraTalker {
    async fn say(self: Box<Self>, speech: &[i16]) -> Result<(), TalkError> {
        let Self { camera_id, speaker } = *self;
        speaker.play(speech).await.map_err(|e| {
            warn!(%camera_id, error = %e, "talk-back ended early");
            TalkError::Interrupted
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use falcon_storage::CameraCredentials;
    use testkit::{Backchannel, SpeakerCamera};

    use super::*;

    fn camera(url: &str) -> CameraRecord {
        let mut config = testkit::synthetic_camera_config(CameraId::new());
        config.url = url.parse().unwrap();
        testkit::camera_record(&config)
    }

    fn talkback() -> (CameraTalkback, CredentialSealer) {
        let sealer = testkit::credential_sealer(Some([7; 32]));
        let talkback = CameraTalkback::new(sealer.clone(), IngestConfig::default());
        (talkback, sealer)
    }

    async fn sealed(sealer: &CredentialSealer, camera: &CameraRecord) -> Vec<u8> {
        let credentials = CameraCredentials {
            username: "admin".to_owned(),
            password: falcon_core::CameraPassword::new("s3cret"),
        };
        sealer.seal(camera.camera.id, &credentials).await.unwrap()
    }

    async fn refusal(talkback: &CameraTalkback, camera: &CameraRecord) -> Option<TalkError> {
        talkback.open(camera).await.err()
    }

    /// With the credentials stored for it, and however long it is spoken to,
    /// a camera hears one talker at a time.
    #[tokio::test]
    async fn one_talker_at_a_time_is_heard() {
        let (talkback, sealer) = talkback();
        let speaker = SpeakerCamera::with_password("admin", "s3cret").await;
        let mut record = camera(&speaker.url());
        record.credentials_sealed = Some(sealed(&sealer, &record).await);
        let other_speaker = SpeakerCamera::start(Backchannel::Pcma).await;

        let talker = talkback.open(&record).await.unwrap();
        assert_eq!(refusal(&talkback, &record).await, Some(TalkError::Busy));
        // Another camera is another conversation.
        let other = talkback.open(&camera(&other_speaker.url())).await.unwrap();
        drop(other);

        talker.say(&[i16::MAX; 160]).await.unwrap();
        let heard = speaker.heard(|h| !h.packets.is_empty()).await;
        assert!(heard.audio().starts_with(&[0x80; 160]));

        // Whoever goes away without a word gives the turn back too, once
        // the camera has seen them off.
        drop(talkback.open(&record).await.unwrap());
        tokio::time::timeout(Duration::from_secs(10), async {
            while refusal(&talkback, &record).await == Some(TalkError::Busy) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    /// A camera still ending a session may refuse another, so whoever is cut
    /// off or goes away keeps the turn until it has, or two seconds have
    /// passed.
    #[tokio::test]
    async fn the_turn_lasts_until_the_session_has_ended() {
        for speaks in [true, false] {
            let (talkback, _) = talkback();
            let speaker = SpeakerCamera::ignoring_teardown().await;
            let record = camera(&speaker.url());
            let talker = talkback.open(&record).await.unwrap();
            if speaks {
                let talk = tokio::spawn(async move { talker.say(&[0; 80_000]).await });
                speaker.heard(|h| !h.packets.is_empty()).await;
                talk.abort();
                assert!(talk.await.unwrap_err().is_cancelled());
            } else {
                drop(talker);
            }
            assert_eq!(refusal(&talkback, &record).await, Some(TalkError::Busy));

            tokio::time::pause();
            tokio::time::sleep(Duration::from_millis(2_100)).await;
            tokio::time::resume();
            assert_eq!(refusal(&talkback, &record).await, None);
        }
    }

    /// Credentials the master key does not open are the server's trouble,
    /// not something about the camera or the request.
    #[tokio::test]
    async fn a_camera_the_server_cannot_read_is_not_called_unsupported() {
        let speaker = SpeakerCamera::start(Backchannel::Pcmu).await;
        let mut record = camera(&speaker.url());
        let another = testkit::credential_sealer(Some([8; 32]));
        record.credentials_sealed = Some(sealed(&another, &record).await);
        let (talkback, _) = talkback();
        assert_eq!(refusal(&talkback, &record).await, Some(TalkError::Internal));
    }

    #[tokio::test]
    async fn what_cannot_be_talked_to_says_why_and_is_free_again() {
        let (talkback, _) = talkback();
        let mute = SpeakerCamera::start(Backchannel::Refused).await;
        let mute = camera(&mute.url());
        let gone = camera("rtsp://127.0.0.1:1/stream");
        for _ in 0..2 {
            assert!(matches!(
                refusal(&talkback, &mute).await,
                Some(TalkError::Unsupported(_))
            ));
            assert_eq!(
                refusal(&talkback, &gone).await,
                Some(TalkError::Unreachable)
            );
        }

        let rude = SpeakerCamera::hanging_up_after(2).await;
        let talker = talkback.open(&camera(&rude.url())).await.unwrap();
        assert_eq!(talker.say(&[0; 80_000]).await, Err(TalkError::Interrupted));
    }
}

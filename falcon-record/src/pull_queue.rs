//! The per-camera write queue between the RTSP pull and the recorder (#31).
//!
//! The camera's frame stream is driven on its own task into a bounded
//! queue the recorder reads from, so a recorder waiting on storage or the
//! database never stops the session from being read: a camera whose
//! session goes unread drops it. When the queue is full the pull drops
//! frames rather than wait, and keeps dropping until the next video
//! keyframe, so the recorder never receives a group of pictures with a
//! hole in it; it sees a discontinuity, which it already records as one.
//! While it drops, the camera's `camera:{id}` health component is degraded,
//! so a store that never recovers shows as a degraded camera rather than a
//! healthy one silently losing footage.

use std::sync::Arc;

use falcon_core::{CameraId, HealthSignal};
use falcon_ingest::FrameStream;
use falcon_media::{FrameKind, MediaFrame};
use futures::StreamExt as _;
use metrics::counter;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// What the pull does with a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admit {
    Queue,
    Drop,
}

/// The overflow policy: a frame is queued while there is room, except that
/// once one frame is dropped every frame is dropped until a video keyframe
/// finds room again.
#[derive(Debug, Default)]
pub(crate) struct Overflow {
    dropping: bool,
}

impl Overflow {
    /// Judge `frame`, given whether the queue has room for it now.
    pub(crate) fn admit(&mut self, frame: &MediaFrame, room: bool) -> Admit {
        let opens_gop = frame.is_keyframe && matches!(frame.kind, FrameKind::Video(_));
        if room && (!self.dropping || opens_gop) {
            self.dropping = false;
            Admit::Queue
        } else {
            self.dropping = true;
            Admit::Drop
        }
    }

    /// Whether frames are being dropped.
    pub(crate) fn dropping(&self) -> bool {
        self.dropping
    }
}

/// The cause the pull degrades the camera's `camera:{id}` health under
/// while it drops frames; it recovers when a keyframe finds room again.
pub(crate) const WRITE_QUEUE_CAUSE: &str = "write-queue";

/// Pull `frames` on a task of its own into a queue of `capacity` frames,
/// returning the queue as a stream and the task. The task ends when the
/// stream ends or fails (the failure is queued last), when `cancel` fires,
/// or when the returned stream is dropped. While it drops frames, `health`
/// is degraded under [`WRITE_QUEUE_CAUSE`]; it never awaits the signal.
pub(crate) fn spawn(
    camera_id: CameraId,
    mut frames: FrameStream,
    capacity: usize,
    health: Arc<HealthSignal>,
    cancel: CancellationToken,
) -> (FrameStream, JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel(capacity.max(1));
    let task = tokio::spawn(async move {
        let mut overflow = Overflow::default();
        let mut dropped: u64 = 0;
        loop {
            let next = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = tx.closed() => return,
                next = frames.next() => next,
            };
            let frame = match next {
                None => return,
                Some(Ok(frame)) => frame,
                Some(Err(err)) => {
                    // The session is over; the recorder must see why, so
                    // the failure waits for room.
                    let _ = tx.send(Err(err)).await;
                    return;
                }
            };
            // The pull is the queue's only sender, so room seen here
            // cannot vanish before the send below.
            let was_dropping = overflow.dropping();
            match overflow.admit(&frame, tx.capacity() > 0) {
                Admit::Queue => {
                    if was_dropping {
                        info!(%camera_id, dropped, "write queue drained; recording resumes at a keyframe");
                        health.recover_cause(
                            WRITE_QUEUE_CAUSE,
                            format!("write queue drained after dropping {dropped} frames"),
                        );
                        dropped = 0;
                    }
                    if tx.try_send(Ok(frame)).is_err() {
                        return;
                    }
                }
                Admit::Drop => {
                    if !was_dropping {
                        warn!(
                            %camera_id,
                            capacity,
                            "write queue full: the recorder is behind the camera; dropping \
                             frames until the next keyframe"
                        );
                        health.degrade_cause(
                            WRITE_QUEUE_CAUSE,
                            format!(
                                "write queue full ({capacity} frames): the recorder is behind \
                                 the camera and footage is being dropped"
                            ),
                        );
                    }
                    dropped += 1;
                    counter!("falcon_recorder_queue_dropped_frames_total",
                        "camera" => camera_id.to_string())
                    .increment(1);
                }
            }
        }
    });
    let stream: FrameStream = Box::pin(futures::stream::poll_fn(move |cx| rx.poll_recv(cx)));
    (stream, task)
}

/// The default queue length: 30 seconds of a 30 fps camera that also sends
/// 48 kHz AAC audio, whose 1,024-sample frames come about 47 a second and
/// take queue slots like video frames do. It fills only while the recorder
/// is stalled, so it costs memory only then.
pub(crate) const DEFAULT_CAPACITY: usize = 30 * (30 + 47);

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use falcon_media::{AudioCodec, VideoCodec};
    use jiff::Timestamp;
    use proptest::prelude::*;

    use super::*;

    fn video(n: u64, keyframe: bool) -> MediaFrame {
        MediaFrame {
            payload: Bytes::from(n.to_be_bytes().to_vec()),
            kind: FrameKind::Video(VideoCodec::H264),
            pts: Duration::from_millis(n * 10),
            dts: Duration::from_millis(n * 10),
            is_keyframe: keyframe,
            received_at: Timestamp::now(),
        }
    }

    fn signal() -> Arc<HealthSignal> {
        let bus: Arc<dyn falcon_core::EventBus> = Arc::new(falcon_core::BroadcastEventBus::new(16));
        Arc::new(HealthSignal::new("camera:test", bus))
    }

    fn audio(n: u64) -> MediaFrame {
        MediaFrame {
            kind: FrameKind::Audio(AudioCodec::Aac),
            ..video(n, false)
        }
    }

    proptest! {
        /// With room for every frame nothing is dropped; after any drop,
        /// nothing is queued until a video keyframe finds room, so every
        /// run of queued frames after a drop starts on a keyframe.
        #[test]
        fn a_drop_lasts_until_a_keyframe_finds_room(
            frames in prop::collection::vec((0u8..3, any::<bool>()), 1..200),
        ) {
            let mut overflow = Overflow::default();
            let mut after_drop = false;
            for (i, (kind, room)) in frames.into_iter().enumerate() {
                let n = i as u64;
                let frame = match kind {
                    0 => video(n, true),
                    1 => video(n, false),
                    _ => audio(n),
                };
                let opens_gop = kind == 0;
                let verdict = overflow.admit(&frame, room);
                if !room {
                    prop_assert_eq!(verdict, Admit::Drop);
                } else if after_drop && !opens_gop {
                    prop_assert_eq!(verdict, Admit::Drop);
                } else {
                    prop_assert_eq!(verdict, Admit::Queue);
                }
                after_drop = verdict == Admit::Drop;
            }
        }
    }

    /// The pull keeps reading while nobody drains the queue, then delivers
    /// what fitted and resumes on the first keyframe after the drop. The
    /// runtime is single-threaded, so the pull runs only while this test
    /// awaits, and reads everything sent before it does.
    #[tokio::test(flavor = "current_thread")]
    async fn a_full_queue_drops_to_the_next_keyframe() {
        let camera_id = CameraId::new();
        let (tx, mut rx) = mpsc::channel(16);
        let input: FrameStream = Box::pin(futures::stream::poll_fn(move |cx| rx.poll_recv(cx)));
        let health = signal();
        let (mut queued, task) = spawn(
            camera_id,
            input,
            3,
            health.clone(),
            CancellationToken::new(),
        );
        // Frames 0-5 arrive with nothing drained: 0-2 fit, 3-5 drop.
        for n in 0..6 {
            tx.send(Ok(video(n, n == 0))).await.unwrap();
        }
        let mut got = Vec::new();
        for _ in 0..3 {
            got.push(queued.next().await.unwrap().unwrap().pts);
        }
        assert!(
            health.is_degraded(),
            "frames dropped with the camera healthy"
        );
        // Now there is room, but 6 is mid-GOP; 7 opens the next one.
        tx.send(Ok(video(6, false))).await.unwrap();
        tx.send(Ok(video(7, true))).await.unwrap();
        tx.send(Ok(video(8, false))).await.unwrap();
        drop(tx);
        while let Some(frame) = queued.next().await {
            got.push(frame.unwrap().pts);
        }
        task.await.unwrap();
        let ms: Vec<u128> = got.iter().map(Duration::as_millis).collect();
        assert_eq!(ms, [0, 10, 20, 70, 80]);
        assert!(
            !health.is_degraded(),
            "recording resumed but the camera stayed degraded"
        );
    }

    /// The default queue holds 30 s of a 30 fps camera that also sends
    /// 48 kHz AAC audio (1,024 samples a frame, about 47 frames a second),
    /// since audio frames take queue slots like video frames do.
    #[test]
    fn the_default_queue_holds_30_seconds_of_video_and_audio() {
        let per_second = 30 + 48_000_usize.div_ceil(1024);
        assert!(
            DEFAULT_CAPACITY >= 30 * per_second,
            "{DEFAULT_CAPACITY} frames is {:.1} s of a 30 fps camera with AAC audio",
            DEFAULT_CAPACITY as f64 / per_second as f64
        );
    }

    /// Dropping the queue's reader ends the pull, releasing the session.
    #[tokio::test]
    async fn the_pull_ends_with_its_reader() {
        let input: FrameStream = Box::pin(futures::stream::pending());
        let (queued, task) = spawn(
            CameraId::new(),
            input,
            3,
            signal(),
            CancellationToken::new(),
        );
        drop(queued);
        task.await.unwrap();
    }

    /// A stream failure reaches the reader after the frames before it.
    #[tokio::test]
    async fn a_stream_failure_is_queued_last() {
        let input: FrameStream = Box::pin(futures::stream::iter(vec![
            Ok(video(0, true)),
            Err(falcon_media::StreamError::Ingest("gone".into())),
        ]));
        let (mut queued, task) = spawn(
            CameraId::new(),
            input,
            3,
            signal(),
            CancellationToken::new(),
        );
        assert!(queued.next().await.unwrap().is_ok());
        assert!(queued.next().await.unwrap().is_err());
        assert!(queued.next().await.is_none());
        task.await.unwrap();
    }
}

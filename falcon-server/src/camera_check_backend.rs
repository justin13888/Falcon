//! The composition root's [`CameraChecker`]: `POST /api/camera-checks` over
//! the doctor `falcon camera doctor` runs (adr/0078), so a camera the web
//! app's wizard passes is one the command line passes too.

use std::time::Duration;

use async_trait::async_trait;
use falcon_api::{
    CameraCheck, CameraCheckError, CameraCheckId, CameraCheckResult, CameraCheckStatus,
    CameraCheckTarget, CameraChecker, CheckedStream,
};
use falcon_cli::doctor::{
    self, CameraReport, CheckId, OnvifTarget, Status, StreamBlock, Target, Timing, Verdict,
};
use tokio::sync::Semaphore;

/// Shorter than the command line's: someone is watching a form. Ten seconds
/// of footage still spans the keyframes of any camera that can record.
const TIMING: Timing = Timing {
    probe: Duration::from_secs(10),
    record: Duration::from_secs(10),
    analysis: Duration::from_secs(5),
    events: Duration::from_secs(5),
};

/// What a camera that answers slowly at every stage may take in all.
const LIMIT: Duration = Duration::from_secs(90);

/// Checks one camera at a time: each check records and decodes video on the
/// machine that is recording every other camera.
#[derive(Debug)]
pub(crate) struct DoctorChecker {
    timing: Timing,
    limit: Duration,
    running: Semaphore,
}

impl Default for DoctorChecker {
    fn default() -> Self {
        Self::new(TIMING, LIMIT)
    }
}

impl DoctorChecker {
    fn new(timing: Timing, limit: Duration) -> Self {
        Self {
            timing,
            limit,
            running: Semaphore::new(1),
        }
    }
}

#[async_trait]
impl CameraChecker for DoctorChecker {
    async fn check(&self, target: CameraCheckTarget) -> Result<CameraCheck, CameraCheckError> {
        let _running = self
            .running
            .try_acquire()
            .map_err(|_| CameraCheckError::Busy)?;
        let target = Target {
            main: target.url,
            sub: target.substream_url,
            transport: target.transport,
            credentials: target
                .credentials
                .map(|(user, password)| (user, password.expose().to_owned())),
            onvif: target.onvif_url.map_or(OnvifTarget::Skip, OnvifTarget::At),
        };
        let report = tokio::time::timeout(self.limit, doctor::check(&target, self.timing))
            .await
            .map_err(|_| CameraCheckError::TimedOut)?
            .map_err(|e| CameraCheckError::Failed(e.to_string()))?;
        Ok(present(report))
    }
}

fn present(report: CameraReport) -> CameraCheck {
    CameraCheck {
        verdict: match report.verdict {
            Verdict::Pass => CameraCheckStatus::Pass,
            Verdict::Warn => CameraCheckStatus::Warn,
            Verdict::Fail => CameraCheckStatus::Fail,
        },
        checks: report
            .checks
            .into_iter()
            .map(|check| CameraCheckResult {
                id: id(check.id),
                status: match check.status {
                    Status::Skip => CameraCheckStatus::Skip,
                    Status::Pass => CameraCheckStatus::Pass,
                    Status::Warn => CameraCheckStatus::Warn,
                    Status::Fail => CameraCheckStatus::Fail,
                },
                codes: check.codes,
                detail: check.detail,
            })
            .collect(),
        main: stream(report.main),
        substream: report.sub.map(stream),
    }
}

fn stream(stream: StreamBlock) -> CheckedStream {
    CheckedStream {
        reachable: stream.reachable,
        codec: stream.codec,
        width: stream.width,
        height: stream.height,
        framerate: stream.framerate,
        keyframe_interval_seconds: stream.keyframe_interval_seconds,
    }
}

fn id(id: CheckId) -> CameraCheckId {
    match id {
        CheckId::RtspMain => CameraCheckId::RtspMain,
        CheckId::Codec => CameraCheckId::Codec,
        CheckId::Gop => CameraCheckId::Gop,
        CheckId::BFrames => CameraCheckId::BFrames,
        CheckId::RtspSub => CameraCheckId::RtspSub,
        CheckId::AnalysisSource => CameraCheckId::AnalysisSource,
        CheckId::Record => CameraCheckId::Record,
        CheckId::Decode => CameraCheckId::Decode,
        CheckId::Motion => CameraCheckId::Motion,
        CheckId::Inference => CameraCheckId::Inference,
        CheckId::Snapshot => CameraCheckId::Snapshot,
        CheckId::OnvifDevice => CameraCheckId::OnvifDevice,
        CheckId::OnvifEvents => CameraCheckId::OnvifEvents,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::sync::Arc;

    use falcon_core::{CameraPassword, RtspTransport};
    use openh264::OpenH264API;
    use openh264::encoder::{Encoder, EncoderConfig, FrameRate};
    use openh264::formats::YUVBuffer;
    use testkit::{AccessUnit, RtspCamera, split_annex_b};
    use tokio::sync::broadcast;

    use super::*;

    const WIDTH: usize = 320;
    const HEIGHT: usize = 176;
    const FPS: u32 = 15;

    const QUICK: Timing = Timing {
        probe: Duration::from_secs(10),
        record: Duration::from_secs(3),
        analysis: Duration::from_secs(2),
        events: Duration::from_secs(1),
    };

    /// A camera filming a bright square crossing a grey scene, a keyframe
    /// every second.
    async fn camera() -> RtspCamera {
        let (frames, mut first) = broadcast::channel(64);
        let filming = frames.clone();
        std::thread::spawn(move || {
            let config = EncoderConfig::new()
                .skip_frames(false)
                .max_frame_rate(FrameRate::from_hz(15.0));
            let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
            for i in 0u32.. {
                std::thread::sleep(Duration::from_secs(1) / FPS);
                let is_keyframe = i % FPS == 0;
                if is_keyframe {
                    encoder.force_intra_frame();
                }
                let mut yuv = vec![128u8; WIDTH * HEIGHT * 3 / 2];
                let left = (i as usize * 4) % (WIDTH - 40);
                for row in yuv[..WIDTH * HEIGHT].chunks_mut(WIDTH).skip(60).take(40) {
                    row[left..left + 40].fill(235);
                }
                let coded = encoder
                    .encode(&YUVBuffer::from_vec(yuv, WIDTH, HEIGHT))
                    .unwrap()
                    .to_vec();
                // Watched by nobody between sessions.
                let _ = filming.send(Arc::new(AccessUnit {
                    nals: split_annex_b(&coded),
                    is_keyframe,
                    rtp_time: i.wrapping_mul(90_000 / FPS),
                }));
            }
        });
        let unit = first.recv().await.unwrap();
        let nal = |kind: u8| unit.nals.iter().find(|nal| nal[0] & 0x1f == kind).unwrap();
        RtspCamera::start(nal(7), nal(8), frames).await
    }

    fn target(url: &str) -> CameraCheckTarget {
        CameraCheckTarget {
            url: url.parse().unwrap(),
            substream_url: None,
            onvif_url: None,
            transport: RtspTransport::Tcp,
            credentials: Some(("admin".to_owned(), CameraPassword::new("s3cret"))),
        }
    }

    /// Over real RTSP, a camera that works is one that records, reads back
    /// and is analysed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_working_camera_passes_what_it_was_asked() {
        let (main, sub) = (camera().await, camera().await);
        let check = DoctorChecker::new(QUICK, LIMIT)
            .check(CameraCheckTarget {
                substream_url: Some(sub.url().parse().unwrap()),
                ..target(&main.url())
            })
            .await
            .unwrap();
        for result in &check.checks {
            let expected = match result.id {
                CameraCheckId::Inference
                | CameraCheckId::OnvifDevice
                | CameraCheckId::OnvifEvents => CameraCheckStatus::Skip,
                _ => CameraCheckStatus::Pass,
            };
            assert_eq!(result.status, expected, "{result:?}");
        }
        assert_eq!(check.verdict, CameraCheckStatus::Pass);
        assert_eq!(check.main.codec.as_deref(), Some("h264"));
        assert_eq!(check.main.width, Some(320));
        assert!(check.substream.unwrap().reachable);
    }

    /// A camera that takes a connection and never answers.
    async fn silent() -> (tokio::net::TcpListener, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("rtsp://{}/stream", listener.local_addr().unwrap());
        (listener, url)
    }

    #[tokio::test]
    async fn a_second_check_is_refused_while_one_runs() {
        let (listener, url) = silent().await;
        let checker = Arc::new(DoctorChecker::new(QUICK, LIMIT));
        let first = tokio::spawn({
            let (checker, url) = (checker.clone(), url.clone());
            async move { checker.check(target(&url)).await }
        });
        // The first check has reached the camera.
        let _connection = listener.accept().await.unwrap();
        let second = checker.check(target(&url)).await;
        assert_eq!(second, Err(CameraCheckError::Busy));

        // A request that ends takes its check with it.
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let unreachable = checker.check(target("rtsp://127.0.0.1:1/s")).await.unwrap();
        assert_eq!(unreachable.verdict, CameraCheckStatus::Fail);
        assert!(!unreachable.main.reachable);
    }

    #[tokio::test]
    async fn a_check_that_drags_on_is_ended() {
        let (_listener, url) = silent().await;
        let checker = DoctorChecker::new(QUICK, Duration::from_millis(200));
        let ended = checker.check(target(&url)).await;
        assert_eq!(ended, Err(CameraCheckError::TimedOut));
    }
}

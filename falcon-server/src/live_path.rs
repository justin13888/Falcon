//! One camera's live path (adr/0068): the streams its viewers watch, fed
//! with the frames its sessions deliver on their way to the recorder and to
//! analysis.

use std::sync::Arc;
use std::time::Duration;

use falcon_core::CameraConfig;
use falcon_ingest::{CameraIngest, LiveTeeIngest, SubstreamBackoff, run_substream};
use falcon_live::{LiveConfig, LiveMuxer, LiveStream, StreamKind, live_stream};
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

type LiveTask = Box<dyn FnMut() -> Option<BoxFuture<'static, ()>> + Send>;

pub(crate) struct LivePath {
    /// The camera's main ingest, whose frames now also feed the live main
    /// stream.
    pub main: Arc<dyn CameraIngest>,
    /// The substream's ingest, likewise, when analysis runs its session.
    pub analysed_substream: Option<Arc<dyn CameraIngest>>,
    pub streams: Vec<(StreamKind, Arc<LiveStream>)>,
    muxers: Vec<Arc<tokio::sync::Mutex<LiveMuxer>>>,
    /// A substream nothing else runs: its session is opened for viewers.
    watched_substream: Option<(Arc<dyn CameraIngest>, Arc<LiveStream>)>,
}

impl LivePath {
    /// `analysed` says that analysis reads the substream, which keeps its
    /// session open: the live substream is then always ready. Otherwise it
    /// starts for its first viewer, as the main stream always does.
    pub(crate) fn new(
        cfg: &CameraConfig,
        main: Arc<dyn CameraIngest>,
        substream: Option<Arc<dyn CameraIngest>>,
        analysed: bool,
    ) -> Self {
        let mut path = Self {
            main: main.clone(),
            analysed_substream: None,
            streams: Vec::new(),
            muxers: Vec::new(),
            watched_substream: None,
        };
        path.main = path.tee(cfg, StreamKind::Main, true, main).0;
        if let Some(substream) = substream {
            let (ingest, stream) = path.tee(cfg, StreamKind::Sub, !analysed, substream);
            if analysed {
                path.analysed_substream = Some(ingest);
            } else {
                path.watched_substream = Some((ingest, stream));
            }
        }
        path
    }

    fn tee(
        &mut self,
        cfg: &CameraConfig,
        kind: StreamKind,
        on_demand: bool,
        ingest: Arc<dyn CameraIngest>,
    ) -> (Arc<dyn CameraIngest>, Arc<LiveStream>) {
        let config = LiveConfig {
            part: cfg
                .llhls
                .then(|| Duration::from_secs_f32(cfg.part_duration_seconds)),
            on_demand,
        };
        let (stream, feed, muxer) = live_stream(cfg.id, kind, config);
        self.streams.push((kind, stream.clone()));
        self.muxers.push(Arc::new(tokio::sync::Mutex::new(muxer)));
        (Arc::new(LiveTeeIngest::new(ingest, Arc::new(feed))), stream)
    }

    /// The tasks behind the streams, each able to be made again after it
    /// died.
    pub(crate) fn tasks(&self, cancel: &CancellationToken) -> Vec<(&'static str, LiveTask)> {
        let mut tasks: Vec<(&'static str, LiveTask)> = Vec::new();
        for muxer in &self.muxers {
            let (muxer, cancel) = (muxer.clone(), cancel.clone());
            tasks.push((
                "live-muxer",
                Box::new(move || {
                    let (muxer, cancel) = (muxer.clone(), cancel.clone());
                    Some(Box::pin(async move {
                        muxer.lock().await.run(cancel).await;
                    }))
                }),
            ));
        }
        if let Some((ingest, stream)) = &self.watched_substream {
            let (ingest, stream, cancel) = (ingest.clone(), stream.clone(), cancel.clone());
            tasks.push((
                "live-substream",
                Box::new(move || {
                    Some(Box::pin(run_watched(
                        ingest.clone(),
                        stream.clone(),
                        cancel.clone(),
                    )))
                }),
            ));
        }
        tasks
    }
}

/// Keep `ingest`'s session open while `stream` is watched, and only then.
async fn run_watched(
    ingest: Arc<dyn CameraIngest>,
    stream: Arc<LiveStream>,
    cancel: CancellationToken,
) {
    while cancel
        .run_until_cancelled(stream.until_wanted())
        .await
        .is_some()
    {
        // The frames reach the stream through the ingest's own tee.
        let session = run_substream(
            ingest.clone(),
            SubstreamBackoff::default(),
            cancel.clone(),
            |_| {},
        );
        tokio::select! {
            () = session => {}
            () = stream.until_idle() => {}
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use falcon_core::CameraId;
    use falcon_ingest::{FrameStream, SyntheticCameraIngest};
    use falcon_live::Reload;
    use falcon_media::{StreamError, StreamParameters};
    use testkit::synthetic_camera_config;

    use super::*;

    /// A synthetic camera that counts its open sessions.
    struct Counted {
        inner: SyntheticCameraIngest,
        opened: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl CameraIngest for Counted {
        fn camera_id(&self) -> CameraId {
            self.inner.camera_id()
        }
        async fn start(&self) -> Result<(StreamParameters, FrameStream), StreamError> {
            self.opened.fetch_add(1, Ordering::Relaxed);
            self.inner.start().await
        }
    }

    fn camera(id: CameraId) -> Arc<Counted> {
        Arc::new(Counted {
            inner: SyntheticCameraIngest::new(id)
                .with_keyframe_every(10)
                .with_frame_interval(Duration::from_millis(100)),
            opened: AtomicUsize::new(0),
        })
    }

    /// A substream nothing analyses is opened for its first viewer and
    /// closed after its last; recording never opens a second main session.
    #[tokio::test(start_paused = true)]
    async fn an_unanalysed_substream_is_open_only_while_watched() {
        let cfg = synthetic_camera_config(CameraId::new());
        let (main, sub) = (camera(cfg.id), camera(cfg.id));
        let path = LivePath::new(&cfg, main.clone(), Some(sub.clone()), false);
        assert!(path.analysed_substream.is_none());
        let cancel = CancellationToken::new();
        let tasks: Vec<_> = path
            .tasks(&cancel)
            .into_iter()
            .map(|(_, mut factory)| tokio::spawn(factory().unwrap()))
            .collect();
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(sub.opened.load(Ordering::Relaxed), 0);

        let stream = &path
            .streams
            .iter()
            .find(|(kind, _)| *kind == StreamKind::Sub)
            .unwrap()
            .1;
        for session in 1..=2 {
            let first = stream.media_playlist(None, None).await;
            assert!(matches!(first, Reload::Playlist(_)), "{first:?}");
            assert_eq!(sub.opened.load(Ordering::Relaxed), session);
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert!(!stream.wanted());
        }
        assert_eq!(main.opened.load(Ordering::Relaxed), 0);
        cancel.cancel();
        for task in tasks {
            task.await.unwrap();
        }
    }

    /// Analysis keeps the substream's session open, so its live view is
    /// ready without a wait and shares that one session.
    #[tokio::test]
    async fn an_analysed_substream_is_shared_and_always_on() {
        let cfg = synthetic_camera_config(CameraId::new());
        let path = LivePath::new(&cfg, camera(cfg.id), Some(camera(cfg.id)), true);
        assert!(path.analysed_substream.is_some());
        let wanted = |wanted: StreamKind| {
            let (_, stream) = path.streams.iter().find(|(k, _)| *k == wanted).unwrap();
            stream.wanted()
        };
        assert!(wanted(StreamKind::Sub));
        assert!(!wanted(StreamKind::Main));
        assert_eq!(path.tasks(&CancellationToken::new()).len(), 2);
    }
}

//! A live stream from frames to playlist, all of it in memory.
//!
//! ```text
//! cargo run -p falcon-live --example live_stream
//! ```
//!
//! Three things to see: the feed takes frames without ever waiting, the
//! playlist lists a segment's parts before the segment is complete, and a
//! request for the part it hints at is answered the moment that part exists.
//! The media is synthetic, so the playlist is real but no player shows it.

use std::time::Duration;

use falcon_core::CameraId;
use falcon_ingest::{CameraIngest as _, LiveTeeIngest, SyntheticCameraIngest};
use falcon_live::{LiveConfig, Reload, StreamKind, live_stream};
use futures::StreamExt as _;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let camera_id = CameraId::new();
    let (stream, feed, mut muxer) = live_stream(
        camera_id,
        StreamKind::Sub,
        LiveConfig {
            part: Some(Duration::from_millis(250)),
            on_demand: false,
        },
    );
    tokio::spawn(async move { muxer.run(CancellationToken::new()).await });

    // The tee copies each frame to the feed on its way to whoever drives
    // the ingest: in the server, the recorder.
    let camera = SyntheticCameraIngest::new(camera_id)
        .with_keyframe_every(40)
        .with_frame_interval(Duration::from_millis(50));
    let ingest = LiveTeeIngest::new(std::sync::Arc::new(camera), std::sync::Arc::new(feed));
    let (_, mut frames) = ingest.start().await?;
    tokio::spawn(async move { while frames.next().await.is_some() {} });

    tokio::time::sleep(Duration::from_millis(2600)).await;
    let Reload::Playlist(playlist) = stream.media_playlist(None, None).await else {
        return Err("the stream did not start".into());
    };
    println!("{playlist}");

    let hinted = playlist
        .split_once("PRELOAD-HINT:TYPE=PART,URI=\"parts/")
        .and_then(|(_, rest)| rest.split_once(".m4s"))
        .and_then(|(part, _)| part.split_once('.'))
        .ok_or("no preload hint")?;
    let asked = std::time::Instant::now();
    let part = stream.part(hinted.0.parse()?, hinted.1.parse()?).await;
    println!(
        "the hinted part: {} bytes, {} ms after asking for it",
        part.ok_or("the hinted part never came")?.len(),
        asked.elapsed().as_millis()
    );
    Ok(())
}

//! The cameras: an encoded clip, a media server, and its publishers.

use std::path::Path;
use std::process::{Child, Command, Stdio};

use super::CLIP_GOP_FRAMES;

/// Clip length; long enough that loop points are rare in a window.
const CLIP_SECONDS: u32 = 60;

pub(super) const CLIP_FPS: u32 = 15;

/// Kills its children on drop, so a failed run leaves no publishers behind.
pub(super) struct Fleet(pub(super) Vec<Child>);

impl Drop for Fleet {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(super) fn require(tool: &str) -> Result<(), String> {
    Command::new(tool)
        .arg(if tool == "mediamtx" { "--help" } else { "-V" })
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|_| ())
        .map_err(|e| format!("`{tool}` is required on PATH: {e}"))
}

/// A static scene with one moving box, so motion regions stay small, the
/// way a real yard looks.
pub(super) fn encode_clip(path: &Path, width: u32, height: u32) -> Result<(), String> {
    let (bw, bh) = (width / 10, height / 3);
    let graph = format!(
        "color=c=0x406040:s={width}x{height}:r={CLIP_FPS}[bg];\
         color=c=white:s={bw}x{bh}:r={CLIP_FPS}[box];\
         [bg][box]overlay=x='mod(t*{speed},{range})':y={y}:shortest=1",
        speed = width / 8,
        range = width - bw,
        y = height / 3,
    );
    let status = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-filter_complex", &graph])
        .args(["-t", &CLIP_SECONDS.to_string()])
        .args(["-c:v", "libx264", "-preset", "veryfast", "-bf", "0"])
        .args(["-g", &CLIP_GOP_FRAMES.to_string(), "-pix_fmt", "yuv420p"])
        .arg(path)
        .status()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| format!("ffmpeg failed to encode {}", path.display()))
}

pub(super) fn start_mediamtx(dir: &Path, port: u16) -> Result<Child, String> {
    let config = dir.join("mediamtx.yml");
    std::fs::write(
        &config,
        format!(
            "logLevel: error\nrtspAddress: 127.0.0.1:{port}\nrtspTransports: [tcp]\n\
             rtmp: no\nhls: no\nwebrtc: no\nsrt: no\nmoq: no\napi: no\n\
             paths:\n  all_others:\n"
        ),
    )
    .map_err(|e| format!("write mediamtx.yml: {e}"))?;
    let log = std::fs::File::create(dir.join("mediamtx.log"))
        .map_err(|e| format!("create mediamtx.log: {e}"))?;
    Command::new("mediamtx")
        .arg(&config)
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .map_err(|e| format!("start mediamtx: {e}"))
}

pub(super) fn publish(clip: &Path, url: &str) -> Result<Child, String> {
    Command::new("ffmpeg")
        .args(["-loglevel", "error", "-re", "-stream_loop", "-1", "-i"])
        .arg(clip)
        .args(["-c", "copy", "-f", "rtsp", "-rtsp_transport", "tcp", url])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("start publisher {url}: {e}"))
}

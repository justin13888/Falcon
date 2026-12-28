//! `falcon cameras coverage`: how much of a time range was recorded.
//!
//! It adds up the stored segments themselves, not Falcon's own report of its
//! health, so it can judge an installation whose health report is wrong.

use clap::Args;
use eyre::{Result, bail, ensure, eyre};
use falcon_client::types::Camera;
use falcon_client::{Client, DateTime, PlaybackTimelineParams, PlaybackTimelineParamsRequired};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use super::api::{PAGE, body, print_json, print_table, printable};
use super::cameras::{all, find};

/// Which footage `falcon cameras coverage` measures.
#[derive(Debug, Args)]
pub struct CoverageArgs {
    /// The camera, or without it every camera the caller may see.
    #[arg(value_name = "CAMERA")]
    pub camera: Option<String>,

    /// Start of the range. Without it, `--hours` before its end. Time before
    /// a camera was added is left out.
    #[arg(long, value_name = "TIME", conflicts_with = "hours")]
    pub from: Option<Timestamp>,

    /// End of the range. Without it two minutes ago, since the newest footage
    /// may not be stored yet.
    #[arg(long, value_name = "TIME")]
    pub to: Option<Timestamp>,

    /// The length of the range in hours.
    #[arg(long, default_value_t = 24, value_parser = clap::value_parser!(u32).range(1..=87_600))]
    pub hours: u32,

    /// Fail when a camera has less than this percentage of the range.
    #[arg(long, value_name = "PERCENT", value_parser = percentage)]
    pub min: Option<f64>,
}

fn percentage(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(value) if (0.0..=100.0).contains(&value) => Ok(value),
        _ => Err("not a percentage between 0 and 100".into()),
    }
}

/// Footage recorded up to here is surely stored.
const SETTLED: SignedDuration = SignedDuration::from_mins(2);

/// No segment is longer than this: a camera's setting ends at a minute. The server lists segments by their start,
/// so asking from this much earlier finds the one running at `from`.
const LONGEST_SEGMENT: SignedDuration = SignedDuration::from_mins(2);

/// A hole longer than this is listed. Shorter ones come from rounding, and
/// still count against the percentage.
const LISTED: SignedDuration = SignedDuration::from_secs(1);

/// A time without footage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Gap {
    pub(super) from: Timestamp,
    pub(super) to: Timestamp,
}

/// What a camera has of the time it should have recorded.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Coverage {
    pub(super) from: Timestamp,
    pub(super) to: Timestamp,
    pub(super) recorded_seconds: f64,
    pub(super) percent: f64,
    /// The holes longer than a second.
    pub(super) gaps: Vec<Gap>,
}

/// One camera's line of the answer.
#[derive(Debug, Serialize)]
struct Line {
    camera_id: String,
    camera: String,
    /// Absent when the camera was added after the range.
    #[serde(flatten)]
    coverage: Option<Coverage>,
}

pub(super) async fn run(client: &Client, args: CoverageArgs, json: bool) -> Result<()> {
    let to = args.to.unwrap_or(Timestamp::now().checked_sub(SETTLED)?);
    let from = match args.from {
        Some(from) => from,
        None => to.checked_sub(SignedDuration::from_hours(args.hours.into()))?,
    };
    ensure!(from < to, "the range is empty: --from must be before --to");

    let cameras = match &args.camera {
        Some(camera) => vec![find(client, camera).await?],
        None => all(client).await?,
    };
    ensure!(!cameras.is_empty(), "there are no cameras to measure");
    let mut lines = Vec::with_capacity(cameras.len());
    for camera in cameras {
        lines.push(Line {
            coverage: measure(client, &camera, from, to).await?,
            camera_id: camera.id.to_string(),
            camera: camera.name,
        });
    }

    if json {
        print_json(&lines)?;
    } else {
        print(&lines);
    }
    verdict(&lines, args.min)
}

/// Refuse when a camera has less than `min` percent, or nothing to measure.
fn verdict(lines: &[Line], min: Option<f64>) -> Result<()> {
    let Some(min) = min else { return Ok(()) };
    let short: Vec<String> = lines
        .iter()
        .filter(|l| l.coverage.as_ref().is_none_or(|c| c.percent < min))
        .map(|l| printable(&l.camera))
        .collect();
    if !short.is_empty() {
        bail!("less than {min}% was recorded by: {}", short.join(", "));
    }
    Ok(())
}

fn print(lines: &[Line]) {
    print_table(
        ["CAMERA", "RECORDED", "GAPS", "LONGEST"],
        lines.iter().map(|line| {
            let Some(c) = &line.coverage else {
                return [
                    line.camera.clone(),
                    "added later".into(),
                    String::new(),
                    String::new(),
                ];
            };
            let longest = c.gaps.iter().map(Gap::length).max();
            [
                line.camera.clone(),
                floored(c.percent),
                c.gaps.len().to_string(),
                longest.map(|l| format!("{l:#}")).unwrap_or_default(),
            ]
        }),
    );
    let gaps = lines.iter().flat_map(|line| {
        let gaps = line.coverage.iter().flat_map(|c| &c.gaps);
        gaps.map(|gap| {
            [
                line.camera.clone(),
                gap.from.to_string(),
                gap.to.to_string(),
                format!("{:#}", gap.length()),
            ]
        })
    });
    let mut gaps = gaps.peekable();
    if gaps.peek().is_some() {
        println!();
        print_table(["CAMERA", "GAP FROM", "TO", "LENGTH"], gaps);
    }
}

/// `percent` rounded down, so that 100% is printed for nothing less.
pub(super) fn floored(percent: f64) -> String {
    format!("{:.3}%", (percent * 1000.0).floor() / 1000.0)
}

impl Gap {
    /// In whole milliseconds, which is as fine as a segment's length is known.
    fn length(&self) -> SignedDuration {
        let length = self.to.duration_since(self.from);
        SignedDuration::from_millis(i64::try_from(length.as_millis()).unwrap_or(i64::MAX))
    }
}

/// What `camera` recorded of `[from, to)`, or nothing when it was added later.
pub(super) async fn measure(
    client: &Client,
    camera: &Camera,
    from: Timestamp,
    to: Timestamp,
) -> Result<Option<Coverage>> {
    let from = from.max(timestamp(&camera.created_at)?);
    if from >= to {
        return Ok(None);
    }
    let mut spans = Vec::new();
    // Each page starts at the last segment of the one before. An offset would
    // skip footage when old segments are deleted between two pages.
    let mut cursor = from.checked_sub(LONGEST_SEGMENT)?;
    loop {
        let params = PlaybackTimelineParams::from(PlaybackTimelineParamsRequired {
            from: cursor.into(),
            to: to.into(),
        })
        .limit(PAGE);
        let page = body(client.playback_timeline(camera.id, params).await)?;
        let mut newest = cursor;
        for segment in page.recordings.iter().flat_map(|r| &r.segments) {
            let start = timestamp(&segment.started_at)?;
            newest = newest.max(start);
            spans.push((start, end(start, segment.duration_seconds)));
        }
        if !page.has_more {
            break;
        }
        ensure!(
            newest > cursor,
            "the server repeats the footage of '{}' from {cursor}",
            printable(&camera.name)
        );
        cursor = newest;
    }
    Ok(Some(coverage(from, to, spans)))
}

/// Where a segment ends. A length that makes no sense counts as none.
fn end(start: Timestamp, seconds: f64) -> Timestamp {
    SignedDuration::try_from_secs_f64(seconds)
        .ok()
        .filter(SignedDuration::is_positive)
        .and_then(|length| start.checked_add(length).ok())
        .unwrap_or(start)
}

/// How much of `[from, to)` the `spans` cover, counting an overlap once.
pub(super) fn coverage(
    from: Timestamp,
    to: Timestamp,
    mut spans: Vec<(Timestamp, Timestamp)>,
) -> Coverage {
    spans.sort_unstable();
    let mut gaps = Vec::new();
    let mut missing = SignedDuration::ZERO;
    let mut covered = from;
    for (start, end) in spans.into_iter().chain([(to, to)]) {
        let start = start.min(to);
        if start > covered {
            let hole = start.duration_since(covered);
            missing += hole;
            if hole > LISTED {
                gaps.push(Gap {
                    from: covered,
                    to: start,
                });
            }
        }
        covered = covered.max(end.min(to));
    }
    let expected = to.duration_since(from);
    let recorded = expected - missing;
    Coverage {
        from,
        to,
        recorded_seconds: recorded.as_secs_f64(),
        percent: 100.0 * recorded.as_secs_f64() / expected.as_secs_f64(),
        gaps,
    }
}

fn timestamp(time: &DateTime) -> Result<Timestamp> {
    time.to_timestamp()
        .map_err(|e| eyre!("the server sent a time that cannot be read: {e}"))
}

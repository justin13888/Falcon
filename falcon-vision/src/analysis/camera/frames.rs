//! A decoded frame's path: regions, inference, tracks.

use jiff::Timestamp;
use metrics::{counter, histogram};
use tokio::sync::oneshot;
use tracing::{debug, warn};

use super::CameraAnalyzer;
use super::state::{Inflight, State};
use crate::analysis::device_motion::UnitPlan;
use crate::analysis::faces::Moment;
use crate::analysis::frame::{PixelRect, YuvFrame};
use crate::analysis::inference::{InferenceError, InferenceOutcome, RegionCrop};
use crate::analysis::regions::{RegionTargets, full_frame_tiles};
use crate::analysis::review::{ReviewFootage, SeenObject};
use crate::analysis::stills::Sighting;
use crate::analysis::tracker::TrackEvent;

impl CameraAnalyzer {
    pub(super) fn on_frame(
        &self,
        state: &mut State,
        frame: YuvFrame,
        received_at: Timestamp,
        plan: UnitPlan,
    ) {
        counter!("falcon_vision_frames_analysed_total").increment(1);
        // Masked pixels are gone before motion, inference and face crops
        // read the frame (adr/0038).
        let frame = state.masks.apply(frame);
        state.stills.frame(&frame, received_at);
        // A background left stale while luma was not running would report
        // the whole gap as motion, so it is re-learnt.
        if plan.luma && !state.luma_live {
            state.regions.reset();
        }
        state.luma_live = plan.luma;
        let (width, height) = (frame.width(), frame.height());
        let mut motion = if plan.luma {
            let masked = state.masks.union_for(width, height);
            let resets = state.regions.lightswitch_resets();
            let motion = state.regions.detect_masked(&frame, masked.as_deref());
            if state.regions.lightswitch_resets() > resets {
                debug!(camera_id = %self.camera_id,
                    "lighting change; the motion background starts over");
                counter!("falcon_vision_motion_lightswitch_resets_total",
                    "camera" => self.camera_id.to_string())
                .increment(1);
            }
            motion
        } else {
            Vec::new()
        };
        // A device's motion counts as the whole frame's: it does not say
        // where it was.
        let motion_area = match (motion.is_empty(), plan.tiles) {
            (true, true) => 1.0,
            (true, false) => 0.0,
            (false, _) => state.regions.motion_area(),
        };
        state.activity.frame(received_at, motion_area);
        let regions = if motion.is_empty() && plan.tiles {
            motion = vec![PixelRect::new(0, 0, width, height)];
            full_frame_tiles(
                width,
                height,
                self.scheduler.input_size(),
                self.config.regions.max_regions,
            )
        } else {
            let looks = state.tracker.looks(&motion);
            let targets = RegionTargets {
                tracks: &looks.now,
                motion: &motion,
                rechecks: &looks.rechecks,
            };
            state.regions.regions(&targets, width, height)
        };
        if regions.is_empty() {
            return;
        }
        if state.inflight.is_some() {
            counter!("falcon_vision_frames_shed_total").increment(1);
            return;
        }
        let crops: Vec<RegionCrop> = regions
            .into_iter()
            .map(|rect| RegionCrop::cut(&frame, rect))
            .collect();
        let rx = self.scheduler.submit(self.camera_id, crops);
        state.inflight = Some(Inflight {
            rx,
            frame,
            motion,
            received_at,
        });
    }

    pub(super) async fn on_inferred(
        &self,
        state: &mut State,
        inflight: Inflight,
        result: Result<Result<InferenceOutcome, InferenceError>, oneshot::error::RecvError>,
    ) {
        // A request that failed late was as slow as one that answered late.
        let lag = self.lag_since(inflight.received_at);
        state.shedder.observe(lag);
        let outcome = match result {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(e)) => {
                debug!(camera_id = %self.camera_id, error = %e, "inference request ended");
                return;
            }
            Err(_) => return,
        };
        if let Some(meter) = &self.meter {
            meter.inferred(outcome.latency);
        }
        histogram!("falcon_vision_analysis_lag_seconds").record(lag.as_secs_f64());
        let pts = inflight.frame.pts();
        let events = state
            .tracker
            .update(pts, &outcome.covered, &outcome.detections);
        // Every confirmed object matched in this frame has its zones
        // evaluated, active or not: a still one keeps loitering (adr/0038).
        // This runs before newly confirmed tracks are reported, so their
        // detections name the item they join.
        let (width, height) = (inflight.frame.width(), inflight.frame.height());
        let seen: Vec<SeenObject> = state
            .tracker
            .sightings(pts, &inflight.motion)
            .map(|(t, active)| SeenObject {
                track_id: t.id,
                label: t.label.clone(),
                score: t.confidence,
                zones: state.zones.evaluate(t, width, height, pts),
                active,
            })
            .collect();
        for object in seen.iter().filter(|o| o.active) {
            state.activity.object(inflight.received_at, &object.label);
        }
        let (recording_id, segment_id) = state.emitter.footage(&self.outputs);
        let changed = state.review.observe(
            self.outputs.clock.now(),
            &seen,
            ReviewFootage {
                recording_id,
                segment_id,
            },
        );
        let review_item_id = state.review.current();
        state.stills.observe(
            &changed,
            review_item_id,
            (&inflight.frame, inflight.received_at),
            state
                .tracker
                .sightings(pts, &inflight.motion)
                .map(|(track, active)| Sighting {
                    track,
                    active,
                    score: state.tracker.last_score(track),
                }),
        );
        self.write_reviews(state, changed).await;
        for event in events {
            match event {
                TrackEvent::Confirmed(track) => {
                    if let Err(e) = state
                        .emitter
                        .track_confirmed(&self.outputs, &track, review_item_id)
                        .await
                    {
                        warn!(camera_id = %self.camera_id, error = %e, "detection not recorded");
                    }
                }
                TrackEvent::Lost(track) => {
                    state.faces.lost(track.id);
                    state.plates.lost(track.id);
                    state.zones.forget(track.id);
                    state.review.forget(track.id);
                }
            }
        }
        let people = state
            .tracker
            .tracks()
            .iter()
            .filter(|t| t.confirmed && t.label == "person" && t.last_seen == pts)
            .map(|t| (t.id, t.bbox));
        let moment = Moment {
            at: self.outputs.clock.now(),
            recording_id,
            segment_id,
            review_item_id,
        };
        state.faces.offer(&inflight.frame, moment, people);
        let tracked = state
            .tracker
            .tracks()
            .iter()
            .filter(|t| t.confirmed && t.last_seen == pts)
            .map(|t| (t.id, t.label.as_str(), t.bbox));
        state.plates.offer(&inflight.frame, moment, tracked);
    }
}

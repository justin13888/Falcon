//! MQTT publisher ([server/mqtt](../../docs/server/mqtt.md)): bridges the
//! in-process event bus to an external broker for Home Assistant and other
//! automation consumers. QoS 1 (at-least-once — the right trade on lossy
//! links), a retained availability topic backed by a Last Will, and
//! reconnection handled *inside* the task: broker flaps are expected
//! operation, like camera flaps, not process-fatal errors.

use std::sync::Arc;
use std::time::Duration;

use falcon_core::{CameraId, Event, EventBus, EventPayload, MqttConfig};
use futures::StreamExt as _;
use rumqttc::{AsyncClient, Event as MqttEvent, LastWill, MqttOptions, Packet, QoS};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// One message bound for the broker. Pure output of [`map_event`] so the
/// topic/payload contract is unit-testable without a broker.
#[derive(Debug, PartialEq)]
pub(crate) struct MqttMessage {
    pub(crate) topic: String,
    pub(crate) payload: Vec<u8>,
    pub(crate) retained: bool,
}

/// Map a bus event to its MQTT message, if it is externally interesting.
/// `SegmentWritten` is deliberately not published (a ~0.5 Hz/camera firehose
/// with no automation value); `Lagged` is a local diagnostics marker.
pub(crate) fn map_event(prefix: &str, event: &Event) -> Option<MqttMessage> {
    let (suffix, retained, body): (String, bool, serde_json::Value) = match &event.payload {
        EventPayload::DetectionEvent(d) => (
            format!("cameras/{}/detection", d.camera_id),
            false,
            serde_json::json!({
                "id": event.id,
                "at": event.at,
                "camera_id": d.camera_id,
                "label": d.label,
                "confidence": d.confidence,
                "bbox": d.bbox,
            }),
        ),
        EventPayload::FaceMatchEvent(m) => (
            format!("cameras/{}/face_match", m.camera_id),
            false,
            serde_json::json!({
                "id": event.id,
                "at": event.at,
                "camera_id": m.camera_id,
                "identity_id": m.identity_id,
                "identity_name": m.identity_name,
                "similarity": m.similarity,
            }),
        ),
        EventPayload::CameraStateChanged(c) => (
            format!("cameras/{}/state", c.camera_id),
            true, // late subscribers must see current camera state
            serde_json::json!({
                "at": event.at,
                "camera_id": c.camera_id,
                "state": c.state,
                "detail": c.detail,
            }),
        ),
        EventPayload::AudioEvent(a) => (
            format!("cameras/{}/audio_event", a.camera_id),
            false,
            serde_json::json!({
                "id": event.id,
                "at": event.at,
                "camera_id": a.camera_id,
                "label": a.class.as_str(),
                "confidence": a.confidence,
            }),
        ),
        EventPayload::SystemHealth(h) => (
            format!("health/{}", h.component),
            false,
            serde_json::json!({
                "at": event.at,
                "component": h.component,
                "status": h.status,
                "detail": h.detail,
            }),
        ),
        EventPayload::SegmentWritten(_) | EventPayload::Lagged { .. } => return None,
    };
    Some(MqttMessage {
        topic: format!("{prefix}/{suffix}"),
        payload: serde_json::to_vec(&body).ok()?,
        retained,
    })
}

/// The retained availability topic (`online`/`offline`), also the Last Will.
pub(crate) fn availability_topic(prefix: &str) -> String {
    format!("{prefix}/availability")
}

/// Seconds after which Home Assistant flips the motion/person binary sensors
/// back OFF (`off_delay` in the discovery payload); Falcon only ever
/// publishes ON edges, one per detection event.
pub(crate) const HA_OFF_DELAY_SECONDS: u32 = 30;

/// Retained Home Assistant MQTT-discovery configs, published on every
/// connect when `mqtt.ha_discovery` ([server/mqtt](../../docs/server/mqtt.md)):
/// per camera a `motion` binary sensor (any detection), a `person` binary
/// sensor (label == "person"), a camera-state sensor, and — only when
/// `audio_enabled` (the `audio.enabled` config key) — a `sound` binary
/// sensor, all grouped under one HA device per camera and gated on the
/// availability topic. The sound entity is audio-gated because a disabled
/// subsystem must not leave a permanently-off entity in the operator's HA
/// device (server/mqtt.md).
///
/// Live view deliberately does **not** ride MQTT: discovery cannot carry a
/// stream URL, so the HLS integration is documented HA YAML instead.
pub(crate) fn ha_discovery_messages(
    cfg: &MqttConfig,
    cameras: &[(falcon_core::CameraId, String)],
    audio_enabled: bool,
) -> Vec<MqttMessage> {
    let prefix = &cfg.topic_prefix;
    let ha = &cfg.ha_discovery_prefix;
    let mut messages = Vec::with_capacity(cameras.len() * 4);
    for (id, name) in cameras {
        let device = serde_json::json!({
            "identifiers": [format!("falcon_{id}")],
            "name": name,
            "manufacturer": "Falcon",
        });
        let availability = availability_topic(prefix);
        let mut entries = vec![
            (
                format!("{ha}/binary_sensor/falcon_{id}/motion/config"),
                serde_json::json!({
                    "name": "Motion",
                    "unique_id": format!("falcon_{id}_motion"),
                    "device_class": "motion",
                    "state_topic": format!("{prefix}/cameras/{id}/motion/state"),
                    "off_delay": HA_OFF_DELAY_SECONDS,
                    "availability_topic": availability,
                    "device": device,
                }),
            ),
            (
                format!("{ha}/binary_sensor/falcon_{id}/person/config"),
                serde_json::json!({
                    "name": "Person",
                    "unique_id": format!("falcon_{id}_person"),
                    "device_class": "occupancy",
                    "state_topic": format!("{prefix}/cameras/{id}/person/state"),
                    "off_delay": HA_OFF_DELAY_SECONDS,
                    "availability_topic": availability,
                    "device": device,
                }),
            ),
            (
                format!("{ha}/sensor/falcon_{id}/state/config"),
                serde_json::json!({
                    "name": "Camera state",
                    "unique_id": format!("falcon_{id}_state"),
                    "state_topic": format!("{prefix}/cameras/{id}/state"),
                    "value_template": "{{ value_json.state }}",
                    "availability_topic": availability,
                    "device": device,
                }),
            ),
        ];
        if audio_enabled {
            entries.push((
                format!("{ha}/binary_sensor/falcon_{id}/sound/config"),
                serde_json::json!({
                    "name": "Sound",
                    "unique_id": format!("falcon_{id}_sound"),
                    "device_class": "sound",
                    "state_topic": format!("{prefix}/cameras/{id}/sound/state"),
                    "off_delay": HA_OFF_DELAY_SECONDS,
                    "availability_topic": availability,
                    "device": device,
                }),
            ));
        }
        for (topic, body) in entries {
            if let Ok(payload) = serde_json::to_vec(&body) {
                messages.push(MqttMessage {
                    topic,
                    payload,
                    retained: true,
                });
            }
        }
    }
    messages
}

/// Clear a removed camera's retained Home Assistant discovery configs: an
/// empty retained payload on each config topic deletes the broker's retained
/// message, so HA drops the device instead of showing a ghost camera forever
/// ([server/mqtt](../../docs/server/mqtt.md) A3, runtime camera lifecycle).
pub(crate) fn ha_discovery_clear_messages(
    cfg: &MqttConfig,
    camera_id: CameraId,
) -> Vec<MqttMessage> {
    let ha = &cfg.ha_discovery_prefix;
    // The sound config topic is cleared unconditionally: a previous run may
    // have had `audio.enabled = true`, and clearing a never-set retained
    // topic is a broker no-op.
    [
        format!("{ha}/binary_sensor/falcon_{camera_id}/motion/config"),
        format!("{ha}/binary_sensor/falcon_{camera_id}/person/config"),
        format!("{ha}/sensor/falcon_{camera_id}/state/config"),
        format!("{ha}/binary_sensor/falcon_{camera_id}/sound/config"),
    ]
    .into_iter()
    .map(|topic| MqttMessage {
        topic,
        payload: Vec::new(),
        retained: true,
    })
    .collect()
}

/// Clear a removed camera's retained state topic. Without this, a deleted
/// camera would show its last state (`disabled`) to every late subscriber
/// forever — the retained-state contract only makes sense for cameras that
/// still exist.
pub(crate) fn retained_state_clear_message(prefix: &str, camera_id: CameraId) -> MqttMessage {
    MqttMessage {
        topic: format!("{prefix}/cameras/{camera_id}/state"),
        payload: Vec::new(),
        retained: true,
    }
}

/// Camera ids present in `old` but absent from `new` — the removals a
/// camera-set change carries.
pub(crate) fn removed_camera_ids(
    old: &[(CameraId, String)],
    new: &[(CameraId, String)],
) -> Vec<CameraId> {
    old.iter()
        .filter(|(id, _)| !new.iter().any(|(nid, _)| nid == id))
        .map(|(id, _)| *id)
        .collect()
}

/// ON edges for the Home Assistant binary sensors: every detection trips
/// `motion`; a `person` label additionally trips `person`; every audio
/// event trips `sound`. OFF is HA's job (`off_delay`).
pub(crate) fn ha_state_messages(prefix: &str, event: &Event) -> Vec<MqttMessage> {
    match &event.payload {
        EventPayload::DetectionEvent(d) => {
            let mut messages = vec![MqttMessage {
                topic: format!("{prefix}/cameras/{}/motion/state", d.camera_id),
                payload: b"ON".to_vec(),
                retained: false,
            }];
            if d.label == "person" {
                messages.push(MqttMessage {
                    topic: format!("{prefix}/cameras/{}/person/state", d.camera_id),
                    payload: b"ON".to_vec(),
                    retained: false,
                });
            }
            messages
        }
        // Sound ON edge (server/mqtt.md): the analyzer only publishes
        // events above `audio.confidence_threshold`, and with
        // `audio.enabled = false` no `AudioEvent` ever reaches the bus, so
        // the pinned "topics only when audio.enabled" rule is structural.
        EventPayload::AudioEvent(a) => vec![MqttMessage {
            topic: format!("{prefix}/cameras/{}/sound/state", a.camera_id),
            payload: b"ON".to_vec(),
            retained: false,
        }],
        _ => Vec::new(),
    }
}

/// Every message a single bus event produces: the structured topic from
/// [`map_event`] plus the Home Assistant binary-sensor ON edges from
/// [`ha_state_messages`]. Pure so the emission contract (which topics fire
/// for which event, under which config) is golden-testable without a broker.
pub(crate) fn outgoing_messages(cfg: &MqttConfig, event: &Event) -> Vec<MqttMessage> {
    let mut outgoing = Vec::new();
    if let Some(msg) = map_event(&cfg.topic_prefix, event) {
        outgoing.push(msg);
    }
    // Unconditional by contract (docs/server/mqtt.md topic table):
    // `mqtt.ha_discovery` gates only the retained discovery configs, never
    // the ON-edge state topics — hand-written HA YAML and non-HA automations
    // consume these too.
    outgoing.extend(ha_state_messages(&cfg.topic_prefix, event));
    outgoing
}

/// Enqueue one message on the client's request channel without ever awaiting:
/// a full (or closed) channel drops the message with a debug log — the pinned
/// backpressure contract (docs/server/mqtt.md). An awaiting send here would
/// suspend the caller's select! loop, stop `eventloop.poll()` from draining
/// the very channel it is waiting on, and wedge the task past cancellation.
fn enqueue(client: &AsyncClient, msg: MqttMessage) {
    if let Err(e) = client.try_publish(msg.topic, QoS::AtLeastOnce, msg.retained, msg.payload) {
        // Channel full/closed: drop the event (the bus is already
        // best-effort — completeness lives in the database, not the bridge).
        debug!(error = %e, "mqtt publish enqueue failed; dropping message");
    }
}

/// What the dedicated eventloop task reports back to the publisher's select
/// loop over a small mpsc: connection established (re-announce availability
/// and discovery), a QoS 1 publish acknowledged (lets the graceful goodbye
/// wait for its flush), or a connection error (connectivity tracking for
/// the teardown path — backoff happens inside the eventloop task).
#[derive(Debug, Clone, Copy)]
enum EventloopStatus {
    ConnAck,
    PubAck,
    ConnError,
}

/// How long the graceful `offline` goodbye may wait for the broker's ack at
/// shutdown. Best-effort: on timeout (or with no live connection at all) the
/// task tears down anyway and the Last Will speaks instead.
const OFFLINE_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// Drive `eventloop.poll()` **exclusively**, reporting status over `status`.
///
/// This runs as its own task because `poll()` is not cancel-safe as a
/// `select!` branch: rumqttc clears its write buffer only after the whole
/// frame is written, so a poll cancelled mid-write (another select arm
/// winning the race) would re-transmit a partial frame on the next poll and
/// corrupt the MQTT stream. Here nothing races the poll — the task either
/// polls or has already broken out of the loop for good, so a cancellation
/// observed between polls (or one that aborts a poll right before teardown)
/// never resumes a torn write.
///
/// Reconnection lives here too: errors log, back off 5 s, and retry; only
/// `stop` ends the task. `try_send` keeps polling free of backpressure —
/// the receiver drains promptly, and a status dropped against a full
/// channel is re-reported by the connection's next round trip.
async fn run_eventloop(
    mut eventloop: rumqttc::EventLoop,
    status: tokio::sync::mpsc::Sender<EventloopStatus>,
    stop: CancellationToken,
) {
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            polled = eventloop.poll() => {
                let report = match polled {
                    Ok(MqttEvent::Incoming(Packet::ConnAck(_))) => {
                        debug!("mqtt connected");
                        Some(EventloopStatus::ConnAck)
                    }
                    Ok(MqttEvent::Incoming(Packet::PubAck(_))) => Some(EventloopStatus::PubAck),
                    Ok(_) => None,
                    Err(e) => {
                        warn!(error = %e, "mqtt connection error; retrying");
                        Some(EventloopStatus::ConnError)
                    }
                };
                let backoff = matches!(report, Some(EventloopStatus::ConnError));
                if let Some(report) = report {
                    let _ = status.try_send(report);
                }
                if backoff {
                    tokio::select! {
                        () = stop.cancelled() => break,
                        () = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                }
            }
        }
    }
}

/// Run the publisher until cancellation. Owns the client and spawns the
/// eventloop into its own task (joined on exit — see [`run_eventloop`] for
/// why polling must not race other select arms); connection errors back off
/// and retry inside that task.
///
/// `cameras` is the **live** camera set ([server/mqtt] A3): the runtime
/// camera registry publishes a fresh `(id, name)` list on every add, rebuild,
/// or removal, and the publisher re-emits the retained HA discovery configs
/// for the new set and clears the retained configs (and state topic) of every
/// removed camera — no restart, no reconnect needed.
pub(crate) async fn run_publisher(
    cfg: MqttConfig,
    password: Option<String>,
    audio_enabled: bool,
    mut cameras: watch::Receiver<Vec<(CameraId, String)>>,
    event_bus: Arc<dyn EventBus>,
    cancel: CancellationToken,
) {
    let (host, port) = match cfg.broker.rsplit_once(':') {
        Some((host, port)) => (host.to_string(), port.parse::<u16>().unwrap_or(1883)),
        None => (cfg.broker.clone(), 1883),
    };
    let mut options = MqttOptions::new(cfg.client_id.clone(), host, port);
    options.set_keep_alive(Duration::from_secs(30));
    options.set_last_will(LastWill::new(
        availability_topic(&cfg.topic_prefix),
        "offline",
        QoS::AtLeastOnce,
        true,
    ));
    if let (Some(user), Some(pass)) = (cfg.username.clone(), password) {
        options.set_credentials(user, pass);
    }
    // Capacity mirrors the ingest channel scale; the eventloop drains it.
    let (client, eventloop) = AsyncClient::new(options, 64);

    // The eventloop task owns polling exclusively (cancel-safety — see
    // `run_eventloop`); it reports ConnAck/PubAck/errors over this channel
    // and is stopped and joined on the way out.
    let eventloop_stop = CancellationToken::new();
    let (status_tx, mut status_rx) = tokio::sync::mpsc::channel::<EventloopStatus>(8);
    let eventloop_task = tokio::spawn(run_eventloop(eventloop, status_tx, eventloop_stop.clone()));

    let mut bus = event_bus.subscribe();
    // Mirror of the last camera set acted on; the diff against a watch
    // update yields the removed cameras whose retained topics get cleared.
    let mut current: Vec<(CameraId, String)> = cameras.borrow().clone();
    // When the sender side drops (registry gone during shutdown) the watch
    // branch is disabled rather than spinning on an error.
    let mut watch_alive = true;
    // Whether the last eventloop status says the broker connection is live —
    // gates the graceful goodbye below (an unreachable broker gets no wait).
    let mut connected = false;
    info!(broker = %cfg.broker, prefix = %cfg.topic_prefix, "mqtt publisher started");
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            // Connection status from the eventloop task.
            status = status_rx.recv() => match status {
                Some(EventloopStatus::ConnAck) => {
                    connected = true;
                    enqueue(
                        &client,
                        MqttMessage {
                            topic: availability_topic(&cfg.topic_prefix),
                            payload: b"online".to_vec(),
                            retained: true,
                        },
                    );
                    // Re-announce HA discovery on every (re)connect so a
                    // restarted broker/HA regains the retained configs.
                    if cfg.ha_discovery {
                        for msg in ha_discovery_messages(&cfg, &current, audio_enabled) {
                            enqueue(&client, msg);
                        }
                    }
                }
                Some(EventloopStatus::PubAck) => {}
                Some(EventloopStatus::ConnError) => connected = false,
                // The eventloop task only exits on stop; defensive.
                None => break,
            },
            // Runtime camera-set change ([server/mqtt] A3): clear retained
            // topics for removed cameras, then re-emit discovery for the new
            // set (covers adds and renames alike).
            changed = cameras.changed(), if watch_alive => match changed {
                Ok(()) => {
                    let new_set = cameras.borrow_and_update().clone();
                    let mut outgoing = Vec::new();
                    for removed in removed_camera_ids(&current, &new_set) {
                        if cfg.ha_discovery {
                            outgoing.extend(ha_discovery_clear_messages(&cfg, removed));
                        }
                        outgoing.push(retained_state_clear_message(&cfg.topic_prefix, removed));
                    }
                    if cfg.ha_discovery {
                        outgoing.extend(ha_discovery_messages(&cfg, &new_set, audio_enabled));
                    }
                    current = new_set;
                    for msg in outgoing {
                        enqueue(&client, msg);
                    }
                }
                Err(_) => watch_alive = false,
            },
            event = bus.next() => match event {
                Some(event) => {
                    for msg in outgoing_messages(&cfg, &event) {
                        enqueue(&client, msg);
                    }
                }
                None => break, // bus closed: process is shutting down
            },
        }
    }
    // Best-effort polite goodbye; the Last Will covers unclean exits. Only
    // attempted while the connection is live: the eventloop task is still
    // polling, so the retained `offline` gets a short window to actually be
    // written and acked (QoS 1) before teardown. The wait ends on the first
    // PubAck seen after the enqueue — with FIFO request handling that is at
    // worst an earlier in-flight ack, which is fine for best-effort — on a
    // connection error, or on the timeout.
    if connected {
        enqueue(
            &client,
            MqttMessage {
                topic: availability_topic(&cfg.topic_prefix),
                payload: b"offline".to_vec(),
                retained: true,
            },
        );
        let deadline = tokio::time::sleep(OFFLINE_FLUSH_TIMEOUT);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                () = &mut deadline => break,
                status = status_rx.recv() => match status {
                    Some(EventloopStatus::PubAck | EventloopStatus::ConnError) | None => break,
                    Some(_) => {}
                },
            }
        }
    }
    eventloop_stop.cancel();
    if let Err(e) = eventloop_task.await {
        warn!(error = %e, "mqtt eventloop task join failed");
    }
    info!("mqtt publisher stopped");
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use chrono::{TimeZone as _, Utc};
    use falcon_core::{
        CameraId, CameraState, CameraStateChangedEvent, DetectionEvent, EventId,
        SegmentWrittenEvent, SystemHealthEvent,
    };

    use super::*;

    fn fixed_event(payload: EventPayload) -> Event {
        Event {
            id: EventId::from_uuid(uuid::Uuid::nil()),
            at: Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap(),
            payload,
        }
    }

    fn camera() -> CameraId {
        CameraId::from_uuid(uuid::Uuid::nil())
    }

    #[test]
    fn detection_event_maps_to_camera_topic() {
        let event = fixed_event(EventPayload::DetectionEvent(DetectionEvent {
            camera_id: camera(),
            recording_id: None,
            segment_id: None,
            label: "person".into(),
            confidence: 0.87,
            bbox: [1.0, 2.0, 3.0, 4.0],
        }));
        let msg = map_event("falcon", &event).unwrap();
        assert_eq!(
            msg.topic,
            "falcon/cameras/00000000-0000-0000-0000-000000000000/detection"
        );
        assert!(!msg.retained);
        // Golden payload: the shape is an external contract (server/mqtt.md).
        let json: serde_json::Value = serde_json::from_slice(&msg.payload).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "id": "00000000-0000-0000-0000-000000000000",
                "at": "2026-01-02T03:04:05Z",
                "camera_id": "00000000-0000-0000-0000-000000000000",
                "label": "person",
                "confidence": 0.87f32,
                "bbox": [1.0, 2.0, 3.0, 4.0],
            })
        );
    }

    #[test]
    fn camera_state_is_retained() {
        let event = fixed_event(EventPayload::CameraStateChanged(CameraStateChangedEvent {
            camera_id: camera(),
            state: CameraState::Healthy,
            detail: None,
        }));
        let msg = map_event("falcon", &event).unwrap();
        assert!(msg.retained, "state must survive for late subscribers");
        let json: serde_json::Value = serde_json::from_slice(&msg.payload).unwrap();
        assert_eq!(json["state"], "healthy");
    }

    #[test]
    fn system_health_maps_per_component() {
        let event = fixed_event(EventPayload::SystemHealth(SystemHealthEvent {
            component: "storage".into(),
            status: falcon_core::HealthStatus::Degraded,
            detail: Some("primary slow".into()),
        }));
        let msg = map_event("falcon", &event).unwrap();
        assert_eq!(msg.topic, "falcon/health/storage");
        let json: serde_json::Value = serde_json::from_slice(&msg.payload).unwrap();
        assert_eq!(json["status"], "degraded");
    }

    #[test]
    fn ha_discovery_configs_are_retained_and_complete() {
        let cfg = MqttConfig::default();
        let msgs = ha_discovery_messages(&cfg, &[(camera(), "Front door".into())], false);
        assert_eq!(
            msgs.len(),
            3,
            "motion + person + state per camera with audio disabled"
        );
        assert!(msgs.iter().all(|m| m.retained));

        // Golden motion config: the shape is Home Assistant's contract.
        let motion = &msgs[0];
        assert_eq!(
            motion.topic,
            "homeassistant/binary_sensor/falcon_00000000-0000-0000-0000-000000000000/motion/config"
        );
        let json: serde_json::Value = serde_json::from_slice(&motion.payload).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "Motion",
                "unique_id": "falcon_00000000-0000-0000-0000-000000000000_motion",
                "device_class": "motion",
                "state_topic": "falcon/cameras/00000000-0000-0000-0000-000000000000/motion/state",
                "off_delay": 30,
                "availability_topic": "falcon/availability",
                "device": {
                    "identifiers": ["falcon_00000000-0000-0000-0000-000000000000"],
                    "name": "Front door",
                    "manufacturer": "Falcon",
                },
            })
        );

        let state: serde_json::Value = serde_json::from_slice(&msgs[2].payload).unwrap();
        assert_eq!(state["value_template"], "{{ value_json.state }}");
    }

    #[test]
    fn person_detection_trips_both_binary_sensors() {
        let event = fixed_event(EventPayload::DetectionEvent(DetectionEvent {
            camera_id: camera(),
            recording_id: None,
            segment_id: None,
            label: "person".into(),
            confidence: 0.9,
            bbox: [0.0; 4],
        }));
        let msgs = ha_state_messages("falcon", &event);
        let topics: Vec<&str> = msgs.iter().map(|m| m.topic.as_str()).collect();
        assert_eq!(
            topics,
            [
                "falcon/cameras/00000000-0000-0000-0000-000000000000/motion/state",
                "falcon/cameras/00000000-0000-0000-0000-000000000000/person/state",
            ]
        );
        assert!(msgs.iter().all(|m| m.payload == b"ON"));

        // A non-person label trips motion only.
        let event = fixed_event(EventPayload::DetectionEvent(DetectionEvent {
            camera_id: camera(),
            recording_id: None,
            segment_id: None,
            label: "dog".into(),
            confidence: 0.9,
            bbox: [0.0; 4],
        }));
        assert_eq!(ha_state_messages("falcon", &event).len(), 1);
    }

    /// S70: clearing a removed camera's discovery is an empty retained
    /// payload on exactly the three config topics discovery created — the
    /// broker deletes the retained message and HA drops the device.
    #[test]
    fn ha_discovery_clear_messages_blank_every_config_topic() {
        let cfg = MqttConfig::default();
        let clear = ha_discovery_clear_messages(&cfg, camera());
        // The clear set covers the audio-enabled discovery set: clearing the
        // sound config even when audio is off is a broker no-op, while NOT
        // clearing it would strand a ghost entity from a previous
        // audio-enabled run.
        let emitted = ha_discovery_messages(&cfg, &[(camera(), "Front door".into())], true);
        assert_eq!(clear.len(), emitted.len(), "one clear per config topic");
        let clear_topics: Vec<&str> = clear.iter().map(|m| m.topic.as_str()).collect();
        let emitted_topics: Vec<&str> = emitted.iter().map(|m| m.topic.as_str()).collect();
        assert_eq!(clear_topics, emitted_topics);
        assert!(clear.iter().all(|m| m.retained && m.payload.is_empty()));
    }

    /// S68 (server/mqtt.md): the audio_event topic and payload shape are an
    /// external contract, golden-tested like the detection mapping.
    #[test]
    fn audio_event_maps_to_camera_topic_with_pinned_payload() {
        let event = fixed_event(EventPayload::AudioEvent(falcon_core::AudioEvent {
            camera_id: camera(),
            recording_id: None,
            segment_id: None,
            class: falcon_core::AudioClass::GlassBreak,
            // Exactly representable in f32 and f64 so the golden compare is
            // byte-stable across serde's float widening.
            confidence: 0.75,
        }));
        let msg = map_event("falcon", &event).unwrap();
        assert_eq!(
            msg.topic,
            "falcon/cameras/00000000-0000-0000-0000-000000000000/audio_event"
        );
        assert!(!msg.retained);
        let json: serde_json::Value = serde_json::from_slice(&msg.payload).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "id": "00000000-0000-0000-0000-000000000000",
                "at": "2026-01-02T03:04:05Z",
                "camera_id": "00000000-0000-0000-0000-000000000000",
                "label": "glass_break",
                "confidence": 0.75f32,
            })
        );
    }

    /// S68: an audio event trips the sound binary sensor's ON edge —
    /// structured topic + sound/state, nothing else.
    #[test]
    fn audio_event_trips_the_sound_binary_sensor() {
        let cfg = MqttConfig::default();
        let event = fixed_event(EventPayload::AudioEvent(falcon_core::AudioEvent {
            camera_id: camera(),
            recording_id: None,
            segment_id: None,
            class: falcon_core::AudioClass::Alarm,
            confidence: 0.8,
        }));
        let msgs = outgoing_messages(&cfg, &event);
        let topics: Vec<&str> = msgs.iter().map(|m| m.topic.as_str()).collect();
        assert_eq!(
            topics,
            [
                "falcon/cameras/00000000-0000-0000-0000-000000000000/audio_event",
                "falcon/cameras/00000000-0000-0000-0000-000000000000/sound/state",
            ]
        );
        assert_eq!(msgs[1].payload, b"ON");
        assert!(!msgs[1].retained);
    }

    /// S68 (server/mqtt.md): the Sound discovery entry exists only when
    /// `audio.enabled = true` — a disabled subsystem must not leave a
    /// permanently-off entity in the operator's HA device. Golden payload.
    #[test]
    fn sound_discovery_entry_is_audio_gated_and_golden() {
        let cfg = MqttConfig::default();
        let with_audio = ha_discovery_messages(&cfg, &[(camera(), "Front door".into())], true);
        assert_eq!(with_audio.len(), 4, "motion + person + state + sound");
        let sound = &with_audio[3];
        assert_eq!(
            sound.topic,
            "homeassistant/binary_sensor/falcon_00000000-0000-0000-0000-000000000000/sound/config"
        );
        assert!(sound.retained);
        let json: serde_json::Value = serde_json::from_slice(&sound.payload).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "Sound",
                "unique_id": "falcon_00000000-0000-0000-0000-000000000000_sound",
                "device_class": "sound",
                "state_topic": "falcon/cameras/00000000-0000-0000-0000-000000000000/sound/state",
                "off_delay": 30,
                "availability_topic": "falcon/availability",
                "device": {
                    "identifiers": ["falcon_00000000-0000-0000-0000-000000000000"],
                    "name": "Front door",
                    "manufacturer": "Falcon",
                },
            })
        );

        let without_audio = ha_discovery_messages(&cfg, &[(camera(), "Front door".into())], false);
        assert!(
            without_audio.iter().all(|m| !m.topic.contains("/sound/")),
            "no sound entity may be advertised while audio is disabled"
        );
    }

    /// S70: the retained state topic of a removed camera is cleared too —
    /// otherwise HA shows the deleted camera as `disabled` forever.
    #[test]
    fn retained_state_clear_targets_the_state_topic() {
        let msg = retained_state_clear_message("falcon", camera());
        assert_eq!(
            msg.topic,
            "falcon/cameras/00000000-0000-0000-0000-000000000000/state"
        );
        assert!(msg.retained);
        assert!(msg.payload.is_empty());
    }

    #[test]
    fn removed_camera_ids_diffs_old_against_new() {
        let a = CameraId::new();
        let b = CameraId::new();
        let c = CameraId::new();
        let old = vec![(a, "a".to_string()), (b, "b".to_string())];
        // b survives (renamed), a is removed, c is added.
        let new = vec![(b, "b-renamed".to_string()), (c, "c".to_string())];
        assert_eq!(removed_camera_ids(&old, &new), vec![a]);
        assert!(removed_camera_ids(&new, &new).is_empty());
    }

    /// docs/server/mqtt.md pins the state-topic table unconditionally:
    /// `{prefix}/cameras/{id}/motion/state` and `.../person/state` fire on
    /// every detection; `mqtt.ha_discovery` gates only the retained discovery
    /// *configs*. A consumer that hand-writes its HA YAML (or any non-HA
    /// automation) must still receive the ON edges with discovery off.
    #[test]
    fn ha_state_topics_emit_with_discovery_disabled() {
        let cfg = MqttConfig {
            ha_discovery: false,
            ..MqttConfig::default()
        };
        let event = fixed_event(EventPayload::DetectionEvent(DetectionEvent {
            camera_id: camera(),
            recording_id: None,
            segment_id: None,
            label: "person".into(),
            confidence: 0.9,
            bbox: [0.0; 4],
        }));
        let topics: Vec<String> = outgoing_messages(&cfg, &event)
            .into_iter()
            .map(|m| m.topic)
            .collect();
        assert_eq!(
            topics,
            [
                "falcon/cameras/00000000-0000-0000-0000-000000000000/detection",
                "falcon/cameras/00000000-0000-0000-0000-000000000000/motion/state",
                "falcon/cameras/00000000-0000-0000-0000-000000000000/person/state",
            ],
            "state topics are pinned unconditionally; only discovery configs are flag-gated"
        );
    }

    /// docs/server/mqtt.md backpressure contract: with the 64-slot client
    /// channel full (no broker draining it), enqueue failure must *drop* the
    /// event — never suspend the select! loop on an awaiting send, which
    /// stops `eventloop.poll()`, prevents the channel from ever draining, and
    /// wedges the task past cancellation (blocking the shutdown drain).
    #[tokio::test(start_paused = true)]
    async fn publisher_honors_cancellation_with_full_publish_queue() {
        use std::sync::Arc;

        use falcon_core::{BroadcastEventBus, EventBus};
        use tokio_util::sync::CancellationToken;

        // Nothing listens here: the eventloop never connects, so the request
        // channel is never drained and >64 mapped messages overfill it.
        let cfg = MqttConfig {
            broker: "127.0.0.1:1".into(),
            ..MqttConfig::default()
        };
        let bus: Arc<dyn EventBus> = BroadcastEventBus::shared(1024);
        let cancel = CancellationToken::new();
        // Keep the sender alive so the camera-set watch arm stays armed —
        // the wedge under test lives in the event-bus arm either way.
        let (_camera_tx, camera_rx) = watch::channel(Vec::new());
        let handle = tokio::spawn(run_publisher(
            cfg,
            None,
            false,
            camera_rx,
            bus.clone(),
            cancel.clone(),
        ));

        // Let the task subscribe before publishing (broadcast subscribers only
        // see events published after subscription).
        tokio::time::sleep(Duration::from_millis(100)).await;
        for _ in 0..200 {
            bus.publish(Event::new(EventPayload::DetectionEvent(DetectionEvent {
                camera_id: camera(),
                recording_id: None,
                segment_id: None,
                label: "dog".into(),
                confidence: 0.9,
                bbox: [0.0; 4],
            })));
        }
        // Ride out several connect-failure backoff windows (virtual time) so
        // the task has drained the bus into the never-draining client channel.
        tokio::time::sleep(Duration::from_secs(30)).await;

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("publisher must honor cancellation promptly with a full publish queue")
            .expect("publisher task panicked");
    }

    #[test]
    fn segments_and_lag_are_not_published() {
        let seg = fixed_event(EventPayload::SegmentWritten(SegmentWrittenEvent {
            camera_id: camera(),
            recording_id: falcon_core::RecordingId::new(),
            segment_id: falcon_core::SegmentId::new(),
            sequence: 1,
            duration_seconds: 2.0,
            size_bytes: 1,
            storage_key: "k".into(),
        }));
        assert!(map_event("falcon", &seg).is_none());
        let lag = fixed_event(EventPayload::Lagged { lost: 3 });
        assert!(map_event("falcon", &lag).is_none());
    }
}

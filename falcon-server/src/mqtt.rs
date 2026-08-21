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
/// sensor (label == "person"), and a camera-state sensor, all grouped under
/// one HA device per camera and gated on the availability topic.
///
/// Live view deliberately does **not** ride MQTT: discovery cannot carry a
/// stream URL, so the HLS integration is documented HA YAML instead.
pub(crate) fn ha_discovery_messages(
    cfg: &MqttConfig,
    cameras: &[(falcon_core::CameraId, String)],
) -> Vec<MqttMessage> {
    let prefix = &cfg.topic_prefix;
    let ha = &cfg.ha_discovery_prefix;
    let mut messages = Vec::with_capacity(cameras.len() * 3);
    for (id, name) in cameras {
        let device = serde_json::json!({
            "identifiers": [format!("falcon_{id}")],
            "name": name,
            "manufacturer": "Falcon",
        });
        let availability = availability_topic(prefix);
        let entries = [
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
    [
        format!("{ha}/binary_sensor/falcon_{camera_id}/motion/config"),
        format!("{ha}/binary_sensor/falcon_{camera_id}/person/config"),
        format!("{ha}/sensor/falcon_{camera_id}/state/config"),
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
/// `motion`; a `person` label additionally trips `person`. OFF is HA's job
/// (`off_delay`).
pub(crate) fn ha_state_messages(prefix: &str, event: &Event) -> Vec<MqttMessage> {
    let EventPayload::DetectionEvent(d) = &event.payload else {
        return Vec::new();
    };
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

/// Run the publisher until cancellation. Owns its client + event loop;
/// connection errors back off and retry inside the task.
///
/// `cameras` is the **live** camera set ([server/mqtt] A3): the runtime
/// camera registry publishes a fresh `(id, name)` list on every add, rebuild,
/// or removal, and the publisher re-emits the retained HA discovery configs
/// for the new set and clears the retained configs (and state topic) of every
/// removed camera — no restart, no reconnect needed.
pub(crate) async fn run_publisher(
    cfg: MqttConfig,
    password: Option<String>,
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
    let (client, mut eventloop) = AsyncClient::new(options, 64);

    let mut bus = event_bus.subscribe();
    // Mirror of the last camera set acted on; the diff against a watch
    // update yields the removed cameras whose retained topics get cleared.
    let mut current: Vec<(CameraId, String)> = cameras.borrow().clone();
    // When the sender side drops (registry gone during shutdown) the watch
    // branch is disabled rather than spinning on an error.
    let mut watch_alive = true;
    info!(broker = %cfg.broker, prefix = %cfg.topic_prefix, "mqtt publisher started");
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            // Drive the connection. Errors mean the broker is unreachable —
            // log, back off, keep recording unaffected.
            polled = eventloop.poll() => match polled {
                Ok(MqttEvent::Incoming(Packet::ConnAck(_))) => {
                    debug!("mqtt connected");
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
                        for msg in ha_discovery_messages(&cfg, &current) {
                            enqueue(&client, msg);
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    warn!(error = %e, "mqtt connection error; retrying");
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        () = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                }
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
                        outgoing.extend(ha_discovery_messages(&cfg, &new_set));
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
    // Best-effort polite goodbye; the Last Will covers unclean exits.
    enqueue(
        &client,
        MqttMessage {
            topic: availability_topic(&cfg.topic_prefix),
            payload: b"offline".to_vec(),
            retained: true,
        },
    );
    info!("mqtt publisher stopped");
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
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
        let msgs = ha_discovery_messages(&cfg, &[(camera(), "Front door".into())]);
        assert_eq!(msgs.len(), 3, "motion + person + state per camera");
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
        let emitted = ha_discovery_messages(&cfg, &[(camera(), "Front door".into())]);
        assert_eq!(clear.len(), emitted.len(), "one clear per config topic");
        let clear_topics: Vec<&str> = clear.iter().map(|m| m.topic.as_str()).collect();
        let emitted_topics: Vec<&str> = emitted.iter().map(|m| m.topic.as_str()).collect();
        assert_eq!(clear_topics, emitted_topics);
        assert!(clear.iter().all(|m| m.retained && m.payload.is_empty()));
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

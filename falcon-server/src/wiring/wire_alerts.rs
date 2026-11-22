//! Alert wiring: the optional MQTT publisher.

use std::sync::Arc;

use falcon_core::{CameraId, EventBus, FalconConfig, GracefulShutdown, spawn_supervised_unit};
use tokio::task::JoinHandle;

/// Start the `mqtt-publisher` task when `[mqtt]` is configured.
pub(super) fn spawn_mqtt(
    config: &FalconConfig,
    camera_set_rx: Option<tokio::sync::watch::Receiver<Vec<(CameraId, String)>>>,
    event_bus: &Arc<dyn EventBus>,
    shutdown: &GracefulShutdown,
) -> Option<JoinHandle<()>> {
    // MQTT publisher ([server/mqtt]): optional, enabled by the `[mqtt]`
    // section. Broker credentials resolve env-indirectly like every other
    // secret; broker flaps are handled inside the task (reconnect + backoff),
    // so only cancellation ends it.
    match (config.mqtt.clone(), camera_set_rx) {
        (Some(mqtt_cfg), Some(cameras_rx)) => {
            let password = mqtt_cfg
                .password_env
                .as_deref()
                .and_then(|var| std::env::var(var).ok());
            let bus = event_bus.clone();
            let cancel = shutdown.child_token();
            Some(spawn_supervised_unit(
                "mqtt-publisher",
                shutdown.clone(),
                falcon_alerts::run_publisher(
                    mqtt_cfg,
                    password,
                    config.audio.enabled,
                    cameras_rx,
                    bus,
                    cancel,
                ),
            ))
        }
        _ => None,
    }
}

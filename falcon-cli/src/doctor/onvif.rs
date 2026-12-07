//! The ONVIF stage: device identity and capabilities through the
//! compatibility probe, then a pull-point subscription held open for a
//! short window, as the server's ONVIF motion source would hold one.

use std::time::Duration;

use falcon_ingest::{OnvifClient, probe_onvif};

use super::observe::{EventsObservation, OnvifObservations, Stage};

/// How long the doctor's subscription is asked to live; it is closed as
/// soon as the window ends.
const SUBSCRIPTION_TERM: Duration = Duration::from_secs(60);
/// Most messages one pull returns.
const PULL_LIMIT: u32 = 64;

/// Probe the device, then its events service for `events_window`.
pub(crate) async fn onvif(
    mut client: OnvifClient,
    events_window: Duration,
) -> Stage<OnvifObservations> {
    let device = match probe_onvif(&mut client).await {
        Ok(device) => device,
        Err(err) => return Stage::failed("onvif_unreachable", err),
    };
    let events = events(&mut client, events_window).await;
    Stage::Done(OnvifObservations { device, events })
}

async fn events(client: &mut OnvifClient, window: Duration) -> Stage<EventsObservation> {
    match client.resolve_service_endpoints().await {
        Ok(caps) if caps.events_xaddr.is_none() => {
            return Stage::failed("onvif_events_unsupported", "");
        }
        Ok(_) => {}
        Err(err) => return Stage::failed("onvif_events_failed", err),
    }
    let subscription = match client
        .create_pull_point_subscription(SUBSCRIPTION_TERM)
        .await
    {
        Ok(subscription) => subscription,
        Err(err) => return Stage::failed("onvif_events_failed", err),
    };
    let pulled = client
        .pull_messages(&subscription, window, PULL_LIMIT)
        .await;
    // Best effort: the device expires the subscription on its own anyway.
    if let Err(err) = client.unsubscribe(&subscription).await {
        tracing::debug!(error = %err, "unsubscribe failed; the subscription will expire");
    }
    match pulled {
        Ok(messages) => Stage::Done(EventsObservation {
            motion_notifications: u32::try_from(messages.len()).unwrap_or(u32::MAX),
        }),
        Err(err) => Stage::failed("onvif_events_failed", err),
    }
}

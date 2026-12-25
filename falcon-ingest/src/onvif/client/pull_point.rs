//! The Events service's pull-point subscription cycle.

use std::time::Duration;

use super::address::check_device_supplied_url;
use super::{OnvifClient, expect_response};
use crate::onvif::error::OnvifError;
use crate::onvif::events::{self, MotionNotification, PullPointSubscription};
use crate::onvif::soap::XmlNode;

impl OnvifClient {
    // -- Events service -----------------------------------------------------

    /// ONVIF Events `CreatePullPointSubscription`: open a device-side event
    /// queue that expires after `initial_termination` unless
    /// [`renew`](Self::renew_subscription) extends it.
    ///
    /// The returned [`PullPointSubscription`] carries its own address —
    /// every later call goes there, not to the Events service URL.
    pub async fn create_pull_point_subscription(
        &self,
        initial_termination: Duration,
    ) -> Result<PullPointSubscription, OnvifError> {
        let body = events::create_pull_point_body(initial_termination);
        let (doc, raw) = self
            .call_raw(
                self.events_url.clone(),
                Some(events::ACTION_CREATE_PULL_POINT),
                None,
                &body,
            )
            .await?;
        let subscription = events::parse_subscription(&doc, &raw)?;
        check_device_supplied_url(
            &subscription.address,
            &self.device_url,
            "subscription address",
        )
        .await?;
        Ok(subscription)
    }

    /// ONVIF Events `PullMessages`: long-poll the subscription for up to
    /// `timeout`, returning at most `limit` messages.
    ///
    /// The device holds the request open until an event arrives or the
    /// timeout expires, so the HTTP budget must exceed `timeout` — the
    /// client raises its own deadline for this call rather than making the
    /// caller reason about both.
    ///
    /// Only motion notifications are returned; a device publishing its whole
    /// topic set to one pull point is normal, and the rest are parsed past.
    pub async fn pull_messages(
        &self,
        subscription: &PullPointSubscription,
        timeout: Duration,
        limit: u32,
    ) -> Result<Vec<MotionNotification>, OnvifError> {
        let body = events::pull_messages_body(timeout, limit);
        let doc = self
            .call_subscription(
                subscription,
                events::ACTION_PULL_MESSAGES,
                &body,
                // Headroom over the device's own long-poll budget so a
                // device that answers exactly on time is not raced by the
                // transport deadline.
                Some(timeout + self.timeout),
            )
            .await?;
        Ok(events::parse_motion_notifications(&doc))
    }

    /// WS-BaseNotification `Renew`: extend the subscription by `termination`.
    pub async fn renew_subscription(
        &self,
        subscription: &PullPointSubscription,
        termination: Duration,
    ) -> Result<events::SubscriptionTerm, OnvifError> {
        let body = events::renew_body(termination);
        let doc = self
            .call_subscription(subscription, events::ACTION_RENEW, &body, None)
            .await?;
        // The renewal's own grant, not the create's: a device is free to cap
        // a renewal shorter than the subscription it first handed out.
        events::parse_renew_term(&doc)
    }

    /// WS-BaseNotification `Unsubscribe`: close the subscription and let the
    /// device release its queue rather than waiting for expiry.
    pub async fn unsubscribe(
        &self,
        subscription: &PullPointSubscription,
    ) -> Result<(), OnvifError> {
        let doc = self
            .call_subscription(
                subscription,
                events::ACTION_UNSUBSCRIBE,
                events::UNSUBSCRIBE_BODY,
                None,
            )
            .await?;
        expect_response(&doc, "UnsubscribeResponse")
    }

    /// A call addressed at a pull-point subscription: WS-Addressing `To` and
    /// `Action` headers, plus the device's own reference parameters echoed
    /// verbatim.
    async fn call_subscription(
        &self,
        subscription: &PullPointSubscription,
        action: &str,
        body: &str,
        deadline: Option<Duration>,
    ) -> Result<XmlNode, OnvifError> {
        let header = events::addressing_header(
            &subscription.address,
            action,
            subscription.reference_parameters.as_deref(),
        );
        self.call_inner(
            subscription.address.clone(),
            Some(header),
            body,
            deadline.unwrap_or(self.timeout),
        )
        .await
        .map(|(doc, _raw)| doc)
    }
}

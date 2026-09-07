//! ONVIF Events, pull-point subscription (namespaces
//! `http://www.onvif.org/ver10/events/wsdl` and the WS-BaseNotification /
//! WS-Addressing dialects it builds on).
//!
//! A pull-point subscription is a device-side queue: `CreatePullPointSubscription`
//! opens it, `PullMessages` long-polls it, `Renew` keeps it from expiring, and
//! `Unsubscribe` closes it. Falcon consumes exactly one thing from that queue —
//! whether the device currently sees motion — because that is the one signal it
//! has a consumer for ([stream/recording.md] "ONVIF-triggered force-open").
//! Everything else the device publishes (tampering, storage, relay outputs) is
//! parsed past, not modelled: an unconsumed event type is speculation, and
//! stream/onvif.md D6 was explicit that the shelf gets stocked only when
//! something is there to eat.
//!
//! Two topics carry motion in Profile S devices, and both are accepted
//! because vendors split roughly evenly between them:
//! `tns1:RuleEngine/CellMotionDetector/Motion` (data item `IsMotion`) and
//! `tns1:VideoSource/MotionAlarm` (data item `State`).

use std::time::Duration;

use chrono::{DateTime, Utc};
use url::Url;

use super::error::OnvifError;
use super::soap::{XmlNode, xml_escape, xsd_duration};

/// WS-Addressing action for `CreatePullPointSubscription`.
pub(crate) const ACTION_CREATE_PULL_POINT: &str =
    "http://www.onvif.org/ver10/events/wsdl/EventPortType/CreatePullPointSubscriptionRequest";
/// WS-Addressing action for `PullMessages`.
pub(crate) const ACTION_PULL_MESSAGES: &str =
    "http://www.onvif.org/ver10/events/wsdl/PullPointSubscription/PullMessagesRequest";
/// WS-Addressing action for `Renew`.
pub(crate) const ACTION_RENEW: &str =
    "http://docs.oasis-open.org/wsn/bw-2/SubscriptionManager/RenewRequest";
/// WS-Addressing action for `Unsubscribe`.
pub(crate) const ACTION_UNSUBSCRIBE: &str =
    "http://docs.oasis-open.org/wsn/bw-2/SubscriptionManager/UnsubscribeRequest";

/// A live pull-point subscription on one device.
///
/// `address` is the endpoint every subsequent `PullMessages`/`Renew`/
/// `Unsubscribe` is POSTed to — devices hand back a *different* URL from the
/// events service, commonly carrying the subscription identity in its path or
/// query. `reference_parameters` is the raw XML the device asked to have
/// echoed in the SOAP header of those calls; it is captured and replayed
/// **verbatim from the response bytes** rather than re-serialized from the
/// parsed tree, because the parsed tree keeps local names only (D2) and a
/// re-serialized parameter would lose the namespace binding the device
/// matches on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullPointSubscription {
    /// `SubscriptionReference/Address` — where the follow-up calls go.
    pub address: Url,
    /// Raw inner XML of `SubscriptionReference/ReferenceParameters`, echoed
    /// verbatim into later request headers. `None` when the device sent none.
    pub reference_parameters: Option<String>,
    /// `TerminationTime`, when the device reported a parseable one. Drives
    /// renewal scheduling; absent means "renew on the caller's own cadence".
    pub termination_time: Option<DateTime<Utc>>,
    /// `CurrentTime` — the device's own clock at the moment it stamped
    /// `termination_time`. WS-BaseNotification carries it precisely so the
    /// remaining term can be measured as `termination - current` on the
    /// device's clock rather than against ours: surveillance hardware
    /// routinely runs without a working RTC or NTP, and a camera hours off
    /// would otherwise look like it granted a term already expired.
    pub current_time: Option<DateTime<Utc>>,
}

/// What a device granted, from a `CreatePullPointSubscription` or a `Renew`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SubscriptionTerm {
    /// `TerminationTime`, if the device reported a parseable one.
    pub termination_time: Option<DateTime<Utc>>,
    /// `CurrentTime`, if the device reported a parseable one.
    pub current_time: Option<DateTime<Utc>>,
}

impl SubscriptionTerm {
    /// How long the grant runs, measured on whichever clock is coherent.
    ///
    /// `termination - current` when the device stamped both, so its own skew
    /// cancels. Falling back to our clock when it did not, and to `None` when
    /// it named no termination at all.
    #[must_use]
    pub fn remaining(&self) -> Option<Duration> {
        let until = self.termination_time?;
        let from = self.current_time.unwrap_or_else(Utc::now);
        (until - from).to_std().ok()
    }
}

/// Parse the times out of a response that grants or extends a subscription.
fn parse_term(node: &XmlNode) -> SubscriptionTerm {
    let at = |name: &str| {
        node.find(name)
            .map(XmlNode::text)
            .filter(|text| !text.is_empty())
            .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
            .map(|dt| dt.with_timezone(&Utc))
    };
    SubscriptionTerm {
        termination_time: at("TerminationTime"),
        current_time: at("CurrentTime"),
    }
}

/// The term a `RenewResponse` grants. A device may cap a renewal shorter than
/// the original subscription, so this is read on every renewal rather than
/// assumed constant from the create.
pub(crate) fn parse_renew_term(doc: &XmlNode) -> Result<SubscriptionTerm, OnvifError> {
    Ok(parse_term(doc.require("RenewResponse")?))
}

/// One motion notification pulled from the device's queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MotionNotification {
    /// The `wsnt:Topic` text as the device wrote it, prefix and all.
    pub topic: String,
    /// Whether the device is reporting motion *starting* (`true`) or
    /// *ending* (`false`). Both edges are carried: a device that only ever
    /// said "motion" would leave the consumer unable to tell a 1-second
    /// event from a 10-minute one.
    pub active: bool,
    /// `tt:Message`'s `UtcTime` attribute, when parseable.
    pub utc_time: Option<DateTime<Utc>>,
}

/// Request body for `CreatePullPointSubscription`.
pub(crate) fn create_pull_point_body(initial_termination: Duration) -> String {
    let termination = xsd_duration(initial_termination);
    format!(
        "<tev:CreatePullPointSubscription \
         xmlns:tev=\"http://www.onvif.org/ver10/events/wsdl\" \
         xmlns:wsnt=\"http://docs.oasis-open.org/wsn/b-2\">\
         <tev:InitialTerminationTime>{termination}</tev:InitialTerminationTime>\
         </tev:CreatePullPointSubscription>"
    )
}

/// Request body for `PullMessages`. `timeout` is the device-side long-poll
/// budget — how long the device may hold the request open waiting for an
/// event — and `limit` caps how many queued messages one response carries.
pub(crate) fn pull_messages_body(timeout: Duration, limit: u32) -> String {
    let timeout = xsd_duration(timeout);
    format!(
        "<tev:PullMessages xmlns:tev=\"http://www.onvif.org/ver10/events/wsdl\">\
         <tev:Timeout>{timeout}</tev:Timeout>\
         <tev:MessageLimit>{limit}</tev:MessageLimit></tev:PullMessages>"
    )
}

/// Request body for `Renew`, extending the subscription by `termination`.
pub(crate) fn renew_body(termination: Duration) -> String {
    let termination = xsd_duration(termination);
    format!(
        "<wsnt:Renew xmlns:wsnt=\"http://docs.oasis-open.org/wsn/b-2\">\
         <wsnt:TerminationTime>{termination}</wsnt:TerminationTime></wsnt:Renew>"
    )
}

/// Request body for `Unsubscribe`.
pub(crate) const UNSUBSCRIBE_BODY: &str =
    r#"<wsnt:Unsubscribe xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2"/>"#;

/// Render the WS-Addressing header fragment addressed at a subscription.
pub(crate) fn addressing_header(
    to: &Url,
    action: &str,
    reference_parameters: Option<&str>,
) -> String {
    let to = xml_escape(to.as_str());
    let action = xml_escape(action);
    let params = reference_parameters.unwrap_or_default();
    format!(
        "<wsa:To s:mustUnderstand=\"1\" \
         xmlns:wsa=\"http://www.w3.org/2005/08/addressing\">{to}</wsa:To>\
         <wsa:Action s:mustUnderstand=\"1\" \
         xmlns:wsa=\"http://www.w3.org/2005/08/addressing\">{action}</wsa:Action>\
         {params}"
    )
}

/// Parse a `CreatePullPointSubscriptionResponse`.
///
/// `raw` is the untouched response body, needed only to lift
/// `ReferenceParameters` out with its namespaces intact.
pub(crate) fn parse_subscription(
    doc: &XmlNode,
    raw: &[u8],
) -> Result<PullPointSubscription, OnvifError> {
    let response = doc.require("CreatePullPointSubscriptionResponse")?;
    let reference = response.require("SubscriptionReference")?;
    let address_text = reference.require_text("Address")?;
    let address = Url::parse(&address_text).map_err(|err| {
        OnvifError::Parse(format!(
            "subscription address {address_text:?} is not a valid url: {err}"
        ))
    })?;
    let term = parse_term(response);
    Ok(PullPointSubscription {
        address,
        reference_parameters: extract_reference_parameters(raw),
        termination_time: term.termination_time,
        current_time: term.current_time,
    })
}

/// Lift the inner XML of the first `ReferenceParameters` element out of a raw
/// response body, preserving it byte for byte.
///
/// Deliberately a byte-level slice rather than a re-serialization: WS-Addressing
/// requires reference parameters be echoed *as the device wrote them*, and the
/// parsed [`XmlNode`] tree has already discarded namespace prefixes by design
/// (stream/onvif.md D2). Returns `None` for an absent, empty, or unterminated
/// element — a device that sends none is the common case, not an error.
fn extract_reference_parameters(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?;
    let open_start = find_element_start(text, "ReferenceParameters")?;
    let open_end = text[open_start..].find('>')? + open_start + 1;
    // A self-closing `<...ReferenceParameters/>` carries nothing.
    if text[..open_end].ends_with("/>") {
        return None;
    }
    let close_start = find_element_close(&text[open_end..], "ReferenceParameters")? + open_end;
    let inner = text.get(open_end..close_start)?.trim();
    (!inner.is_empty()).then(|| inner.to_owned())
}

/// Byte offset of `<[prefix:]local`, ignoring any namespace prefix.
fn find_element_start(text: &str, local: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(rel) = text[from..].find('<') {
        let at = from + rel;
        let rest = text.get(at + 1..)?;
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .unwrap_or(rest.len());
        let name = rest.get(..name_end)?;
        if local_name(name) == local {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// Byte offset of `</[prefix:]local>`, ignoring any namespace prefix.
fn find_element_close(text: &str, local: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(rel) = text[from..].find("</") {
        let at = from + rel;
        let rest = text.get(at + 2..)?;
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '>')
            .unwrap_or(rest.len());
        let name = rest.get(..name_end)?;
        if local_name(name) == local {
            return Some(at);
        }
        from = at + 2;
    }
    None
}

/// Strip a `prefix:` from a qualified name.
fn local_name(qname: &str) -> &str {
    qname.rsplit(':').next().unwrap_or(qname)
}

/// Parse a `PullMessagesResponse` into the motion notifications it carries.
///
/// Non-motion notifications are skipped rather than erroring: a device
/// publishes its whole topic set to one pull point, and refusing to parse a
/// tampering event would take motion down with it.
pub(crate) fn parse_motion_notifications(doc: &XmlNode) -> Vec<MotionNotification> {
    let Some(response) = doc.find("PullMessagesResponse") else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    response.find_all("NotificationMessage", &mut messages);
    messages
        .into_iter()
        .filter_map(motion_from_notification)
        .collect()
}

/// Extract a motion notification from one `wsnt:NotificationMessage`, or
/// `None` when the message is about something else.
fn motion_from_notification(message: &XmlNode) -> Option<MotionNotification> {
    let topic = message.child("Topic").map(XmlNode::text)?.to_owned();
    if !topic_is_motion(&topic) {
        return None;
    }
    // Direct children, not a DFS: `find` includes self, so descending from
    // the outer wsnt:Message with it would land back on the wrapper and miss
    // the inner tt:Message that carries UtcTime and the data items.
    let inner = message.child("Message")?.child("Message")?;
    let utc_time = inner
        .attr("UtcTime")
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let mut items = Vec::new();
    inner.find_all("SimpleItem", &mut items);
    let active = items.iter().find_map(|item| {
        let name = item.attr("Name")?;
        if !matches!(name, "IsMotion" | "State" | "Motion") {
            return None;
        }
        parse_bool(item.attr("Value")?)
    })?;

    Some(MotionNotification {
        topic,
        active,
        utc_time,
    })
}

/// Whether a topic expression names one of the two motion topics Falcon
/// consumes. Matched on the path segments, prefix-agnostically, because the
/// `tns1:` binding is a document-local prefix like every other (D2).
fn topic_is_motion(topic: &str) -> bool {
    let path: Vec<&str> = topic
        .split('/')
        .map(|segment| local_name(segment.trim()))
        .collect();
    matches!(
        path.as_slice(),
        [.., "VideoSource", "MotionAlarm"] | [.., "CellMotionDetector", "Motion"]
    )
}

/// `xs:boolean` accepts `true`/`false` and `1`/`0`; devices use both.
fn parse_bool(value: &str) -> Option<bool> {
    match value.trim() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::onvif::soap;

    const CREATE_RESPONSE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">
 <s:Body>
  <tev:CreatePullPointSubscriptionResponse xmlns:tev="http://www.onvif.org/ver10/events/wsdl">
   <tev:SubscriptionReference>
    <wsa:Address xmlns:wsa="http://www.w3.org/2005/08/addressing">http://192.0.2.10/onvif/Subscription?Idx=7</wsa:Address>
   </tev:SubscriptionReference>
   <wsnt:CurrentTime xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2">2026-09-01T10:00:00Z</wsnt:CurrentTime>
   <wsnt:TerminationTime xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2">2026-09-01T10:01:00Z</wsnt:TerminationTime>
  </tev:CreatePullPointSubscriptionResponse>
 </s:Body>
</s:Envelope>"#;

    fn parse(xml: &str) -> XmlNode {
        soap::parse_response(xml.as_bytes()).unwrap()
    }

    #[test]
    fn parses_subscription_address_and_termination() {
        let doc = parse(CREATE_RESPONSE);
        let sub = parse_subscription(&doc, CREATE_RESPONSE.as_bytes()).unwrap();
        assert_eq!(
            sub.address.as_str(),
            "http://192.0.2.10/onvif/Subscription?Idx=7"
        );
        assert_eq!(sub.reference_parameters, None);
        assert_eq!(
            sub.termination_time.unwrap().to_rfc3339(),
            "2026-09-01T10:01:00+00:00"
        );
    }

    /// Reference parameters must survive verbatim, namespace declaration and
    /// all — the device matches on the binding, and the parsed tree has
    /// thrown prefixes away (D2). This is why the extraction reads the raw
    /// bytes rather than re-serializing.
    #[test]
    fn reference_parameters_are_captured_byte_for_byte() {
        let raw = CREATE_RESPONSE.replace(
            "</tev:SubscriptionReference>",
            r#"<wsa:ReferenceParameters xmlns:wsa="http://www.w3.org/2005/08/addressing"><dev:SubscriptionId xmlns:dev="http://vendor.example/ns">42</dev:SubscriptionId></wsa:ReferenceParameters></tev:SubscriptionReference>"#,
        );
        let doc = parse(&raw);
        let sub = parse_subscription(&doc, raw.as_bytes()).unwrap();
        assert_eq!(
            sub.reference_parameters.as_deref(),
            Some(
                r#"<dev:SubscriptionId xmlns:dev="http://vendor.example/ns">42</dev:SubscriptionId>"#
            )
        );
    }

    #[test]
    fn self_closing_reference_parameters_carry_nothing() {
        let raw = CREATE_RESPONSE.replace(
            "</tev:SubscriptionReference>",
            r#"<wsa:ReferenceParameters xmlns:wsa="http://www.w3.org/2005/08/addressing"/></tev:SubscriptionReference>"#,
        );
        let doc = parse(&raw);
        let sub = parse_subscription(&doc, raw.as_bytes()).unwrap();
        assert_eq!(sub.reference_parameters, None);
    }

    #[test]
    fn a_non_url_subscription_address_is_a_typed_parse_error() {
        let raw =
            CREATE_RESPONSE.replace("http://192.0.2.10/onvif/Subscription?Idx=7", "not a url");
        let doc = parse(&raw);
        let err = parse_subscription(&doc, raw.as_bytes()).unwrap_err();
        assert!(matches!(err, OnvifError::Parse(_)), "{err}");
    }

    fn pull_response(body: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">
 <s:Body>
  <tev:PullMessagesResponse xmlns:tev="http://www.onvif.org/ver10/events/wsdl"
      xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2"
      xmlns:tt="http://www.onvif.org/ver10/schema">
   <tev:CurrentTime>2026-09-01T10:00:00Z</tev:CurrentTime>
   <tev:TerminationTime>2026-09-01T10:01:00Z</tev:TerminationTime>
   {body}
  </tev:PullMessagesResponse>
 </s:Body>
</s:Envelope>"#
        )
    }

    fn cell_motion(value: &str) -> String {
        format!(
            r#"<wsnt:NotificationMessage>
   <wsnt:Topic Dialect="http://docs.oasis-open.org/wsn/t-1/TopicExpression/Concrete">tns1:RuleEngine/CellMotionDetector/Motion</wsnt:Topic>
   <wsnt:Message>
    <tt:Message UtcTime="2026-09-01T10:00:05Z" PropertyOperation="Changed">
     <tt:Source><tt:SimpleItem Name="VideoSourceConfigurationToken" Value="VSC0"/></tt:Source>
     <tt:Data><tt:SimpleItem Name="IsMotion" Value="{value}"/></tt:Data>
    </tt:Message>
   </wsnt:Message>
  </wsnt:NotificationMessage>"#
        )
    }

    #[test]
    fn parses_cell_motion_detector_start_and_stop() {
        let doc = parse(&pull_response(&format!(
            "{}{}",
            cell_motion("true"),
            cell_motion("false")
        )));
        let events = parse_motion_notifications(&doc);
        assert_eq!(events.len(), 2);
        assert!(events[0].active);
        assert!(!events[1].active);
        assert_eq!(
            events[0].utc_time.unwrap().to_rfc3339(),
            "2026-09-01T10:00:05+00:00"
        );
    }

    /// The other half of the vendor split: `VideoSource/MotionAlarm` with a
    /// `State` item. Both dialects must work or half the fleet is silent.
    #[test]
    fn parses_video_source_motion_alarm() {
        let body = r#"<wsnt:NotificationMessage>
   <wsnt:Topic>tns1:VideoSource/MotionAlarm</wsnt:Topic>
   <wsnt:Message><tt:Message UtcTime="2026-09-01T10:00:07Z">
    <tt:Data><tt:SimpleItem Name="State" Value="1"/></tt:Data>
   </tt:Message></wsnt:Message>
  </wsnt:NotificationMessage>"#;
        let doc = parse(&pull_response(body));
        let events = parse_motion_notifications(&doc);
        assert_eq!(events.len(), 1);
        assert!(events[0].active);
        assert_eq!(events[0].topic, "tns1:VideoSource/MotionAlarm");
    }

    /// A device publishes its whole topic set to one pull point. Unrelated
    /// topics must be skipped, not error — otherwise a tampering event takes
    /// motion detection down with it.
    #[test]
    fn unrelated_topics_are_skipped_not_errors() {
        let body = format!(
            r#"<wsnt:NotificationMessage>
   <wsnt:Topic>tns1:Device/Trigger/Relay</wsnt:Topic>
   <wsnt:Message><tt:Message UtcTime="2026-09-01T10:00:01Z">
    <tt:Data><tt:SimpleItem Name="LogicalState" Value="active"/></tt:Data>
   </tt:Message></wsnt:Message>
  </wsnt:NotificationMessage>{}"#,
            cell_motion("true")
        );
        let doc = parse(&pull_response(&body));
        let events = parse_motion_notifications(&doc);
        assert_eq!(events.len(), 1, "only the motion message is consumed");
        assert!(events[0].active);
    }

    /// An empty queue is the steady state of a quiet camera, not a failure.
    #[test]
    fn an_empty_pull_response_yields_no_events() {
        let doc = parse(&pull_response(""));
        assert!(parse_motion_notifications(&doc).is_empty());
    }

    /// A motion topic whose data item is missing or unparseable yields
    /// nothing rather than a guessed edge: inventing `active = true` would
    /// start a recording on a malformed message.
    #[test]
    fn motion_without_a_parseable_state_is_dropped() {
        let body = r#"<wsnt:NotificationMessage>
   <wsnt:Topic>tns1:VideoSource/MotionAlarm</wsnt:Topic>
   <wsnt:Message><tt:Message UtcTime="2026-09-01T10:00:07Z">
    <tt:Data><tt:SimpleItem Name="State" Value="perhaps"/></tt:Data>
   </tt:Message></wsnt:Message>
  </wsnt:NotificationMessage>"#;
        let doc = parse(&pull_response(body));
        assert!(parse_motion_notifications(&doc).is_empty());
    }

    #[test]
    fn topic_matching_ignores_namespace_prefixes() {
        assert!(topic_is_motion("tns1:RuleEngine/CellMotionDetector/Motion"));
        assert!(topic_is_motion(
            "ns5:RuleEngine/tnsx:CellMotionDetector/Motion"
        ));
        assert!(topic_is_motion("tns1:VideoSource/MotionAlarm"));
        assert!(!topic_is_motion("tns1:VideoSource/ImageTooBlurry"));
        assert!(!topic_is_motion(""));
    }

    #[test]
    fn bodies_render_xsd_durations() {
        assert!(create_pull_point_body(Duration::from_secs(60)).contains("PT60S"));
        assert!(pull_messages_body(Duration::from_millis(1500), 10).contains("PT1.500S"));
        assert!(pull_messages_body(Duration::from_secs(10), 10).contains("<tev:MessageLimit>10<"));
        assert!(renew_body(Duration::from_secs(60)).contains("PT60S"));
    }

    #[test]
    fn addressing_header_escapes_and_carries_reference_parameters() {
        let url = Url::parse("http://192.0.2.10/onvif/Subscription?a=1&b=2").unwrap();
        let header = addressing_header(&url, ACTION_PULL_MESSAGES, Some("<x:Id>7</x:Id>"));
        assert!(header.contains("a=1&amp;b=2"), "{header}");
        assert!(header.contains("<x:Id>7</x:Id>"), "{header}");
        assert!(header.contains(ACTION_PULL_MESSAGES), "{header}");
    }
}

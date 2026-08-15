//! ONVIF PTZ service: `ContinuousMove`, `Stop`, `AbsoluteMove`,
//! `RelativeMove`, `GotoPreset`, `GetPresets`
//! (namespace `http://www.onvif.org/ver20/ptz/wsdl`).
//!
//! This is a typed translation layer over ONVIF's coordinate model —
//! normalization, clamping policy, and authorization live with the consumer
//! (the GraphQL PTZ mutations, api/graphql.md D9).

use std::time::Duration;

use super::error::OnvifError;
use super::soap::{XmlNode, xml_escape};

/// A pan/tilt pair in the device's normalized space (`tt:PanTilt`'s `x` and
/// `y` attributes).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanTilt {
    /// Pan: `x` attribute.
    pub x: f32,
    /// Tilt: `y` attribute.
    pub y: f32,
}

/// A PTZ vector — velocity, absolute position, or relative translation
/// depending on the operation. Mirrors ONVIF's `PTZSpeed`/`PTZVector`
/// exactly: pan/tilt travel together as one optional element, zoom is a
/// second optional element, and an omitted element means "leave that axis
/// alone" (or "device default speed" in a `Speed` argument).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PtzVector {
    /// `tt:PanTilt`, omitted when `None`.
    pub pan_tilt: Option<PanTilt>,
    /// `tt:Zoom`'s `x` attribute, omitted when `None`.
    pub zoom: Option<f32>,
}

impl PtzVector {
    /// True when no axis is set — a no-op command the caller probably wants
    /// to reject before it reaches the device.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pan_tilt.is_none() && self.zoom.is_none()
    }
}

/// One stored preset from `GetPresets`. `token` is the device's opaque
/// handle, passed back verbatim to `GotoPreset` — Falcon stores no preset
/// state of its own (api/graphql.md D9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtzPreset {
    /// The preset's `token` attribute.
    pub token: String,
    /// `tt:Name`, when the device reports one.
    pub name: Option<String>,
}

const TPTZ: &str = r#"xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema""#;

/// Render a `PtzVector` as the children of a Velocity/Position/Translation
/// element. Empty string when the vector is empty.
fn vector_xml(v: PtzVector) -> String {
    let mut out = String::new();
    if let Some(PanTilt { x, y }) = v.pan_tilt {
        out.push_str(&format!(r#"<tt:PanTilt x="{x}" y="{y}"/>"#));
    }
    if let Some(zoom) = v.zoom {
        out.push_str(&format!(r#"<tt:Zoom x="{zoom}"/>"#));
    }
    out
}

/// Render an optional `tptz:Speed` element.
fn speed_xml(speed: Option<PtzVector>) -> String {
    match speed {
        Some(s) if !s.is_empty() => format!("<tptz:Speed>{}</tptz:Speed>", vector_xml(s)),
        _ => String::new(),
    }
}

/// Format a `Duration` as an `xs:duration` (`PT2S`, `PT0.500S`).
fn xsd_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms.is_multiple_of(1000) {
        format!("PT{}S", ms / 1000)
    } else {
        format!("PT{}.{:03}S", ms / 1000, ms % 1000)
    }
}

/// Request body for `ContinuousMove`. `timeout` is the device-enforced
/// deadman; `None` leaves it to the device default.
pub(crate) fn continuous_move_body(
    profile_token: &str,
    velocity: PtzVector,
    timeout: Option<Duration>,
) -> String {
    let token = xml_escape(profile_token);
    let velocity = vector_xml(velocity);
    let timeout = timeout
        .map(|t| format!("<tptz:Timeout>{}</tptz:Timeout>", xsd_duration(t)))
        .unwrap_or_default();
    format!(
        "<tptz:ContinuousMove {TPTZ}><tptz:ProfileToken>{token}</tptz:ProfileToken>\
         <tptz:Velocity>{velocity}</tptz:Velocity>{timeout}</tptz:ContinuousMove>"
    )
}

/// Request body for `Stop`.
pub(crate) fn stop_body(profile_token: &str, pan_tilt: bool, zoom: bool) -> String {
    let token = xml_escape(profile_token);
    format!(
        "<tptz:Stop {TPTZ}><tptz:ProfileToken>{token}</tptz:ProfileToken>\
         <tptz:PanTilt>{pan_tilt}</tptz:PanTilt><tptz:Zoom>{zoom}</tptz:Zoom></tptz:Stop>"
    )
}

/// Request body for `AbsoluteMove`.
pub(crate) fn absolute_move_body(
    profile_token: &str,
    position: PtzVector,
    speed: Option<PtzVector>,
) -> String {
    let token = xml_escape(profile_token);
    let position = vector_xml(position);
    let speed = speed_xml(speed);
    format!(
        "<tptz:AbsoluteMove {TPTZ}><tptz:ProfileToken>{token}</tptz:ProfileToken>\
         <tptz:Position>{position}</tptz:Position>{speed}</tptz:AbsoluteMove>"
    )
}

/// Request body for `RelativeMove`.
pub(crate) fn relative_move_body(
    profile_token: &str,
    translation: PtzVector,
    speed: Option<PtzVector>,
) -> String {
    let token = xml_escape(profile_token);
    let translation = vector_xml(translation);
    let speed = speed_xml(speed);
    format!(
        "<tptz:RelativeMove {TPTZ}><tptz:ProfileToken>{token}</tptz:ProfileToken>\
         <tptz:Translation>{translation}</tptz:Translation>{speed}</tptz:RelativeMove>"
    )
}

/// Request body for `GotoPreset`.
pub(crate) fn goto_preset_body(profile_token: &str, preset_token: &str) -> String {
    let token = xml_escape(profile_token);
    let preset = xml_escape(preset_token);
    format!(
        "<tptz:GotoPreset {TPTZ}><tptz:ProfileToken>{token}</tptz:ProfileToken>\
         <tptz:PresetToken>{preset}</tptz:PresetToken></tptz:GotoPreset>"
    )
}

/// Request body for `GetPresets`.
pub(crate) fn get_presets_body(profile_token: &str) -> String {
    let token = xml_escape(profile_token);
    format!(
        "<tptz:GetPresets {TPTZ}><tptz:ProfileToken>{token}</tptz:ProfileToken></tptz:GetPresets>"
    )
}

/// Parse a `GetPresetsResponse`. A preset without a `token` attribute is
/// malformed (the token is the only way to recall it).
pub(crate) fn parse_presets(doc: &XmlNode) -> Result<Vec<PtzPreset>, OnvifError> {
    let response = doc.require("GetPresetsResponse")?;
    let mut presets = Vec::new();
    for node in response.children_named("Preset") {
        let token = node
            .attr("token")
            .ok_or_else(|| OnvifError::Parse("preset without token attribute".into()))?
            .to_string();
        let name = node
            .child("Name")
            .map(|n| n.text().to_string())
            .filter(|n| !n.is_empty());
        presets.push(PtzPreset { token, name });
    }
    Ok(presets)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use assert_matches::assert_matches;

    use super::super::soap::{parse_response, parse_xml};
    use super::*;

    fn pan_tilt(x: f32, y: f32) -> Option<PanTilt> {
        Some(PanTilt { x, y })
    }

    // -- envelope-construction golden tests --------------------------------

    #[test]
    fn continuous_move_body_golden() {
        let body = continuous_move_body(
            "Profile_1",
            PtzVector {
                pan_tilt: pan_tilt(0.5, -0.25),
                zoom: Some(0.1),
            },
            Some(Duration::from_secs(5)),
        );
        assert_eq!(
            body,
            "<tptz:ContinuousMove xmlns:tptz=\"http://www.onvif.org/ver20/ptz/wsdl\" \
             xmlns:tt=\"http://www.onvif.org/ver10/schema\">\
             <tptz:ProfileToken>Profile_1</tptz:ProfileToken>\
             <tptz:Velocity><tt:PanTilt x=\"0.5\" y=\"-0.25\"/><tt:Zoom x=\"0.1\"/></tptz:Velocity>\
             <tptz:Timeout>PT5S</tptz:Timeout></tptz:ContinuousMove>"
        );
        // And it is well-formed XML.
        parse_xml(body.as_bytes()).unwrap();
    }

    #[test]
    fn continuous_move_omits_absent_axes_and_timeout() {
        let body = continuous_move_body(
            "p",
            PtzVector {
                pan_tilt: None,
                zoom: Some(-1.0),
            },
            None,
        );
        assert!(!body.contains("PanTilt"));
        assert!(!body.contains("Timeout"));
        assert!(body.contains("<tt:Zoom x=\"-1\"/>"));
    }

    #[test]
    fn stop_body_golden() {
        let body = stop_body("p1", true, false);
        assert!(body.contains("<tptz:PanTilt>true</tptz:PanTilt>"));
        assert!(body.contains("<tptz:Zoom>false</tptz:Zoom>"));
        parse_xml(body.as_bytes()).unwrap();
    }

    #[test]
    fn absolute_move_with_speed_golden() {
        let body = absolute_move_body(
            "p1",
            PtzVector {
                pan_tilt: pan_tilt(0.0, 1.0),
                zoom: Some(0.5),
            },
            Some(PtzVector {
                pan_tilt: pan_tilt(1.0, 1.0),
                zoom: None,
            }),
        );
        assert!(body.contains(
            "<tptz:Position><tt:PanTilt x=\"0\" y=\"1\"/><tt:Zoom x=\"0.5\"/></tptz:Position>"
        ));
        assert!(body.contains("<tptz:Speed><tt:PanTilt x=\"1\" y=\"1\"/></tptz:Speed>"));
        parse_xml(body.as_bytes()).unwrap();
    }

    #[test]
    fn relative_move_without_speed_omits_speed() {
        let body = relative_move_body(
            "p1",
            PtzVector {
                pan_tilt: pan_tilt(-0.1, 0.0),
                zoom: None,
            },
            None,
        );
        assert!(
            body.contains("<tptz:Translation><tt:PanTilt x=\"-0.1\" y=\"0\"/></tptz:Translation>")
        );
        assert!(!body.contains("Speed"));
        parse_xml(body.as_bytes()).unwrap();
    }

    #[test]
    fn goto_preset_and_get_presets_escape_tokens() {
        let body = goto_preset_body("p<1>", "pre&set");
        assert!(body.contains("<tptz:ProfileToken>p&lt;1&gt;</tptz:ProfileToken>"));
        assert!(body.contains("<tptz:PresetToken>pre&amp;set</tptz:PresetToken>"));
        let body = get_presets_body("p&1");
        assert!(body.contains("<tptz:ProfileToken>p&amp;1</tptz:ProfileToken>"));
    }

    #[test]
    fn xsd_duration_formats() {
        assert_eq!(xsd_duration(Duration::from_secs(5)), "PT5S");
        assert_eq!(xsd_duration(Duration::from_millis(500)), "PT0.500S");
        assert_eq!(xsd_duration(Duration::from_millis(2250)), "PT2.250S");
        assert_eq!(xsd_duration(Duration::ZERO), "PT0S");
    }

    // -- response parsing ---------------------------------------------------

    const PRESETS: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<SOAP-ENV:Envelope xmlns:SOAP-ENV="http://www.w3.org/2003/05/soap-envelope"
                   xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"
                   xmlns:tt="http://www.onvif.org/ver10/schema">
  <SOAP-ENV:Body>
    <tptz:GetPresetsResponse>
      <tptz:Preset token="1"><tt:Name>Door</tt:Name></tptz:Preset>
      <tptz:Preset token="2"><tt:Name>Gate</tt:Name></tptz:Preset>
      <tptz:Preset token="3"/>
    </tptz:GetPresetsResponse>
  </SOAP-ENV:Body>
</SOAP-ENV:Envelope>"#;

    #[test]
    fn parses_presets_fixture() {
        let doc = parse_response(PRESETS).unwrap();
        let presets = parse_presets(&doc).unwrap();
        assert_eq!(
            presets,
            vec![
                PtzPreset {
                    token: "1".into(),
                    name: Some("Door".into())
                },
                PtzPreset {
                    token: "2".into(),
                    name: Some("Gate".into())
                },
                PtzPreset {
                    token: "3".into(),
                    name: None
                },
            ]
        );
    }

    #[test]
    fn preset_without_token_is_malformed() {
        let doc = parse_response(
            b"<Envelope><Body><GetPresetsResponse><Preset><Name>x</Name></Preset>\
              </GetPresetsResponse></Body></Envelope>",
        )
        .unwrap();
        assert_matches!(parse_presets(&doc), Err(OnvifError::Parse(_)));
    }

    #[test]
    fn empty_vector_renders_nothing_and_reports_empty() {
        assert!(PtzVector::default().is_empty());
        assert_eq!(vector_xml(PtzVector::default()), "");
        assert_eq!(speed_xml(Some(PtzVector::default())), "");
    }
}

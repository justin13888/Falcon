//! ONVIF Device service: `GetDeviceInformation` and `GetCapabilities`
//! (namespace `http://www.onvif.org/ver10/device/wsdl`).

use url::Url;

use super::error::OnvifError;
use super::soap::XmlNode;

/// Request body for `GetDeviceInformation`.
pub(crate) const GET_DEVICE_INFORMATION: &str =
    r#"<tds:GetDeviceInformation xmlns:tds="http://www.onvif.org/ver10/device/wsdl"/>"#;

/// Request body for `GetCapabilities` (all categories).
pub(crate) const GET_CAPABILITIES: &str = r#"<tds:GetCapabilities xmlns:tds="http://www.onvif.org/ver10/device/wsdl"><tds:Category>All</tds:Category></tds:GetCapabilities>"#;

/// Request body for `GetScopes`.
pub(crate) const GET_SCOPES: &str =
    r#"<tds:GetScopes xmlns:tds="http://www.onvif.org/ver10/device/wsdl"/>"#;

/// The `GetDeviceInformation` response: the fields the compatibility report
/// publishes (operations/camera-compatibility.md — manufacturer, model,
/// firmware, hardware id in cleartext; the serial is hashed downstream and
/// never published raw).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInformation {
    /// `tds:Manufacturer`.
    pub manufacturer: String,
    /// `tds:Model`.
    pub model: String,
    /// `tds:FirmwareVersion`.
    pub firmware_version: String,
    /// `tds:SerialNumber`. A device identifier — never publish in cleartext
    /// (operations/camera-compatibility.md D2).
    pub serial_number: String,
    /// `tds:HardwareId`.
    pub hardware_id: String,
}

/// The service XAddrs a device advertises via `GetCapabilities`. `None`
/// means the device did not advertise that service (e.g. no PTZ support).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    /// `Capabilities/Media/XAddr`.
    pub media_xaddr: Option<Url>,
    /// `Capabilities/PTZ/XAddr`.
    pub ptz_xaddr: Option<Url>,
    /// `Capabilities/Events/XAddr` (pull-point events are future scope,
    /// stream/onvif.md D6; the XAddr is surfaced so a later slice can
    /// consume it without re-fetching capabilities).
    pub events_xaddr: Option<Url>,
}

/// Parse a `GetDeviceInformationResponse`. All five fields are mandatory in
/// the ONVIF schema; a response missing any of them is malformed.
pub(crate) fn parse_device_information(doc: &XmlNode) -> Result<DeviceInformation, OnvifError> {
    let response = doc.require("GetDeviceInformationResponse")?;
    Ok(DeviceInformation {
        manufacturer: response.require_text("Manufacturer")?,
        model: response.require_text("Model")?,
        firmware_version: response.require_text("FirmwareVersion")?,
        serial_number: response.require_text("SerialNumber")?,
        hardware_id: response.require_text("HardwareId")?,
    })
}

/// Parse a `GetCapabilitiesResponse`, tolerating absent service sections
/// (a fixed camera legitimately has no PTZ block). An XAddr that is present
/// but not a valid URL is malformed — a typed error, not a silent `None`.
pub(crate) fn parse_capabilities(doc: &XmlNode) -> Result<Capabilities, OnvifError> {
    let response = doc.require("GetCapabilitiesResponse")?;
    let caps = response.require("Capabilities")?;
    Ok(Capabilities {
        media_xaddr: service_xaddr(caps, "Media")?,
        ptz_xaddr: service_xaddr(caps, "PTZ")?,
        events_xaddr: service_xaddr(caps, "Events")?,
    })
}

/// Parse a `GetScopesResponse` into its scope URIs (each `Scopes/ScopeItem`
/// text, e.g. `onvif://www.onvif.org/Profile/Streaming`). Empty or absent
/// items are skipped: a device with sparse scopes is common and not
/// malformed.
pub(crate) fn parse_scopes(doc: &XmlNode) -> Result<Vec<String>, OnvifError> {
    let response = doc.require("GetScopesResponse")?;
    Ok(response
        .children_named("Scopes")
        .filter_map(|node| node.child("ScopeItem"))
        .map(|item| item.text().to_string())
        .filter(|text| !text.is_empty())
        .collect())
}

fn service_xaddr(caps: &XmlNode, service: &str) -> Result<Option<Url>, OnvifError> {
    let Some(node) = caps.child(service) else {
        return Ok(None);
    };
    let Some(xaddr) = node.child("XAddr") else {
        return Ok(None);
    };
    let text = xaddr.text();
    if text.is_empty() {
        return Ok(None);
    }
    Url::parse(text)
        .map(Some)
        .map_err(|err| OnvifError::Parse(format!("invalid {service} XAddr {text:?}: {err}")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use assert_matches::assert_matches;

    use super::super::soap::parse_response;
    use super::*;

    // Recorded-fixture shape: prefixed namespaces, whitespace, and an
    // xml declaration, as real cameras send.
    const DEVICE_INFO: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<SOAP-ENV:Envelope xmlns:SOAP-ENV="http://www.w3.org/2003/05/soap-envelope"
                   xmlns:tds="http://www.onvif.org/ver10/device/wsdl">
  <SOAP-ENV:Body>
    <tds:GetDeviceInformationResponse>
      <tds:Manufacturer>ExampleCorp</tds:Manufacturer>
      <tds:Model>EC-2000</tds:Model>
      <tds:FirmwareVersion>V5.7.3 build 240118</tds:FirmwareVersion>
      <tds:SerialNumber>EC2K-00042</tds:SerialNumber>
      <tds:HardwareId>EC2000-A</tds:HardwareId>
    </tds:GetDeviceInformationResponse>
  </SOAP-ENV:Body>
</SOAP-ENV:Envelope>"#;

    #[test]
    fn parses_device_information_fixture() {
        let doc = parse_response(DEVICE_INFO).unwrap();
        let info = parse_device_information(&doc).unwrap();
        assert_eq!(
            info,
            DeviceInformation {
                manufacturer: "ExampleCorp".into(),
                model: "EC-2000".into(),
                firmware_version: "V5.7.3 build 240118".into(),
                serial_number: "EC2K-00042".into(),
                hardware_id: "EC2000-A".into(),
            }
        );
    }

    #[test]
    fn missing_mandatory_field_is_malformed() {
        let doc = parse_response(
            b"<Envelope><Body><GetDeviceInformationResponse>\
              <Manufacturer>X</Manufacturer>\
              </GetDeviceInformationResponse></Body></Envelope>",
        )
        .unwrap();
        assert_matches!(parse_device_information(&doc), Err(OnvifError::Parse(_)));
    }

    #[test]
    fn parses_scopes_fixture() {
        let doc = parse_response(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<SOAP-ENV:Envelope xmlns:SOAP-ENV="http://www.w3.org/2003/05/soap-envelope"
                   xmlns:tds="http://www.onvif.org/ver10/device/wsdl"
                   xmlns:tt="http://www.onvif.org/ver10/schema">
  <SOAP-ENV:Body>
    <tds:GetScopesResponse>
      <tds:Scopes>
        <tt:ScopeDef>Fixed</tt:ScopeDef>
        <tt:ScopeItem>onvif://www.onvif.org/Profile/Streaming</tt:ScopeItem>
      </tds:Scopes>
      <tds:Scopes>
        <tt:ScopeDef>Fixed</tt:ScopeDef>
        <tt:ScopeItem>onvif://www.onvif.org/Profile/T</tt:ScopeItem>
      </tds:Scopes>
      <tds:Scopes>
        <tt:ScopeDef>Configurable</tt:ScopeDef>
        <tt:ScopeItem>onvif://www.onvif.org/name/EC-2000</tt:ScopeItem>
      </tds:Scopes>
    </tds:GetScopesResponse>
  </SOAP-ENV:Body>
</SOAP-ENV:Envelope>"#,
        )
        .unwrap();
        assert_eq!(
            parse_scopes(&doc).unwrap(),
            vec![
                "onvif://www.onvif.org/Profile/Streaming".to_string(),
                "onvif://www.onvif.org/Profile/T".to_string(),
                "onvif://www.onvif.org/name/EC-2000".to_string(),
            ]
        );
    }

    #[test]
    fn scopes_tolerate_empty_and_missing_items() {
        let doc = parse_response(
            b"<Envelope><Body><GetScopesResponse>\
              <Scopes><ScopeDef>Fixed</ScopeDef></Scopes>\
              <Scopes><ScopeItem></ScopeItem></Scopes>\
              </GetScopesResponse></Body></Envelope>",
        )
        .unwrap();
        assert_eq!(parse_scopes(&doc).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn scopes_without_response_element_is_malformed() {
        let doc = parse_response(b"<Envelope><Body><Other/></Body></Envelope>").unwrap();
        assert_matches!(parse_scopes(&doc), Err(OnvifError::Parse(_)));
    }

    #[test]
    fn capabilities_with_all_services() {
        let doc = parse_response(
            br#"<Envelope><Body><GetCapabilitiesResponse><Capabilities>
              <Media><XAddr>http://10.0.0.5/onvif/media</XAddr></Media>
              <PTZ><XAddr>http://10.0.0.5/onvif/ptz</XAddr></PTZ>
              <Events><XAddr>http://10.0.0.5/onvif/events</XAddr></Events>
            </Capabilities></GetCapabilitiesResponse></Body></Envelope>"#,
        )
        .unwrap();
        let caps = parse_capabilities(&doc).unwrap();
        assert_eq!(caps.media_xaddr.unwrap().path(), "/onvif/media");
        assert_eq!(caps.ptz_xaddr.unwrap().path(), "/onvif/ptz");
        assert_eq!(caps.events_xaddr.unwrap().path(), "/onvif/events");
    }

    #[test]
    fn absent_ptz_section_reports_none_not_error() {
        let doc = parse_response(
            br#"<Envelope><Body><GetCapabilitiesResponse><Capabilities>
              <Media><XAddr>http://10.0.0.5/onvif/media</XAddr></Media>
            </Capabilities></GetCapabilitiesResponse></Body></Envelope>"#,
        )
        .unwrap();
        let caps = parse_capabilities(&doc).unwrap();
        assert!(caps.media_xaddr.is_some());
        assert_eq!(caps.ptz_xaddr, None);
        assert_eq!(caps.events_xaddr, None);
    }

    #[test]
    fn invalid_xaddr_is_malformed_not_none() {
        let doc = parse_response(
            br#"<Envelope><Body><GetCapabilitiesResponse><Capabilities>
              <Media><XAddr>not a url</XAddr></Media>
            </Capabilities></GetCapabilitiesResponse></Body></Envelope>"#,
        )
        .unwrap();
        assert_matches!(parse_capabilities(&doc), Err(OnvifError::Parse(_)));
    }
}

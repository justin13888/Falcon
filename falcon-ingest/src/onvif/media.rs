//! ONVIF Media service: `GetProfiles` and `GetStreamUri`
//! (namespace `http://www.onvif.org/ver10/media/wsdl`).

use url::Url;

use super::error::OnvifError;
use super::soap::{XmlNode, xml_escape};

/// Request body for `GetProfiles`.
pub(crate) const GET_PROFILES: &str =
    r#"<trt:GetProfiles xmlns:trt="http://www.onvif.org/ver10/media/wsdl"/>"#;

/// Request body for `GetStreamUri`, pinned to `RTP-Unicast`/`RTSP` — the
/// transport Falcon ingests (stream/ingest.md); interleaved-vs-UDP RTP is
/// then negotiated inside the RTSP session by `cameras.*.transport`.
pub(crate) fn get_stream_uri_body(profile_token: &str) -> String {
    let token = xml_escape(profile_token);
    format!(
        r#"<trt:GetStreamUri xmlns:trt="http://www.onvif.org/ver10/media/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema"><trt:StreamSetup><tt:Stream>RTP-Unicast</tt:Stream><tt:Transport><tt:Protocol>RTSP</tt:Protocol></tt:Transport></trt:StreamSetup><trt:ProfileToken>{token}</trt:ProfileToken></trt:GetStreamUri>"#
    )
}

/// One media profile from `GetProfiles`. Falcon keeps only what its
/// consumers need: the token (every other Media/PTZ call takes it), the
/// display name, and whether the profile carries a PTZ configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaProfile {
    /// The profile's `token` attribute — the handle passed to
    /// `GetStreamUri` and every PTZ operation.
    pub token: String,
    /// `tt:Name` (empty when the device omits it).
    pub name: String,
    /// The token of the profile's `PTZConfiguration`, when it has one.
    /// `None` means PTZ operations on this profile will be refused by the
    /// device.
    pub ptz_configuration_token: Option<String>,
    /// The `AudioEncoderConfiguration/Encoding` value (`AAC`, `G711`,
    /// `G726`), when the profile carries an audio encoder. `None` means the
    /// profile is video-only. Consumed by the compatibility report's
    /// `onvif.audio` / `onvif.audio_codec` fields
    /// (operations/camera-compatibility.md).
    pub audio_encoding: Option<String>,
}

/// Parse a `GetProfilesResponse`. A device with no profiles yields an empty
/// vec (technically non-conformant for Profile S, but an empty list is the
/// caller's decision to reject, not a parse failure). A `Profiles` element
/// without a `token` attribute is malformed.
pub(crate) fn parse_profiles(doc: &XmlNode) -> Result<Vec<MediaProfile>, OnvifError> {
    let response = doc.require("GetProfilesResponse")?;
    let mut profiles = Vec::new();
    for node in response.children_named("Profiles") {
        let token = node
            .attr("token")
            .ok_or_else(|| OnvifError::Parse("profile without token attribute".into()))?
            .to_string();
        let name = node
            .child("Name")
            .map(|n| n.text().to_string())
            .unwrap_or_default();
        let ptz_configuration_token = node
            .child("PTZConfiguration")
            .and_then(|p| p.attr("token"))
            .map(str::to_string);
        let audio_encoding = node
            .child("AudioEncoderConfiguration")
            .and_then(|a| a.child("Encoding"))
            .map(|e| e.text().to_string())
            .filter(|text| !text.is_empty());
        profiles.push(MediaProfile {
            token,
            name,
            ptz_configuration_token,
            audio_encoding,
        });
    }
    Ok(profiles)
}

/// Parse a `GetStreamUriResponse` down to its `MediaUri/Uri`.
pub(crate) fn parse_stream_uri(doc: &XmlNode) -> Result<Url, OnvifError> {
    let uri = doc
        .require("GetStreamUriResponse")?
        .require("MediaUri")?
        .require_text("Uri")?;
    Url::parse(&uri).map_err(|err| OnvifError::Parse(format!("invalid stream uri {uri:?}: {err}")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use assert_matches::assert_matches;

    use super::super::soap::parse_response;
    use super::*;

    const PROFILES: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<SOAP-ENV:Envelope xmlns:SOAP-ENV="http://www.w3.org/2003/05/soap-envelope"
                   xmlns:trt="http://www.onvif.org/ver10/media/wsdl"
                   xmlns:tt="http://www.onvif.org/ver10/schema">
  <SOAP-ENV:Body>
    <trt:GetProfilesResponse>
      <trt:Profiles token="Profile_1" fixed="true">
        <tt:Name>mainStream</tt:Name>
        <tt:VideoEncoderConfiguration token="VideoEncoder_1">
          <tt:Name>VideoEncoder_1</tt:Name>
          <tt:Encoding>H264</tt:Encoding>
        </tt:VideoEncoderConfiguration>
        <tt:PTZConfiguration token="PTZ_1">
          <tt:Name>ptz0</tt:Name>
        </tt:PTZConfiguration>
        <tt:AudioEncoderConfiguration token="AudioEncoder_1">
          <tt:Name>audio0</tt:Name>
          <tt:Encoding>AAC</tt:Encoding>
          <tt:Bitrate>64</tt:Bitrate>
        </tt:AudioEncoderConfiguration>
      </trt:Profiles>
      <trt:Profiles token="Profile_2" fixed="true">
        <tt:Name>subStream</tt:Name>
      </trt:Profiles>
    </trt:GetProfilesResponse>
  </SOAP-ENV:Body>
</SOAP-ENV:Envelope>"#;

    #[test]
    fn parses_profiles_fixture() {
        let doc = parse_response(PROFILES).unwrap();
        let profiles = parse_profiles(&doc).unwrap();
        assert_eq!(
            profiles,
            vec![
                MediaProfile {
                    token: "Profile_1".into(),
                    name: "mainStream".into(),
                    ptz_configuration_token: Some("PTZ_1".into()),
                    audio_encoding: Some("AAC".into()),
                },
                MediaProfile {
                    token: "Profile_2".into(),
                    name: "subStream".into(),
                    ptz_configuration_token: None,
                    audio_encoding: None,
                },
            ]
        );
    }

    #[test]
    fn empty_profiles_response_is_empty_vec() {
        let doc =
            parse_response(b"<Envelope><Body><GetProfilesResponse/></Body></Envelope>").unwrap();
        assert_eq!(parse_profiles(&doc).unwrap(), vec![]);
    }

    #[test]
    fn profile_without_token_is_malformed() {
        let doc = parse_response(
            b"<Envelope><Body><GetProfilesResponse><Profiles><Name>x</Name></Profiles>\
              </GetProfilesResponse></Body></Envelope>",
        )
        .unwrap();
        assert_matches!(parse_profiles(&doc), Err(OnvifError::Parse(_)));
    }

    #[test]
    fn parses_stream_uri_fixture() {
        let doc = parse_response(
            br#"<Envelope xmlns="http://www.w3.org/2003/05/soap-envelope"><Body>
              <GetStreamUriResponse xmlns="http://www.onvif.org/ver10/media/wsdl">
                <MediaUri xmlns="http://www.onvif.org/ver10/schema">
                  <Uri>rtsp://10.0.0.5:554/Streaming/Channels/101</Uri>
                  <InvalidAfterConnect>false</InvalidAfterConnect>
                  <InvalidAfterReboot>false</InvalidAfterReboot>
                  <Timeout>PT0S</Timeout>
                </MediaUri>
              </GetStreamUriResponse></Body></Envelope>"#,
        )
        .unwrap();
        let uri = parse_stream_uri(&doc).unwrap();
        assert_eq!(uri.as_str(), "rtsp://10.0.0.5:554/Streaming/Channels/101");
    }

    #[test]
    fn stream_uri_that_is_not_a_url_is_malformed() {
        let doc = parse_response(
            b"<Envelope><Body><GetStreamUriResponse><MediaUri><Uri>::nope::</Uri>\
              </MediaUri></GetStreamUriResponse></Body></Envelope>",
        )
        .unwrap();
        assert_matches!(parse_stream_uri(&doc), Err(OnvifError::Parse(_)));
    }

    #[test]
    fn stream_uri_body_escapes_profile_token() {
        let body = get_stream_uri_body("a<b>&token");
        assert!(body.contains("<trt:ProfileToken>a&lt;b&gt;&amp;token</trt:ProfileToken>"));
        assert!(body.contains("<tt:Stream>RTP-Unicast</tt:Stream>"));
        assert!(body.contains("<tt:Protocol>RTSP</tt:Protocol>"));
    }
}

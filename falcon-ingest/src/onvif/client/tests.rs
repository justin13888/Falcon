/// The screen runs once, on the URL we are about to request. An HTTP
/// redirect moves the target *after* it has passed, so following one
/// hands a camera the whole screen for free — and 307 preserves the
/// method and body, which for ONVIF means the WS-UsernameToken digest
/// and nonce are replayed to whatever the camera named.
#[tokio::test]
async fn a_device_redirect_is_not_followed() {
    let internal = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body/></s:Envelope>"#,
            "application/soap+xml",
        ))
        .mount(&internal)
        .await;

    let camera = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header(
            "location",
            format!("{}/onvif/device_service", internal.uri()),
        ))
        .mount(&camera)
        .await;

    let client =
        OnvifClient::new(Url::parse(&format!("{}/onvif/device_service", camera.uri())).unwrap());
    let _ = client
        .create_pull_point_subscription(Duration::from_secs(60))
        .await;

    let reached = internal.received_requests().await.unwrap_or_default();
    assert!(
        reached.is_empty(),
        "a camera redirected Falcon to {} and it followed, carrying {} request(s) \
         worth of authenticated body to a host the screen never saw",
        internal.uri(),
        reached.len(),
    );
}

/// 4c: the Events loop runs unattended for the process lifetime, so a
/// camera that answers with somewhere else must not become a durable POST
/// primitive aimed at the Falcon host's own network.
#[tokio::test]
async fn device_supplied_urls_may_not_escalate_off_the_camera() {
    let configured = Url::parse("http://192.168.1.50/onvif/device_service").unwrap();
    let ok = async |u: &str| {
        check_device_supplied_url(&Url::parse(u).unwrap(), &configured, "test")
            .await
            .is_ok()
    };

    // The camera's own host, and an ordinary peer, are fine — a device
    // may legitimately serve events from another host (WS-BaseNotification).
    assert!(ok("http://192.168.1.50:8000/onvif/events").await);
    assert!(ok("http://192.168.1.77/events").await);
    // A hostname's verdict is whatever it resolves to, so it is asserted
    // against an injected resolver in
    // `a_hostname_that_resolves_to_loopback_is_refused` rather than here,
    // where it would depend on what DNS says today.
    // ...but not the Falcon host's own services, nor cloud metadata,
    // in any spelling. The v4-mapped v6 forms matter because they reach
    // the embedded v4 address on a dual-stack host while
    // `Ipv6Addr::is_loopback` is false for them, and `localhost` matters
    // because it is the obvious name to reach for.
    assert!(!ok("http://127.0.0.1:8080/admin").await);
    assert!(!ok("http://169.254.169.254/latest/meta-data/").await);
    assert!(!ok("http://[::1]:9000/").await);
    assert!(!ok("http://0.0.0.0/").await);
    assert!(!ok("http://localhost:8080/admin").await);
    assert!(!ok("http://LOCALHOST:8080/admin").await);
    assert!(!ok("http://localhost./admin").await);
    assert!(!ok("http://foo.localhost/admin").await);
    assert!(!ok("http://[::ffff:127.0.0.1]:8080/admin").await);
    assert!(!ok("http://[::ffff:169.254.169.254]/latest/meta-data/").await);
    assert!(!ok("http://[0:0:0:0:0:ffff:7f00:1]/").await);
    // Alternate integer spellings of 127.0.0.1 normalize in `Url`.
    assert!(!ok("http://2130706433/").await);
    assert!(!ok("http://0x7f000001/").await);
    assert!(!ok("http://127.1/").await);
    // ...and not a scheme that is not SOAP over HTTP at all.
    assert!(!ok("file:///etc/passwd").await);
    assert!(!ok("gopher://192.168.1.77/").await);
}

/// The screen judges literals and rejects the name `localhost`, and
/// leaves every other name to the resolver — but never asks it. A camera
/// that answers with a name it controls, pointed at 127.0.0.1, therefore
/// walks straight through on the first attempt. No DNS-rebinding race is
/// needed: the name resolves to loopback the one and only time it is
/// looked up.
#[tokio::test]
async fn a_hostname_that_resolves_to_loopback_is_refused() {
    let configured = Url::parse("http://192.168.1.50/onvif/device_service").unwrap();
    let candidate = Url::parse("http://events.camera.example/onvif/events").unwrap();

    let verdict = check_device_supplied_url_resolving(
        &candidate,
        &configured,
        "subscription address",
        |_name, _port| async { Some(vec![IpAddr::from([127, 0, 0, 1])]) },
    )
    .await;
    assert_matches!(
        verdict,
        Err(OnvifError::Parse(_)),
        "a name is only as safe as what it resolves to",
    );

    // A name that resolves somewhere ordinary is still accepted — the
    // screen must not reject every hostname.
    let verdict = check_device_supplied_url_resolving(
        &candidate,
        &configured,
        "subscription address",
        |_name, _port| async { Some(vec![IpAddr::from([192, 168, 1, 77])]) },
    )
    .await;
    assert!(verdict.is_ok(), "conforming devices may name another host");

    // Every address the name reaches is judged, not just the first: a
    // name with one benign and one loopback address is a bypass.
    let verdict = check_device_supplied_url_resolving(
        &candidate,
        &configured,
        "subscription address",
        |_name, _port| async {
            Some(vec![
                IpAddr::from([192, 168, 1, 77]),
                IpAddr::from([169, 254, 169, 254]),
            ])
        },
    )
    .await;
    assert_matches!(verdict, Err(OnvifError::Parse(_)));

    // A name that resolves to nothing is refused rather than waved
    // through: "no answer" is not "no blocked address", and a camera
    // whose own nameserver answers this query with SERVFAIL and the
    // connect's query with loopback would otherwise walk straight past.
    let verdict = check_device_supplied_url_resolving(
        &candidate,
        &configured,
        "subscription address",
        |_name, _port| async { None },
    )
    .await;
    assert_matches!(verdict, Err(OnvifError::Parse(_)));
}

/// An operator who points Falcon at a camera through a loopback tunnel
/// means it — but only at the endpoint they named. Trusting the host
/// alone would hand that camera every other port on the Falcon host,
/// which is the escalation the screen exists to stop.
#[tokio::test]
async fn the_configured_endpoint_is_trusted_but_only_that_endpoint() {
    let configured = Url::parse("http://127.0.0.1:8080/onvif/device_service").unwrap();
    let check = async |u: &str| {
        check_device_supplied_url(&Url::parse(u).unwrap(), &configured, "test")
            .await
            .is_ok()
    };
    assert!(check("http://127.0.0.1:8080/onvif/events").await);
    assert!(
        !check("http://127.0.0.1:22/anything").await,
        "another port on the loopback host is an escalation, not the configured camera"
    );
}
use assert_matches::assert_matches;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::address::check_device_supplied_url_resolving;
use super::*;
use std::net::IpAddr;

fn client_for(server: &MockServer) -> OnvifClient {
    let url = Url::parse(&format!("{}/onvif/device_service", server.uri())).unwrap();
    OnvifClient::new(url)
}

const DEVICE_INFO_RESPONSE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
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

// -- Events service -----------------------------------------------------

fn create_response(uri: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">
 <s:Body>
  <tev:CreatePullPointSubscriptionResponse xmlns:tev="http://www.onvif.org/ver10/events/wsdl">
   <tev:SubscriptionReference>
    <wsa:Address xmlns:wsa="http://www.w3.org/2005/08/addressing">{uri}/onvif/Subscription?Idx=7</wsa:Address>
    <wsa:ReferenceParameters xmlns:wsa="http://www.w3.org/2005/08/addressing"><dev:SubId xmlns:dev="http://vendor.example/ns">7</dev:SubId></wsa:ReferenceParameters>
   </tev:SubscriptionReference>
   <wsnt:TerminationTime xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2">2026-09-01T10:01:00Z</wsnt:TerminationTime>
  </tev:CreatePullPointSubscriptionResponse>
 </s:Body>
</s:Envelope>"#
    )
}

const PULL_RESPONSE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">
 <s:Body>
  <tev:PullMessagesResponse xmlns:tev="http://www.onvif.org/ver10/events/wsdl"
      xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2"
      xmlns:tt="http://www.onvif.org/ver10/schema">
   <wsnt:NotificationMessage>
    <wsnt:Topic>tns1:RuleEngine/CellMotionDetector/Motion</wsnt:Topic>
    <wsnt:Message><tt:Message UtcTime="2026-09-01T10:00:05Z">
     <tt:Data><tt:SimpleItem Name="IsMotion" Value="true"/></tt:Data>
    </tt:Message></wsnt:Message>
   </wsnt:NotificationMessage>
  </tev:PullMessagesResponse>
 </s:Body>
</s:Envelope>"#;

/// The subscription's own address — not the events service URL — is
/// where every follow-up call goes, and the device's reference
/// parameters ride the header of each one.
#[tokio::test]
async fn pull_point_round_trip_addresses_the_subscription() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/onvif/device_service"))
        .and(body_string_contains("CreatePullPointSubscription"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(create_response(&server.uri()), "application/soap+xml"),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/onvif/Subscription"))
        .and(body_string_contains("PullMessages"))
        // The device's reference parameters must come back verbatim,
        // namespace binding intact.
        .and(body_string_contains(
            r#"<dev:SubId xmlns:dev="http://vendor.example/ns">7</dev:SubId>"#,
        ))
        .and(body_string_contains("/PullMessagesRequest"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(PULL_RESPONSE, "application/soap+xml"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = client_for(&server);
    let sub = client
        .create_pull_point_subscription(Duration::from_secs(60))
        .await
        .unwrap();
    assert!(sub.address.as_str().contains("/onvif/Subscription"));
    assert!(sub.reference_parameters.is_some());

    let events = client
        .pull_messages(&sub, Duration::from_secs(1), 10)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert!(events[0].active);
}

#[tokio::test]
async fn renew_and_unsubscribe_expect_their_responses() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/onvif/device_service"))
        .and(body_string_contains("CreatePullPointSubscription"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(create_response(&server.uri()), "application/soap+xml"),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/onvif/Subscription"))
        .and(body_string_contains("Renew"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>
                   <wsnt:RenewResponse xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2"/>
                   </s:Body></s:Envelope>"#,
            "application/soap+xml",
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/onvif/Subscription"))
        .and(body_string_contains("Unsubscribe"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>
                   <wsnt:UnsubscribeResponse xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2"/>
                   </s:Body></s:Envelope>"#,
            "application/soap+xml",
        ))
        .mount(&server)
        .await;

    let client = client_for(&server);
    let sub = client
        .create_pull_point_subscription(Duration::from_secs(60))
        .await
        .unwrap();
    client
        .renew_subscription(&sub, Duration::from_secs(60))
        .await
        .unwrap();
    client.unsubscribe(&sub).await.unwrap();
}

/// A device that answers the subscription request with a fault must
/// surface it typed, not as a silent "no events" — the consumer decides
/// whether to fall back, and it cannot decide on a lie.
#[tokio::test]
async fn a_device_without_an_event_service_faults_cleanly() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/onvif/device_service"))
        .respond_with(ResponseTemplate::new(500).set_body_raw(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>
                   <s:Fault><s:Code><s:Value>s:Receiver</s:Value>
                   <s:Subcode><s:Value>ter:ActionNotSupported</s:Value></s:Subcode></s:Code>
                   <s:Reason><s:Text>Optional Action Not Implemented</s:Text></s:Reason>
                   </s:Fault></s:Body></s:Envelope>"#,
            "application/soap+xml",
        ))
        .mount(&server)
        .await;

    let err = client_for(&server)
        .create_pull_point_subscription(Duration::from_secs(60))
        .await
        .unwrap_err();
    assert_matches!(err, OnvifError::Fault { .. });
}

#[tokio::test]
async fn get_device_information_round_trip() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/onvif/device_service"))
        .and(header(
            "content-type",
            "application/soap+xml; charset=utf-8",
        ))
        .and(body_string_contains("GetDeviceInformation"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(DEVICE_INFO_RESPONSE, "application/soap+xml"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let info = client_for(&server).get_device_information().await.unwrap();
    assert_eq!(info.manufacturer, "ExampleCorp");
    assert_eq!(info.model, "EC-2000");
    assert_eq!(info.firmware_version, "V5.7.3 build 240118");
    assert_eq!(info.serial_number, "EC2K-00042");
    assert_eq!(info.hardware_id, "EC2000-A");
}

#[tokio::test]
async fn credentialed_request_carries_username_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("<wsse:UsernameToken>"))
        .and(body_string_contains("<wsse:Username>admin</wsse:Username>"))
        .and(body_string_contains("#PasswordDigest"))
        .and(body_string_contains("<wsse:Nonce"))
        .and(body_string_contains("<wsu:Created>"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(DEVICE_INFO_RESPONSE, "application/soap+xml"),
        )
        .expect(1)
        .mount(&server)
        .await;

    // The password lookup is injected (env mutation is off the table:
    // `set_var` is unsafe on edition 2024 and `unsafe_code = forbid`),
    // so the test stays hermetic.
    let client = client_for(&server)
        .with_credentials("admin", "FALCON_TEST_ONVIF_PW")
        .with_env_lookup(|key| (key == "FALCON_TEST_ONVIF_PW").then(|| "userpassword".into()));
    client.get_device_information().await.unwrap();
}

/// A password unsealed from the database (adr/0046) signs requests
/// with no environment lookup at all.
#[tokio::test]
async fn an_unsealed_password_signs_requests() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("<wsse:Username>admin</wsse:Username>"))
        .and(body_string_contains("#PasswordDigest"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(DEVICE_INFO_RESPONSE, "application/soap+xml"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = client_for(&server)
        .with_password("admin", falcon_core::CameraPassword::new("userpassword"))
        .with_env_lookup(|_| panic!("an unsealed password must not read the environment"));
    client.get_device_information().await.unwrap();
}

#[tokio::test]
async fn missing_password_env_var_is_a_credentials_error() {
    let server = MockServer::start().await;
    let client = client_for(&server)
        .with_credentials("admin", "FALCON_TEST_ONVIF_PW_ABSENT")
        .with_env_lookup(|_| None);
    let err = client.get_device_information().await.unwrap_err();
    assert_matches!(err, OnvifError::Credentials(_));
}

#[tokio::test]
async fn anonymous_request_has_no_security_header() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(DEVICE_INFO_RESPONSE, "application/soap+xml"),
        )
        .mount(&server)
        .await;

    let client = client_for(&server);
    client.get_device_information().await.unwrap();
    let requests = server.received_requests().await.unwrap();
    let body = String::from_utf8(requests[0].body.clone()).unwrap();
    assert!(!body.contains("wsse:Security"));
    assert!(body.contains("<s:Body><tds:GetDeviceInformation"));
}

#[tokio::test]
async fn soap_fault_maps_to_typed_error() {
    let server = MockServer::start().await;
    let fault = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>
            <s:Fault><s:Code><s:Value>s:Receiver</s:Value>
            <s:Subcode><s:Value>ter:ActionNotSupported</s:Value></s:Subcode></s:Code>
            <s:Reason><s:Text>Optional Action Not Implemented</s:Text></s:Reason></s:Fault>
          </s:Body></s:Envelope>"#;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_raw(fault, "application/soap+xml"))
        .mount(&server)
        .await;

    let err = client_for(&server)
        .get_device_information()
        .await
        .unwrap_err();
    assert_matches!(err, OnvifError::Fault { code, reason } => {
        assert_eq!(code, "s:Receiver/ter:ActionNotSupported");
        assert_eq!(reason, "Optional Action Not Implemented");
    });
}

#[tokio::test]
async fn http_401_maps_to_unauthorized() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let err = client_for(&server)
        .get_device_information()
        .await
        .unwrap_err();
    assert_matches!(err, OnvifError::Unauthorized { status: 401 });
}

#[tokio::test]
async fn malformed_response_fails_cleanly() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("<oops", "application/soap+xml"))
        .mount(&server)
        .await;
    let err = client_for(&server)
        .get_device_information()
        .await
        .unwrap_err();
    assert_matches!(err, OnvifError::Parse(_));
}

#[tokio::test]
async fn missing_expected_element_fails_cleanly() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<Envelope><Body><SomethingElse/></Body></Envelope>",
            "application/soap+xml",
        ))
        .mount(&server)
        .await;
    let err = client_for(&server)
        .get_device_information()
        .await
        .unwrap_err();
    assert_matches!(err, OnvifError::Parse(_));
}

#[tokio::test]
async fn non_success_status_with_clean_body_maps_to_http() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(503)
                .set_body_raw("<Envelope><Body/></Envelope>", "application/soap+xml"),
        )
        .mount(&server)
        .await;
    let err = client_for(&server)
        .get_device_information()
        .await
        .unwrap_err();
    assert_matches!(err, OnvifError::Http { status: 503 });
}

#[tokio::test]
async fn connection_refused_is_transport() {
    // Bound but never listened on: it refuses connections, and no other test
    // is given the port while this one runs.
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind(([127, 0, 0, 1], 0).into()).unwrap();
    let address = closed.local_addr().unwrap();
    let url = Url::parse(&format!("http://{address}/onvif/device_service")).unwrap();
    let err = OnvifClient::new(url)
        .get_device_information()
        .await
        .unwrap_err();
    assert_matches!(err, OnvifError::Transport(_));
}

#[tokio::test]
async fn resolve_service_endpoints_retargets_media_and_events() {
    let server = MockServer::start().await;
    let caps = format!(
        r#"<Envelope xmlns="http://www.w3.org/2003/05/soap-envelope"><Body>
              <GetCapabilitiesResponse xmlns="http://www.onvif.org/ver10/device/wsdl">
                <Capabilities xmlns="http://www.onvif.org/ver10/schema">
                  <Media><XAddr>{0}/onvif/media</XAddr></Media>
                  <Events><XAddr>{0}/onvif/events</XAddr></Events>
                </Capabilities>
              </GetCapabilitiesResponse></Body></Envelope>"#,
        server.uri()
    );
    Mock::given(method("POST"))
        .and(path("/onvif/device_service"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(caps, "application/soap+xml"))
        .mount(&server)
        .await;

    let mut client = client_for(&server);
    let caps = client.resolve_service_endpoints().await.unwrap();
    assert!(caps.events_xaddr.is_some());
    assert_eq!(client.media_service_url().path(), "/onvif/media");
    assert_eq!(client.events_service_url().path(), "/onvif/events");

    // A device with no Events XAddr leaves the default untouched and
    // reports the absence to the caller.
    let server2 = MockServer::start().await;
    let caps2 = r#"<Envelope><Body><GetCapabilitiesResponse>
              <Capabilities><Media><XAddr>http://10.0.0.9/onvif/media</XAddr></Media></Capabilities>
            </GetCapabilitiesResponse></Body></Envelope>"#;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(caps2, "application/soap+xml"))
        .mount(&server2)
        .await;
    let mut client2 = client_for(&server2);
    let resolved = client2.resolve_service_endpoints().await.unwrap();
    assert!(resolved.events_xaddr.is_none());
    assert_eq!(client2.events_service_url().path(), "/onvif/device_service");
}

#[test]
fn credential_resolution_matches_ingest_contract() {
    let lookup = |key: &str| (key == "PW").then(|| "secret".to_string());
    assert_eq!(resolve_credentials(None, None, lookup).unwrap(), None);
    assert_eq!(
        resolve_credentials(Some("admin"), Some("PW"), lookup).unwrap(),
        Some(("admin".to_string(), "secret".to_string()))
    );
    assert_matches!(
        resolve_credentials(Some("admin"), Some("MISSING"), lookup),
        Err(OnvifError::Credentials(_))
    );
    assert_matches!(
        resolve_credentials(Some("admin"), None, lookup),
        Err(OnvifError::Credentials(_))
    );
    assert_matches!(
        resolve_credentials(None, Some("PW"), lookup),
        Err(OnvifError::Credentials(_))
    );
}

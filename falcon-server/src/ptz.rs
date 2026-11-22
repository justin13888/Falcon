//! ONVIF-backed [`PtzBackend`] (api/graphql.md "PTZ", stream/onvif.md D7):
//! the composition root's camera → ONVIF endpoint map and the lazy
//! capability/profile resolution behind the GraphQL PTZ surface.
//!
//! The endpoint source is **configuration only**: `cameras.<label>.onvif_url`
//! (configuration.md). A camera without the key — every runtime-added camera
//! included — has no PTZ capability: `supports` is `false` and every command
//! refuses with [`PtzCommandError::NotSupported`] **without any network
//! I/O**, so a non-ONVIF camera fails with a typed error, never a timeout.
//!
//! For a configured camera, the first command resolves the device once —
//! `GetCapabilities` (retargeting Media/PTZ at the advertised XAddrs;
//! `ptz_xaddr: None` means the device has no PTZ service), then
//! `GetProfiles`, selecting the **first profile that carries a PTZ
//! configuration** — and caches the outcome for the process lifetime.
//! Resolution is **per camera** (a `tokio::sync::OnceCell` per configured
//! endpoint, stream/onvif.md D7): concurrent first commands against the
//! same camera share one discovery, while distinct cameras never contend —
//! one slow device cannot serialize another camera's commands. Definitive
//! `NotSupported` outcomes (no PTZ service, no PTZ-capable profile) are
//! cached like success; transient transport failures are **not** cached and
//! the next command retries discovery. Devices do not re-profile between
//! requests; a camera swap is a config change and a restart
//! (configuration.md A1).

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use falcon_api::{PtzBackend, PtzCommandError};
use falcon_core::{CameraId, FalconConfig};
use falcon_ingest::{OnvifClient, OnvifError, PtzPreset, PtzVector};
use tokio::sync::OnceCell;
use tracing::info;
use url::Url;

/// One camera's configured ONVIF endpoint (`cameras.<label>.onvif_url` plus
/// the camera's own credential pair — ONVIF and RTSP share credentials,
/// stream/onvif.md D3).
#[derive(Debug, Clone)]
pub(crate) struct PtzEndpoint {
    pub device_url: Url,
    pub username: Option<String>,
    pub password_env: Option<String>,
}

/// A resolved device: the client retargeted at the advertised XAddrs and the
/// PTZ-capable profile token every command takes.
#[derive(Debug, Clone)]
struct ResolvedPtz {
    client: OnvifClient,
    profile_token: String,
}

/// A **definitive** per-camera resolution outcome, cached for the process
/// lifetime: either the device is ready for commands, or it declared itself
/// PTZ-less (no PTZ XAddr / no PTZ-capable profile) — re-asking would only
/// re-discover the same refusal. Transport-class failures never become a
/// `Resolution`; they surface as the initializer's error and stay uncached.
// One instance lives per configured camera inside a `OnceCell`; the size
// spread between variants is irrelevant at that population.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
enum Resolution {
    Ready(ResolvedPtz),
    NotSupported(String),
}

/// One configured camera's endpoint plus its private resolution cell.
/// Per-camera cells mean concurrent first commands on the same camera share
/// one discovery while distinct cameras never contend.
struct CameraSlot {
    endpoint: PtzEndpoint,
    cell: OnceCell<Resolution>,
}

pub(crate) struct OnvifPtzBackend {
    cameras: HashMap<CameraId, CameraSlot>,
}

impl OnvifPtzBackend {
    /// Build the camera → endpoint map from the loaded configuration.
    pub(crate) fn from_config(config: &FalconConfig) -> Self {
        Self::from_endpoints(
            config
                .cameras
                .values()
                .filter_map(|cam| {
                    cam.onvif_url.as_ref().map(|url| {
                        (
                            cam.id,
                            PtzEndpoint {
                                device_url: url.clone(),
                                username: cam.username.clone(),
                                password_env: cam.password_env.clone(),
                            },
                        )
                    })
                })
                .collect(),
        )
    }

    pub(crate) fn from_endpoints(endpoints: HashMap<CameraId, PtzEndpoint>) -> Self {
        Self {
            cameras: endpoints
                .into_iter()
                .map(|(id, endpoint)| {
                    (
                        id,
                        CameraSlot {
                            endpoint,
                            cell: OnceCell::new(),
                        },
                    )
                })
                .collect(),
        }
    }

    /// Resolve (and cache) the camera's ONVIF client + PTZ profile token
    /// through its private `OnceCell` (stream/onvif.md D7): concurrent
    /// first commands on one camera share a single discovery, other cameras
    /// resolve in parallel, a cached `NotSupported` refuses without network
    /// I/O, and a transport failure leaves the cell empty so the next
    /// command retries.
    async fn resolve(&self, camera_id: CameraId) -> Result<ResolvedPtz, PtzCommandError> {
        let Some(slot) = self.cameras.get(&camera_id) else {
            return Err(PtzCommandError::NotSupported(format!(
                "camera {camera_id} has no onvif_url configured"
            )));
        };
        let resolution = slot
            .cell
            .get_or_try_init(|| Self::discover(camera_id, &slot.endpoint))
            .await?;
        match resolution {
            Resolution::Ready(dev) => Ok(dev.clone()),
            Resolution::NotSupported(msg) => Err(PtzCommandError::NotSupported(msg.clone())),
        }
    }

    /// One discovery pass against the device. `Ok` is a **definitive**
    /// outcome (ready, or declared PTZ-less) that the caller caches; `Err`
    /// is transport-class (device unreachable, fault, parse) and is never
    /// cached — the device may simply be rebooting.
    async fn discover(
        camera_id: CameraId,
        endpoint: &PtzEndpoint,
    ) -> Result<Resolution, PtzCommandError> {
        let mut client = OnvifClient::new(endpoint.device_url.clone());
        if let (Some(username), Some(password_env)) = (&endpoint.username, &endpoint.password_env) {
            client = client.with_credentials(username.clone(), password_env.clone());
        }
        let caps = client
            .resolve_service_endpoints()
            .await
            .map_err(map_onvif)?;
        if caps.ptz_xaddr.is_none() {
            return Ok(Resolution::NotSupported(format!(
                "device at {} reports no PTZ service",
                endpoint.device_url
            )));
        }
        let profiles = client.get_profiles().await.map_err(map_onvif)?;
        let Some(profile) = profiles
            .iter()
            .find(|p| p.ptz_configuration_token.is_some())
        else {
            return Ok(Resolution::NotSupported(format!(
                "device at {} has no PTZ-capable media profile",
                endpoint.device_url
            )));
        };
        let entry = ResolvedPtz {
            client,
            profile_token: profile.token.clone(),
        };
        info!(
            camera_id = %camera_id,
            profile = %entry.profile_token,
            "resolved ONVIF PTZ endpoint"
        );
        Ok(Resolution::Ready(entry))
    }
}

/// Every ONVIF failure past the capability gate — transport, fault, parse,
/// credentials — is a device-side rejection: the GraphQL layer surfaces it
/// as a 500-class `ApiError::Internal` (api/graphql.md PTZ).
fn map_onvif(e: OnvifError) -> PtzCommandError {
    PtzCommandError::Device(e.to_string())
}

#[async_trait]
impl PtzBackend for OnvifPtzBackend {
    async fn supports(&self, camera_id: CameraId) -> bool {
        self.cameras.contains_key(&camera_id)
    }

    async fn continuous_move(
        &self,
        camera_id: CameraId,
        velocity: PtzVector,
        timeout: Option<Duration>,
    ) -> Result<(), PtzCommandError> {
        let dev = self.resolve(camera_id).await?;
        dev.client
            .continuous_move(&dev.profile_token, velocity, timeout)
            .await
            .map_err(map_onvif)
    }

    async fn stop(
        &self,
        camera_id: CameraId,
        pan_tilt: bool,
        zoom: bool,
    ) -> Result<(), PtzCommandError> {
        let dev = self.resolve(camera_id).await?;
        dev.client
            .stop(&dev.profile_token, pan_tilt, zoom)
            .await
            .map_err(map_onvif)
    }

    async fn absolute_move(
        &self,
        camera_id: CameraId,
        position: PtzVector,
        speed: Option<PtzVector>,
    ) -> Result<(), PtzCommandError> {
        let dev = self.resolve(camera_id).await?;
        dev.client
            .absolute_move(&dev.profile_token, position, speed)
            .await
            .map_err(map_onvif)
    }

    async fn relative_move(
        &self,
        camera_id: CameraId,
        translation: PtzVector,
        speed: Option<PtzVector>,
    ) -> Result<(), PtzCommandError> {
        let dev = self.resolve(camera_id).await?;
        dev.client
            .relative_move(&dev.profile_token, translation, speed)
            .await
            .map_err(map_onvif)
    }

    async fn goto_preset(
        &self,
        camera_id: CameraId,
        preset_token: &str,
    ) -> Result<(), PtzCommandError> {
        let dev = self.resolve(camera_id).await?;
        dev.client
            .goto_preset(&dev.profile_token, preset_token)
            .await
            .map_err(map_onvif)
    }

    async fn presets(&self, camera_id: CameraId) -> Result<Vec<PtzPreset>, PtzCommandError> {
        let dev = self.resolve(camera_id).await?;
        dev.client
            .get_presets(&dev.profile_token)
            .await
            .map_err(map_onvif)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use assert_matches::assert_matches;
    use falcon_ingest::PanTilt;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn endpoint_for(server: &MockServer) -> PtzEndpoint {
        PtzEndpoint {
            device_url: Url::parse(&format!("{}/onvif/device_service", server.uri())).unwrap(),
            username: None,
            password_env: None,
        }
    }

    fn backend_for(server: &MockServer, id: CameraId) -> OnvifPtzBackend {
        OnvifPtzBackend::from_endpoints(HashMap::from([(id, endpoint_for(server))]))
    }

    fn soap(body: &str) -> String {
        format!(
            r#"<Envelope xmlns="http://www.w3.org/2003/05/soap-envelope"><Body>{body}</Body></Envelope>"#
        )
    }

    /// GetCapabilities advertising Media + PTZ services on the mock server.
    async fn mount_capabilities(server: &MockServer, with_ptz: bool) {
        let ptz = if with_ptz {
            format!("<PTZ><XAddr>{}/onvif/ptz</XAddr></PTZ>", server.uri())
        } else {
            String::new()
        };
        let caps = soap(&format!(
            r#"<GetCapabilitiesResponse><Capabilities>
                 <Media><XAddr>{}/onvif/media</XAddr></Media>{ptz}
               </Capabilities></GetCapabilitiesResponse>"#,
            server.uri()
        ));
        Mock::given(method("POST"))
            .and(path("/onvif/device_service"))
            .and(body_string_contains("GetCapabilities"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(caps, "application/soap+xml"))
            .mount(server)
            .await;
    }

    /// GetProfiles at the advertised media XAddr: one video-only profile,
    /// then the PTZ-capable one the backend must select.
    async fn mount_profiles(server: &MockServer) {
        let profiles = soap(
            r#"<GetProfilesResponse>
                 <Profiles token="video_only"><Name>main</Name></Profiles>
                 <Profiles token="ptz_profile"><Name>ptz</Name>
                   <PTZConfiguration token="PTZCFG_1"/></Profiles>
               </GetProfilesResponse>"#,
        );
        Mock::given(method("POST"))
            .and(path("/onvif/media"))
            .and(body_string_contains("GetProfiles"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(profiles, "application/soap+xml"))
            .mount(server)
            .await;
    }

    /// Accept any PTZ-service POST with the named `<XxxResponse>` element.
    async fn mount_ptz_ok(server: &MockServer, operation: &str) {
        Mock::given(method("POST"))
            .and(path("/onvif/ptz"))
            .and(body_string_contains(operation))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                soap(&format!("<{operation}Response/>")),
                "application/soap+xml",
            ))
            .mount(server)
            .await;
    }

    /// Bodies of every request the PTZ service received, for golden
    /// assertions on the ONVIF mapping (S74's wiremock idiom).
    async fn ptz_bodies(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.url.path() == "/onvif/ptz")
            .map(|r| String::from_utf8(r.body).unwrap())
            .collect()
    }

    /// A camera with no `onvif_url` refuses with `NotSupported` and performs
    /// **zero** network I/O — the pinned no-timeout guarantee for non-ONVIF
    /// cameras (api/graphql.md PTZ).
    #[tokio::test]
    async fn unconfigured_camera_is_not_supported_without_io() {
        let backend = OnvifPtzBackend::from_endpoints(HashMap::new());
        let id = CameraId::new();
        assert!(!backend.supports(id).await);
        let err = backend.stop(id, true, true).await.expect_err("must refuse");
        assert_matches!(err, PtzCommandError::NotSupported(_));
        let err = backend.presets(id).await.expect_err("must refuse");
        assert_matches!(err, PtzCommandError::NotSupported(_));
    }

    /// A device whose capabilities carry no PTZ XAddr is `NotSupported`, and
    /// the backend never proceeds to `GetProfiles`. The outcome is
    /// **definitive and cached** (stream/onvif.md D7): a second command
    /// refuses again with zero additional network I/O instead of
    /// re-discovering the same refusal per command.
    #[tokio::test]
    async fn device_without_ptz_service_is_not_supported_and_the_outcome_is_cached() {
        let server = MockServer::start().await;
        mount_capabilities(&server, false).await;
        let id = CameraId::new();
        let backend = backend_for(&server, id);
        assert!(backend.supports(id).await, "endpoint is configured");

        let err = backend
            .continuous_move(
                id,
                PtzVector {
                    pan_tilt: Some(PanTilt { x: 0.5, y: 0.0 }),
                    zoom: None,
                },
                None,
            )
            .await
            .expect_err("no PTZ service must refuse");
        assert_matches!(err, PtzCommandError::NotSupported(msg) => {
            assert!(msg.contains("no PTZ service"), "{msg}");
        });
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "capabilities only, no GetProfiles");

        // Second command: same typed refusal, no further round trip.
        let err = backend
            .stop(id, true, true)
            .await
            .expect_err("still refuses");
        assert_matches!(err, PtzCommandError::NotSupported(_));
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "the NotSupported outcome is cached");
    }

    /// A transport-class discovery failure (device unreachable / non-SOAP
    /// answer) is a `Device` error and is **not** cached: once the device
    /// answers properly, the next command resolves and succeeds.
    #[tokio::test]
    async fn transient_discovery_failure_is_not_cached() {
        let server = MockServer::start().await;
        // No mocks mounted yet: the capabilities POST gets a bare 404.
        let id = CameraId::new();
        let backend = backend_for(&server, id);
        let err = backend
            .stop(id, true, true)
            .await
            .expect_err("unreachable discovery must fail");
        assert_matches!(err, PtzCommandError::Device(_));

        // The device comes back: discovery is retried and the command runs.
        mount_capabilities(&server, true).await;
        mount_profiles(&server).await;
        mount_ptz_ok(&server, "Stop").await;
        backend
            .stop(id, true, true)
            .await
            .expect("retry after a transient failure must resolve");
        let bodies = ptz_bodies(&server).await;
        assert_eq!(bodies.len(), 1);
        assert!(bodies[0].contains("<tptz:Stop"));
    }

    /// A device whose profiles all lack a PTZ configuration is
    /// `NotSupported`.
    #[tokio::test]
    async fn device_without_ptz_profile_is_not_supported() {
        let server = MockServer::start().await;
        mount_capabilities(&server, true).await;
        let profiles = soap(
            r#"<GetProfilesResponse>
                 <Profiles token="video_only"><Name>main</Name></Profiles>
               </GetProfilesResponse>"#,
        );
        Mock::given(method("POST"))
            .and(path("/onvif/media"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(profiles, "application/soap+xml"))
            .mount(&server)
            .await;

        let id = CameraId::new();
        let backend = backend_for(&server, id);
        let err = backend.presets(id).await.expect_err("must refuse");
        assert_matches!(err, PtzCommandError::NotSupported(msg) => {
            assert!(msg.contains("no PTZ-capable media profile"), "{msg}");
        });
    }

    /// Golden mapping test: each backend command resolves the PTZ-capable
    /// profile and issues its ONVIF operation with the arguments rendered
    /// into the pinned envelope shapes (stream/onvif.md).
    #[tokio::test]
    async fn commands_map_to_onvif_operations_against_the_resolved_profile() {
        let server = MockServer::start().await;
        mount_capabilities(&server, true).await;
        mount_profiles(&server).await;
        for op in [
            "ContinuousMove",
            "Stop",
            "AbsoluteMove",
            "RelativeMove",
            "GotoPreset",
        ] {
            mount_ptz_ok(&server, op).await;
        }
        let presets = soap(
            r#"<GetPresetsResponse>
                 <Preset token="1"><Name>Door</Name></Preset>
               </GetPresetsResponse>"#,
        );
        Mock::given(method("POST"))
            .and(path("/onvif/ptz"))
            .and(body_string_contains("GetPresets"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(presets, "application/soap+xml"))
            .mount(&server)
            .await;

        let id = CameraId::new();
        let backend = backend_for(&server, id);

        backend
            .continuous_move(
                id,
                PtzVector {
                    pan_tilt: Some(PanTilt { x: 0.5, y: -0.25 }),
                    zoom: Some(0.1),
                },
                Some(Duration::from_secs(2)),
            )
            .await
            .unwrap();
        backend.stop(id, true, false).await.unwrap();
        backend
            .absolute_move(
                id,
                PtzVector {
                    pan_tilt: Some(PanTilt { x: 0.0, y: 1.0 }),
                    zoom: Some(0.5),
                },
                Some(PtzVector {
                    pan_tilt: Some(PanTilt { x: 0.8, y: 0.8 }),
                    zoom: Some(0.8),
                }),
            )
            .await
            .unwrap();
        backend
            .relative_move(
                id,
                PtzVector {
                    pan_tilt: Some(PanTilt { x: -0.1, y: 0.0 }),
                    zoom: None,
                },
                None,
            )
            .await
            .unwrap();
        backend.goto_preset(id, "preset-7").await.unwrap();
        let got = backend.presets(id).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].token, "1");
        assert_eq!(got[0].name.as_deref(), Some("Door"));

        let bodies = ptz_bodies(&server).await;
        assert_eq!(bodies.len(), 6);
        // Every operation runs against the PTZ-capable profile's token —
        // never the video-only one.
        for body in &bodies {
            assert!(
                body.contains("<tptz:ProfileToken>ptz_profile</tptz:ProfileToken>"),
                "{body}"
            );
            assert!(!body.contains("video_only"), "{body}");
        }
        assert!(bodies[0].contains("<tptz:ContinuousMove"));
        assert!(bodies[0].contains(r#"<tt:PanTilt x="0.5" y="-0.25"/>"#));
        assert!(bodies[0].contains(r#"<tt:Zoom x="0.1"/>"#));
        assert!(bodies[0].contains("<tptz:Timeout>PT2S</tptz:Timeout>"));
        assert!(bodies[1].contains("<tptz:PanTilt>true</tptz:PanTilt>"));
        assert!(bodies[1].contains("<tptz:Zoom>false</tptz:Zoom>"));
        assert!(bodies[2].contains(
            r#"<tptz:Position><tt:PanTilt x="0" y="1"/><tt:Zoom x="0.5"/></tptz:Position>"#
        ));
        assert!(bodies[2].contains(
            r#"<tptz:Speed><tt:PanTilt x="0.8" y="0.8"/><tt:Zoom x="0.8"/></tptz:Speed>"#
        ));
        assert!(
            bodies[3]
                .contains(r#"<tptz:Translation><tt:PanTilt x="-0.1" y="0"/></tptz:Translation>"#)
        );
        assert!(!bodies[3].contains("Speed"), "absent speed is omitted");
        assert!(bodies[4].contains("<tptz:PresetToken>preset-7</tptz:PresetToken>"));
        assert!(bodies[5].contains("<tptz:GetPresets"));

        // Resolution ran once: exactly one GetCapabilities and one
        // GetProfiles across all six commands.
        let all = server.received_requests().await.unwrap();
        let device_calls = all
            .iter()
            .filter(|r| r.url.path() == "/onvif/device_service")
            .count();
        let media_calls = all
            .iter()
            .filter(|r| r.url.path() == "/onvif/media")
            .count();
        assert_eq!(device_calls, 1, "capability resolution is cached");
        assert_eq!(media_calls, 1, "profile resolution is cached");
    }

    /// A device that answers a command with a SOAP fault surfaces as a
    /// `Device` error (the GraphQL layer's 500-class path), not a panic and
    /// not `NotSupported`.
    #[tokio::test]
    async fn device_fault_on_command_maps_to_device_error() {
        let server = MockServer::start().await;
        mount_capabilities(&server, true).await;
        mount_profiles(&server).await;
        let fault = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>
            <s:Fault><s:Code><s:Value>s:Receiver</s:Value></s:Code>
            <s:Reason><s:Text>preset does not exist</s:Text></s:Reason></s:Fault>
          </s:Body></s:Envelope>"#;
        Mock::given(method("POST"))
            .and(path("/onvif/ptz"))
            .respond_with(ResponseTemplate::new(500).set_body_raw(fault, "application/soap+xml"))
            .mount(&server)
            .await;

        let id = CameraId::new();
        let backend = backend_for(&server, id);
        let err = backend
            .goto_preset(id, "ghost")
            .await
            .expect_err("fault must surface");
        assert_matches!(err, PtzCommandError::Device(msg) => {
            assert!(msg.contains("preset does not exist"), "{msg}");
        });
    }

    /// `from_config` maps exactly the cameras that declare `onvif_url`,
    /// carrying the camera's own credential pair (stream/onvif.md D3).
    #[test]
    fn from_config_maps_only_onvif_cameras() {
        let mut config = FalconConfig::default();
        let with = testkit::synthetic_camera_config(CameraId::new());
        let mut with = with;
        with.onvif_url = Some(Url::parse("http://cam.lan/onvif/device_service").unwrap());
        with.username = Some("admin".to_string());
        with.password_env = Some("CAM_PW".to_string());
        let without = testkit::synthetic_camera_config(CameraId::new());
        let (with_id, without_id) = (with.id, without.id);
        config.cameras.insert("with".to_string(), with);
        config.cameras.insert("without".to_string(), without);

        let backend = OnvifPtzBackend::from_config(&config);
        assert!(backend.cameras.contains_key(&with_id));
        assert!(!backend.cameras.contains_key(&without_id));
        let ep = &backend.cameras[&with_id].endpoint;
        assert_eq!(
            ep.device_url.as_str(),
            "http://cam.lan/onvif/device_service"
        );
        assert_eq!(ep.username.as_deref(), Some("admin"));
        assert_eq!(ep.password_env.as_deref(), Some("CAM_PW"));
    }
}

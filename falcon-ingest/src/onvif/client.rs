//! The ONVIF client: one HTTP/SOAP request cycle shared by the Device,
//! Media, and Events services (stream/onvif.md).

mod address;
mod pull_point;
mod transport;

use std::time::Duration;

use tracing::warn;
use url::Url;

use super::device::{self, Capabilities, DeviceInformation};
use super::error::OnvifError;
use super::media::{self, MediaProfile};
use super::soap::XmlNode;

pub(crate) use address::check_device_supplied_url;

/// Default per-request timeout budget.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Which service endpoint a request is addressed to.
#[derive(Debug, Clone, Copy)]
enum Service {
    Device,
    Media,
}

/// A typed ONVIF Profile S client for one device.
///
/// Construction is I/O-free: `new` captures the device-service URL and
/// [`with_credentials`](Self::with_credentials) the camera-config credential
/// pair (`username` + `password_env`, the same env-indirect scheme the RTSP
/// ingest uses — configuration.md D5). The password is resolved from the
/// environment per request, and every authenticated request carries a fresh
/// WS-UsernameToken digest header (stream/onvif.md D3).
///
/// Media and Events requests default to the device-service URL; call
/// [`resolve_service_endpoints`](Self::resolve_service_endpoints) (or the
/// `with_*_url` setters) to address the per-service XAddrs a device
/// advertises via `GetCapabilities`.
#[derive(Debug, Clone)]
pub struct OnvifClient {
    http: reqwest::Client,
    device_url: Url,
    media_url: Url,
    events_url: Url,
    username: Option<String>,
    password_env: Option<String>,
    /// A password held in memory, unsealed from the database (adr/0046);
    /// it takes precedence over `password_env`.
    password: Option<falcon_core::CameraPassword>,
    timeout: Duration,
    /// How `password_env` is read. Production: `std::env::var`. Injectable
    /// so credential-bearing tests stay hermetic (edition 2024 makes
    /// `set_var` unsafe, and `unsafe_code = forbid` rules it out anyway).
    env_lookup: fn(&str) -> Option<String>,
}

impl OnvifClient {
    /// Capture the device-service URL (conventionally
    /// `http://<host>/onvif/device_service`). No I/O happens here.
    #[must_use]
    pub fn new(device_service_url: Url) -> Self {
        Self {
            // Redirects are never followed. ONVIF's own redirection is the
            // Capabilities XAddrs and a pull point's SubscriptionReference,
            // both of which are screened before they are adopted; an HTTP 3xx
            // moves the target after that screen has passed. `build` fails
            // only on TLS or resolver initialization, which is a
            // process-level fault rather than a per-camera one.
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("reqwest client with a redirect policy and no other configuration"),
            media_url: device_service_url.clone(),
            events_url: device_service_url.clone(),
            device_url: device_service_url,
            username: None,
            password_env: None,
            password: None,
            timeout: DEFAULT_TIMEOUT,
            env_lookup: |key| std::env::var(key).ok(),
        }
    }

    /// Test seam: override how `password_env` is resolved.
    #[cfg(test)]
    fn with_env_lookup(mut self, lookup: fn(&str) -> Option<String>) -> Self {
        self.env_lookup = lookup;
        self
    }

    /// Authenticate as `username`, reading the password from the env var
    /// named by `password_env` at request time — the password itself never
    /// sits in config or in this struct (configuration.md D5).
    #[must_use]
    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password_env: impl Into<String>,
    ) -> Self {
        self.username = Some(username.into());
        self.password_env = Some(password_env.into());
        self
    }

    /// Authenticate as `username` with a password held in memory: a
    /// camera's credentials unsealed from the database (adr/0046).
    /// Replaces any [`with_credentials`](Self::with_credentials) pair.
    #[must_use]
    pub fn with_password(
        mut self,
        username: impl Into<String>,
        password: falcon_core::CameraPassword,
    ) -> Self {
        self.username = Some(username.into());
        self.password_env = None;
        self.password = Some(password);
        self
    }

    /// Address Media-service requests to this URL instead of the device URL.
    #[must_use]
    pub fn with_media_url(mut self, url: Url) -> Self {
        self.media_url = url;
        self
    }

    /// Address Events-service requests to this URL instead of the device URL.
    #[must_use]
    pub fn with_events_url(mut self, url: Url) -> Self {
        self.events_url = url;
        self
    }

    /// Override the per-request timeout budget (default 10 s).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The device-service URL this client addresses.
    #[must_use]
    pub fn device_service_url(&self) -> &Url {
        &self.device_url
    }

    /// The Media-service URL this client addresses.
    #[must_use]
    pub fn media_service_url(&self) -> &Url {
        &self.media_url
    }

    /// The Events-service URL this client addresses.
    #[must_use]
    pub fn events_service_url(&self) -> &Url {
        &self.events_url
    }

    // -- Device service -----------------------------------------------------

    /// ONVIF Device `GetDeviceInformation`: manufacturer, model, firmware,
    /// serial number, hardware id.
    pub async fn get_device_information(&self) -> Result<DeviceInformation, OnvifError> {
        let doc = self
            .call(Service::Device, device::GET_DEVICE_INFORMATION)
            .await?;
        device::parse_device_information(&doc)
    }

    /// ONVIF Device `GetCapabilities`: the per-service XAddrs the device
    /// advertises (Media and Events when present).
    pub async fn get_capabilities(&self) -> Result<Capabilities, OnvifError> {
        let doc = self.call(Service::Device, device::GET_CAPABILITIES).await?;
        device::parse_capabilities(&doc)
    }

    /// ONVIF Device `GetScopes`: the device's scope URIs (e.g.
    /// `onvif://www.onvif.org/Profile/Streaming`). The `Profile/…` scopes are
    /// how a device declares which ONVIF profiles it conforms to — the
    /// compatibility report's `onvif.profiles` source
    /// (operations/camera-compatibility.md).
    pub async fn get_scopes(&self) -> Result<Vec<String>, OnvifError> {
        let doc = self.call(Service::Device, device::GET_SCOPES).await?;
        device::parse_scopes(&doc)
    }

    /// Fetch `GetCapabilities` and retarget this client's Media/Events
    /// requests at the advertised XAddrs. Returns the capabilities for
    /// inspection (e.g. `events_xaddr: None` means the device has no Events
    /// service).
    pub async fn resolve_service_endpoints(&mut self) -> Result<Capabilities, OnvifError> {
        let caps = self.get_capabilities().await?;
        let device_url = self.device_url.clone();
        // Every XAddr here is a URL the *device* chose. Adopting one moves
        // where Falcon sends authenticated SOAP, so each is screened before
        // it is trusted; a device that names somewhere implausible keeps the
        // configured endpoint rather than failing the camera outright.
        for (target, candidate, what) in [
            (
                &mut self.media_url,
                caps.media_xaddr.as_ref(),
                "media XAddr",
            ),
            (
                &mut self.events_url,
                caps.events_xaddr.as_ref(),
                "events XAddr",
            ),
        ] {
            let Some(url) = candidate else { continue };
            match check_device_supplied_url(url, &device_url, what).await {
                Ok(()) => *target = url.clone(),
                Err(err) => warn!(%url, what, error = %err, "ignoring device-supplied XAddr"),
            }
        }
        Ok(caps)
    }

    // -- Media service ------------------------------------------------------

    /// ONVIF Media `GetProfiles`: every media profile the device exposes.
    pub async fn get_profiles(&self) -> Result<Vec<MediaProfile>, OnvifError> {
        let doc = self.call(Service::Media, media::GET_PROFILES).await?;
        media::parse_profiles(&doc)
    }

    /// ONVIF Media `GetStreamUri` for one profile, requesting an RTSP
    /// (`RTP-Unicast`) URI — the transport Falcon ingests
    /// (stream/ingest.md).
    pub async fn get_stream_uri(&self, profile_token: &str) -> Result<Url, OnvifError> {
        let body = media::get_stream_uri_body(profile_token);
        let doc = self.call(Service::Media, &body).await?;
        media::parse_stream_uri(&doc)
    }

    /// POST one SOAP envelope and parse the response. SOAP faults, auth
    /// refusals, bad statuses, over-long bodies, and malformed XML all
    /// surface as typed [`OnvifError`]s.
    async fn call(&self, service: Service, body: &str) -> Result<XmlNode, OnvifError> {
        let url = match service {
            Service::Device => &self.device_url,
            Service::Media => &self.media_url,
        };
        self.call_raw(url.clone(), None, None, body)
            .await
            .map(|(doc, _raw)| doc)
    }
}

/// A command response must contain its `<XxxResponse>` element; a device
/// that answers something else gets a typed parse error, not silent success.
fn expect_response(doc: &XmlNode, local: &str) -> Result<(), OnvifError> {
    doc.require(local).map(|_| ())
}

/// Resolve the camera-config credential pair. `Ok(None)` means anonymous;
/// a half-configured pair or a missing env var is a typed error (the same
/// contract as the RTSP ingest's credential resolution, stream/ingest.md).
fn resolve_credentials(
    username: Option<&str>,
    password_env: Option<&str>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<(String, String)>, OnvifError> {
    match (username, password_env) {
        (None, None) => Ok(None),
        (Some(username), Some(env_key)) => match lookup(env_key) {
            Some(password) => Ok(Some((username.to_string(), password))),
            None => Err(OnvifError::Credentials(format!(
                "password env var {env_key} is not set or not readable"
            ))),
        },
        (Some(_), None) => Err(OnvifError::Credentials(
            "username set without password_env".to_string(),
        )),
        (None, Some(_)) => Err(OnvifError::Credentials(
            "password_env set without username".to_string(),
        )),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;

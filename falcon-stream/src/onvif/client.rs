//! The ONVIF client: one HTTP/SOAP request cycle shared by the Device,
//! Media, and PTZ services (stream/onvif.md).

use std::net::IpAddr;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use tracing::warn;
use url::Url;

use super::device::{self, Capabilities, DeviceInformation};
use super::error::OnvifError;
use super::events::{self, MotionNotification, PullPointSubscription};
use super::media::{self, MediaProfile};
use super::ptz::{self, PtzPreset, PtzVector};
use super::soap::{self, XmlNode};

/// Default per-request timeout budget.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum SOAP response body accepted from a device. ONVIF responses are a
/// few KiB; the cap bounds memory against a hostile or broken device.
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Which service endpoint a request is addressed to.
#[derive(Debug, Clone, Copy)]
enum Service {
    Device,
    Media,
    Ptz,
}

/// Screen a URL the *device* supplied before Falcon sends anything to it.
///
/// ONVIF hands the device three chances to redirect Falcon — the Capabilities
/// XAddrs and the `SubscriptionReference/Address` of a pull point — and
/// WS-BaseNotification legitimately permits the last of these to name a
/// different host, so this cannot be pinned to the configured endpoint
/// without breaking conforming devices ([stream/onvif.md] D9).
///
/// What it does block is the shape that only ever means trouble. Before
/// pull-point events the client ran solely on operator action; it now loops
/// unattended for the process lifetime, which turns a hostile or spoofed
/// camera into a durable POST primitive aimed at whatever Falcon can reach
/// and the camera cannot — the loopback interface of the Falcon host, or a
/// cloud instance's link-local metadata endpoint. Cameras are the least
/// trustworthy devices on a surveillance network and the usual way onto one,
/// so those targets are refused unless the configured device URL already
/// names that same host, and everything else is allowed through.
pub(crate) async fn check_device_supplied_url(
    url: &Url,
    configured: &Url,
    what: &str,
) -> Result<(), OnvifError> {
    check_device_supplied_url_resolving(url, configured, what, resolve_host).await
}

/// How long a device-supplied hostname is given to resolve. `getaddrinfo`
/// runs on a blocking thread that dropping this future does not cancel, and
/// glibc will sit on an unreachable resolver for tens of seconds — long
/// enough for a camera naming a black-holed nameserver to hold up the
/// shutdown drain.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// Every address a host names, or `None` when it names none — a name that
/// does not resolve, or that does not resolve in time.
async fn resolve_host(name: String, port: u16) -> Option<Vec<IpAddr>> {
    let resolved = tokio::time::timeout(RESOLVE_TIMEOUT, tokio::net::lookup_host((name, port)))
        .await
        .ok()?
        .ok()?;
    let addrs: Vec<IpAddr> = resolved.map(|addr| addr.ip()).collect();
    (!addrs.is_empty()).then_some(addrs)
}

/// [`check_device_supplied_url`] with the resolver injected, so the screen
/// can be tested against a name without depending on what DNS says today.
async fn check_device_supplied_url_resolving<F, Fut>(
    url: &Url,
    configured: &Url,
    what: &str,
    resolve: F,
) -> Result<(), OnvifError>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = Option<Vec<IpAddr>>>,
{
    if !matches!(url.scheme(), "http" | "https") {
        return Err(OnvifError::Parse(format!(
            "{what} {url} uses scheme {:?}; only http and https are accepted",
            url.scheme()
        )));
    }
    let Some(host) = url.host() else {
        return Err(OnvifError::Parse(format!("{what} {url} has no host")));
    };
    // The camera's own host is already trusted: the operator pointed Falcon
    // at it. An operator who configures a camera behind a loopback tunnel or
    // a local proxy means it, and refusing that would break a deployment
    // Falcon supports to guard against nothing. What is screened below is a
    // device *escalating* off its own address onto a more sensitive one.
    // The camera's own host *and port* are already trusted: the operator
    // pointed Falcon at exactly that endpoint. Matching on host alone would
    // hand a camera configured behind a loopback tunnel every other port on
    // the Falcon host, which is the escalation this screen exists to stop.
    if Some(&host) == configured.host().as_ref()
        && url.port_or_known_default() == configured.port_or_known_default()
    {
        return Ok(());
    }
    let ip = match &host {
        url::Host::Ipv4(v4) => Some(IpAddr::V4(*v4)),
        // An IPv4-mapped v6 literal reaches the v4 address it embeds on a
        // dual-stack host, and `Ipv6Addr::is_loopback` is false for
        // `::ffff:127.0.0.1` — so unwrap the mapping before judging it,
        // rather than letting the longer spelling of loopback through.
        url::Host::Ipv6(v6) => Some(match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(*v6),
        }),
        // `localhost` is loopback by name on every platform Falcon runs on,
        // and is the obvious spelling to reach for — but it is only the
        // obvious one. A name is worth exactly what it resolves to, so every
        // other name is resolved and each address it reaches is judged
        // below. Refusing names outright would break conforming devices,
        // which WS-BaseNotification permits to name another host.
        url::Host::Domain(name) => {
            let name = name.trim_end_matches('.');
            if name == "localhost" || name.ends_with(".localhost") {
                return Err(OnvifError::Parse(format!(
                    "{what} {url} names localhost; a camera must not redirect Falcon at the \
                     host's own network"
                )));
            }
            // Failing closed. An unresolvable name is one Falcon cannot
            // reach anyway, so refusing it costs nothing — and treating "no
            // answer" as "no blocked address" would let a camera pass the
            // screen by having its own nameserver answer this query with
            // SERVFAIL and the connect's query with loopback.
            let Some(addrs) =
                resolve(name.to_owned(), url.port_or_known_default().unwrap_or(80)).await
            else {
                return Err(OnvifError::Parse(format!(
                    "{what} {url} does not resolve; a device-supplied host is screened by \
                     the addresses it names, and one that names none cannot be screened"
                )));
            };
            for ip in addrs {
                if is_blocked(ip) {
                    return Err(blocked_error(url, what, ip));
                }
            }
            None
        }
    };
    if let Some(ip) = ip
        && is_blocked(ip)
    {
        return Err(blocked_error(url, what, ip));
    }
    Ok(())
}

/// Addresses a camera must never be able to point Falcon at: the Falcon
/// host's own loopback, the link-local range that carries cloud metadata
/// endpoints, and the unspecified/broadcast catch-alls.
fn is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn blocked_error(url: &Url, what: &str, ip: IpAddr) -> OnvifError {
    OnvifError::Parse(format!(
        "{what} {url} points at {ip}, which is loopback, link-local, or unspecified; \
         a camera must not redirect Falcon at the host's own network"
    ))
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
/// Media and PTZ requests default to the device-service URL; call
/// [`resolve_service_endpoints`](Self::resolve_service_endpoints) (or the
/// `with_*_url` setters) to address the per-service XAddrs a device
/// advertises via `GetCapabilities`.
#[derive(Debug, Clone)]
pub struct OnvifClient {
    http: reqwest::Client,
    device_url: Url,
    media_url: Url,
    ptz_url: Url,
    events_url: Url,
    username: Option<String>,
    password_env: Option<String>,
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
            ptz_url: device_service_url.clone(),
            events_url: device_service_url.clone(),
            device_url: device_service_url,
            username: None,
            password_env: None,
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

    /// Address Media-service requests to this URL instead of the device URL.
    #[must_use]
    pub fn with_media_url(mut self, url: Url) -> Self {
        self.media_url = url;
        self
    }

    /// Address PTZ-service requests to this URL instead of the device URL.
    #[must_use]
    pub fn with_ptz_url(mut self, url: Url) -> Self {
        self.ptz_url = url;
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

    /// The PTZ-service URL this client addresses.
    #[must_use]
    pub fn ptz_service_url(&self) -> &Url {
        &self.ptz_url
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
    /// advertises (Media, PTZ, Events when present).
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

    /// Fetch `GetCapabilities` and retarget this client's Media/PTZ requests
    /// at the advertised XAddrs. Returns the capabilities for inspection
    /// (e.g. `ptz_xaddr: None` means the device has no PTZ service).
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
            (&mut self.ptz_url, caps.ptz_xaddr.as_ref(), "ptz XAddr"),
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

    // -- PTZ service --------------------------------------------------------

    /// ONVIF PTZ `ContinuousMove`: start moving at `velocity` until
    /// [`stop`](Self::stop) or the device-enforced `timeout` elapses
    /// (`None` = the device's default deadman).
    pub async fn continuous_move(
        &self,
        profile_token: &str,
        velocity: PtzVector,
        timeout: Option<Duration>,
    ) -> Result<(), OnvifError> {
        let body = ptz::continuous_move_body(profile_token, velocity, timeout);
        let doc = self.call(Service::Ptz, &body).await?;
        expect_response(&doc, "ContinuousMoveResponse")
    }

    /// ONVIF PTZ `Stop`: halt pan/tilt and/or zoom motion.
    pub async fn stop(
        &self,
        profile_token: &str,
        pan_tilt: bool,
        zoom: bool,
    ) -> Result<(), OnvifError> {
        let body = ptz::stop_body(profile_token, pan_tilt, zoom);
        let doc = self.call(Service::Ptz, &body).await?;
        expect_response(&doc, "StopResponse")
    }

    /// ONVIF PTZ `AbsoluteMove`: move to `position` in the device's
    /// normalized coordinate space, optionally at `speed`.
    pub async fn absolute_move(
        &self,
        profile_token: &str,
        position: PtzVector,
        speed: Option<PtzVector>,
    ) -> Result<(), OnvifError> {
        let body = ptz::absolute_move_body(profile_token, position, speed);
        let doc = self.call(Service::Ptz, &body).await?;
        expect_response(&doc, "AbsoluteMoveResponse")
    }

    /// ONVIF PTZ `RelativeMove`: move by `translation` from the current
    /// position, optionally at `speed`.
    pub async fn relative_move(
        &self,
        profile_token: &str,
        translation: PtzVector,
        speed: Option<PtzVector>,
    ) -> Result<(), OnvifError> {
        let body = ptz::relative_move_body(profile_token, translation, speed);
        let doc = self.call(Service::Ptz, &body).await?;
        expect_response(&doc, "RelativeMoveResponse")
    }

    /// ONVIF PTZ `GotoPreset`: recall a preset by its device-side token
    /// (enumerated by [`get_presets`](Self::get_presets)).
    pub async fn goto_preset(
        &self,
        profile_token: &str,
        preset_token: &str,
    ) -> Result<(), OnvifError> {
        let body = ptz::goto_preset_body(profile_token, preset_token);
        let doc = self.call(Service::Ptz, &body).await?;
        expect_response(&doc, "GotoPresetResponse")
    }

    /// ONVIF PTZ `GetPresets`: the device's stored presets for one profile.
    pub async fn get_presets(&self, profile_token: &str) -> Result<Vec<PtzPreset>, OnvifError> {
        let body = ptz::get_presets_body(profile_token);
        let doc = self.call(Service::Ptz, &body).await?;
        ptz::parse_presets(&doc)
    }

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

    // -- request cycle ------------------------------------------------------

    /// Build the WS-Security header for one request: fresh 16-byte nonce,
    /// fresh `Created` timestamp, digest per the ONVIF construction.
    /// `Ok(None)` means anonymous (no credentials configured).
    fn security_header(&self) -> Result<Option<String>, OnvifError> {
        let Some((username, password)) = resolve_credentials(
            self.username.as_deref(),
            self.password_env.as_deref(),
            self.env_lookup,
        )?
        else {
            return Ok(None);
        };
        let nonce: [u8; 16] = rand::random();
        let created = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        Ok(Some(soap::username_token_header(
            &username, &password, &nonce, &created,
        )))
    }

    /// POST one SOAP envelope and parse the response. SOAP faults, auth
    /// refusals, bad statuses, over-long bodies, and malformed XML all
    /// surface as typed [`OnvifError`]s.
    async fn call(&self, service: Service, body: &str) -> Result<XmlNode, OnvifError> {
        let url = match service {
            Service::Device => &self.device_url,
            Service::Media => &self.media_url,
            Service::Ptz => &self.ptz_url,
        };
        self.call_raw(url.clone(), None, None, body)
            .await
            .map(|(doc, _raw)| doc)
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

    /// POST to an explicit URL, optionally carrying a WS-Addressing action,
    /// and return the parsed document *and* the raw body — reference
    /// parameters must be lifted from the untouched bytes
    /// ([`events::parse_subscription`]).
    async fn call_raw(
        &self,
        url: Url,
        action: Option<&str>,
        reference_parameters: Option<&str>,
        body: &str,
    ) -> Result<(XmlNode, Vec<u8>), OnvifError> {
        let header =
            action.map(|action| events::addressing_header(&url, action, reference_parameters));
        self.call_inner(url, header, body, self.timeout).await
    }

    async fn call_inner(
        &self,
        url: Url,
        extra_header: Option<String>,
        body: &str,
        deadline: Duration,
    ) -> Result<(XmlNode, Vec<u8>), OnvifError> {
        let header = match (self.security_header()?, extra_header) {
            (Some(security), Some(extra)) => Some(format!("{security}{extra}")),
            (Some(only), None) | (None, Some(only)) => Some(only),
            (None, None) => None,
        };
        let envelope = soap::envelope(header.as_deref(), body);

        let response = self
            .http
            .post(url)
            .timeout(deadline)
            .header("Content-Type", "application/soap+xml; charset=utf-8")
            .body(envelope)
            .send()
            .await
            .map_err(|err| self.map_reqwest_with(err, deadline))?;

        let status = response.status().as_u16();
        let body = read_capped(response, deadline).await?;

        // Auth refusal dominates: a 401/403 body is rarely useful SOAP.
        if status == 401 || status == 403 {
            return Err(OnvifError::Unauthorized { status });
        }

        match soap::parse_response(&body) {
            // Well-formed, fault-free.
            Ok(doc) if (200..300).contains(&status) => Ok((doc, body)),
            // Non-success status but a clean body: report the status.
            Ok(_) => Err(OnvifError::Http { status }),
            // A SOAP fault is the most informative failure whatever the
            // HTTP status (devices fault with 400/500 alike).
            Err(fault @ OnvifError::Fault { .. }) => Err(fault),
            // Unparseable body: the status is the better signal when it was
            // an error status; otherwise report the malformation.
            Err(parse_err) => {
                if (200..300).contains(&status) {
                    Err(parse_err)
                } else {
                    Err(OnvifError::Http { status })
                }
            }
        }
    }

    fn map_reqwest_with(&self, err: reqwest::Error, deadline: Duration) -> OnvifError {
        if err.is_timeout() {
            OnvifError::Timeout {
                phase: "soap-call",
                after: deadline,
            }
        } else {
            OnvifError::Transport(err.to_string())
        }
    }
}

/// Read the response body with a hard byte cap so a hostile or broken device
/// cannot balloon memory.
async fn read_capped(
    mut response: reqwest::Response,
    timeout: Duration,
) -> Result<Vec<u8>, OnvifError> {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                    return Err(OnvifError::Parse(format!(
                        "response body exceeds {MAX_RESPONSE_BYTES} bytes"
                    )));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(err) if err.is_timeout() => {
                return Err(OnvifError::Timeout {
                    phase: "soap-call",
                    after: timeout,
                });
            }
            Err(err) => return Err(OnvifError::Transport(err.to_string())),
        }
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
mod tests {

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

        let client = OnvifClient::new(
            Url::parse(&format!("{}/onvif/device_service", camera.uri())).unwrap(),
        );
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

    use super::*;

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
                ResponseTemplate::new(200)
                    .set_body_raw(DEVICE_INFO_RESPONSE, "application/soap+xml"),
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
                ResponseTemplate::new(200)
                    .set_body_raw(DEVICE_INFO_RESPONSE, "application/soap+xml"),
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
                ResponseTemplate::new(200)
                    .set_body_raw(DEVICE_INFO_RESPONSE, "application/soap+xml"),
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
        // Bind-then-drop reserves a port nothing listens on.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let url = Url::parse(&format!("http://127.0.0.1:{port}/onvif/device_service")).unwrap();
        let err = OnvifClient::new(url)
            .get_device_information()
            .await
            .unwrap_err();
        assert_matches!(err, OnvifError::Transport(_));
    }

    #[tokio::test]
    async fn resolve_service_endpoints_retargets_media_and_ptz() {
        let server = MockServer::start().await;
        let caps = format!(
            r#"<Envelope xmlns="http://www.w3.org/2003/05/soap-envelope"><Body>
              <GetCapabilitiesResponse xmlns="http://www.onvif.org/ver10/device/wsdl">
                <Capabilities xmlns="http://www.onvif.org/ver10/schema">
                  <Media><XAddr>{0}/onvif/media</XAddr></Media>
                  <PTZ><XAddr>{0}/onvif/ptz</XAddr></PTZ>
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
        assert!(caps.ptz_xaddr.is_some());
        assert_eq!(client.media_service_url().path(), "/onvif/media");
        assert_eq!(client.ptz_service_url().path(), "/onvif/ptz");

        // A device with no PTZ XAddr leaves the default untouched and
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
        assert!(resolved.ptz_xaddr.is_none());
        assert_eq!(client2.ptz_service_url().path(), "/onvif/device_service");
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
}

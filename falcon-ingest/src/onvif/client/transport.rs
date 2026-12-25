//! One authenticated SOAP request and its bounded response.

use std::time::Duration;

use jiff::Timestamp;
use url::Url;

use super::{OnvifClient, resolve_credentials};
use crate::onvif::error::OnvifError;
use crate::onvif::events;
use crate::onvif::soap::{self, XmlNode};

/// Maximum SOAP response body accepted from a device. ONVIF responses are a
/// few KiB; the cap bounds memory against a hostile or broken device.
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

impl OnvifClient {
    // -- request cycle ------------------------------------------------------

    /// Build the WS-Security header for one request: fresh 16-byte nonce,
    /// fresh `Created` timestamp, digest per the ONVIF construction.
    /// `Ok(None)` means anonymous (no credentials configured).
    fn security_header(&self) -> Result<Option<String>, OnvifError> {
        if let (Some(username), Some(password)) = (&self.username, &self.password) {
            let nonce: [u8; 16] = rand::random();
            let created = format!("{:.3}", Timestamp::now());
            return Ok(Some(soap::username_token_header(
                username,
                password.expose(),
                &nonce,
                &created,
            )));
        }
        let Some((username, password)) = resolve_credentials(
            self.username.as_deref(),
            self.password_env.as_deref(),
            self.env_lookup,
        )?
        else {
            return Ok(None);
        };
        let nonce: [u8; 16] = rand::random();
        let created = format!("{:.3}", Timestamp::now());
        Ok(Some(soap::username_token_header(
            &username, &password, &nonce, &created,
        )))
    }

    /// POST to an explicit URL, optionally carrying a WS-Addressing action,
    /// and return the parsed document *and* the raw body — reference
    /// parameters must be lifted from the untouched bytes
    /// ([`events::parse_subscription`]).
    pub(super) async fn call_raw(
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

    pub(super) async fn call_inner(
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

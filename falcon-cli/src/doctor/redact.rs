//! Redaction: what a report may say about the site it was run at.
//!
//! A report is written to be published, so nothing that identifies a site
//! or unlocks a camera may survive into it: no host, port, user name,
//! password or query string. URLs keep their scheme and path, which say
//! what kind of camera it is. Free text (error details) has every secret
//! the run learnt replaced, because an RTSP or HTTP error routinely quotes
//! the address it failed to reach.

use sha2::{Digest as _, Sha256};
use url::Url;

/// What replaces a redacted value.
pub const REDACTED: &str = "<redacted>";

/// The secrets one run learnt, and the rules that keep them out of text.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    /// Longest first, so a secret containing another is replaced whole.
    secrets: Vec<String>,
}

impl Redactor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Learn one secret. Empty strings are ignored.
    pub fn learn(&mut self, secret: &str) {
        if secret.is_empty() || self.secrets.iter().any(|s| s == secret) {
            return;
        }
        self.secrets.push(secret.to_string());
        self.secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    }

    /// Learn everything in `url` that identifies a site: host, host with
    /// port, user name, password and query, raw and percent-decoded.
    pub fn learn_url(&mut self, url: &Url) {
        if let Some(host) = url.host_str() {
            self.learn(host);
            // IPv6 hosts appear bracketed in URLs and bare in socket
            // errors.
            self.learn(host.trim_start_matches('[').trim_end_matches(']'));
            if let Some(port) = url.port() {
                self.learn(&format!("{host}:{port}"));
            }
        }
        for raw in [url.username(), url.password().unwrap_or_default()] {
            self.learn(raw);
            if let Ok(decoded) = percent_decode(raw) {
                self.learn(&decoded);
            }
        }
        if let Some(query) = url.query() {
            self.learn(query);
        }
    }

    /// `text` with every learnt secret replaced, and every IPv4 address
    /// too: a device can name hosts the run never learnt (an ONVIF XAddr),
    /// and an error may quote one.
    #[must_use]
    pub fn text(&self, text: &str) -> String {
        let text = self.secrets.iter().fold(text.to_string(), |acc, secret| {
            acc.replace(secret, REDACTED)
        });
        redact_ipv4(&text)
    }

    /// `url` as `scheme://<redacted>/path`, with `?<redacted>` when it had a
    /// query. The path is kept: it names the camera's stream layout. Any
    /// learnt secret inside the path (some cameras take the password as a
    /// path segment) is replaced too.
    #[must_use]
    pub fn url(&self, url: &Url) -> String {
        let query = if url.query().is_some() {
            format!("?{REDACTED}")
        } else {
            String::new()
        };
        format!(
            "{}://{REDACTED}{}{query}",
            url.scheme(),
            self.text(url.path())
        )
    }
}

/// `text` with every dotted-quad IPv4 address replaced.
fn redact_ipv4(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(|c: char| c.is_ascii_digit()) {
        let (before, from) = rest.split_at(start);
        out.push_str(before);
        let run = from
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(from.len());
        let (candidate, after) = from.split_at(run);
        let octets: Vec<&str> = candidate.trim_end_matches('.').split('.').collect();
        let is_ipv4 = octets.len() == 4
            && octets
                .iter()
                .all(|o| !o.is_empty() && o.len() <= 3 && o.parse::<u8>().is_ok());
        if is_ipv4 {
            out.push_str(REDACTED);
            // Keep a sentence-ending dot.
            out.push_str(
                candidate
                    .get(candidate.trim_end_matches('.').len()..)
                    .unwrap_or_default(),
            );
        } else {
            out.push_str(candidate);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Percent-decode a URL component.
fn percent_decode(raw: &str) -> Result<String, std::string::FromUtf8Error> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&byte) = bytes.get(i) {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (byte, hex) {
            (b'%', Some(decoded)) => {
                out.push(decoded);
                i += 3;
            }
            _ => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out)
}

/// Hash a serial for publication:
///
/// ```text
/// serial_hash = hex( SHA-256(
///     b"falcon-camera-serial-v1" ||
///     manufacturer || 0x00 ||
///     model        || 0x00 ||
///     serial
/// ) )[0..16]
/// ```
///
/// Sixteen hex characters of a domain-separated SHA-256: deterministic, so
/// two reports of one device deduplicate, and not reversible. Unsalted on
/// purpose: a known serial can be confirmed, not recovered. Unchanged from
/// `falcon-camera-report/v1`, so a device hashes the same in both.
#[must_use]
pub fn serial_hash(manufacturer: &str, model: &str, serial: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"falcon-camera-serial-v1");
    hasher.update(manufacturer.as_bytes());
    hasher.update([0u8]);
    hasher.update(model.as_bytes());
    hasher.update([0u8]);
    hasher.update(serial.as_bytes());
    let mut hash = hex::encode(hasher.finalize());
    hash.truncate(16);
    hash
}

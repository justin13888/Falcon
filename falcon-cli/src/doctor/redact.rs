//! Redaction: what a report may say about the site it was run at.
//!
//! A report is written to be published, so nothing that identifies a site
//! or unlocks a camera may survive into it: no host, port, user name,
//! password or query string. URLs keep their scheme and path, which say
//! what kind of camera it is. Free text (error details) has every secret
//! the run learnt replaced, because an RTSP or HTTP error routinely quotes
//! the address it failed to reach. It also loses what an error can quote
//! that the run never learnt: the authority of every URL in it (and that
//! host wherever else the text names it), and every IPv4 and IPv6 literal,
//! such as the operator's own address in retina's `conn: <local>(me)->`
//! line.

use std::ops::Range;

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

    /// `text` with every learnt secret replaced, and what an error can
    /// quote without the run having learnt it: the authority and query of
    /// every URL in `text` (its host is then replaced wherever else `text`
    /// names it), and every IPv4 and IPv6 literal. A device can name hosts the
    /// run never learnt (an ONVIF XAddr), and the operator's own address
    /// is never learnt at all.
    #[must_use]
    pub fn text(&self, text: &str) -> String {
        let mut secrets = self.secrets.clone();
        for host in quoted_hosts(text) {
            if !host.is_empty() && !secrets.contains(&host) {
                secrets.push(host);
            }
        }
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let text = secrets
            .iter()
            .fold(redact_quoted_urls(text), |acc, secret| {
                acc.replace(secret.as_str(), REDACTED)
            });
        redact_ipv4(&redact_ipv6(&text))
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

/// What of one URL quoted in free text identifies a site.
struct QuotedUrl {
    /// `user@host:port`.
    authority: Range<usize>,
    /// What follows the `?`, when there is anything.
    query: Option<Range<usize>>,
}

/// Every `scheme://` URL quoted in `text`.
fn quoted_urls(text: &str) -> Vec<QuotedUrl> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = text.get(from..).and_then(|rest| rest.find("://")) {
        let sep = from + at;
        let start = sep + 3;
        from = start;
        // A scheme is a letter, then letters, digits, `+`, `-` or `.`.
        let scheme_start = text
            .get(..sep)
            .unwrap_or_default()
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map_or(0, |i| i + 1);
        if scheme_start == sep || !bytes.get(scheme_start).is_some_and(u8::is_ascii_alphabetic) {
            continue;
        }
        let mut end = start;
        let mut bracketed = false;
        while let Some(&b) = bytes.get(end) {
            match b {
                b'[' => bracketed = true,
                b']' if bracketed => bracketed = false,
                b']' | b'/' | b'?' | b'#' | b')' | b'<' | b'>' | b'"' | b'\'' | b',' | b';' => {
                    break;
                }
                b if b.is_ascii_whitespace() => break,
                _ => {}
            }
            end += 1;
        }
        if end == start {
            continue;
        }
        // The path runs to the end of the URL.
        let url_end = end
            + bytes
                .get(end..)
                .unwrap_or_default()
                .iter()
                .take_while(|&&b| !(b.is_ascii_whitespace() || b"#)<>\"'".contains(&b)))
                .count();
        let query = text
            .get(end..url_end)
            .and_then(|path| path.find('?'))
            .map(|q| end + q + 1..url_end)
            .filter(|query| !query.is_empty());
        out.push(QuotedUrl {
            authority: start..end,
            query,
        });
        from = url_end;
    }
    out
}

/// The host of each URL `text` quotes, bracketless for IPv6.
fn quoted_hosts(text: &str) -> Vec<String> {
    quoted_urls(text)
        .into_iter()
        .filter_map(|url| text.get(url.authority))
        .map(|authority| {
            let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            match host_port.strip_prefix('[') {
                Some(rest) => rest.split(']').next().unwrap_or_default(),
                None => host_port.split(':').next().unwrap_or_default(),
            }
            .to_string()
        })
        .collect()
}

/// `text` with the authority and query of every URL in it replaced.
fn redact_quoted_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let ranges = quoted_urls(text)
        .into_iter()
        .flat_map(|url| std::iter::once(url.authority).chain(url.query));
    for range in ranges {
        out.push_str(text.get(copied..range.start).unwrap_or_default());
        out.push_str(REDACTED);
        copied = range.end;
    }
    out.push_str(text.get(copied..).unwrap_or_default());
    out
}

/// `text` with every IPv6 literal replaced, its zone (`%eth0`) too. A
/// literal stands alone: one glued to a word (`Type::new`) is not one.
fn redact_ipv6(text: &str) -> String {
    let in_literal = |b: u8| b.is_ascii_hexdigit() || b == b':' || b == b'.';
    let word = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        if !bytes.get(i).copied().is_some_and(in_literal) {
            i += 1;
            continue;
        }
        let start = i;
        while bytes.get(i).copied().is_some_and(in_literal) {
            i += 1;
        }
        let literal = text
            .get(start..i)
            .unwrap_or_default()
            .trim_end_matches([':', '.']);
        let mut end = start + literal.len();
        if bytes.get(end) == Some(&b'%') {
            let zone = bytes
                .get(end + 1..)
                .unwrap_or_default()
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                .count();
            if zone > 0 {
                end += 1 + zone;
            }
        }
        let standalone =
            !word(start.checked_sub(1).and_then(|p| bytes.get(p))) && !word(bytes.get(end));
        if standalone
            && literal.contains(':')
            && literal.bytes().any(|b| b.is_ascii_hexdigit())
            && literal.parse::<std::net::Ipv6Addr>().is_ok()
        {
            out.push_str(text.get(copied..start).unwrap_or_default());
            out.push_str(REDACTED);
            copied = end;
            i = i.max(end);
        }
    }
    out.push_str(text.get(copied..).unwrap_or_default());
    out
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

/// Percent-decode a URL component. An escape is `%` and exactly two hex
/// digits (RFC 3986 §2.1); any other `%` is kept as written.
pub(super) fn percent_decode(raw: &str) -> Result<String, std::string::FromUtf8Error> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&byte) = bytes.get(i) {
        let hex = match bytes.get(i + 1..i + 3) {
            Some(&[high, low]) => hex_digit(high).zip(hex_digit(low)),
            _ => None,
        }
        .map(|(high, low)| high << 4 | low);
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

/// The value of one ASCII hex digit; `None` for anything else, a sign
/// included.
fn hex_digit(byte: u8) -> Option<u8> {
    char::from(byte)
        .to_digit(16)
        .and_then(|digit| u8::try_from(digit).ok())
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

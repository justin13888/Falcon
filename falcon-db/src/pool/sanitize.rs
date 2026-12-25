//! Strips secrets from a database URL before it reaches a log or an error.

use std::net::Ipv6Addr;

#[cfg(test)]
mod tests;

/// Shown instead of a string whose secret cannot be located.
const REDACTED: &str = "<redacted>";

/// The URL with what may hold a secret removed, for logs and errors: the
/// query string (`?password=…` is legal in a PostgreSQL URL), the userinfo's
/// password (`postgres://user:secret@host`), and the password pairs of a
/// libpq keyword/value string (`host=db password=…`), whether the pairs stand
/// alone or follow a URL. [`REDACTED`] where the secret cannot be located.
pub(super) fn sanitize_url(url: &str) -> String {
    without_secrets(url).unwrap_or_else(|| REDACTED.to_owned())
}

/// `url` without its secrets, or `None` where one has no boundary to cut it
/// at.
fn without_secrets(url: &str) -> Option<String> {
    let split = url.split_once("://");
    let Some((scheme, rest)) = split.filter(|(scheme, _)| is_scheme(scheme)) else {
        // Credentials after a `://` that follows no scheme: an environment
        // assignment, a quoted URL.
        if split.is_some_and(|(_, rest)| rest.contains('@')) {
            return None;
        }
        let kept = without_password_pairs(url)?;
        return Some(kept.split('?').next().unwrap_or(&kept).to_owned());
    };
    let (authority, tail) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    // Either the path or query holds an `@`, or an unencoded `/` or `?` in
    // the password ended the authority early.
    if tail.contains('@') {
        return None;
    }
    let path = tail.split('?').next().unwrap_or(tail);
    let shown = match authority.rsplit_once('@') {
        Some((userinfo, host)) => {
            let user = userinfo.split(':').next().unwrap_or_default();
            format!("{scheme}://{user}@{host}{path}")
        }
        // Without an `@`, what stands in the port's place may be a password.
        // SQLite has neither: its authority is the start of a path.
        None if scheme != "sqlite" && !has_only_a_port(authority) => return None,
        None => format!("{scheme}://{authority}{path}"),
    };
    without_password_pairs(&shown)
}

/// Whether nothing but a port, if anything, follows the host of an authority
/// without userinfo. An all-digit password that is a valid port cannot be
/// told from one.
fn has_only_a_port(authority: &str) -> bool {
    let address = authority.split_whitespace().next().unwrap_or_default();
    // The `:`s of an IPv6 host are inside its brackets.
    let after_ipv6 = address
        .strip_prefix('[')
        .and_then(|s| s.split_once(']'))
        .filter(|(host, _)| host.parse::<Ipv6Addr>().is_ok())
        .map(|(_, after)| after);
    let port = after_ipv6
        .unwrap_or(address)
        .split_once(':')
        .map_or("", |(_, port)| port);
    port.is_empty() || (port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok())
}

/// Whether `s` is a URL scheme: a letter, then letters, digits, `+`, `-` and
/// `.` (RFC 3986, section 3.1).
fn is_scheme(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// `s` with every libpq pair whose key names a password (`password`,
/// `sslpassword`) removed and every other whitespace-separated word kept
/// verbatim. A value is single-quoted (with `\'` and `\\` escapes) or runs to
/// the next unescaped whitespace, as libpq parses a keyword/value connection
/// string.
///
/// `None` where a password's extent is unclear: a bare word after its pair
/// may be the rest of it, and a pair inside another's value (`user=
/// password=…`, an unclosed quote) is not one libpq would read as a password.
fn without_password_pairs(s: &str) -> Option<String> {
    let mut dropped = false;
    let mut kept = Vec::new();
    let mut rest = s;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let key_end = rest
            .find(|c: char| c == '=' || c.is_whitespace())
            .unwrap_or(rest.len());
        let key = &rest[..key_end];
        let Some(value) = rest[key_end..].trim_start().strip_prefix('=') else {
            // A bare word, not a pair (`sqlite::memory:`, a file path).
            if dropped {
                return None;
            }
            kept.push(key);
            rest = &rest[key_end..];
            continue;
        };
        let value = value.trim_start();
        let consumed = rest.len() - value.len() + value_len(value);
        if names_password(key) {
            dropped = true;
        } else {
            kept.push(&rest[..consumed]);
        }
        rest = &rest[consumed..];
    }
    let kept = kept.join(" ");
    let holds_password = kept
        .match_indices('=')
        .any(|(i, _)| names_password(kept[..i].trim_end()));
    (!holds_password).then_some(kept)
}

/// Whether the key `s` is, or the text `s` ends in, a password's: libpq's
/// `password` and `sslpassword`, or the environment's `PGPASSWORD`.
fn names_password(s: &str) -> bool {
    s.to_ascii_lowercase().ends_with("password")
}

/// The byte length of the libpq value `s` starts with.
fn value_len(s: &str) -> usize {
    let quoted = s.starts_with('\'');
    let mut escaped = false;
    for (i, c) in s.char_indices().skip(usize::from(quoted)) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '\'' if quoted => return i + 1,
            c if !quoted && c.is_whitespace() => return i,
            _ => {}
        }
    }
    s.len()
}

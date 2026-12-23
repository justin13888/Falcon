//! Strips secrets from a database URL before it reaches a log or an error.

#[cfg(test)]
mod tests;

/// Shown instead of a string whose secret cannot be located.
const REDACTED: &str = "<redacted>";

/// The URL with what may hold a secret removed, for logs and errors: the
/// query string (`?password=…` is legal in a PostgreSQL URL) and the
/// userinfo's password (`postgres://user:secret@host`). A string that is
/// not a URL may be a libpq keyword/value string (`host=db password=…`), so
/// its `password` pair is dropped too, even where a value holds `://`.
///
/// Credentials after a `://` that does not follow a scheme (an environment
/// assignment, a quoted URL) have no boundary to cut them at, so such a
/// string is replaced by [`REDACTED`].
pub(super) fn sanitize_url(url: &str) -> String {
    let split = url.split_once("://");
    let Some((scheme, rest)) = split.filter(|(scheme, _)| is_scheme(scheme)) else {
        if split.is_some_and(|(_, rest)| rest.contains('@')) {
            return REDACTED.to_owned();
        }
        let kept = without_password_pair(url);
        return kept.split('?').next().unwrap_or(&kept).to_owned();
    };
    let rest = rest.split('?').next().unwrap_or(rest);
    let (authority, path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
    match authority.rsplit_once('@') {
        Some((userinfo, host)) => {
            let user = userinfo.split(':').next().unwrap_or_default();
            format!("{scheme}://{user}@{host}{path}")
        }
        None => format!("{scheme}://{rest}"),
    }
}

/// Whether `s` is a URL scheme: a letter, then letters, digits, `+`, `-` and
/// `.` (RFC 3986, section 3.1).
fn is_scheme(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// `s` with every libpq `password = value` pair removed and every other
/// whitespace-separated word kept verbatim. A value is single-quoted (with
/// `\'` and `\\` escapes) or runs to the next unescaped whitespace, as libpq
/// parses a keyword/value connection string.
fn without_password_pair(s: &str) -> String {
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
            kept.push(key);
            rest = &rest[key_end..];
            continue;
        };
        let value = value.trim_start();
        let consumed = rest.len() - value.len() + value_len(value);
        if key != "password" {
            kept.push(&rest[..consumed]);
        }
        rest = &rest[consumed..];
    }
    kept.join(" ")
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

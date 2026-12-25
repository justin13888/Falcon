//! Strips secrets from a database URL before it reaches a log or an error.

use std::net::Ipv6Addr;
use std::path::Path;

#[cfg(test)]
mod tests;

/// Shown instead of a string of no known form.
const REDACTED: &str = "<redacted>";

/// The libpq keywords whose pairs are shown. An unknown one may be a
/// misspelt `password`, or the rest of a password that holds a space.
const SHOWN_KEYWORDS: &[&str] = &[
    "application_name",
    "connect_timeout",
    "dbname",
    "host",
    "hostaddr",
    "port",
    "sslcert",
    "sslkey",
    "sslmode",
    "sslrootcert",
    "target_session_attrs",
    "user",
];

/// The address without its secrets, for logs and errors. It is shown only
/// where the whole string has one of the forms below, each of which holds no
/// secret or says exactly where it is; anything else is [`REDACTED`].
///
/// - A SQLite URL, without its query.
/// - `postgres://user:password@host:port/database?query`, or another server's
///   scheme, without the password and the query (`?password=…` is legal in a
///   PostgreSQL URL).
/// - A libpq keyword/value string (`host=db password=…`), without the pairs
///   that hold a password.
/// - The path of a SQLite file, which lacks only its `sqlite:`.
///
/// A secret written where a well-formed address holds something else cannot be
/// told from it, and is shown: `postgres://user:5432/secret` reads as a port
/// and a database, `postgres://user:pass@word` as a password and a host, and
/// `password=two host=words` as two pairs.
pub(super) fn sanitize_url(url: &str) -> String {
    let shown = if let Some(address) = url.strip_prefix("sqlite:") {
        sqlite_path(address).map(|path| format!("sqlite:{path}"))
    } else if let Some((scheme, rest)) = url.split_once("://").filter(|(s, _)| is_server_scheme(s))
    {
        server_address(rest).map(|address| format!("{scheme}://{address}"))
    } else {
        without_password_pairs(url).or_else(|| sqlite_file(url).map(str::to_owned))
    };
    shown.unwrap_or_else(|| REDACTED.to_owned())
}

/// What follows `sqlite:`, up to its query. `None` where it may not be a path:
/// it holds an `@`, a `=` or another URL, or it starts like a user and a
/// password (`user:secret`).
fn sqlite_path(address: &str) -> Option<&str> {
    let shown = before_query(address);
    let path = shown.strip_prefix("//").unwrap_or(shown);
    let first_segment = path.split('/').next().unwrap_or_default();
    let is_path =
        !path.contains(['@', '=']) && !path.contains("://") && !first_segment.contains(':');
    (path == ":memory:" || is_path).then_some(shown)
}

/// The file `s` names, up to a query, if its extension is a SQLite
/// database's.
fn sqlite_file(s: &str) -> Option<&str> {
    let path = before_query(s);
    let extension = Path::new(path).extension()?.to_str()?;
    (is_plain(path, "/") && matches!(extension, "db" | "sqlite" | "sqlite3")).then_some(path)
}

fn before_query(s: &str) -> &str {
    s.split('?').next().unwrap_or_default()
}

/// What follows a server URL's `://`, without the password and the query.
/// `None` where any part is malformed.
fn server_address(rest: &str) -> Option<String> {
    let (authority, tail) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    // Either the path or query holds an `@`, or an unencoded `/` or `?` in
    // the password ended the authority early.
    if tail.contains('@') {
        return None;
    }
    let path = before_query(tail);
    // An unencoded `@` in the password is not the last one.
    let (user, host) = match authority.rsplit_once('@') {
        Some((userinfo, host)) => (userinfo.split(':').next(), host),
        None => (None, authority),
    };
    let well_formed = user.is_none_or(|user| is_plain(user, ""))
        && is_host_and_port(host)
        && is_plain(path.strip_prefix('/').unwrap_or(path), "");
    let user = user.map(|user| format!("{user}@")).unwrap_or_default();
    well_formed.then(|| format!("{user}{host}{path}"))
}

/// Whether `s` is a host, which may be empty or a bracketed IPv6 address, and
/// a valid port if a `:` follows it. An empty port is refused: without an `@`,
/// the password stands in the port's place, and `:/` may be how it starts.
fn is_host_and_port(s: &str) -> bool {
    let (is_host, port) =
        if let Some((host, after)) = s.strip_prefix('[').and_then(|s| s.split_once(']')) {
            let port = after.strip_prefix(':');
            let is_host = host.parse::<Ipv6Addr>().is_ok() && (after.is_empty() || port.is_some());
            (is_host, port)
        } else {
            let (host, port) = s.split_once(':').map_or((s, None), |(h, p)| (h, Some(p)));
            (is_plain(host, ""), port)
        };
    is_host && port.is_none_or(is_port)
}

fn is_port(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u16>().is_ok()
}

/// Whether `s` holds only letters, digits, the punctuation usual in a name
/// (`%` for an encoded character) and the characters of `also`: nothing that
/// separates a secret from what stands before it.
fn is_plain(s: &str, also: &str) -> bool {
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "._~%+-$".contains(c) || also.contains(c))
}

/// Whether `s` is the URL scheme of a database server: PostgreSQL's, with any
/// suffix a scheme may hold (`postgresql`, `postgres+ssl`), or one an operator
/// may try instead. In `falcon://secret` the text before the `:` may be a user.
fn is_server_scheme(s: &str) -> bool {
    matches!(s, "mysql" | "mariadb")
        || s.strip_prefix("postgres").is_some_and(|suffix| {
            suffix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        })
}

/// `s` without the libpq pairs whose key names a password (`password`,
/// `sslpassword`), the others kept verbatim. A value is single-quoted (with
/// `\'` and `\\` escapes) or runs to the next unescaped whitespace, as libpq
/// parses a keyword/value connection string.
///
/// `None` where `s` is anything but pairs of [`SHOWN_KEYWORDS`] with plain
/// values and of passwords.
fn without_password_pairs(s: &str) -> Option<String> {
    let mut kept = Vec::new();
    let mut rest = s.trim();
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let (key, value) = rest.split_once('=')?;
        let (key, value) = (key.trim_end(), value.trim_start());
        let (value, after) = value.split_at(value_len(value));
        // Text against a closing quote may be the rest of the value.
        if !(after.is_empty() || after.starts_with(char::is_whitespace)) {
            return None;
        }
        if key.contains(char::is_whitespace) {
            return None;
        }
        if !names_password(key) {
            if !SHOWN_KEYWORDS.contains(&key) || !is_shown_value(value) {
                return None;
            }
            kept.push(&rest[..rest.len() - after.len()]);
        }
        rest = after.trim_start();
    }
    Some(kept.join(" "))
}

/// Whether the libpq value `s` holds nothing that could be a pair, a URL or
/// credentials.
fn is_shown_value(s: &str) -> bool {
    let unquoted = s
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .unwrap_or(s);
    is_plain(unquoted, "/, ") || unquoted.parse::<Ipv6Addr>().is_ok()
}

/// Whether the key `s` is a password's: libpq's `password` and `sslpassword`, or the environment's `PGPASSWORD`.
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

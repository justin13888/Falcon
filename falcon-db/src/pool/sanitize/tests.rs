use proptest::prelude::*;

use super::sanitize_url;

/// A PostgreSQL URL carries its password in the userinfo or the query;
/// neither may reach a log line or an error message.
#[test]
fn sanitized_urls_hold_no_password() {
    for (url, shown) in [
        (
            "postgres://falcon:s3cret@db:5432/falcon",
            "postgres://falcon@db:5432/falcon",
        ),
        (
            "postgres://falcon@db/falcon?password=s3cret",
            "postgres://falcon@db/falcon",
        ),
        ("postgres://db/falcon", "postgres://db/falcon"),
        (
            "postgres://user:p@ss:w@rd@db/falcon",
            "postgres://user@db/falcon",
        ),
        (
            "sqlite://data/falcon.sqlite?mode=rwc",
            "sqlite://data/falcon.sqlite",
        ),
        ("sqlite::memory:", "sqlite::memory:"),
        ("sqlite::memory:?cache=shared", "sqlite::memory:"),
        ("data/falcon.sqlite", "data/falcon.sqlite"),
    ] {
        assert_eq!(sanitize_url(url), shown, "{url}");
    }
}

/// A libpq keyword/value string is not a URL, but carries its password
/// as a `password=` pair, quoted or not, with or without spaces around
/// `=`; the pair is dropped and every other pair kept.
#[test]
fn sanitized_key_value_strings_hold_no_password() {
    for (dsn, shown) in [
        ("host=db password=s3cret", "host=db"),
        (
            "host=db password=s3cret dbname=falcon",
            "host=db dbname=falcon",
        ),
        ("password = s3cret host=db", "host=db"),
        (
            "host=db password='s3 cret' user=falcon",
            "host=db user=falcon",
        ),
        (
            r"host=db password='it\'s s3cret' user=falcon",
            "host=db user=falcon",
        ),
        (
            r"host=db password=s3\ cret user=falcon",
            "host=db user=falcon",
        ),
        ("host=db password=s3?cret", "host=db"),
        ("host=db user=falcon", "host=db user=falcon"),
    ] {
        let sanitized = sanitize_url(dsn);
        assert_eq!(sanitized, shown, "{dsn}");
        assert!(!sanitized.contains("s3"), "{dsn} -> {sanitized}");
    }
}

/// `://` inside a libpq value does not make the string a URL: the pair
/// holding the password is still found and dropped.
#[test]
fn a_scheme_separator_in_a_value_does_not_expose_the_password() {
    for (dsn, shown) in [
        (
            "host=db password=s3cret application_name=a://b",
            "host=db application_name=a://b",
        ),
        (
            "host=db password=s3://cret user=falcon",
            "host=db user=falcon",
        ),
        (
            "host=db password='s3 ://cret' user=falcon",
            "host=db user=falcon",
        ),
        ("password=s3://cret", ""),
        (
            "application_name = a://b password = s3cret",
            "application_name = a://b",
        ),
    ] {
        assert_eq!(sanitize_url(dsn), shown, "{dsn}");
    }
}

/// After its first letter a scheme may hold digits, `+`, `-` and `.`
/// (RFC 3986, section 3.1), so such a URL still shows all but its password.
#[test]
fn a_scheme_may_hold_digits_and_punctuation_after_its_first_letter() {
    for (url, shown) in [
        (
            "postgres+ssl://user:s3cret@db/falcon",
            "postgres+ssl://user@db/falcon",
        ),
        ("postgres-ssl://user:s3cret@db", "postgres-ssl://user@db"),
        ("postgres.ssl://user:s3cret@db", "postgres.ssl://user@db"),
        ("postgres16://user:s3cret@db", "postgres16://user@db"),
    ] {
        assert_eq!(sanitize_url(url), shown, "{url}");
    }
}

/// A scheme starts with a letter, so what follows any other first character
/// is not trusted to be a URL's userinfo and nothing is shown.
#[test]
fn a_scheme_that_does_not_start_with_a_letter_is_redacted_whole() {
    for text in [
        "1a://user:s3cret@db",
        "+a://user:s3cret@db",
        "-a://user:s3cret@db",
        ".a://user:s3cret@db",
    ] {
        assert_eq!(sanitize_url(text), "<redacted>", "{text}");
    }
}

/// Credentials of a URL embedded in something that is not itself a URL (a
/// pasted environment assignment, a quoted or indented URL) cannot be told
/// apart from the text around them, so nothing of the string is shown.
#[test]
fn an_embedded_url_with_userinfo_is_redacted_whole() {
    for text in [
        "DATABASE_URL=postgres://user:s3cret@host/falcon",
        "DATABASE_URL=postgres://user:s3 cret@host/falcon",
        "DATABASE_URL=postgres://user:s3?cret@host/falcon",
        "export DATABASE_URL=postgres://user:s3cret@host",
        "\"postgres://user:s3cret@host/falcon\"",
        " postgres://user:s3cret@host/falcon",
        "://user:s3cret@host",
        "host=db password=s3://cret@home",
        "password=s3cret dbname=postgres://user:s3cret@host",
    ] {
        assert_eq!(sanitize_url(text), "<redacted>", "{text}");
    }
}

/// Every key that names a password holds a secret, `sslpassword` (the client
/// key's passphrase) as much as `password`, and in whatever case it is typed.
#[test]
fn every_password_key_is_dropped() {
    for (dsn, shown) in [
        ("host=db sslpassword=s3cret", "host=db"),
        (
            "host=db sslpassword='s3 cret' password=s3cret user=falcon",
            "host=db user=falcon",
        ),
        ("PGPASSWORD=s3cret host=db", "host=db"),
        ("host=db dbname=password", "host=db dbname=password"),
    ] {
        assert_eq!(sanitize_url(dsn), shown, "{dsn}");
    }
}

/// Where a malformed string leaves no telling which words are the password's
/// (an empty value takes the next pair as its value, as in libpq; an unquoted
/// password holds a space; a quote is never closed), nothing is shown.
#[test]
fn a_password_without_a_clear_extent_is_redacted_whole() {
    for text in [
        "host=db user= password=s3cret",
        "host=db user= password = s3cret",
        "host='db password=s3cret",
        "host=db password=s3 cret",
        "host=db password='s3'cret' user=falcon",
        "postgres://db/falcon password=s3 cret",
        "postgres://db/falcon user= password=s3cret",
    ] {
        assert_eq!(sanitize_url(text), "<redacted>", "{text}");
    }
}

/// An unencoded `/` or `?` in the password ends the authority before the `@`
/// that closes the userinfo, so an `@` after either cannot be told apart from
/// one inside the password and nothing is shown.
#[test]
fn a_url_with_an_at_sign_after_its_authority_is_redacted_whole() {
    for url in [
        "postgres://user:s3/cret@db/falcon",
        "postgres://user:s3?cret@db/falcon",
        "postgres://user:s3@cr/et@db/falcon",
        "postgres://user:s3@cr?et@db/falcon",
        "postgres://falcon@db/falcon?password=s3@cret",
    ] {
        assert_eq!(sanitize_url(url), "<redacted>", "{url}");
    }
}

/// Without the `@` that closes the userinfo, a password stands where the port
/// would, so whatever is there and is not a port shows nothing of the URL.
#[test]
fn a_url_whose_port_is_not_a_port_is_redacted_whole() {
    for url in [
        "postgres://user:s3cret",
        "postgres://user:s3cret/falcon",
        "postgres://user:s3cret:5432/falcon",
        "postgres://user:s3cret?sslmode=require",
        "postgres://user:s3 cret/falcon",
        "postgres://user:+5432",
        "postgres://user:99999",
        "postgres://[user:s3cret]",
        "postgres://[user]:s3cret",
        "postgres://user:s3cret connect_timeout=5",
        "postgresql://user:s3cret",
        "mysql://user:s3cret",
    ] {
        assert_eq!(sanitize_url(url), "<redacted>", "{url}");
    }
}

/// A port, an IPv6 host and a SQLite path hold a `:` that starts no password,
/// so the URL is still shown.
#[test]
fn a_colon_that_starts_no_password_is_shown() {
    for url in [
        "postgres://db:5432/falcon",
        "postgres://db:/falcon",
        "postgres://[::1]/falcon",
        "postgres://[::1]:5432/falcon",
        "postgres://db:5432 application_name=a:b",
        "sqlite://:memory:",
        "sqlite://a:b/falcon.sqlite",
    ] {
        assert_eq!(sanitize_url(url), url);
    }
}

/// A pair written after a URL is not part of its host or path: a password
/// there is dropped as it is from a keyword/value string.
#[test]
fn a_password_pair_after_a_url_is_dropped() {
    for (url, shown) in [
        (
            "postgres://db/falcon password=s3cret",
            "postgres://db/falcon",
        ),
        (
            "postgres://user:s3cret@db/falcon sslpassword = 's3 cret' connect_timeout=5",
            "postgres://user@db/falcon connect_timeout=5",
        ),
        ("postgres://db password=s3/cret", "postgres://db"),
        ("postgres://db password=s3@cret", "postgres://db"),
        (
            "sqlite:///my data/falcon.sqlite",
            "sqlite:///my data/falcon.sqlite",
        ),
    ] {
        assert_eq!(sanitize_url(url), shown, "{url}");
    }
}

proptest! {
    /// Wherever the password pair sits among pairs whose values may hold
    /// `://`, `@` or `?` or be empty, its value is not shown.
    #[test]
    fn no_key_value_string_shows_its_password(
        before in prop::collection::vec("[a-z_]{1,8}=[a-z:/@?=]{0,12}", 0..4),
        prefix in "[a-z:/@?=]{0,6}",
        suffix in "[a-z:/@?=]{0,6}",
        after in prop::collection::vec("[a-z_]{1,8}=[a-z:/@?=]{0,12}", 0..4),
    ) {
        let mut pairs = before;
        pairs.push(format!("password={prefix}S3CRET{suffix}"));
        pairs.extend(after);
        let dsn = pairs.join(" ");
        let shown = sanitize_url(&dsn);
        prop_assert!(!shown.contains("S3CRET"), "{dsn} -> {shown}");
    }

    /// Whatever delimiters an unencoded password holds, no part of a URL's
    /// userinfo password is shown.
    #[test]
    fn no_url_shows_its_userinfo_password(
        prefix in "[a-z:/@?#= ]{0,6}",
        suffix in "[a-z:/@?#= ]{0,6}",
    ) {
        let url = format!("postgres://user:{prefix}S3CRET{suffix}@db/falcon");
        let shown = sanitize_url(&url);
        prop_assert!(!shown.contains("S3CRET"), "{url} -> {shown}");
    }

    /// A password that is not a port is not shown when the URL has no `@`.
    #[test]
    fn no_url_without_an_at_sign_shows_its_password(
        password in "[a-z:?#= ]{0,6}S3CRET[a-z0-9:/?#= ]{0,6}",
        path in "(/falcon)?",
    ) {
        let url = format!("postgres://user:x{password}{path}");
        prop_assert_eq!(sanitize_url(&url), "<redacted>", "{}", url);
    }

    /// Wherever a password pair sits among the pairs after a URL, and
    /// whichever password it names, its value is not shown.
    #[test]
    fn no_url_shows_the_password_of_a_pair_after_it(
        before in prop::collection::vec("[a-z_]{1,8}=[a-z:/@?=]{0,12}", 0..4),
        key in "(ssl)?password ?= ?",
        prefix in "[a-z:/@?=]{0,6}",
        suffix in "[a-z:/@?=]{0,6}",
        after in prop::collection::vec("[a-z_]{1,8}=[a-z:/@?=]{0,12}", 0..4),
    ) {
        let mut words = vec!["postgres://db/falcon".to_owned()];
        words.extend(before);
        words.push(format!("{key}{prefix}S3CRET{suffix}"));
        words.extend(after);
        let url = words.join(" ");
        let shown = sanitize_url(&url);
        prop_assert!(!shown.contains("S3CRET"), "{url} -> {shown}");
    }
}

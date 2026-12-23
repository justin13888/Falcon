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

proptest! {
    /// Wherever the password pair sits among pairs whose values may hold
    /// `://`, `@` or `?` and are never empty, its value is not shown.
    #[test]
    fn no_key_value_string_shows_its_password(
        before in prop::collection::vec("[a-z_]{1,8}=[a-z:/@?=]{1,12}", 0..4),
        prefix in "[a-z:/@?=]{0,6}",
        suffix in "[a-z:/@?=]{0,6}",
        after in prop::collection::vec("[a-z_]{1,8}=[a-z:/@?=]{1,12}", 0..4),
    ) {
        let mut pairs = before;
        pairs.push(format!("password={prefix}S3CRET{suffix}"));
        pairs.extend(after);
        let dsn = pairs.join(" ");
        let shown = sanitize_url(&dsn);
        prop_assert!(!shown.contains("S3CRET"), "{dsn} -> {shown}");
    }
}

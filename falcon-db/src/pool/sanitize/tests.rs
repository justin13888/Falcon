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

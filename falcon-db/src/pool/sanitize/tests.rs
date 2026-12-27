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
            "postgresql://falcon:s3%2Fcret@db.lan:5432/falcon?sslmode=require",
            "postgresql://falcon@db.lan:5432/falcon",
        ),
        (
            "postgres://falcon:s3cret@[fd00::1]:5432/falcon",
            "postgres://falcon@[fd00::1]:5432/falcon",
        ),
        (
            "postgres:///falcon?host=/run/postgresql&password=s3cret",
            "postgres:///falcon",
        ),
        (
            "postgres://falcon:s3cret@%2Frun%2Fpostgresql/falcon",
            "postgres://falcon@%2Frun%2Fpostgresql/falcon",
        ),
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
        ("data/falcon.sqlite?mode=rwc", "data/falcon.sqlite"),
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
        ("host=db password=s3://cret@home", "host=db"),
        ("host=db user=falcon", "host=db user=falcon"),
        (
            "host=::1 port=5432 sslrootcert=/etc/ca.pem application_name='Falcon NVR'",
            "host=::1 port=5432 sslrootcert=/etc/ca.pem application_name='Falcon NVR'",
        ),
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
            "host=db password=s3://cret user=falcon",
            "host=db user=falcon",
        ),
        (
            "host=db password='s3 ://cret' user=falcon",
            "host=db user=falcon",
        ),
        ("password=s3://cret", ""),
        // A value that may itself be a URL is not shown.
        (
            "host=db password=s3cret application_name=a://b",
            "<redacted>",
        ),
        ("application_name = a://b password = s3cret", "<redacted>"),
    ] {
        assert_eq!(sanitize_url(dsn), shown, "{dsn}");
    }
}

/// A scheme may hold digits, `+`, `-` and `.` (RFC 3986, section 3.1), so a
/// PostgreSQL URL with such a suffix still shows all but its password.
#[test]
fn a_postgresql_scheme_may_have_a_suffix() {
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

/// The URL of a server Falcon does not support, but an operator may try, shows
/// all but its password and query, so the error names what was configured.
#[test]
fn a_mysql_or_mariadb_url_is_shown_without_its_password_and_query() {
    for (url, shown) in [
        (
            "mysql://falcon:s3cret@db/falcon",
            "mysql://falcon@db/falcon",
        ),
        (
            "mysql://falcon@db:3306/falcon?password=s3cret",
            "mysql://falcon@db:3306/falcon",
        ),
        (
            "mariadb://falcon:s3cret@db/falcon",
            "mariadb://falcon@db/falcon",
        ),
        (
            "mariadb://falcon@db:3306/falcon?password=s3cret",
            "mariadb://falcon@db:3306/falcon",
        ),
    ] {
        assert_eq!(sanitize_url(url), shown, "{url}");
    }
}

/// Only a database server's scheme is trusted to start a URL: the text before
/// any other `://` may be a user, and what follows it a password.
#[test]
fn a_scheme_of_no_database_server_is_redacted_whole() {
    for text in [
        "falcon://s3cret",
        "s3cret://db",
        "https://user:s3cret@db",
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
/// apart from the text around them, so nothing of the string is shown,
/// whether or not an `@` follows them.
#[test]
fn an_embedded_url_is_redacted_whole() {
    for text in [
        "DATABASE_URL=postgres://user:s3cret@host/falcon",
        "DATABASE_URL=postgres://user:s3 cret@host/falcon",
        "DATABASE_URL=postgres://user:s3?cret@host/falcon",
        "export DATABASE_URL=postgres://user:s3cret@host",
        "\"postgres://user:s3cret@host/falcon\"",
        " postgres://user:s3cret@host/falcon",
        "://user:s3cret@host",
        "password=s3cret dbname=postgres://user:s3cret@host",
        "DATABASE_URL=postgres://user:s3cret",
        "url=postgres://user:s3cret",
        "\"postgres://user:s3cret\"",
        "'postgres://user:s3cret/falcon'",
        " postgres://user:s3cret",
        "dbname=postgres://user:s3cret",
        "jdbc:postgresql://user:s3cret",
        "sqlite:postgres://user:s3cret",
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
        "host=db password=s3 cret=x",
        "host=db pass=s3cret",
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
        "postgres://user:/s3cret",
        "postgres://user:?s3cret",
        "postgres://user: s3cret",
        "postgres://user:5432 s3cret",
        "postgres://[::1]:/s3cret",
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

/// A port, an IPv6 host and a file under a SQLite directory hold a `:` that
/// starts no password, so the URL is still shown.
#[test]
fn a_colon_that_starts_no_password_is_shown() {
    for url in [
        "postgres://db:5432/falcon",
        "postgres://[::1]/falcon",
        "postgres://[::1]:5432/falcon",
        "sqlite://:memory:",
        "sqlite:///data/a:b.sqlite",
        "sqlite:///my data/falcon.sqlite",
    ] {
        assert_eq!(sanitize_url(url), url);
    }
}

/// Text after a URL belongs to no form an address takes, so its secrets
/// cannot be located.
#[test]
fn a_url_followed_by_text_is_redacted_whole() {
    for url in [
        "postgres://db/falcon password=s3cret",
        "postgres://user:s3cret@db/falcon sslpassword = 's3 cret'",
        "postgres://db password=s3@cret",
        "postgres://db/falcon s3cret",
        "sqlite:///data/falcon.sqlite password=s3cret",
        "sqlite:///data/falcon.sqlite postgres://user:s3cret",
    ] {
        assert_eq!(sanitize_url(url), "<redacted>", "{url}");
    }
}

/// A SQLite address names a file, so one that starts like a user and a
/// password is not taken for a path.
#[test]
fn a_sqlite_url_that_looks_like_credentials_is_redacted_whole() {
    for url in [
        "sqlite://user:s3cret",
        "sqlite://user:s3cret@db/falcon",
        "sqlite://user:s3?cret@db",
        "sqlite:user:s3cret",
    ] {
        assert_eq!(sanitize_url(url), "<redacted>", "{url}");
    }
}

/// Malformed addresses, or ones a secret must be cut out of, with `{}` where
/// the secret stands.
const SHAPES: &[&str] = &[
    "{}",
    "user:{}",
    "user:{}@db/falcon",
    "://user:{}",
    "postgres:user:{}",
    "postgres:/user:{}",
    "postgres//user:{}",
    "postgres://:{}",
    "postgres://user:{}",
    "postgres://user:{}/falcon",
    "postgres://user:{}?sslmode=require",
    "postgres://user:{}:5432/falcon",
    "postgres://user:{} connect_timeout=5",
    "postgres://user:{}@",
    "postgres://user:{}@db:5432/falcon",
    "postgres://user {}@db/falcon",
    "postgres://user={}@db/falcon",
    "postgres://db:5432:{}",
    "postgres://[user:{}]",
    "postgres://[::1]:{}",
    "postgres://db/falcon {}",
    "postgres://db/falcon password={}",
    "postgres://db/falcon?password={}",
    "mysql://user:{}",
    "DATABASE_URL=postgres://user:{}",
    "export DATABASE_URL=postgres://user:{}",
    "url=postgres://user:{}",
    "\"postgres://user:{}\"",
    " postgres://user:{}",
    "jdbc:postgresql://user:{}",
    "sqlite:user:{}",
    "sqlite://user:{}",
    "sqlite:postgres://user:{}",
    "sqlite:///data/falcon.sqlite password={}",
    "password={}",
    "password={} host=db",
    "PGPASSWORD={} psql",
    "password: {}",
    "host=db password {}",
    "host=db password='{}",
    "host=db password='{}' user=falcon",
    "host=db 'password={}'",
    "host=db user= password={}",
    "host=db pass={}",
    "host=db dbname=postgres://user:{}",
];

proptest! {
    /// Wherever the password pair sits among pairs whose values may hold
    /// `://`, `@` or `?` or be empty, its value is not shown.
    #[test]
    fn no_key_value_string_shows_its_password(
        before in prop::collection::vec("(host|user|dbname|port)=[a-z:/@?=]{0,12}", 0..4),
        prefix in "[a-z:/@?=]{0,6}",
        suffix in "[a-z:/@?=]{0,6}",
        after in prop::collection::vec("(host|user|dbname|port)=[a-z:/@?=]{0,12}", 0..4),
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

    /// Whatever the secret starts with, a delimiter or a digit included, and
    /// whatever follows, no shape shows it. A port before a delimiter
    /// (`5432/…`) and a leading `@` are left out: they make a well-formed
    /// URL of another meaning.
    #[test]
    fn no_shape_shows_its_secret(
        shape in prop::sample::select(SHAPES),
        prefix in "[:/?#&= ]{0,3}[0-9]{0,6}",
        suffix in "[a-z0-9:/@?#&%=' ]{0,8}",
    ) {
        let text = shape.replace("{}", &format!("{prefix}S3CRET{suffix}"));
        let shown = sanitize_url(&text);
        prop_assert!(!shown.contains("S3CRET"), "{text} -> {shown}");
    }

    /// A well-formed PostgreSQL URL loses its password and query, and nothing
    /// else.
    #[test]
    fn a_well_formed_url_loses_only_its_password_and_query(
        user in "[a-z][a-z0-9_.-]{0,8}",
        password in "(:([a-zA-Z0-9._~!$-]|%[0-9A-F]{2}){0,12})?",
        host in "([a-z][a-z0-9.-]{0,8}|[0-9]{1,3}(\\.[0-9]{1,3}){3}|\\[fd00::[0-9a-f]{1,4}\\])",
        port in prop::option::of(any::<u16>()),
        database in "(/[a-z0-9_-]{0,8})?",
        query in "(\\?[a-z]{1,8}=[a-z0-9]{0,8})?",
    ) {
        let port = port.map(|p| format!(":{p}")).unwrap_or_default();
        let url = format!("postgres://{user}{password}@{host}{port}{database}{query}");
        prop_assert_eq!(
            sanitize_url(&url),
            format!("postgres://{user}@{host}{port}{database}"),
            "{}",
            url
        );
    }
}

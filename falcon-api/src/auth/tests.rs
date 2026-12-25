use super::oidc_users::oidc_username;
use super::*;

#[test]
fn usernames_are_lowercased_and_checked() {
    assert_eq!(
        normalize_username("  Alice.B@Home "),
        Ok("alice.b@home".into())
    );
    assert!(normalize_username("").is_err());
    assert!(normalize_username("-lead").is_err());
    assert!(normalize_username("has space").is_err());
    assert!(normalize_username(&"a".repeat(65)).is_err());
    assert!(normalize_username(&"a".repeat(64)).is_ok());
}

#[test]
fn the_highest_claimed_role_wins_and_unknown_names_are_ignored() {
    let roles = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        role_from_claims(&roles(&["viewer", "admin"])),
        Some(Role::Admin)
    );
    assert_eq!(
        role_from_claims(&roles(&["operator", "x"])),
        Some(Role::Operator)
    );
    assert_eq!(role_from_claims(&roles(&["staff"])), None);
}

#[test]
fn oidc_usernames_fall_back_and_stay_valid() {
    let claims = |pref: Option<&str>, email: Option<&str>, sub: &str| OidcClaims {
        issuer: "https://idp".into(),
        sub: sub.into(),
        email: email.map(Into::into),
        name: None,
        preferred_username: pref.map(Into::into),
        roles: vec![],
    };
    assert_eq!(
        oidc_username(&claims(Some("Bob Smith"), None, "1")),
        "bobsmith"
    );
    assert_eq!(oidc_username(&claims(None, Some("A@x.io"), "1")), "a@x.io");
    assert_eq!(oidc_username(&claims(None, None, "Sub|42")), "sub42");
    let odd = oidc_username(&claims(Some("___"), None, "s"));
    assert!(odd.starts_with("oidc-"), "{odd}");
    for name in [
        odd,
        oidc_username(&claims(Some(&"x".repeat(99)), None, "1")),
    ] {
        assert!(normalize_username(&name).is_ok(), "{name}");
    }
}

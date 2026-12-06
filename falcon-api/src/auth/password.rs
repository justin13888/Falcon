//! Local account passwords (adr/0005): argon2id PHC strings with the
//! RustCrypto defaults (19 MiB, 2 passes, 1 lane — OWASP's minimum
//! recommendation), hashed off the async runtime.

use std::sync::LazyLock;

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};

/// The shortest password an account may set, in characters.
pub const MIN_PASSWORD_CHARS: usize = 8;
/// The longest, in bytes: a bound on the work one login request can ask of
/// argon2, not a strength rule.
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// Why a password could not be set or hashed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PasswordError {
    #[error("password must be at least {MIN_PASSWORD_CHARS} characters")]
    TooShort,
    #[error("password must be at most {MAX_PASSWORD_BYTES} bytes")]
    TooLong,
    #[error("password hashing failed")]
    Hash,
}

/// The length rules a new password must meet. Composition rules are left
/// out deliberately (NIST SP 800-63B): they push users to predictable
/// patterns without adding strength.
pub fn validate_password(password: &str) -> Result<(), PasswordError> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(PasswordError::TooLong);
    }
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(PasswordError::TooShort);
    }
    Ok(())
}

/// Hash `password` into an argon2id PHC string, on this thread.
pub fn hash_password_blocking(password: &str) -> Result<String, PasswordError> {
    validate_password(password)?;
    let hash: PasswordHash = Argon2::default()
        .hash_password(password.as_bytes())
        .map_err(|_| PasswordError::Hash)?;
    Ok(hash.to_string())
}

/// [`hash_password_blocking`] on the blocking pool.
pub async fn hash_password(password: String) -> Result<String, PasswordError> {
    tokio::task::spawn_blocking(move || hash_password_blocking(&password))
        .await
        .map_err(|_| PasswordError::Hash)?
}

/// A hash no password matches, verified in place of a missing one so an
/// unknown username takes as long to refuse as a wrong password.
static DUMMY_HASH: LazyLock<Option<String>> = LazyLock::new(|| {
    let secret = hex::encode(rand::random::<[u8; 32]>());
    hash_password_blocking(&secret).ok()
});

/// Whether `password` matches `hash`, on this thread. A missing or
/// unparsable hash matches nothing, after the same work a real one costs.
pub(crate) fn verify_password_blocking(password: &str, hash: Option<&str>) -> bool {
    if password.len() > MAX_PASSWORD_BYTES {
        return false;
    }
    let (stored, real) = match hash {
        Some(h) => (h, true),
        None => match DUMMY_HASH.as_deref() {
            Some(dummy) => (dummy, false),
            None => return false,
        },
    };
    let Ok(parsed) = PasswordHash::new(stored) else {
        return false;
    };
    let matched = Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok();
    real && matched
}

/// [`verify_password_blocking`] on the blocking pool.
pub(crate) async fn verify_password(password: String, hash: Option<String>) -> bool {
    tokio::task::spawn_blocking(move || verify_password_blocking(&password, hash.as_deref()))
        .await
        .unwrap_or(false)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn hashes_are_argon2id_salted_and_verify() {
        let a = hash_password_blocking("correct horse").unwrap();
        let b = hash_password_blocking("correct horse").unwrap();
        assert!(a.starts_with("$argon2id$"), "{a}");
        assert_ne!(a, b, "every hash has its own salt");
        assert!(verify_password_blocking("correct horse", Some(&a)));
        assert!(!verify_password_blocking("wrong horse!", Some(&a)));
    }

    #[test]
    fn a_missing_or_garbage_hash_matches_nothing() {
        assert!(!verify_password_blocking("anything at all", None));
        assert!(!verify_password_blocking(
            "anything at all",
            Some("not a phc")
        ));
    }

    #[test]
    fn length_rules_bound_new_passwords() {
        assert_eq!(validate_password("short"), Err(PasswordError::TooShort));
        // Characters, not bytes: eight multi-byte characters pass.
        assert_eq!(validate_password("éééééééé"), Ok(()));
        let long = "x".repeat(MAX_PASSWORD_BYTES + 1);
        assert_eq!(validate_password(&long), Err(PasswordError::TooLong));
        assert!(!verify_password_blocking(&long, None));
    }
}

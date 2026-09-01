//! Build identity, and the AGPL-3.0 source offer that depends on it.
//!
//! Falcon is AGPL-3.0-only and is, by design, reached over a network: the
//! embedded web frontend and the GraphQL API are its whole product surface.
//! Section 13 of the licence attaches precisely there — a user interacting
//! with the program remotely must be offered the Corresponding Source of
//! *the version they are talking to*. A repository link alone does not
//! discharge that, because it does not identify which build is running;
//! version and revision are what make the offer specific.
//!
//! These values come from Cargo's own metadata, so they cannot drift from
//! the manifest. [`REVISION`] is the one exception: it is absent unless the
//! build sets `FALCON_GIT_SHA`, and callers must present it as unknown
//! rather than guessing.

/// Workspace version of the running build (`CARGO_PKG_VERSION`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// SPDX licence identifier (`CARGO_PKG_LICENSE`) — the licence whose
/// section 13 obligation [`SOURCE_URL`] exists to satisfy.
pub const LICENSE: &str = env!("CARGO_PKG_LICENSE");

/// Canonical source location (`CARGO_PKG_REPOSITORY`).
pub const SOURCE_URL: &str = env!("CARGO_PKG_REPOSITORY");

/// Exact commit this binary was built from, when the build supplied it as
/// `FALCON_GIT_SHA`. `None` for an ordinary `cargo build`, and callers must
/// say "unknown" rather than substituting a branch name or a version — an
/// inaccurate revision is worse than an absent one, because it sends
/// someone to source that is not what they are running.
pub const REVISION: Option<&str> = option_env!("FALCON_GIT_SHA");

/// Identity of the running build, as served to network users.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildInfo {
    pub version: &'static str,
    /// `None` when the build did not record one; serialized as `null`.
    pub revision: Option<&'static str>,
    pub license: &'static str,
    /// Where to obtain the Corresponding Source for this version.
    pub source_url: &'static str,
}

impl BuildInfo {
    /// The identity of this binary.
    #[must_use]
    pub const fn current() -> Self {
        Self {
            version: VERSION,
            revision: REVISION,
            license: LICENSE,
            source_url: SOURCE_URL,
        }
    }
}

impl Default for BuildInfo {
    fn default() -> Self {
        Self::current()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_info_carries_the_manifest_identity() {
        let info = BuildInfo::current();
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(info.license, "AGPL-3.0-only");
        assert!(
            info.source_url.starts_with("https://"),
            "the source offer must be a reachable URL, got {}",
            info.source_url
        );
    }

    /// The offer is only meaningful if it names a version, so serialization
    /// must always carry one — and must render an absent revision as null
    /// rather than omitting the field or inventing a value.
    #[test]
    fn serializes_with_a_null_revision_when_the_build_recorded_none() {
        let info = BuildInfo {
            revision: None,
            ..BuildInfo::current()
        };
        let json = serde_json::to_value(info).expect("serialize");
        assert!(json.get("version").is_some_and(|v| v.is_string()));
        assert_eq!(json.get("revision"), Some(&serde_json::Value::Null));
        assert!(json.get("sourceUrl").is_some_and(|v| v.is_string()));
    }

    #[test]
    fn serializes_the_revision_when_present() {
        let info = BuildInfo {
            revision: Some("cd66a09"),
            ..BuildInfo::current()
        };
        let json = serde_json::to_value(info).expect("serialize");
        assert_eq!(
            json.get("revision").and_then(serde_json::Value::as_str),
            Some("cd66a09")
        );
    }
}

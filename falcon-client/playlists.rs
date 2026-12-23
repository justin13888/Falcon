//! The HLS playlist paths the generated client leaves out (adr/0057).
//!
//! Compiled into the build script and into `tests/playlists.rs`, so the rules
//! the tests judge are the ones the build applies.

use spargen::{OmitRule, Spec};

/// `spec` with one omit rule for each path of `document` that ends in
/// `.m3u8`.
///
/// `document` is the parsed text `spec` names. The rules are read from it
/// rather than listed, because spargen rejects a rule that matches nothing
/// (E019) as well as a playlist no rule covers (E009).
pub(crate) fn omit(spec: Spec, document: &serde_json::Value) -> Spec {
    document
        .get("paths")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flat_map(serde_json::Map::keys)
        .filter(|path| path.ends_with(".m3u8"))
        .fold(spec, |spec, path| {
            spec.add_omit_rule(OmitRule::path(path.clone()))
        })
}

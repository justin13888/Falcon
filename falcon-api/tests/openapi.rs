//! The committed `openapi.json` is the contract clients are generated from,
//! so it must be exactly what the router describes. `mise run openapi`
//! regenerates it.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use serde_json::Value;

#[test]
fn the_committed_description_matches_the_router() {
    let committed =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/openapi.json")).unwrap();
    let generated = falcon_api::openapi_json().unwrap();
    assert!(
        committed == generated,
        "falcon-api/openapi.json is stale: run `mise run openapi` and commit the result"
    );
}

#[test]
fn the_description_is_openapi_3_2_at_the_contract_version() {
    let doc: Value = serde_json::from_str(&falcon_api::openapi_json().unwrap()).unwrap();
    assert_eq!(doc["openapi"], "3.2.0");
    assert_eq!(doc["info"]["version"], falcon_api::API_VERSION);
    assert_eq!(doc["info"]["license"]["identifier"], "AGPL-3.0-only");
    // Every operation but the source offer is behind the bearer scheme.
    for (path, item) in doc["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap() {
            let secured = op
                .get("security")
                .is_some_and(|s| !s.as_array().unwrap().is_empty());
            assert_eq!(secured, path != "/version", "{method} {path}");
        }
    }
}

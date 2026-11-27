//! Drift guards: the shipped deploy files keep a fresh install reachable only
//! from its own host (`adr/0033-loopback-by-default-with-host-and-origin-checks.pkl`).
//!
//! - Compose publishes every port on the host's loopback, so nothing in the
//!   stack is reachable from another machine until a port is widened.
//! - The compose `falcon` services bind all container interfaces through
//!   their environment; without it the loopback default is unreachable
//!   through the published port.
//! - The image itself sets no bind: an `ENV` would override the
//!   `server.bind` of any mounted config, because env merges after the file.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `deploy/` at the workspace root.
fn deploy_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .join("deploy")
}

fn read_deploy_file(name: &str) -> String {
    let path = deploy_dir().join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// One service's `ports:` mappings and `environment:` entries.
#[derive(Debug, Default)]
struct Service {
    ports: Vec<String>,
    environment: BTreeMap<String, String>,
}

/// A YAML scalar without its quotes, or without a trailing comment when it
/// is unquoted.
fn scalar(raw: &str) -> String {
    let raw = raw.trim();
    for quote in ['"', '\''] {
        if let Some(rest) = raw.strip_prefix(quote) {
            let end = rest
                .find(quote)
                .unwrap_or_else(|| panic!("unterminated scalar {raw:?}"));
            return rest[..end].to_string();
        }
    }
    raw.split(" #").next().unwrap_or(raw).trim().to_string()
}

/// The services of a compose file, parsed line-wise. There is no YAML crate
/// in the workspace, so this assumes the shape `deploy/compose.yaml` is
/// written in: block style with two-space indentation, short-syntax port
/// strings (`- "host_ip:host:container"`), and `environment:` as a
/// `KEY: value` map. Any other shape under `ports:` or `environment:`
/// panics rather than being skipped, as do a sequence item at the
/// service-key indent and a merge key (`<<:`). An alias value already
/// fails those shapes, so a merge key is the only way a top-level `x-`
/// anchor could reach a service.
fn compose_services(compose: &str) -> BTreeMap<String, Service> {
    let mut services: BTreeMap<String, Service> = BTreeMap::new();
    let (mut in_services, mut service, mut key) = (false, None::<String>, None::<String>);
    for line in compose.lines() {
        let text = line.trim();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        assert!(
            !(in_services && text.starts_with("<<")),
            "merge keys are not supported: {line:?}"
        );
        match indent {
            0 => {
                in_services = text == "services:";
                service = None;
                key = None;
            }
            _ if !in_services => {}
            2 => {
                let name = text
                    .strip_suffix(':')
                    .unwrap_or_else(|| panic!("unexpected service line {line:?}"));
                services.entry(name.to_string()).or_default();
                service = Some(name.to_string());
                key = None;
            }
            4 => {
                assert!(
                    !text.starts_with('-'),
                    "a sequence item must be indented under its key: {line:?}"
                );
                let (name, inline) = text
                    .split_once(':')
                    .unwrap_or_else(|| panic!("unexpected service key {line:?}"));
                if matches!(name, "ports" | "environment") && !inline.trim().is_empty() {
                    panic!("{name} must be a block, not inline: {line:?}");
                }
                key = Some(name.to_string());
            }
            6 => {
                let (Some(service), Some(key)) = (&service, &key) else {
                    panic!("entry outside a service key: {line:?}");
                };
                let entry = services.get_mut(service).expect("service registered");
                match key.as_str() {
                    "ports" => {
                        let item = text
                            .strip_prefix("- ")
                            .unwrap_or_else(|| panic!("ports entry is not a list item: {line:?}"));
                        let mapping = scalar(item);
                        assert!(
                            !mapping.contains(": "),
                            "long-syntax port mapping is not supported: {line:?}"
                        );
                        entry.ports.push(mapping);
                    }
                    "environment" => {
                        let (name, value) = text.split_once(':').unwrap_or_else(|| {
                            panic!("environment entry is not `KEY: value`: {line:?}")
                        });
                        entry
                            .environment
                            .insert(name.trim().to_string(), scalar(value));
                    }
                    _ => {}
                }
            }
            _ => {
                if let Some(key @ ("ports" | "environment")) = key.as_deref() {
                    panic!("unexpected indentation under `{key}`: {line:?}");
                }
            }
        }
    }
    services
}

/// Every published mapping that is not on the host's loopback, as
/// `service: mapping`.
fn ports_off_loopback(services: &BTreeMap<String, Service>) -> Vec<String> {
    services
        .iter()
        .flat_map(|(name, s)| s.ports.iter().map(move |p| (name, p)))
        .filter(|(_, mapping)| !mapping.starts_with("127.0.0.1:"))
        .map(|(name, mapping)| format!("{name}: {mapping}"))
        .collect()
}

/// The 1-based numbers of the Dockerfile lines, comments aside, that mention
/// `FALCON_SERVER__BIND` (an `ENV` instruction or one of its continuation
/// lines).
fn dockerfile_lines_setting_bind(dockerfile: &str) -> Vec<usize> {
    dockerfile
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            let text = line.trim_start();
            !text.starts_with('#') && text.contains("FALCON_SERVER__BIND")
        })
        .map(|(i, _)| i + 1)
        .collect()
}

#[test]
fn compose_publishes_every_port_on_the_host_loopback() {
    let services = compose_services(&read_deploy_file("compose.yaml"));
    let published: usize = services.values().map(|s| s.ports.len()).sum();
    assert!(
        services.get("falcon").is_some_and(|s| !s.ports.is_empty()) && published > 1,
        "the parser found no published ports; has compose.yaml changed shape? {services:?}"
    );
    let open = ports_off_loopback(&services);
    assert!(
        open.is_empty(),
        "ports published beyond the host's loopback: {open:?}"
    );
}

#[test]
fn compose_binds_the_falcon_services_on_all_container_interfaces() {
    let services = compose_services(&read_deploy_file("compose.yaml"));
    for name in ["falcon", "falcon-cuda"] {
        let service = services
            .get(name)
            .unwrap_or_else(|| panic!("compose.yaml has no `{name}` service"));
        assert!(
            service.environment.contains_key("FALCON_CONFIG"),
            "the parser found no environment for `{name}`; has compose.yaml changed shape? \
             {service:?}"
        );
        assert_eq!(
            service
                .environment
                .get("FALCON_SERVER__BIND")
                .map(String::as_str),
            Some("0.0.0.0:3000"),
            "`{name}` must set FALCON_SERVER__BIND so its published port reaches the server"
        );
    }
}

#[test]
fn the_image_does_not_override_a_mounted_server_bind() {
    let lines = dockerfile_lines_setting_bind(&read_deploy_file("Dockerfile"));
    assert!(
        lines.is_empty(),
        "deploy/Dockerfile sets FALCON_SERVER__BIND (lines {lines:?}), which overrides \
         server.bind in any mounted config"
    );
}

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
//! - The shipped nginx config forwards the client's `Host` with its port,
//!   which the Host and Origin checks compare against, in every location
//!   that proxies.
//! - Every Prometheus target on a falcon service's main port names a host
//!   that service's `FALCON_SERVER__ALLOWED_HOSTS` lists.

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

/// Every `proxy_set_header Host` value in an nginx config, with its 1-based
/// line number, comments aside.
fn nginx_host_header_values(conf: &str) -> Vec<(usize, String)> {
    conf.lines()
        .enumerate()
        .filter_map(|(i, line)| {
            let mut words = line.split('#').next().unwrap_or("").split_whitespace();
            let is_host = words.next() == Some("proxy_set_header")
                && words.next().is_some_and(|h| h.eq_ignore_ascii_case("Host"));
            is_host.then(|| (i + 1, words.collect::<Vec<_>>().join(" ")))
        })
        .collect()
}

/// The number of `proxy_pass` directives in an nginx config, comments aside.
fn nginx_proxy_pass_count(conf: &str) -> usize {
    conf.lines()
        .filter(|line| {
            line.split('#')
                .next()
                .unwrap_or("")
                .split_whitespace()
                .next()
                == Some("proxy_pass")
        })
        .count()
}

/// The entries of a YAML flow sequence of scalars (`["a", "b"]`).
fn flow_list(raw: &str) -> Vec<String> {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or_else(|| panic!("not a flow sequence: {raw:?}"));
    inner
        .split(',')
        .map(scalar)
        .filter(|entry| !entry.is_empty())
        .collect()
}

/// Every `host:port` in the `targets:` of a Prometheus config, parsed
/// line-wise: each `targets:` must be a flow sequence on its own line.
fn prometheus_targets(prometheus: &str) -> Vec<(String, u16)> {
    prometheus
        .lines()
        .filter_map(|line| {
            let text = line.trim();
            let text = text.strip_prefix("- ").unwrap_or(text);
            text.strip_prefix("targets:")
        })
        .flat_map(flow_list)
        .map(|target| {
            target
                .rsplit_once(':')
                .and_then(|(host, port)| Some((host.to_string(), port.parse().ok()?)))
                .unwrap_or_else(|| panic!("target {target:?} is not `host:port`"))
        })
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

#[test]
fn nginx_forwards_the_clients_host_with_its_port() {
    let values = nginx_host_header_values(&read_deploy_file("nginx/falcon.conf"));
    assert!(
        !values.is_empty(),
        "deploy/nginx/falcon.conf sets no Host header"
    );
    let other: Vec<_> = values
        .iter()
        .filter(|(_, value)| value != "$http_host;")
        .collect();
    assert!(
        other.is_empty(),
        "proxy_set_header Host must forward `$http_host` (the port included): {other:?}"
    );
    let conf = read_deploy_file("nginx/falcon.conf");
    assert_eq!(
        values.len(),
        nginx_proxy_pass_count(&conf),
        "every location that proxies must set the Host header"
    );
}

#[test]
fn prometheus_scrapes_the_falcon_main_port_by_an_allowed_host() {
    let services = compose_services(&read_deploy_file("compose.yaml"));
    let targets = prometheus_targets(&read_deploy_file("prometheus.yaml"));
    let mut checked = 0;
    for (host, port) in &targets {
        // Only targets on a falcon service's main port pass the Host check.
        let Some(service) = services.get(host) else {
            continue;
        };
        let Some(bind) = service.environment.get("FALCON_SERVER__BIND") else {
            continue;
        };
        let main_port: u16 = bind
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse().ok())
            .unwrap_or_else(|| panic!("`{host}` FALCON_SERVER__BIND {bind:?} has no port"));
        if *port != main_port {
            continue;
        }
        let allowed = service
            .environment
            .get("FALCON_SERVER__ALLOWED_HOSTS")
            .map(|value| flow_list(value))
            .unwrap_or_default();
        assert!(
            allowed.iter().any(|entry| entry.eq_ignore_ascii_case(host)),
            "prometheus scrapes `{host}:{port}`, but `{host}` FALCON_SERVER__ALLOWED_HOSTS is {allowed:?}"
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "no Prometheus target points at a falcon main port: {targets:?}"
    );
}

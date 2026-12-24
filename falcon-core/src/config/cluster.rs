//! `[cluster]`: running several servers on one database (adr/0075).

use std::net::IpAddr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;
use validator::{Validate, ValidationError, ValidationErrors};

use super::{FalconConfig, humantime_serde_compat};

/// How the servers sharing a PostgreSQL database divide the cameras. A
/// server on SQLite is alone, and only `replicas` says anything of it.
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct ClusterConfig {
    /// How many servers the deployment runs. The Helm chart sets it. It is
    /// only checked: SQLite serves exactly one, so more than one there
    /// refuses to start.
    #[validate(range(min = 1))]
    pub replicas: u32,
    /// How long a server that stops answering keeps its cameras: the longest
    /// one goes without an owner. Renewed three times within it, so a
    /// shorter one makes a slow database stop recording sooner. From 3s to
    /// 5m, and the same on every server.
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_lease_ttl"))]
    pub lease_ttl: Duration,
    /// The host the other servers reach this one's `server.bind` port at: an
    /// address or a name. They pass on requests for live view, snapshots and
    /// the newest footage of the cameras this one records. Unset, those
    /// answer only here.
    #[validate(custom(function = "validate_advertise_host"))]
    pub advertise_host: Option<String>,
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            replicas: 1,
            lease_ttl: Duration::from_secs(15),
            advertise_host: None,
        }
    }
}

fn validate_lease_ttl(ttl: &Duration) -> Result<(), ValidationError> {
    if (Duration::from_secs(3)..=Duration::from_secs(300)).contains(ttl) {
        Ok(())
    } else {
        Err(ValidationError::new("lease_ttl")
            .with_message("cluster.lease_ttl must be between 3s and 5m".into()))
    }
}

fn validate_advertise_host(host: &str) -> Result<(), ValidationError> {
    origin(host, 80).map(drop).ok_or_else(|| {
        ValidationError::new("advertise_host").with_message(
            format!("cluster.advertise_host `{host}` is not an address or a host name").into(),
        )
    })
}

/// `http://{host}:{port}`, or `None` when `host` is more or less than a
/// host. An IPv6 address needs no brackets.
fn origin(host: &str, port: u16) -> Option<Url> {
    let authority = match host.parse::<IpAddr>() {
        Ok(IpAddr::V6(v6)) => format!("[{v6}]:{port}"),
        _ => format!("{host}:{port}"),
    };
    let url = Url::parse(&format!("http://{authority}/")).ok()?;
    let bare = url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        // `host` holding a port of its own would leave two.
        && url.port_or_known_default() == Some(port);
    bare.then_some(url)
}

impl FalconConfig {
    /// Where the other servers reach this one: `cluster.advertise_host` at
    /// the port of `server.bind`. `None` when it is not set.
    #[must_use]
    pub fn peer_origin(&self) -> Option<Url> {
        let port = self.server.bind.rsplit_once(':')?.1.parse().ok()?;
        origin(self.cluster.advertise_host.as_deref()?, port)
    }

    /// Refuse more than one server on SQLite: its file belongs to one
    /// process (adr/0075).
    pub(super) fn check_replicas(&self) -> Result<(), ValidationErrors> {
        if self.cluster.replicas <= 1 || !self.database.url.starts_with("sqlite:") {
            return Ok(());
        }
        let mut errors = ValidationErrors::new();
        errors.add(
            "cluster",
            ValidationError::new("sqlite_replicas").with_message(
                format!(
                    "cluster.replicas is {}, but SQLite serves exactly one: point \
                     database.url at PostgreSQL to run more",
                    self.cluster.replicas
                )
                .into(),
            ),
        );
        Err(errors)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn config(url: &str, replicas: u32) -> FalconConfig {
        let mut config = FalconConfig::default();
        config.database.url = url.to_owned();
        config.cluster.replicas = replicas;
        config
    }

    /// Issue #46: SQLite mode refuses more than one replica, naming the key.
    #[test]
    fn sqlite_refuses_a_second_replica() {
        for url in ["sqlite://data/falcon.sqlite", "sqlite::memory:"] {
            assert!(config(url, 1).check_replicas().is_ok());
            let refused = config(url, 2).check_replicas().unwrap_err().to_string();
            assert!(refused.contains("cluster.replicas is 2"), "{refused}");
        }
        assert!(config("postgres://db/falcon", 9).check_replicas().is_ok());
    }

    #[test]
    fn a_lease_is_neither_too_short_nor_too_long() {
        let valid = |ttl| {
            let cluster = ClusterConfig {
                lease_ttl: ttl,
                ..ClusterConfig::default()
            };
            cluster.validate().is_ok()
        };
        assert!(valid(Duration::from_secs(3)) && valid(Duration::from_secs(300)));
        assert!(!valid(Duration::from_millis(2_999)));
        assert!(!valid(Duration::from_secs(301)));
    }

    #[test]
    fn peers_reach_the_main_port_at_the_advertised_host() {
        let mut config = FalconConfig::default();
        config.server.bind = "0.0.0.0:3100".into();
        assert_eq!(config.peer_origin(), None);
        for (host, origin) in [
            ("10.1.2.3", "http://10.1.2.3:3100/"),
            ("fd00::7", "http://[fd00::7]:3100/"),
            ("falcon-0.falcon", "http://falcon-0.falcon:3100/"),
        ] {
            config.cluster.advertise_host = Some(host.into());
            assert!(config.cluster.validate().is_ok(), "{host}");
            assert_eq!(config.peer_origin().unwrap().as_str(), origin);
        }
        for host in ["", "a:1", "http://a", "a/b", "u@a", "a?b", "a b"] {
            config.cluster.advertise_host = Some(host.into());
            assert!(config.cluster.validate().is_err(), "{host:?}");
        }
    }
}

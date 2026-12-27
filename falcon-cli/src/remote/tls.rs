//! The certificates a command uses to reach a server behind an edge that
//! asks for one, or that has a certificate of a private CA (adr/0093).

use std::path::{Path, PathBuf};
use std::time::Duration;

use eyre::{Result, WrapErr as _, ensure, eyre};
use falcon_client::Client;
use reqwest::redirect::Policy;
use reqwest::{Certificate, Identity};
use serde::{Deserialize, Serialize};
use url::Url;

use super::api::describe;
use super::args::TlsArgs;

/// The files a session is reached with. Only their paths are kept: a key
/// stays where its owner put it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TlsFiles {
    /// The certificate to present and its key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) client: Option<ClientFiles>,
    /// CA certificates to trust beside the system's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) ca: Option<PathBuf>,
}

/// A client certificate and its private key, which may be in one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ClientFiles {
    pub(super) cert: PathBuf,
    pub(super) key: PathBuf,
}

impl TlsFiles {
    /// The files `args` name, and `saved` for what they leave out. The
    /// paths are absolute, so a saved one means the same file from anywhere.
    pub(super) fn chosen(args: &TlsArgs, saved: Self) -> Result<Self> {
        let absolute = |path: &PathBuf| {
            std::path::absolute(path).wrap_err_with(|| format!("resolving {}", path.display()))
        };
        let client = match &args.client_cert {
            Some(cert) => Some(ClientFiles {
                cert: absolute(cert)?,
                key: absolute(args.client_key.as_ref().unwrap_or(cert))?,
            }),
            None => saved.client,
        };
        let ca = match &args.ca_cert {
            Some(ca) => Some(absolute(ca)?),
            None => saved.ca,
        };
        Ok(Self { client, ca })
    }

    /// A client for `server` that uses these files.
    pub(super) fn connect(&self, server: &Url) -> Result<Client> {
        if *self == Self::default() {
            return Client::new(server.as_str()).map_err(|e| eyre!("{}", describe(&e)));
        }
        ensure!(
            server.scheme() == "https",
            "{server} is not https, so certificates cannot be used with it"
        );
        // The timeouts and the redirect rule of the client `Client::new`
        // builds: a client supplied to it brings its own.
        let mut http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(5 * 60))
            .redirect(same_origin());
        if let Some(ca) = &self.ca {
            let certificates = Certificate::from_pem_bundle(&read(ca)?)
                .wrap_err_with(|| format!("reading certificates from {}", ca.display()))?;
            ensure!(
                !certificates.is_empty(),
                "{} holds no PEM certificate",
                ca.display()
            );
            http = http.tls_certs_merge(certificates);
        }
        if let Some(ClientFiles { cert, key }) = &self.client {
            let mut pem = read(cert)?;
            if key != cert {
                pem.push(b'\n');
                pem.extend(read(key)?);
            }
            let identity = Identity::from_pem(&pem).wrap_err_with(|| {
                format!(
                    "{} and {} must hold a PEM certificate and its unencrypted private key",
                    cert.display(),
                    key.display()
                )
            })?;
            http = http.identity(identity);
        }
        let http = http.build().wrap_err("using the certificates given")?;
        Client::with_client(http, server.as_str()).map_err(|e| eyre!("{}", describe(&e)))
    }
}

fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).wrap_err_with(|| format!("reading {}", path.display()))
}

/// Follow a redirect only within the server's own origin.
fn same_origin() -> Policy {
    Policy::custom(|attempt| {
        let from = attempt.previous().first().map(Url::origin);
        if from != Some(attempt.url().origin()) {
            attempt.error("the server redirects to another one")
        } else if attempt.previous().len() > 10 {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    })
}

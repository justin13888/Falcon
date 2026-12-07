//! `falcon models fetch`: install the pinned ONNX models (adr/0055).
//!
//! Each model is installed only from bytes whose SHA-256 matches the
//! manifest, by writing a hidden staging file and renaming it into place, so
//! a mismatch or a failed download never leaves a model file, partial or
//! wrong, where the server would load it. A file already present and
//! verified is left alone, so a rerun downloads nothing.

mod manifest;
mod zip;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eyre::{Result, WrapErr as _, bail, ensure, eyre};
use falcon_vision::{CvError, ModelStore};
use sha2::{Digest as _, Sha256};
use url::Url;

pub use manifest::{EMBEDDED_MANIFEST, Manifest, PinnedModel, Source};

use crate::args::{FetchArgs, ModelsArgs, ModelsCommand};

/// Largest archive a model is read out of.
const MAX_ARCHIVE_BYTES: u64 = 1 << 30;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest a download may sit without receiving a byte.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Run `falcon models`.
///
/// # Errors
///
/// An unreadable manifest, an unknown model name, or any model that could
/// not be installed verified.
pub fn run(args: ModelsArgs) -> Result<()> {
    match args.command {
        ModelsCommand::Fetch(fetch_args) => run_fetch(fetch_args),
    }
}

fn run_fetch(args: FetchArgs) -> Result<()> {
    let manifest = match &args.manifest {
        Some(path) => Manifest::parse(
            &std::fs::read_to_string(path)
                .wrap_err_with(|| format!("reading {}", path.display()))?,
        )
        .wrap_err_with(|| format!("model manifest {}", path.display()))?,
        None => Manifest::parse(EMBEDDED_MANIFEST).wrap_err("the embedded model manifest")?,
    };
    let selected = manifest.select(&args.model, args.all)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let reports = runtime.block_on(fetch(&selected, &args.dir))?;
    for (model, report) in selected.iter().zip(&reports) {
        println!(
            "{:<12} {:<9} {}  [{}]",
            model.name,
            report.outcome.as_str(),
            report.path.display(),
            model.license
        );
    }
    Ok(())
}

/// What fetching one model did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The file was already there and verified; nothing was downloaded.
    Verified,
    /// The file was absent and is now installed.
    Installed,
    /// The file was there with other bytes and was replaced.
    Replaced,
}

impl Outcome {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Installed => "installed",
            Self::Replaced => "replaced",
        }
    }
}

/// One model's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub path: PathBuf,
    pub outcome: Outcome,
}

/// Install each of `models` into `dir`, in order, stopping at the first
/// that cannot be installed verified. Models installed before it stay.
///
/// # Errors
///
/// An unusable directory, a failed download, a digest or size mismatch, or
/// an archive the model cannot be read out of.
pub async fn fetch(models: &[&PinnedModel], dir: &Path) -> Result<Vec<Report>> {
    tokio::fs::create_dir_all(dir)
        .await
        .wrap_err_with(|| format!("creating {}", dir.display()))?;
    let mut downloader = Downloader::new()?;
    let mut reports = Vec::with_capacity(models.len());
    for model in models {
        let report = fetch_one(model, dir, &mut downloader)
            .await
            .wrap_err_with(|| format!("model `{}`", model.name))?;
        reports.push(report);
    }
    Ok(reports)
}

async fn fetch_one(model: &PinnedModel, dir: &Path, downloader: &mut Downloader) -> Result<Report> {
    let path = dir.join(&model.file);
    let present = match ModelStore::ensure(&path, Some(&model.sha256)).await {
        Ok(_) => {
            return Ok(Report {
                path,
                outcome: Outcome::Verified,
            });
        }
        Err(CvError::ModelNotFound { .. }) => false,
        Err(CvError::IntegrityFailed { .. }) => true,
        Err(e) => return Err(e).wrap_err_with(|| format!("checking {}", path.display())),
    };
    let limit = match model.source.member {
        None => model.size,
        Some(_) => MAX_ARCHIVE_BYTES,
    };
    let source = downloader
        .get_verified(&model.source.url, &model.source.sha256, limit)
        .await?;
    match &model.source.member {
        None => install(&path, model, source).await?,
        Some(member) => install(&path, model, &zip::extract(source, member, model.size)?).await?,
    }
    Ok(Report {
        path,
        outcome: if present {
            Outcome::Replaced
        } else {
            Outcome::Installed
        },
    })
}

/// Write `bytes` to `path` once they are verified as `model`: through a
/// hidden staging file in the same directory, synced, then renamed over
/// `path`, so `path` only ever holds a whole verified model.
async fn install(path: &Path, model: &PinnedModel, bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() as u64 == model.size,
        "got {} bytes, the pin is {}",
        bytes.len(),
        model.size
    );
    verify(bytes, &model.sha256)?;
    let dir = path
        .parent()
        .ok_or_else(|| eyre!("{} has no directory", path.display()))?;
    let staging = dir.join(format!(".{}.partial", model.file));
    let written = async {
        use tokio::io::AsyncWriteExt as _;
        let mut file = tokio::fs::File::create(&staging).await?;
        file.write_all(bytes).await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&staging, path).await
    }
    .await;
    if let Err(e) = written {
        let _ = tokio::fs::remove_file(&staging).await;
        return Err(e).wrap_err_with(|| format!("installing {}", path.display()));
    }
    Ok(())
}

fn verify(bytes: &[u8], expected: &str) -> Result<()> {
    let actual = hex::encode(Sha256::digest(bytes));
    ensure!(
        actual == expected,
        "SHA-256 mismatch: expected {expected}, got {actual}"
    );
    Ok(())
}

/// Fetches source bytes, each URL once per run, verified before they are
/// kept.
struct Downloader {
    client: reqwest::Client,
    verified: HashMap<String, Vec<u8>>,
}

impl Downloader {
    fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            verified: HashMap::new(),
        })
    }

    async fn get_verified(&mut self, url: &str, sha256: &str, limit: u64) -> Result<&[u8]> {
        if !self.verified.contains_key(url) {
            let bytes = self
                .get(url, limit)
                .await
                .wrap_err_with(|| format!("downloading {url}"))?;
            verify(&bytes, sha256).wrap_err_with(|| format!("source {url}"))?;
            self.verified.insert(url.to_owned(), bytes);
        }
        self.verified
            .get(url)
            .map(Vec::as_slice)
            .ok_or_else(|| eyre!("{url} vanished from the download cache"))
    }

    async fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>> {
        let parsed = Url::parse(url)?;
        match parsed.scheme() {
            "file" => {
                let path = parsed
                    .to_file_path()
                    .map_err(|()| eyre!("{url} is not a local path"))?;
                let len = tokio::fs::metadata(&path).await?.len();
                ensure!(len <= limit, "{len} bytes, over the limit of {limit}");
                Ok(tokio::fs::read(&path).await?)
            }
            "http" | "https" => {
                let mut response = self.client.get(parsed).send().await?.error_for_status()?;
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await? {
                    bytes.extend_from_slice(&chunk);
                    ensure!(
                        bytes.len() as u64 <= limit,
                        "more than the limit of {limit} bytes"
                    );
                }
                Ok(bytes)
            }
            other => bail!("unsupported URL scheme `{other}`"),
        }
    }
}

#[cfg(test)]
mod tests;

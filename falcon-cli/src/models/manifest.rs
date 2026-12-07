//! The pinned model manifest (`deploy/models.manifest.toml`, adr/0055).

use std::collections::HashSet;

use eyre::{Result, bail, ensure};
use serde::Deserialize;

/// The manifest compiled into the binary.
pub const EMBEDDED_MANIFEST: &str = include_str!("../../../deploy/models.manifest.toml");

/// The only manifest schema this binary reads.
const SCHEMA: u32 = 1;

/// Every pinned model.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    schema: u32,
    pub models: Vec<PinnedModel>,
}

/// One model: what it installs as and where its bytes come from.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedModel {
    /// What `--model` selects it by.
    pub name: String,
    /// The installed file's name inside the models directory.
    pub file: String,
    /// SHA-256 of the installed file, lowercase hex.
    pub sha256: String,
    /// Size of the installed file in bytes.
    pub size: u64,
    pub license: String,
    /// Installed by default and shipped in the container image.
    pub bundled: bool,
    pub description: String,
    pub source: Source,
}

/// Where a model's bytes come from.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// `https://`, `http://` or `file://`.
    pub url: String,
    /// SHA-256 of the bytes at `url`, lowercase hex.
    pub sha256: String,
    /// The file inside a zip at `url`; absent when `url` is the model itself.
    pub member: Option<String>,
    /// Size of the zip at `url` in bytes, which caps its download. Present
    /// exactly when `member` is; a direct source is capped at the model's
    /// own size.
    pub size: Option<u64>,
}

impl PinnedModel {
    /// The most bytes `source.url` may hold: the archive's pinned size, or
    /// the model's own for a direct download.
    #[must_use]
    pub fn source_size(&self) -> u64 {
        self.source.size.unwrap_or(self.size)
    }
}

impl Manifest {
    /// Parse and check a manifest.
    ///
    /// # Errors
    ///
    /// Malformed TOML, another schema, a digest that is not 64 lowercase hex
    /// digits, a file name that is not a plain name, a repeated model name
    /// or file, or an archive source without a size (or a direct one with).
    pub fn parse(text: &str) -> Result<Self> {
        let manifest: Self = toml::from_str(text)?;
        ensure!(
            manifest.schema == SCHEMA,
            "model manifest schema {} is not the supported {SCHEMA}",
            manifest.schema
        );
        let mut names = HashSet::new();
        let mut files = HashSet::new();
        for model in &manifest.models {
            ensure!(
                names.insert(model.name.as_str()),
                "model `{}` is listed twice",
                model.name
            );
            ensure!(
                files.insert(model.file.as_str()),
                "file `{}` is listed twice",
                model.file
            );
            ensure!(
                is_plain_file_name(&model.file),
                "model `{}` installs as `{}`, which is not a plain file name",
                model.name,
                model.file
            );
            for digest in [&model.sha256, &model.source.sha256] {
                ensure!(
                    is_sha256_hex(digest),
                    "model `{}` has `{digest}`, which is not a lowercase hex SHA-256",
                    model.name
                );
            }
            if model.source.member.is_none() {
                ensure!(
                    model.source.sha256 == model.sha256,
                    "model `{}` is downloaded as is, so its source digest must be its own",
                    model.name
                );
                ensure!(
                    model.source.size.is_none(),
                    "model `{}` is downloaded as is, so its source size is its own `size`",
                    model.name
                );
            } else {
                ensure!(
                    model.source.size.is_some(),
                    "model `{}` is read out of an archive, which needs a pinned source size",
                    model.name
                );
            }
        }
        Ok(manifest)
    }

    /// The models `names` selects, in manifest order; the bundled ones when
    /// `names` is empty and `all` is false.
    ///
    /// # Errors
    ///
    /// A name no model has.
    pub fn select(&self, names: &[String], all: bool) -> Result<Vec<&PinnedModel>> {
        for name in names {
            if !self.models.iter().any(|m| &m.name == name) {
                let known: Vec<&str> = self.models.iter().map(|m| m.name.as_str()).collect();
                bail!("no pinned model `{name}`; known: {}", known.join(", "));
            }
        }
        Ok(self
            .models
            .iter()
            .filter(|m| {
                if all {
                    true
                } else if names.is_empty() {
                    m.bundled
                } else {
                    names.contains(&m.name)
                }
            })
            .collect())
    }
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A name that stays inside the models directory: no separator, not `.`,
/// `..` or hidden (the staging files are hidden).
fn is_plain_file_name(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('.') && !s.contains(['/', '\\'])
}

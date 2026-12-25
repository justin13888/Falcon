//! Copying objects from a replica to the primary.

use eyre::{Result, WrapErr as _};
use falcon_storage::{ContentType, ObjectMetadata, Storage, StorageError, StorageKey};
use futures::{StreamExt as _, TryStreamExt as _};

use super::{COPIES, PAGE};

/// Every object under `prefix` in `storage`.
pub(super) async fn listing(storage: &dyn Storage, prefix: &str) -> Result<Vec<ObjectMetadata>> {
    let mut objects: Vec<ObjectMetadata> = Vec::new();
    loop {
        let after = objects.last().map(|object| object.key.as_str().to_string());
        let page = storage
            .list(prefix.to_string(), after, PAGE as usize)
            .await?;
        if page.is_empty() {
            return Ok(objects);
        }
        objects.extend(page);
    }
}

#[derive(Default)]
pub(super) struct Tally {
    pub(super) copied: u64,
    pub(super) present: u64,
    /// Keys, in order.
    pub(super) missing: Vec<String>,
}

enum Copied {
    Now,
    Before,
    /// The source lacks it, or holds it at another size.
    Missing(String),
}

/// Fills the primary from a replica.
pub(super) struct Copier<'a> {
    pub(super) source: &'a dyn Storage,
    pub(super) primary: &'a dyn Storage,
}

impl Copier<'_> {
    /// Copy each wanted key the primary lacks, or holds at another size than
    /// the one given.
    pub(super) async fn copy(
        &self,
        wanted: impl Iterator<Item = (String, Option<u64>)>,
        tally: &mut Tally,
    ) -> Result<()> {
        let mut copies = futures::stream::iter(wanted)
            .map(|(key, size)| self.copy_one(key, size))
            .buffer_unordered(COPIES);
        while let Some(copied) = copies.try_next().await? {
            match copied {
                Copied::Now => tally.copied += 1,
                Copied::Before => tally.present += 1,
                Copied::Missing(key) => tally.missing.push(key),
            }
        }
        tally.missing.sort();
        Ok(())
    }

    async fn copy_one(&self, key: String, size: Option<u64>) -> Result<Copied> {
        let stored = StorageKey::new(&*key)?;
        if let Some(there) = self.primary.head(&stored).await?
            && size.is_none_or(|size| size == there.size)
        {
            return Ok(Copied::Before);
        }
        let body = match self.source.get(&stored).await {
            Ok(body) => body,
            Err(StorageError::NotFound { .. }) => return Ok(Copied::Missing(key)),
            Err(e) => return Err(e.into()),
        };
        if size.is_some_and(|size| size != body.len() as u64) {
            return Ok(Copied::Missing(key));
        }
        self.primary
            .put(&stored, body, ContentType::octet_stream())
            .await
            .wrap_err_with(|| format!("restoring {key}"))?;
        Ok(Copied::Now)
    }
}

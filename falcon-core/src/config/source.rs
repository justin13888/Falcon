//! Reading a configuration file.

use std::path::Path;

use figment::providers::{Data, Format as _, Toml};

use crate::error::ConfigError;

/// The TOML at `path`, which may be a pipe.
///
/// # Errors
///
/// Nothing is at `path`, or it cannot be read. figment takes both for an
/// empty file, and any path but a regular file's too.
pub(super) fn toml_at(path: &Path) -> Result<Data<Toml>, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    // Parse errors name a file by the provider's path; a pipe can be read
    // only once.
    if path.is_file() {
        Ok(Toml::file(path))
    } else {
        Ok(Toml::string(&text))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;

    use super::*;
    use crate::{ConfigImport, FalconConfig};

    /// Runs `load` on a pipe holding `toml`, as a shell's `|` or `<(…)`
    /// hands it over.
    fn piped<T>(toml: &str, load: impl FnOnce(&Path) -> T) -> T {
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(toml.as_bytes()).unwrap();
        drop(writer);
        load(Path::new(&format!("/dev/fd/{}", reader.as_raw_fd())))
    }

    #[test]
    fn a_file_piped_in_is_read() {
        let import = piped(
            "[cameras.yard]\nid = \"0192f7b8-7c80-7000-8000-0000000000e2\"\n\
             name = \"Yard\"\nurl = \"rtsp://192.0.2.10/main\"\n",
            |path| ConfigImport::load(path).unwrap(),
        );
        assert!(import.cameras.contains_key("yard"));

        let config = piped("[server]\nbind = \"127.0.0.1:4321\"\n", |path| {
            FalconConfig::load(Some(path)).unwrap()
        });
        assert_eq!(config.server.bind, "127.0.0.1:4321");
    }

    #[test]
    fn a_path_that_cannot_be_read_is_not_an_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        for path in [dir.path().to_owned(), dir.path().join("gone.toml")] {
            for error in [
                ConfigImport::load(&path).err(),
                FalconConfig::load(Some(&path)).err(),
            ] {
                let error = error.unwrap();
                assert!(matches!(error, ConfigError::Read { .. }), "{error}");
            }
        }
    }
}

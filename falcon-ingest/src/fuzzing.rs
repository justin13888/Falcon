//! What the fuzz targets in `fuzz/` call. Built only for them.

use crate::{ingest, onvif};

/// Read `body` as each answer a camera gives over ONVIF.
pub fn onvif(body: &[u8]) {
    onvif::read_every_answer(body);
}

/// Read `config` as an AudioSpecificConfig.
pub fn audio_config(config: &[u8]) {
    ingest::read_audio_config(config);
}

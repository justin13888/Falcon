//! A camera's AudioSpecificConfig, and its AAC frames as muxed.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| falcon_ingest::fuzzing::audio_config(data));

//! A camera's answers over ONVIF and to WS-Discovery.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| falcon_ingest::fuzzing::onvif(data));

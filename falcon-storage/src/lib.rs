//! Falcon storage: a backend-agnostic `Storage` trait, filesystem and S3 (via
//! `opendal`) implementations, redundant fan-out + fallback, segment AEAD
//! encryption (`XChaCha20-Poly1305`), and key vaults.

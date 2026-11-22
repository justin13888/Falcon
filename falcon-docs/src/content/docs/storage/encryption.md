---
title: "Segment encryption"
status: draft
---

**Owns:** `falcon-storage/src/encryption.rs`, `falcon-storage/src/key_vault.rs`, `falcon-storage/src/encrypted.rs`
**Related:** [interface.md](interface.md) (trait, `EncryptionError` taxonomy, key naming scheme), [backends.md](backends.md) (what gets wrapped), [../configuration.md](../configuration.md) (`EncryptionConfig` / `KeyVaultConfig`).

## Purpose

Segments contain surveillance video, so at-rest bytes on disk or S3 must be
unreadable and unforgeable without the master key. This slice provides
authenticated encryption (`SegmentEncryption` + the XChaCha20-Poly1305
implementation), the master-key sources (`KeyVault`), and the transparent
`Storage` decorator (`EncryptedStorage`) that seals on `put` and opens on
`get`.

## Design

### Cipher and wire format

Cipher: **XChaCha20-Poly1305** (`ChaCha20Encryption`,
`encryption.rs:40-51`). Sealed payload layout, pinned
(`encryption.rs:1-10`, assembled at `encryption.rs:105-109`):

```
[ 24-byte XChaCha20 nonce ][ ciphertext ][ 16-byte Poly1305 tag ]
```

`NONCE_LEN = 24`, `TAG_LEN = 16` (`encryption.rs:49-50`); minimum valid
sealed length is therefore 40 bytes — anything shorter is
`EncryptionError::PayloadTooShort { got, need: 40 }`
(`encryption.rs:114-120`). A **fresh random nonce** is drawn from
`rand::thread_rng()` on every seal (`encryption.rs:97-98`); the test suite
asserts nonce uniqueness across calls (`encryption.rs:202-208`).

### Per-segment subkey derivation

The master key never directly encrypts data. Each seal/open derives a
32-byte subkey (`derive_subkey`, `encryption.rs:61-83`), returned as
`Zeroizing<[u8; 32]>` so the intermediate copy is wiped on drop (D6):

```
subkey = HKDF-SHA-256(
    salt = nonce (24 bytes),
    ikm  = master key (32 bytes),
    info = "falcon-segment-encryption-v1" || aad,
)
```

The literal info prefix is `HKDF_INFO_V1 = b"falcon-segment-encryption-v1"`
(`encryption.rs:51`). Consequences: nonce-reuse risk is bounded per subkey
rather than across the dataset, and the master key is read once per segment
(`encryption.rs:5-10`).

**Version bumps:** if the wire format ever changes, a new
`HKDF_INFO_V2` constant is introduced and selected on `ChaCha20Encryption`
(`info` field, `encryption.rs:43-46`); old data then fails decryption
**loudly** (`OpenFailed`) instead of silently producing garbage.

### AAD = the storage key

`SegmentEncryption::seal(plaintext, aad)` / `open(sealed, aad)`
(`encryption.rs:27-37`) authenticate the AAD; mismatched AAD fails with
`EncryptionError::OpenFailed`. `EncryptedStorage` always passes **the
storage key string's bytes** as AAD (`encrypted.rs:49`, `encrypted.rs:56`),
binding every ciphertext to its location in the
[key naming scheme](interface.md): copying or renaming a sealed object to a
different key breaks authentication (`encrypted.rs:1-4`, proven by the
`rename_breaks_authentication` test, `encrypted.rs:119-142`).

### `SecretKey`

`SecretKey(pub Box<[u8; 32]>)` (`key_vault.rs:14-15`):

- `from_slice` rejects anything but exactly 32 bytes with
  `EncryptionError::InvalidKeyLength { got }`, and zeroizes its
  intermediate stack buffer before returning (`key_vault.rs:18-33`).
- **Zeroized on drop** via `zeroize` (`key_vault.rs:39-43`).
- `Debug` is redacted — prints only the length, never bytes
  (`key_vault.rs:45-51`).

D6 covers intermediate copies too: both vaults zeroize the raw material
they read (the env var's base64 text and decoded bytes, the file's
contents) whether or not key construction succeeds, and the per-segment
subkeys derived in `encryption.rs` are `Zeroizing`-wrapped.

### Key vaults

`KeyVault::current_key()` may re-fetch on every call; callers cache as
needed (`key_vault.rs:53-60`).

| Vault | Source | Encoding |
|---|---|---|
| `EnvKeyVault` (`key_vault.rs:63-91`) | process env var; config default var name is `FALCON_MASTER_KEY` (`falcon-core/src/config.rs:258-264`) | **base64** (standard alphabet), value trimmed before decode (`key_vault.rs:78-81`) |
| `FileKeyVault` (`key_vault.rs:96-119`) | file on disk | **raw 32 bytes**, no base64 — files are typically made with `dd if=/dev/urandom bs=32 count=1` (`key_vault.rs:93-95`) |

`key_vault::build(&KeyVaultConfig) -> Arc<dyn KeyVault>` maps
`Env { var }` / `File { path }` to the two impls (`key_vault.rs:122-127`).
All vault failures surface as `EncryptionError::KeyVault(String)`.

### `EncryptedStorage` decorator

`EncryptedStorage::new(inner: Arc<dyn Storage>, enc: Arc<dyn
SegmentEncryption>)` (`encrypted.rs:22-26`) implements `Storage`:

| Method | Behavior |
|---|---|
| `name` | Delegates to inner (`encrypted.rs:38-40`) — encryption is invisible in metrics labels. |
| `put` | `seal(body, key-bytes)` then inner put (`encrypted.rs:43-51`). |
| `get` | Inner get then `open(sealed, key-bytes)` (`encrypted.rs:53-57`). |
| `delete` | Pass-through. |
| `head` | Pass-through — reported `size` is the **sealed** size (plaintext + 40 bytes), per D5 (`encrypted.rs:63-67`). |
| `list` | Pass-through (`encrypted.rs:69-76`) — keys and metadata are not encrypted, only bodies. |

Composition order in the server is encryption **inside** redundancy
(each backend stores sealed bytes; see
[../server/wiring.md](../server/wiring.md)).

## Decisions

- **D1 — XChaCha20-Poly1305 with random nonces.** The 192-bit nonce space
  makes random nonces collision-safe without coordination, which matters
  for a multi-camera writer with no shared counter. Rejected: AES-256-GCM
  (96-bit nonce; random nonces need birthday-bound bookkeeping).
- **D2 — Per-segment HKDF subkeys (salt = nonce, info = version ‖ AAD).**
  Master key exposure per operation is one HKDF input; a hypothetical
  nonce reuse only ever collides within one derived subkey.
- **D3 — AAD is the storage key.** Decryption requires the key material
  *and* the original object path, so an attacker (or bug) that shuffles
  objects inside the bucket produces authentication failures, not silently
  transposed footage.
- **D4 — Format versioning via the HKDF info constant.** A format change
  bumps `falcon-segment-encryption-v1` → `-v2`, making old data fail with
  `OpenFailed` rather than decode as garbage (`encryption.rs:43-45`).
- **D5 — `head` reports the sealed size (accepted quirk).** Making `head`
  subtract the 40-byte overhead would lie for objects not written through
  the decorator. The authoritative plaintext size lives in
  `segments.size_bytes`, recorded by the recorder before sealing
  (`falcon-stream/src/recorder.rs:233`); `head().size` is for
  storage-level accounting only.
- **D6 — `SecretKey` zeroizes and redacts.** A panic backtrace, log line,
  or leaked debug dump must never contain key bytes.
- **D7 — Env vault is base64, file vault is raw.** Env vars are copy-pasted
  text (base64 survives shells); key files come from `dd`/KMS export (raw
  bytes avoid a decode step and accidental trailing-newline bugs).
- **D8 — `zeroize` directly, not the `secrecy` crate.** `SecretKey` already
  provides the two guarantees that matter — zeroize-on-drop (D6) and a
  redacted `Debug` — as ~30 lines over the `zeroize` primitive. `secrecy`
  wraps the same primitive in a generic `SecretBox<T>` with an
  `expose_secret()` ceremony; for a codebase with exactly one secret type
  consumed in exactly one place (subkey derivation), that adds a dependency
  and an indirection without adding a guarantee. Revisit if secret types
  multiply.

## Assumptions

- **A1** — The master key is 32 bytes of high-entropy random material; HKDF
  is used for domain separation, not for stretching weak secrets.
- **A2** — The OS RNG behind `rand::thread_rng()` is sound; nonce
  uniqueness rests on it.
- **A3** — There is a single active master key. Rotation means new writes
  seal under the new key and old objects become unreadable unless
  re-encrypted; no multi-key/key-id lookup exists in the wire format.
- **A4** — Whether encryption is enabled at all is a config decision made at
  wiring time; this slice always encrypts when composed in.

## Current deviations

- None.

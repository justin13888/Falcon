---
title: "Envelope encryption"
status: draft
---

**Owns:** `falcon-storage/src/encryption.rs` (+ `encryption/`), `falcon-storage/src/key_vault.rs`, `falcon-storage/src/encrypted.rs`, `falcon-storage/src/credentials.rs`
**Decision:** adr/0052 (supersedes adr/0051, which superseded adr/0009).
**Related:** [interface.md](interface.md) (`EncryptionError` taxonomy, key naming scheme), [../configuration.md](../configuration.md) (`EncryptionConfig` / `KeyVaultConfig`), [../server/runtime.md](../server/runtime.md) (`falcon keys rotate`).

## Purpose

Footage, init segments and camera credentials must be unreadable and
unforgeable at rest without the master key, a byte range of a chunk must
decrypt on its own, and the master key must be replaceable without
rewriting footage.

## Keys

| Key | What it is | Where it lives |
|---|---|---|
| Master key (KEK) | 32 bytes from a `KeyVault` (`EnvKeyVault`: base64 env var; `FileKeyVault`: raw 32-byte file) | outside Falcon; read once per process |
| KEK id | first 8 bytes of HKDF-SHA256(KEK, info `falcon-kek-id-v1`), hex | each `data_keys` row |
| Data key (DEK) | 32 random bytes, id = 16 random bytes | `data_keys`, wrapped under the KEK |

One DEK per **scope** (a camera id, or `system`) and **UTC day**, made
ahead: `Envelope::provision(scope, day)` stores the day's DEK and the
next day's, a scope's first seal of a day does it, and the server runs it
for today and tomorrow on every camera and `system` at boot and hourly,
storing three days. Passes are not aligned to midnight, so a backup taken
before a day's first pass holds the previous day's last pass, which
already stored the backup's next day: a database backup holds the keys
of the day after it was taken
([../operations/backup-restore.md](../operations/backup-restore.md),
adr/0052).
Two processes racing to make a DEK both use the row that won
(`UNIQUE (scope, day)`).

The wrap is XChaCha20-Poly1305 under the KEK, `[24-byte nonce | sealed
key | 16-byte tag]`, AAD `falcon-dek-wrap-v1 ‖ KEK id ‖ DEK id ‖ scope ‖
day`: a row edited onto another scope or day, or relabelled with another
KEK id, does not unwrap.

## Sealed payload

```
[ 0x02 ][ 16-byte DEK id ][ 24-byte nonce ][ ciphertext ][ 16-byte tag ]
```

57 bytes of overhead (`ENVELOPE_OVERHEAD`), XChaCha20-Poly1305 directly
under the DEK. AAD = `falcon-envelope-v2 ‖ 0x02 ‖ DEK id ‖ scope ‖ day ‖
context`, where the context is:

| Sealed thing | DEK scope | Context |
|---|---|---|
| Fragment of a chunk (`ChunkStore::append`) | its camera | `fragment ‖ chunk key ‖ offset` |
| Init segment (`ChunkStore::put_object`) | its camera | `object ‖ storage key` |
| Object via `EncryptedStorage` | `system` | `object ‖ storage key` |
| Camera credentials (`CredentialSealer`) | the camera | `credentials ‖ camera id` |

Each fragment is sealed alone, so a ranged read of its stored bytes is all
a reader needs; a fragment moved to another chunk or offset fails with
`OpenFailed`. Every read names the scope it expects (`Envelope::open`,
and `ChunkStore::read_fragment`/`get_object`/`recover` take the camera):
a payload whose DEK belongs to another scope is `WrongScope` before any
decryption. A payload in any other format is `UnknownFormat`.

## Database snapshots

A snapshot holds the DEKs, so it is sealed under the KEK instead
(`Envelope::snapshot_cipher`, adr/0062):

```
[ 0x01 ][ 8-byte KEK id ][ 24-byte nonce ][ ciphertext ][ 16-byte tag ]
```

The key is HKDF-SHA256(KEK, salt = snapshot name, info
`falcon-db-snapshot-v1`), one per snapshot. The AAD binds each object to its
place, manifest or part number, so parts cannot be reordered or taken from
another snapshot. One sealed under another master key is `ForeignSnapshot`,
naming both keys. Snapshots are sealed even with footage encryption off.

## Caching and zeroization

`Envelope` reads the KEK on first use (`check_key` forces it) and caches
it; unwrapped DEKs are cached by id for the process's life. A warm seal or
open touches neither the key file nor the database. `SecretKey` and the
cipher (`chacha20poly1305/zeroize`) wipe their key on drop; `Debug` and
errors name keys by id only.

## Rotation

`falcon keys rotate --old-key-file PATH | --old-key-env VAR`:

1. `falcon generate-key` a new key; point `storage.encryption.key_vault` at it.
2. Stop the server (it holds the old KEK and cannot unwrap a moved DEK it
   has not cached).
3. Run rotate with the old key. Each DEK under it is re-wrapped under the
   configured key by compare-and-set; footage is untouched. A rerun skips
   DEKs already moved. DEKs under a third key are reported and fail the
   command.
4. Start the server. With encryption on, boot fails if any DEK is wrapped
   under another key, naming `falcon keys rotate`.
5. Database snapshots from before still need the old key. With a replica the
   server takes a new one at start; keep the old key until
   `falcon backup verify` passes.

## Decisions

- **D1 — XChaCha20-Poly1305 with random 24-byte nonces**, no counters to
  coordinate between writers.
- **D2 — Per-day, per-camera DEKs.** Rotation is one row update per camera
  per day; a day's footage of one camera could be shredded by deleting its
  DEK (not done yet; credentials written that day share it).
- **D3 — The AAD binds where a payload was written**: its storage key
  (and a fragment's offset), so an object cannot be renamed or moved
  without re-encryption. The camera is enforced by the reader: `open`
  checks the DEK's scope against the scope the caller expects, and the
  AAD binds the scope too.
- **D4 — `head` reports the sealed size.** Plaintext sizes live in the
  database.
- **D5 — DEK id in the header**, so a payload is self-describing for
  ranged reads, exports and crash recovery.
- **D6 — `SecretKey` zeroizes and redacts**; so do the ciphers.
- **D7 — Env vault is base64, file vault is raw.**
- **D8 — `zeroize` directly, not `secrecy`.**

## Assumptions

- **A1** — The KEK is 32 bytes of high-entropy random material.
- **A2** — The OS RNG is sound; nonce and id uniqueness rest on it.
- **A3** — Losing the database loses the wrapped DEKs and with them all
  sealed data: back it up with the master key, at least daily, since a
  backup holds DEKs only through the day after it was taken.

## Current deviations

- Footage and credentials sealed before adr/0051 do not open; there is no
  migration.

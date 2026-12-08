# ADR 0004 - Storage format v1

Status: **implemented as M1b-1 (2026-12-07).** The owner chose the cipher
(AES-256-GCM) and data-key recovery (a recovery key) on 2026-12-07 and approved
the crate-scoped BSD-3-Clause license exception (section 6) on 2026-12-08.
Everything else here is an implementation decision within ADR 0001 section 5.
Changing v1 bytes needs a new format version and new fixtures, not an edit.

Scope: the pure format in `src/storage/format/`. Backends, placement, staging,
the write/read path, the keyring, and the recovery-key envelope are later M1b
slices. They are not implemented here.

## 1. Keys

- **Pool data key:** 32 random bytes, identified by a `KeyId` (u32) so keys
  can rotate. It never encrypts anything directly. It is zeroized on drop and
  never printed. Storing and wrapping it (the keyring and the recovery-key
  envelope) is M1b-5.
- **Per-version keys:** HKDF-SHA256 with salt = the version's random 32-byte
  salt, IKM = the data key, and info = `"cloude_pool format v1 version keys"`
  || pool id (16 bytes) || key id (u32 BE) || version id (u64 BE). The 64
  output bytes are the AES-256-GCM key (first 32) and the HMAC-SHA256 shard
  key (last 32).
- **Version salt:** generated fresh when a version is staged and bound to that
  immutable plaintext. Because of the salt, keys stay unique even if a version
  id is reused, for example after a restore. Re-staging different bytes needs
  a new salt; the write path (M1b-4) must enforce this.

## 2. Frames (encryption)

Plaintext is split into 64 KiB frames; only the version's last frame may be
shorter. Each frame is sealed with AES-256-GCM:

- **Nonce:** 4 zero bytes || global frame index (u64 BE). The index is unique
  within the version and the key is unique per version, so no nonce repeats
  under a key.
- **AAD (56 bytes):** `"CLPFRAME"` || format version (u16) || cipher id (u8 1)
  || reserved (u8 0) || key id (u32) || pool id || version id (u64) ||
  total plaintext length (u64) || frame index (u64), all big-endian.
- **Stored frame:** ciphertext || 16-byte tag.

The AAD makes a frame fail to authenticate if it is moved, comes from
another version, or is read under a different declared length. That also
holds for ranged reads that never check a whole shard. Plaintext of a frame is
released only after its tag verifies. A failing decode therefore leaves
the output holding verified earlier frames only (tested).

An empty version has no frames, no stripes, and no objects (ADR 0001).

## 3. Stripes, rows, and cells (erasure coding)

- **Profiles:** 3+2 for versions of 1 MiB or more, and 1+2 below that
  (`Profile::for_plaintext_len`). No other k/m is accepted by encoder or
  decoder.
- **Stripes:** each stripe holds a whole number of frames,
  `frames_per_stripe` per stripe and fewer in the last. Defaults: 1536 for
  3+2 (32 MiB plus 8 KiB per shard, 33 562 768 bytes per object) and 16 for
  1+2 (a whole small file in one stripe). Allowed range: 1 to 4096. The value
  is stored per version.
- **Rows:** the stripe's ciphertext stream is cut into rows of k cells of
  64 KiB, so data shard i holds cell i of every row. Interleaving the cells
  lets the encoder stream with a few rows of memory and lets large reads use
  every shard.
- **Short last row:** cell length = ceil(remaining / k), rounded up to a
  multiple of 64. The data cells are zero-padded. The decoder rejects nonzero
  padding, because no frame tag covers it.
- **Parity:** every row is encoded independently with `reed-solomon-simd` 3.1
  (codec id 1: Leopard-style systematic Reed-Solomon over GF(2^16)). With
  per-row encoding the format never relies on chunked-equals-whole encoding.
  That property does not hold for this codec when cell lengths are not
  multiples of 64 (measured). The crate states that byte layout is stable
  across its versions for multiples of 64.

## 4. Shard objects

Each shard object is `header (112 bytes) || payload || HMAC-SHA256 trailer`.
Every host stores identical objects.

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `CLPSHARD` |
| 8 | 2 | format version (1) |
| 10 | 1 | cipher (1 = AES-256-GCM) |
| 11 | 1 | codec (1, as in section 3) |
| 12 | 3 | k, m, shard index |
| 15 | 1 | reserved (0) |
| 16 | 4 | key id |
| 20 | 16 | pool id |
| 36 | 8 | version id |
| 44 | 32 | version salt |
| 76 | 8 | total plaintext length |
| 84 | 4 | frame plaintext length (65536) |
| 88 | 4 | cell length (65536) |
| 92 | 4 | frames per stripe |
| 96 | 8 | stripe index |
| 104 | 8 | stripe count |

All integers are big-endian. The payload is the shard's cell from every row.
The trailer is HMAC-SHA256 over header || payload, keyed with the version's
MAC key.

- **Headers:** they make objects self-describing for restore without the
  database (with the data key). On read, every header used must equal the
  expected identity; a mismatch is an identity rejection.
- **Trailer MAC:** it attributes corruption to one shard index. That is
  necessary because a frame failure after parity reconstruction cannot say
  which input was bad. `verify_shard_object` checks it, along with the exact
  length; trailing bytes are rejected.
- **Size limits:** `object_len` and `host_stored_bytes` include header,
  tags, padding, and trailer, for backend size limits and admission.

## 5. Read rules

- Supply any k distinct indexes; more are allowed. Unknown indexes and
  duplicates are rejected, even when k distinct indexes are also present.
- Data indexes are preferred, so a healthy stripe is read without touching
  parity (tested with destroyed parity).
- Ranged decode reads only the rows that hold the requested frames.
- The trailer is not checked on decode; frame tags protect the plaintext.
  After a frame or padding failure, the caller verifies whole objects to find
  the bad copy, then retries with other indexes or hosts (M1b-4).

## 6. Dependencies and evidence

| Crate | Version | Note |
|---|---|---|
| aes-gcm | 0.11.1 | `aes` and `zeroize` features, no default features |
| hkdf, hmac, sha2 | 0.13.0, 0.13.0, 0.11.3 | RustCrypto |
| zeroize | 1.9.2 | key wiping |
| reed-solomon-simd | 3.1.0 | license "MIT AND BSD-3-Clause" |

Codec comparison (2026-12-07, scratch project outside the repository,
Intel Core Ultra 7 155H under WSL2, release build, single thread):

| | reed-solomon-erasure 6.0.0 | reed-solomon-simd 3.1.0 |
|---|---|---|
| Maintenance | Changelog: "no longer maintaining this crate" | Maintained |
| cargo-deny | Fails: `instant` unmaintained (RUSTSEC-2024-0384), `lru` unsound (RUSTSEC-2026-0253) | Fails only the license allowlist |
| 3+2 encode, 64 KiB cells | 2 272 MiB/s | 13 589 MiB/s |
| 3+2 decode, 2 data cells lost | 2 329 MiB/s | 929 MiB/s (reused decoder) |
| 1+2 encode / decode | 2 533 / 4 464 MiB/s | 28 356 / 228 MiB/s |
| All 10 (3+2) and 3 (1+2) subsets | Pass | Pass |

Degraded decode is slower with reed-solomon-simd. It is needed only when data
shards are missing, and even then it stays above typical transfer rates.

Engine check: on x86_64 the Naive, NoSimd, SSSE3, AVX2, and default engines
produced identical parity in 56 cases. The cases were 3+2 and 1+2 with cell
lengths from 64 to 65 536 bytes, including the fixture sizes. NEON (aarch64)
was not tested.

The crate is MIT, but it derives from the BSD-3-Clause Leopard codec.
`deny.toml` therefore adds BSD-3-Clause as an exception for this one crate,
not to the global allowlist. **Approved by the owner on 2026-12-08.**
BSD-3-Clause is permissive, but distributing binaries requires reproducing its
notice; packaging must include it. Replacing the codec later would change the
format version.

## 7. Fixtures and tests

- **Stored fixtures:** `tests/fixtures/format-v1/` holds 13 small objects
  (1+2 and a two-stripe 3+2 version; about 120 KiB). Tests decode them from
  every subset, verify them, and require the encoder to reproduce them.
- **Independent rebuild:** a separate test rebuilds the stored objects from
  this ADR's layout using the primitives directly, with no `storage::format`
  code.
- **Digests:** larger multi-row and default-size layouts are pinned by
  SHA-256 digest.
- **Binary attribute:** `.gitattributes` marks the fixtures binary, so line
  endings are never converted on Windows.
- **Behavior tests:** exact round trips; all ten 3+2 and all three 1+2
  subsets; ranges at frame, row, and stripe edges; rejection of wrong pool,
  key id, version, salt, length, stripe size, stripe, and index; wrong key;
  duplicate, unknown, and missing indexes; every-byte corruption of a small
  version; padding corruption; truncation and trailing bytes; short plaintext.
- **Mutation checks:** the tests catch each of these deliberate breaks:
  - padding check, decode header check, or duplicate check removed;
  - constant nonce;
  - length missing from the AAD;
  - MAC verification or trailing-byte check removed;
  - encoder padding not zeroed;
  - data-first ordering removed.

## 8. Not decided here

- Where the data key, keyring, and recovery-key envelope (KDF parameters, salt,
  key identifiers, wrapped keys, checkpoint discovery) are stored: M1b-5.
- Per-cell MACs that would let a ranged read attribute corruption without
  reading whole objects: not needed yet.
- Small-object packing: excluded until measurements justify it (concept
  section 4).

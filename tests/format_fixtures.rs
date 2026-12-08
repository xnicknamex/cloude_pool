//! Byte-exact storage format v1 fixtures. Stored objects must keep decoding
//! and the encoder must keep reproducing them; larger multi-row layouts are
//! pinned by digest. A failure after a dependency upgrade means the format
//! changed: never regenerate v1 fixtures to make it pass. A deliberate
//! change needs a new format version with its own fixtures (ADR 0004).

#![allow(clippy::expect_used, clippy::unwrap_used)]

#[path = "common/format.rs"]
mod fixture;

use std::fs;
use std::path::PathBuf;

use cloude_pool::storage::format::{FRAME_PLAINTEXT_LEN, Profile};
use fixture::{Objects, Params, data, decode_version, encode_version, subsets, verify};
use sha2::{Digest, Sha256};

const F: u64 = FRAME_PLAINTEXT_LEN as u64;

struct Stored {
    name: &'static str,
    params: Params,
    seed: u64,
}

/// Small enough to keep in the repository (about 120 KiB in total).
fn stored() -> [Stored; 2] {
    [
        Stored {
            name: "one-two",
            params: Params::default_for(3000),
            seed: 1,
        },
        Stored {
            name: "three-two",
            params: Params::new(F + 1000, Profile::ThreeTwo, 1),
            seed: 2,
        },
    ]
}

/// Multi-row and default-size layouts pinned by SHA-256 over every object
/// in stripe/index order.
fn digested() -> [(&'static str, Params, u64, &'static str); 2] {
    [
        (
            "three-two multi-row, 3 stripes",
            Params::new(9 * F + 777, Profile::ThreeTwo, 4),
            3,
            "d413bbd8ba40646a06a02a9ef99dac3f3aee9473e99aaa836be1b4f673434688",
        ),
        (
            "three-two default layout, 1 MiB + 1",
            Params::default_for(1024 * 1024 + 1),
            4,
            "52b7c4ff39bf43bff54b4de3e832d2051025cffce29e7a4e7a1af1f9bb95bf0f",
        ),
    ]
}

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format-v1")
}

fn path(name: &str, stripe: usize, index: usize) -> PathBuf {
    dir().join(format!("{name}-s{stripe}-i{index}.bin"))
}

fn digest(objects: &Objects) -> String {
    let mut hash = Sha256::new();
    for object in objects.iter().flatten() {
        hash.update(object);
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn load(case: &Stored) -> Objects {
    let id = case.params.identity();
    (0..id.stripe_count() as usize)
        .map(|stripe| {
            (0..usize::from(id.profile().total_shards()))
                .map(|index| {
                    let p = path(case.name, stripe, index);
                    fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
                })
                .collect()
        })
        .collect()
}

#[test]
fn stored_v1_objects_still_decode_from_every_subset() {
    for case in stored() {
        let keys = case.params.keys();
        let objects = load(&case);
        let plain = data(case.params.len, case.seed);
        let profile = case.params.profile;
        for subset in subsets(profile.total_shards(), profile.data_shards()) {
            assert_eq!(
                decode_version(&keys, &objects, &subset),
                plain,
                "{} {subset:?}",
                case.name
            );
        }
        for (stripe, shards) in objects.iter().enumerate() {
            for (index, object) in shards.iter().enumerate() {
                verify(&keys, stripe as u64, index as u8, object).unwrap();
            }
        }
    }
}

#[test]
fn the_encoder_reproduces_stored_v1_objects_exactly() {
    for case in stored() {
        let keys = case.params.keys();
        let encoded = encode_version(&keys, &data(case.params.len, case.seed));
        assert!(
            encoded == load(&case),
            "{}: encoder output changed",
            case.name
        );
    }
}

#[test]
fn larger_v1_layouts_match_their_pinned_digests() {
    for (name, params, seed, pinned) in digested() {
        let keys = params.keys();
        let objects = encode_version(&keys, &data(params.len, seed));
        assert_eq!(digest(&objects), pinned, "{name}");
        let k = params.profile.data_shards();
        let n = params.profile.total_shards();
        let last_k: Vec<u8> = (n - k..n).collect();
        assert_eq!(
            decode_version(&keys, &objects, &last_k),
            data(params.len, seed)
        );
    }
}

/// Writes missing fixture files only; existing files are never replaced.
#[test]
#[ignore = "creates v1 fixtures; only for introducing a format version"]
fn write_v1_fixtures() {
    fs::create_dir_all(dir()).unwrap();
    for case in stored() {
        let objects = encode_version(&case.params.keys(), &data(case.params.len, case.seed));
        for (stripe, shards) in objects.iter().enumerate() {
            for (index, object) in shards.iter().enumerate() {
                let p = path(case.name, stripe, index);
                if !p.exists() {
                    fs::write(&p, object).unwrap();
                    println!("wrote {}", p.display());
                }
            }
        }
    }
    for (name, params, seed, _) in digested() {
        let objects = encode_version(&params.keys(), &data(params.len, seed));
        println!("{name}: {}", digest(&objects));
    }
}

/// Rebuilds the stored objects from the layout documented in ADR 0004 using
/// the primitives directly, sharing no code with `storage::format`: HKDF
/// inputs, nonce, AAD, header offsets, cell interleaving, per-row parity,
/// padding, and the trailer MAC.
#[test]
fn stored_objects_follow_the_documented_layout() {
    use aes_gcm::aead::{AeadInOut, Nonce};
    use aes_gcm::{Aes256Gcm, KeyInit};
    use hmac::{Hmac, Mac};

    for case in stored() {
        let p = case.params;
        let objects = load(&case);
        let plain = data(p.len, case.seed);
        let k = usize::from(p.profile.data_shards());
        let m = usize::from(p.profile.parity_shards());

        let mut okm = [0u8; 64];
        hkdf::Hkdf::<Sha256>::new(Some(&p.salt), &fixture::KEY)
            .expand_multi_info(
                &[
                    b"cloude_pool format v1 version keys",
                    &p.pool,
                    &p.key_id.to_be_bytes(),
                    &p.version.to_be_bytes(),
                ],
                &mut okm,
            )
            .unwrap();
        let cipher = Aes256Gcm::new_from_slice(&okm[..32]).unwrap();

        // The whole ciphertext stream: frame bodies with their tags.
        let frames = plain
            .chunks(FRAME_PLAINTEXT_LEN)
            .enumerate()
            .map(|(i, chunk)| {
                let mut nonce = [0u8; 12];
                nonce[4..].copy_from_slice(&(i as u64).to_be_bytes());
                let mut aad = Vec::new();
                aad.extend_from_slice(b"CLPFRAME\x00\x01\x01\x00");
                aad.extend_from_slice(&p.key_id.to_be_bytes());
                aad.extend_from_slice(&p.pool);
                aad.extend_from_slice(&p.version.to_be_bytes());
                aad.extend_from_slice(&p.len.to_be_bytes());
                aad.extend_from_slice(&(i as u64).to_be_bytes());
                let mut body = chunk.to_vec();
                let tag = cipher
                    .encrypt_inout_detached(
                        &Nonce::<Aes256Gcm>::from(nonce),
                        &aad,
                        body.as_mut_slice().into(),
                    )
                    .unwrap();
                body.extend_from_slice(tag.as_slice());
                body
            });
        let stream: Vec<Vec<u8>> = frames.collect();
        let fps = p.fps as usize;
        let stripe_count = stream.len().div_ceil(fps);
        assert_eq!(objects.len(), stripe_count);

        for (stripe, shards) in objects.iter().enumerate() {
            let cipher_stripe: Vec<u8> =
                stream[stripe * fps..((stripe + 1) * fps).min(stream.len())].concat();
            let mut payloads = vec![Vec::new(); k + m];
            for row in cipher_stripe.chunks(k * 65536) {
                let cell = if row.len() == k * 65536 {
                    65536
                } else {
                    row.len().div_ceil(k).next_multiple_of(64)
                };
                let mut padded = row.to_vec();
                padded.resize(k * cell, 0);
                let cells: Vec<&[u8]> = padded.chunks(cell).collect();
                let parity = reed_solomon_simd::encode(k, m, &cells).unwrap();
                for (i, c) in cells.iter().enumerate() {
                    payloads[i].extend_from_slice(c);
                }
                for (j, c) in parity.iter().enumerate() {
                    payloads[k + j].extend_from_slice(c);
                }
            }
            for (index, object) in shards.iter().enumerate() {
                let mut header = Vec::new();
                header.extend_from_slice(b"CLPSHARD\x00\x01\x01\x01");
                header.extend_from_slice(&[k as u8, m as u8, index as u8, 0]);
                header.extend_from_slice(&p.key_id.to_be_bytes());
                header.extend_from_slice(&p.pool);
                header.extend_from_slice(&p.version.to_be_bytes());
                header.extend_from_slice(&p.salt);
                header.extend_from_slice(&p.len.to_be_bytes());
                header.extend_from_slice(&65536u32.to_be_bytes());
                header.extend_from_slice(&65536u32.to_be_bytes());
                header.extend_from_slice(&p.fps.to_be_bytes());
                header.extend_from_slice(&(stripe as u64).to_be_bytes());
                header.extend_from_slice(&(stripe_count as u64).to_be_bytes());
                let mut expected = header;
                expected.extend_from_slice(&payloads[index]);
                let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&okm[32..]).unwrap();
                mac.update(&expected);
                expected.extend_from_slice(&mac.finalize().into_bytes());
                assert!(
                    object == &expected,
                    "{} stripe {stripe} index {index}",
                    case.name
                );
            }
        }
    }
}

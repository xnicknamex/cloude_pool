//! Storage format v1 behavior: exact round trips, every decode subset,
//! ranges, and rejection of corrupt, foreign, duplicate, or short input.

#![allow(clippy::expect_used, clippy::unwrap_used)]

#[path = "common/format.rs"]
mod fixture;

use std::io::Cursor;

use cloude_pool::storage::format::{
    FRAME_CIPHERTEXT_LEN, FRAME_PLAINTEXT_LEN, FormatError, HEADER_LEN, Profile,
    SMALL_FILE_THRESHOLD, ShardIndex, TRAILER_LEN, decode_stripe_range, encode_stripe,
};
use fixture::{
    Params, data, decode, decode_stripe, decode_version, encode_version, subsets, verify,
};

const F: u64 = FRAME_PLAINTEXT_LEN as u64;

#[test]
fn round_trips_exact_bytes_across_sizes_with_default_layouts() {
    let mib = SMALL_FILE_THRESHOLD;
    for len in [
        1,
        2,
        63,
        64,
        65,
        1000,
        F - 16,
        F - 1,
        F,
        F + 1,
        3 * F,
        3 * F + 5,
        mib - 1,
        mib,
        mib + 1,
        5 * mib + 123,
    ] {
        let params = Params::default_for(len);
        let keys = params.keys();
        let plain = data(len, len);
        let objects = encode_version(&keys, &plain);
        let k = params.profile.data_shards();
        let data_indexes: Vec<u8> = (0..k).collect();
        assert_eq!(
            decode_version(&keys, &objects, &data_indexes),
            plain,
            "len {len}"
        );
        for (stripe, shards) in objects.iter().enumerate() {
            for (i, object) in shards.iter().enumerate() {
                verify(&keys, stripe as u64, i as u8, object).unwrap();
            }
        }
    }
}

#[test]
fn round_trips_with_many_stripes_and_short_last_stripes() {
    for (profile, fps) in [
        (Profile::ThreeTwo, 1),
        (Profile::ThreeTwo, 2),
        (Profile::ThreeTwo, 3),
        (Profile::ThreeTwo, 4),
        (Profile::OneTwo, 1),
        (Profile::OneTwo, 2),
    ] {
        for len in [F, F + 1, 4 * F, 4 * F + 999, 7 * F - 1] {
            let params = Params::new(len, profile, fps);
            let keys = params.keys();
            let plain = data(len, 99);
            let objects = encode_version(&keys, &plain);
            assert_eq!(objects.len() as u64, keys.identity().stripe_count());
            let last_k: Vec<u8> = (profile.total_shards() - profile.data_shards()
                ..profile.total_shards())
                .take(usize::from(profile.data_shards()))
                .collect();
            assert_eq!(
                decode_version(&keys, &objects, &last_k),
                plain,
                "{profile:?} fps {fps} len {len}"
            );
        }
    }
}

#[test]
fn all_ten_three_of_five_subsets_decode_every_stripe() {
    // Stripes of 4 frames: one full row plus a padded last row; the final
    // stripe is shorter and has only a padded row.
    let len = 9 * F + 777;
    let params = Params::new(len, Profile::ThreeTwo, 4);
    let keys = params.keys();
    let plain = data(len, 5);
    let objects = encode_version(&keys, &plain);
    let all = subsets(5, 3);
    assert_eq!(all.len(), 10);
    for subset in &all {
        assert_eq!(decode_version(&keys, &objects, subset), plain, "{subset:?}");
    }
    // Order of the supplied sources does not matter.
    assert_eq!(decode_version(&keys, &objects, &[4, 0, 3]), plain);
    // Supplying more than k uses data indexes first and still decodes.
    assert_eq!(decode_version(&keys, &objects, &[4, 3, 2, 1, 0]), plain);
}

#[test]
fn all_three_one_of_three_subsets_decode_small_files() {
    for len in [1, 100, F, SMALL_FILE_THRESHOLD - 1] {
        let params = Params::default_for(len);
        assert_eq!(params.profile, Profile::OneTwo);
        let keys = params.keys();
        let plain = data(len, 6);
        let objects = encode_version(&keys, &plain);
        let all = subsets(3, 1);
        assert_eq!(all.len(), 3);
        for subset in &all {
            assert_eq!(
                decode_version(&keys, &objects, subset),
                plain,
                "len {len} {subset:?}"
            );
        }
    }
}

#[test]
fn ranges_match_the_plaintext_from_any_subset() {
    let len = 9 * F + 777;
    let params = Params::new(len, Profile::ThreeTwo, 4);
    let keys = params.keys();
    let id = keys.identity();
    let plain = data(len, 8);
    let objects = encode_version(&keys, &plain);
    let all = subsets(5, 3);
    let fc = FRAME_CIPHERTEXT_LEN as u64;
    let mut rng = data(4096, 77).into_iter().cycle();
    let mut next = |bound: u64| {
        let mut x = 0u64;
        for _ in 0..8 {
            x = (x << 8) | u64::from(rng.next().unwrap());
        }
        x % bound
    };
    let mut checked = 0;
    for stripe in 0..id.stripe_count() {
        let s = id.stripe_plaintext_range(stripe).unwrap();
        let span = s.end - s.start;
        // Edges: empty, single bytes at frame/row/stripe boundaries, whole.
        let mut ranges = vec![s.start..s.start, s.start..s.end, s.end - 1..s.end];
        for edge in [F - 1, F, F + 1, 3 * F, 196_608 - fc, 2 * F + 7] {
            if edge < span {
                let at = s.start + edge;
                ranges.push(at..at + 1);
                ranges.push(s.start..at + 1);
                ranges.push(at..s.end);
            }
        }
        for _ in 0..40 {
            let a = s.start + next(span);
            let b = a + next(s.end - a + 1);
            ranges.push(a..b);
        }
        for (n, range) in ranges.into_iter().enumerate() {
            let subset = &all[n % all.len()];
            let got = decode(&keys, &objects, stripe, subset, range.clone()).unwrap();
            assert_eq!(
                got,
                &plain[range.start as usize..range.end as usize],
                "stripe {stripe} {range:?} {subset:?}"
            );
            checked += 1;
        }
    }
    assert!(checked > 150);
}

#[test]
fn ranges_outside_the_stripe_are_rejected() {
    let params = Params::new(4 * F, Profile::ThreeTwo, 2);
    let keys = params.keys();
    let objects = encode_version(&keys, &data(4 * F, 1));
    for range in [0..2 * F + 1, 2 * F - 1..2 * F + 1, 3 * F..4 * F + 1] {
        let stripe = if range.start < 2 * F { 0 } else { 1 };
        assert!(matches!(
            decode(&keys, &objects, stripe, &[0, 1, 2], range),
            Err(FormatError::RangeOutsideStripe { .. })
        ));
    }
    let mut sources: Vec<(ShardIndex, Cursor<&[u8]>)> = (0..3)
        .map(|i| {
            (
                ShardIndex::new(i),
                Cursor::new(objects[1][usize::from(i)].as_slice()),
            )
        })
        .collect();
    assert!(matches!(
        decode_stripe_range(&keys, 2, &mut sources, 0..1, &mut Vec::new()),
        Err(FormatError::NoSuchStripe {
            stripe: 2,
            count: 2
        })
    ));
}

#[test]
fn foreign_shards_are_rejected_by_identity() {
    let len = 3 * F + 10;
    let params = Params::new(len, Profile::ThreeTwo, 2);
    let keys = params.keys();
    let objects = encode_version(&keys, &data(len, 2));

    // Expected identity differs in one field: every header comparison fails
    // before any payload is read.
    let mut variants = Vec::new();
    for change in 0..6 {
        let mut p = params;
        match change {
            0 => p.pool[0] ^= 1,
            1 => p.key_id += 1,
            2 => p.version += 1,
            3 => p.salt[31] ^= 1,
            4 => p.len += 1,
            _ => p.fps = 3,
        }
        variants.push(p);
    }
    for p in variants {
        let other = p.keys();
        assert!(
            matches!(
                decode_stripe(&other, &objects, 0, &[0, 1, 2]),
                Err(FormatError::IdentityMismatch { index: 0 })
            ),
            "{p:?}"
        );
        assert!(matches!(
            verify(&other, 0, 0, &objects[0][0]),
            Err(FormatError::IdentityMismatch { index: 0 })
        ));
    }

    // A shard of stripe 1 offered as stripe 0, and index 1 offered as 0.
    let mut swapped = objects.clone();
    swapped[0][2] = objects[1][2].clone();
    assert!(matches!(
        decode_stripe(&keys, &swapped, 0, &[0, 1, 2]),
        Err(FormatError::IdentityMismatch { index: 2 })
    ));
    let mut relabeled = objects.clone();
    relabeled[0][0] = objects[0][1].clone();
    assert!(matches!(
        decode_stripe(&keys, &relabeled, 0, &[0, 3, 4]),
        Err(FormatError::IdentityMismatch { index: 0 })
    ));
    assert!(matches!(
        verify(&keys, 0, 0, &objects[0][1]),
        Err(FormatError::IdentityMismatch { index: 0 })
    ));
}

#[test]
fn a_wrong_data_key_never_yields_plaintext() {
    let len = 2 * F + 3;
    let params = Params::new(len, Profile::ThreeTwo, 4);
    let objects = encode_version(&params.keys(), &data(len, 3));
    let wrong = params.keys_with([0x42; 32]);
    for subset in subsets(5, 3) {
        assert!(matches!(
            decode_stripe(&wrong, &objects, 0, &subset),
            Err(FormatError::FrameAuthentication { frame: 0 })
        ));
    }
    for i in 0..5 {
        assert!(matches!(
            verify(&wrong, 0, i, &objects[0][usize::from(i)]),
            Err(FormatError::ShardIntegrity { .. })
        ));
    }
}

#[test]
fn duplicate_unknown_and_missing_indexes_are_rejected() {
    let params = Params::new(F, Profile::ThreeTwo, 4);
    let keys = params.keys();
    let objects = encode_version(&keys, &data(F, 4));
    let cases: [(&[u8], &str); 5] = [
        (&[0, 0, 1], "duplicate"),
        (&[0, 1, 2, 1], "duplicate among extras"),
        (&[0, 1, 5], "unknown index"),
        (&[3, 4], "two of five"),
        (&[], "none"),
    ];
    for (indexes, why) in cases {
        let err = decode_stripe(&keys, &objects, 0, indexes).unwrap_err();
        let ok = match why {
            "unknown index" => matches!(err, FormatError::NoSuchShardIndex(5)),
            "two of five" => matches!(
                err,
                FormatError::NotEnoughShards {
                    needed: 3,
                    available: 2
                }
            ),
            "none" => matches!(
                err,
                FormatError::NotEnoughShards {
                    needed: 3,
                    available: 0
                }
            ),
            _ => matches!(err, FormatError::DuplicateIndex(_)),
        };
        assert!(ok, "{why}: {err:?}");
    }
    // A duplicated index never counts twice, even when k distinct exist.
    let small = Params::default_for(10);
    let small_keys = small.keys();
    let small_objects = encode_version(&small_keys, &data(10, 4));
    assert!(matches!(
        decode_stripe(&small_keys, &small_objects, 0, &[2, 2]),
        Err(FormatError::DuplicateIndex(2))
    ));
    assert!(matches!(
        verify(&small_keys, 0, 3, &small_objects[0][0]),
        Err(FormatError::NoSuchShardIndex(3))
    ));
}

/// Flips every byte of every object of a small 1+2 version, and samples a
/// padded 3+2 version: decoding through the damaged shard never returns
/// wrong plaintext, and whole-object verification always names the shard.
#[test]
fn any_corrupted_byte_is_rejected_never_returned() {
    let cases = [
        (Params::default_for(200), 1usize),
        (Params::new(F + 1000, Profile::ThreeTwo, 4), 97usize),
    ];
    for (params, step) in cases {
        let keys = params.keys();
        let len = params.len;
        let plain = data(len, 9);
        let objects = encode_version(&keys, &plain);
        let k = params.profile.data_shards();
        let n = params.profile.total_shards();
        for index in 0..n {
            let object = &objects[0][usize::from(index)];
            let mut positions: Vec<usize> = (0..object.len()).step_by(step).collect();
            positions.extend(object.len() - TRAILER_LEN - 2..object.len());
            positions.extend(0..HEADER_LEN);
            for at in positions {
                let mut damaged = objects.clone();
                damaged[0][usize::from(index)][at] ^= 0x01;
                assert!(
                    verify(&keys, 0, index, &damaged[0][usize::from(index)]).is_err(),
                    "verify index {index} byte {at}"
                );
                // A subset that includes the damaged index.
                let mut subset: Vec<u8> = (0..n)
                    .filter(|&i| i != index)
                    .take(usize::from(k) - 1)
                    .collect();
                subset.push(index);
                match decode_stripe(&keys, &damaged, 0, &subset) {
                    Ok(got) => {
                        assert_eq!(got, plain, "index {index} byte {at} returned wrong bytes");
                        assert!(
                            at >= object.len() - TRAILER_LEN,
                            "only trailer damage is invisible to a decode (byte {at})"
                        );
                    }
                    Err(
                        FormatError::FrameAuthentication { .. }
                        | FormatError::NonZeroPadding
                        | FormatError::IdentityMismatch { .. }
                        | FormatError::InvalidHeader(_)
                        | FormatError::UnsupportedFormatVersion(_),
                    ) => {}
                    Err(other) => panic!("index {index} byte {at}: unexpected {other:?}"),
                }
            }
        }
    }
}

#[test]
fn padding_is_checked_even_though_no_frame_covers_it() {
    // 1+2, 100 bytes: 116 ciphertext bytes in a 128-byte cell, so the last
    // 12 payload bytes of the data shard are padding outside every frame.
    let params = Params::default_for(100);
    let keys = params.keys();
    let plain = data(100, 10);
    let objects = encode_version(&keys, &plain);
    let mut damaged = objects.clone();
    let pad_at = HEADER_LEN + 120;
    damaged[0][0][pad_at] = 0xff;
    assert!(matches!(
        decode_stripe(&keys, &damaged, 0, &[0]),
        Err(FormatError::NonZeroPadding)
    ));
    assert!(matches!(
        verify(&keys, 0, 0, &damaged[0][0]),
        Err(FormatError::ShardIntegrity { index: 0 })
    ));
    // The other copies still decode.
    assert_eq!(decode_stripe(&keys, &damaged, 0, &[1]).unwrap(), plain);
}

#[test]
fn a_failed_frame_exposes_only_earlier_verified_frames() {
    let len = 4 * F;
    let params = Params::new(len, Profile::ThreeTwo, 4);
    let keys = params.keys();
    let plain = data(len, 11);
    let mut objects = encode_version(&keys, &plain);
    // Frame 2 starts at ciphertext offset 2 * 65_552 = 131_104, which lies in
    // row 0, data cell 2 (offsets 131_072..196_608): byte 32 of that cell.
    objects[0][2][HEADER_LEN + 40] ^= 0x80;
    let mut sources: Vec<(ShardIndex, Cursor<&[u8]>)> = (0..3)
        .map(|i| {
            (
                ShardIndex::new(i),
                Cursor::new(objects[0][usize::from(i)].as_slice()),
            )
        })
        .collect();
    let mut out = Vec::new();
    let err = decode_stripe_range(&keys, 0, &mut sources, 0..len, &mut out).unwrap_err();
    assert!(
        matches!(err, FormatError::FrameAuthentication { frame: 2 }),
        "{err:?}"
    );
    assert_eq!(out, &plain[..2 * F as usize]);
}

#[test]
fn truncated_and_extended_objects_are_rejected() {
    let len = 2 * F + 50;
    let params = Params::new(len, Profile::ThreeTwo, 4);
    let keys = params.keys();
    let plain = data(len, 12);
    let objects = encode_version(&keys, &plain);
    let full = objects[0][1].len();
    for cut in [
        0,
        10,
        HEADER_LEN,
        HEADER_LEN + 1,
        full / 2,
        full - TRAILER_LEN,
        full - 1,
    ] {
        let mut damaged = objects.clone();
        damaged[0][1].truncate(cut);
        assert!(
            matches!(
                verify(&keys, 0, 1, &damaged[0][1]),
                Err(FormatError::Truncated { index: 1 })
            ),
            "verify cut {cut}"
        );
        let decoded = decode_stripe(&keys, &damaged, 0, &[0, 1, 2]);
        if cut >= full - TRAILER_LEN {
            // The payload is complete; only the trailer is missing.
            assert_eq!(decoded.unwrap(), plain);
        } else {
            assert!(
                matches!(decoded, Err(FormatError::Truncated { index: 1 })),
                "decode cut {cut}: {decoded:?}"
            );
        }
    }
    let mut extended = objects[0][1].clone();
    extended.push(0);
    assert!(matches!(
        verify(&keys, 0, 1, &extended),
        Err(FormatError::TrailingBytes { index: 1 })
    ));
}

#[test]
fn encoder_rejects_short_plaintext_and_wrong_writer_counts() {
    let len = 2 * F + 1;
    let params = Params::new(len, Profile::ThreeTwo, 4);
    let keys = params.keys();
    let plain = data(len - 1, 13);
    let mut shards = vec![Vec::new(); 5];
    let err = encode_stripe(&keys, 0, &mut plain.as_slice(), &mut shards).unwrap_err();
    assert!(
        matches!(err, FormatError::ShortPlaintext { expected, got } if expected == len && got == len - 1),
        "{err:?}"
    );
    let mut four = vec![Vec::<u8>::new(); 4];
    assert!(matches!(
        encode_stripe(&keys, 0, &mut plain.as_slice(), &mut four),
        Err(FormatError::WrongShardCount {
            expected: 5,
            got: 4
        })
    ));
    assert!(matches!(
        encode_stripe(&keys, 1, &mut plain.as_slice(), &mut shards),
        Err(FormatError::NoSuchStripe {
            stripe: 1,
            count: 1
        })
    ));
}

#[test]
fn encoding_is_deterministic_and_unique_per_salt() {
    let len = F + 10;
    let plain = data(len, 14);
    let params = Params::new(len, Profile::ThreeTwo, 4);
    let a = encode_version(&params.keys(), &plain);
    assert_eq!(a, encode_version(&params.keys(), &plain));
    let mut other = params;
    other.salt[0] ^= 1;
    let b = encode_version(&other.keys(), &plain);
    for i in 0..5 {
        let (x, y) = (&a[0][i][HEADER_LEN..], &b[0][i][HEADER_LEN..]);
        let same = x.iter().zip(y).filter(|(p, q)| p == q).count();
        assert!(
            same < x.len() / 64,
            "shard {i}: {same} of {} payload bytes equal",
            x.len()
        );
    }
}

#[test]
fn a_healthy_stripe_is_read_from_data_shards_without_touching_parity() {
    let len = 4 * F + 5;
    let params = Params::new(len, Profile::ThreeTwo, 4);
    let keys = params.keys();
    let plain = data(len, 15);
    let mut objects = encode_version(&keys, &plain);
    // Destroy both parity shards completely; offer them first.
    objects[0][3] = vec![0xee; objects[0][3].len()];
    objects[0][4] = Vec::new();
    assert_eq!(
        decode_stripe(&keys, &objects, 0, &[4, 3, 2, 1, 0]).unwrap(),
        &plain[..4 * F as usize]
    );
}

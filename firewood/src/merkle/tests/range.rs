// Copyright (C) 2025, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "tests may panic on overflow"
)]

use firewood_macros::hash_mode;
use firewood_storage::HashMode;
use firewood_storage::U4;
use test_case::test_case;

use super::verify_range_proof;
use super::*;
use crate::RangeProof;
use crate::api::MAX_KEY_BYTES;

type KeyValuePairs = Vec<(Box<[u8]>, Box<[u8]>)>;

/// Helper to build a `PathBuf` from a slice of nibble values.
fn nibble_path(nibbles: &[u8]) -> PathBuf {
    nibbles
        .iter()
        .map(|&n| PathComponent(U4::new_masked(n)))
        .collect()
}

/// Helper to build a minimal `ProofNode` with the given nibble key.
fn proof_node(nibbles: &[u8]) -> ProofNode {
    ProofNode {
        key: nibble_path(nibbles),
        partial_len: 0,
        value_digest: None,
        child_hashes: DenseChildren::new(),
    }
}

/// Build key-value pairs for range proof verification using the key-value
/// iterator's values rather than the original inserted values. Proof
/// generation may rewrite account storageRoot fields (ethhash), and the
/// iterator applies the same fix, so iterator values match what the proof
/// nodes contain. Panics if a key is not present in the trie — callers are
/// expected to pass keys that were just committed.
fn stored_key_values<H: HashMode, K: AsRef<[u8]>>(
    merkle: &Merkle<NodeStore<Committed, MemStore, H>>,
    keys: impl IntoIterator<Item = K>,
) -> KeyValuePairs {
    keys.into_iter()
        .map(|k| {
            let key = k.as_ref();
            let (found_key, val) = merkle
                .key_value_iter_from_key(key)
                .next()
                .expect("iterator should yield at least one item")
                .expect("iterator should not error");
            assert_eq!(
                found_key.as_ref(),
                key,
                "iterator returned wrong key: wanted {key:?}, got {found_key:?}"
            );
            (key.to_vec().into_boxed_slice(), val)
        })
        .collect()
}

#[test]
fn outside_children_empty_proof() {
    let (result, _) = compute_outside_children(&[], &EdgeBoundary::Left(None)).unwrap();
    assert!(result.is_empty());
}

#[test]
fn outside_children_single_node_no_boundary() {
    let nodes = [proof_node(&[1, 2])];
    let (result, _) = compute_outside_children(&nodes, &EdgeBoundary::Left(None)).unwrap();
    assert!(result.is_empty());
}

#[test]
fn outside_children_single_node_exact_match() {
    // Boundary matches terminal exactly — no children marked.
    let nodes = [proof_node(&[1, 2])];
    // boundary key 0x12 expands to nibbles [1, 2]
    let (result, _) = compute_outside_children(&nodes, &EdgeBoundary::Left(Some(&[0x12]))).unwrap();
    assert!(result.is_empty());
}

#[test]
fn outside_children_single_node_exact_match_right_edge() {
    // Boundary matches terminal exactly on right edge — all children marked outside.
    let nodes = [proof_node(&[1, 2])];
    let (result, _) = compute_outside_children(
        &nodes,
        &EdgeBoundary::Right(RightBoundary::InRange(Some(&[0x12]))),
    )
    .unwrap();
    // Look up the mask for the terminal node at [1, 2].
    let mask = result[&nibble_path(&[1, 2])];
    for i in 0..16u8 {
        assert!(
            mask.is_set(U4::new_masked(i)),
            "child {i} should be outside on right edge exact match"
        );
    }
}

#[test]
fn outside_children_ancestor_left_edge() {
    // Terminal key [1], boundary key 0x15 → nibbles [1, 5].
    // Terminal is ancestor of boundary. On-path nibble = 5.
    // Left edge: children < 5 are outside.
    let nodes = [proof_node(&[1])];
    let (result, _) = compute_outside_children(&nodes, &EdgeBoundary::Left(Some(&[0x15]))).unwrap();
    let mask = result[&nibble_path(&[1])];
    // Children 0..5 should be outside (strictly left of 5)
    for i in 0..16u8 {
        assert_eq!(
            mask.is_set(U4::new_masked(i)),
            i < 5,
            "left edge ancestor: child {i}"
        );
    }
}

#[test]
fn outside_children_ancestor_right_edge() {
    // Terminal key [1], boundary key 0x15 → nibbles [1, 5].
    // Right edge: children > 5 are outside.
    let nodes = [proof_node(&[1])];
    let (result, _) = compute_outside_children(
        &nodes,
        &EdgeBoundary::Right(RightBoundary::InRange(Some(&[0x15]))),
    )
    .unwrap();
    let mask = result[&nibble_path(&[1])];
    for i in 0..16u8 {
        assert_eq!(
            mask.is_set(U4::new_masked(i)),
            i > 5,
            "right edge ancestor: child {i}"
        );
    }
}

#[test]
fn outside_children_diverges_past_terminal_left() {
    // Terminal key [1, 3], boundary nibbles [1, 5] (diverge at pos 1: 5 > 3).
    // Left edge + boundary past terminal → all children outside.
    let nodes = [proof_node(&[1, 3])];
    let (result, _) = compute_outside_children(&nodes, &EdgeBoundary::Left(Some(&[0x15]))).unwrap();
    let mask = result[&nibble_path(&[1, 3])];
    for i in 0..16u8 {
        assert!(
            mask.is_set(U4::new_masked(i)),
            "all outside when boundary past terminal (left): child {i}"
        );
    }
}

#[test]
fn outside_children_diverges_before_terminal_left() {
    // Terminal key [1, 7], boundary nibbles [1, 5] (diverge at pos 1: 5 < 7).
    // Left edge + boundary before terminal → no children outside.
    let nodes = [proof_node(&[1, 7])];
    let (result, _) = compute_outside_children(&nodes, &EdgeBoundary::Left(Some(&[0x15]))).unwrap();
    assert!(
        !result.contains_key(&nibble_path(&[1, 7])),
        "no mask when boundary before terminal"
    );
}

#[test]
fn outside_children_two_nodes_left_edge() {
    // Parent [1], child [1, 5]. On-path nibble = 5.
    // Left edge: children < 5 on parent are outside.
    let nodes = [proof_node(&[1]), proof_node(&[1, 5])];
    let (result, _) = compute_outside_children(&nodes, &EdgeBoundary::Left(None)).unwrap();
    let mask = result[&nibble_path(&[1])];
    for i in 0..16u8 {
        assert_eq!(
            mask.is_set(U4::new_masked(i)),
            i < 5,
            "two nodes left: child {i}"
        );
    }
}

#[test]
fn outside_children_two_nodes_right_edge() {
    // Parent [1], child [1, 5]. On-path nibble = 5.
    // Right edge: children > 5 on parent are outside.
    let nodes = [proof_node(&[1]), proof_node(&[1, 5])];
    let (result, _) =
        compute_outside_children(&nodes, &EdgeBoundary::Right(RightBoundary::InRange(None)))
            .unwrap();
    let mask = result[&nibble_path(&[1])];
    for i in 0..16u8 {
        assert_eq!(
            mask.is_set(U4::new_masked(i)),
            i > 5,
            "two nodes right: child {i}"
        );
    }
}

#[test]
fn outside_children_child_not_prefixed_by_parent() {
    // Child key [2, 5] is not prefixed by parent key [1].
    // child.key.get(parent.key.len()) = [2,5].get(1) = Some(5), so no error;
    // but child key [1] with parent [1, 2] means child.key.get(2) = None → error.
    let nodes = [proof_node(&[1, 2]), proof_node(&[1])];
    let result = compute_outside_children(&nodes, &EdgeBoundary::Left(None));
    assert!(
        matches!(result, Err(ProofError::ShouldBePrefixOfNextKey)),
        "expected ShouldBePrefixOfNextKey, got {result:?}"
    );
}

#[hash_mode]
#[test]
// Tests that missing keys can also be proven. The test explicitly uses a single
// entry trie and checks for missing keys both before and after the single entry.
fn test_missing_key_proof<H: HashMode>() {
    let items = [("k", "v")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    for key in ["a", "j", "l", "z"] {
        let proof = merkle.prove(key.as_ref()).unwrap();
        assert!(!proof.is_empty());
        assert_eq!(proof.len(), 1);

        proof
            .verify(key, None::<&[u8]>, &root_hash, H::ALGORITHM)
            .unwrap();
    }
}

#[hash_mode]
#[test]
// A truncated bounded range proof: caller asks for [start, end] with a limit
// that is hit, so the generator anchors `end_proof` at the last returned key
// rather than at `end`. The verifier must accept the proof when called with
// the originally requested `(start, end)` — those are the only bounds the
// caller has; it cannot predict the post-truncation anchor.
fn test_truncated_bounded_range_proof_round_trip<H: HashMode>() {
    let items: Vec<([u8; 4], [u8; 4])> = (0u32..1000)
        .map(|i| (i.to_be_bytes(), i.to_be_bytes()))
        .collect();
    let merkle = init_merkle::<H, _, _, _>(items.iter().map(|(k, v)| (k.as_slice(), v.as_slice())));
    let root_hash = merkle.nodestore().root_hash().unwrap();

    // Bound covers many keys; limit forces truncation.
    let start = items[10].0;
    let end = items[900].0;
    let limit = NonZeroUsize::new(8).unwrap();

    let range_proof = merkle
        .range_proof(Some(&start), Some(&end), Some(limit))
        .unwrap();

    assert_eq!(range_proof.key_values().len(), limit.get());

    // Verify with the *original* requested bounds — the only ones the caller
    // can provide. End_proof anchors at the last returned key, not `end`.
    verify_range_proof(
        Some(&start),
        Some(&end),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap();
}

#[hash_mode]
#[test]
// Unbounded full-range proof: start_key = end_key = None. `Merkle::range_proof`
// produces a proof with empty start_proof, empty end_proof, and every key in
// the trie. The verifier must accept this shape — the root-hash reconstruction
// is the safety net. Regression for the FFI path (TestRoundTripSerialization
// et al.) where the prior check rejected empty end_proof whenever key_values
// was non-empty.
fn test_full_range_proof_verifies_unbounded<H: HashMode>() {
    let merkle = init_merkle::<H, _, _, _>((u8::MIN..=u8::MAX).map(|k| ([k], [k])));
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let range_proof = merkle.range_proof(None, None, None).unwrap();
    assert_eq!(range_proof.key_values().len(), u8::MAX as usize + 1);
    assert!(range_proof.start_proof().is_empty());
    assert!(range_proof.end_proof().is_empty());

    verify_range_proof(
        Option::<&[u8]>::None,
        Option::<&[u8]>::None,
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap();
}

#[hash_mode]
#[test]
// End-proof terminal is a value-node strict prefix of last_kv: trie
// {0x05, 0x10, 0x10\x10, 0x10\x50}, range [0x05, 0x10\x30]. The end_proof
// terminates at the branch node `0x10` (which has value "parent" and
// children at nibbles 1 and 5). The terminal's full key 0x10 is *less
// than* last_kv 0x10\x10, so the right-edge anchor is the caller's
// requested bound `0x10\x30` (inclusive); verify_edge then anchors the
// proof against `0x10\x30` and the hash check correctly catches any
// tampering of `0x10\x10`'s value.
fn test_terminal_strict_prefix_of_last_kv_verifies<H: HashMode>() {
    let items: &[(&[u8], &[u8])] = &[
        (b"\x05", b"before"),
        (b"\x10", b"parent"),
        (b"\x10\x10", b"in_range"),
        (b"\x10\x50", b"after"),
    ];
    let merkle = init_merkle::<H, _, _, _>(items.iter().copied());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let range_proof = merkle
        .range_proof(Some(b"\x05".as_slice()), Some(b"\x10\x30".as_slice()), None)
        .unwrap();

    // Honest proof contains the three in-range keys.
    assert_eq!(range_proof.key_values().len(), 3);

    verify_range_proof(
        Some(b"\x05".as_slice()),
        Some(b"\x10\x30".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap();
}

#[hash_mode]
#[test]
// Dropped trailing key collapses to a smaller proven range: same trie as
// `test_terminal_strict_prefix_of_last_kv_verifies`, but an attacker
// omits `0x10\x10` from key_values. The end_proof's terminal is the
// branch `0x10` — terminal_full_key now equals the (tampered) last_kv
// 0x10, so the right-edge anchor is **inclusive at last_kv = 0x10**.
// Under that anchor the proof verifies (it is structurally a valid proof
// of [0x05, 0x10]). The verifier reports success; the *caller* observes
// that `last_kv < the requested bound` and re-requests `(0x10, 0x10\x30]`
// — that follow-up query is what surfaces the omitted `0x10\x10`. No
// information is hidden.
fn test_dropped_trailing_key_accepted_as_partial_coverage<H: HashMode>() {
    let items: &[(&[u8], &[u8])] = &[
        (b"\x05", b"before"),
        (b"\x10", b"parent"),
        (b"\x10\x10", b"in_range"),
        (b"\x10\x50", b"after"),
    ];
    let merkle = init_merkle::<H, _, _, _>(items.iter().copied());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let honest = merkle
        .range_proof(Some(b"\x05".as_slice()), Some(b"\x10\x30".as_slice()), None)
        .unwrap();

    // Drop `0x10\x10` from key_values, keeping the original end_proof.
    let tampered_kvs: KeyValuePairs = honest
        .key_values()
        .iter()
        .filter(|(k, _)| k.as_ref() != b"\x10\x10")
        .map(|(k, v)| (k.as_ref().into(), v.as_ref().into()))
        .collect();
    assert_eq!(tampered_kvs.len(), 2);
    assert_eq!(tampered_kvs.last().unwrap().0.as_ref(), b"\x10");

    let tampered = RangeProof::new(
        crate::Proof::<Box<[ProofNode]>>::new(honest.start_proof().as_ref().into()),
        crate::Proof::<Box<[ProofNode]>>::new(honest.end_proof().as_ref().into()),
        tampered_kvs.into_boxed_slice(),
        H::ALGORITHM,
    );

    // The verifier accepts: the proof is internally consistent and proves
    // `[0x05, 0x10]`. It is *not* the verifier's job to enforce that the
    // proven range matches the requested range — partial coverage is a
    // valid outcome the caller is responsible for handling.
    let proven = crate::merkle::verify_range_proof(
        Some(b"\x05".as_slice()),
        Some(b"\x10\x30".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &tampered,
    )
    .unwrap();

    // The verifier now *reports* the partial coverage rather than leaving
    // the caller to re-derive it: the proven upper bound is `0x10`, not the
    // requested `0x10\x30`. A caller that replaces state over the requested
    // bound would delete `0x10\x10` on the strength of a proof that stops
    // at `0x10`.
    assert_eq!(proven.start.as_deref(), Some(b"\x05".as_slice()));
    assert_eq!(proven.end.as_deref(), Some(b"\x10".as_slice()));
    assert!(proven.end.as_deref().unwrap() < b"\x10\x30".as_slice());
}

#[hash_mode]
#[test]
// Tampering the *value* of an in-range key must be rejected. Same trie
// and request as `test_terminal_strict_prefix_of_last_kv_verifies`, but
// the value of `0x10\x10` is altered in key_values. With anchor =
// requested bound `0x10\x30` (inclusive, fallback path),
// `compute_outside_children` keeps `0x10`'s child 1 in-range, so the
// hash check recurses into the proving trie's tampered `0x10\x10` leaf
// and the root hash mismatches.
fn test_tampered_in_range_value_rejected<H: HashMode>() {
    let items: &[(&[u8], &[u8])] = &[
        (b"\x05", b"before"),
        (b"\x10", b"parent"),
        (b"\x10\x10", b"in_range"),
        (b"\x10\x50", b"after"),
    ];
    let merkle = init_merkle::<H, _, _, _>(items.iter().copied());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let honest = merkle
        .range_proof(Some(b"\x05".as_slice()), Some(b"\x10\x30".as_slice()), None)
        .unwrap();

    let mut tampered_kvs: KeyValuePairs = honest
        .key_values()
        .iter()
        .map(|(k, v)| (k.as_ref().into(), v.as_ref().into()))
        .collect();
    // Tamper the value of `0x10\x10`.
    for (k, v) in &mut tampered_kvs {
        if k.as_ref() == b"\x10\x10" {
            *v = b"WRONG".to_vec().into_boxed_slice();
        }
    }

    let tampered = RangeProof::new(
        crate::Proof::<Box<[ProofNode]>>::new(honest.start_proof().as_ref().into()),
        crate::Proof::<Box<[ProofNode]>>::new(honest.end_proof().as_ref().into()),
        tampered_kvs.into_boxed_slice(),
        H::ALGORITHM,
    );

    let result = crate::merkle::verify_range_proof(
        Some(b"\x05".as_slice()),
        Some(b"\x10\x30".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &tampered,
    );
    assert!(
        result.is_err(),
        "tampered \\x10\\x10 value should be rejected, got: {result:?}"
    );
}

#[hash_mode]
#[test]
// Divergent terminal past last_kv: trie {0x05, 0x10\x50}, range
// [0x05, 0x10\x30]. The end_proof of `0x10\x30` walks root → leaf
// `0x10\x50` (the leaf's path diverges from `0x10\x30` at the `5` vs `3`
// nibble). terminal.value_digest is set, terminal_full_key = 0x10\x50 >
// last_kv 0x05 → right-edge anchor is **exclusive at 0x10\x50**. The
// proof structurally proves `[0x05, 0x10\x50)`, which covers the
// requested `[0x05, 0x10\x30]`.
fn test_divergent_terminal_past_last_kv<H: HashMode>() {
    let items: &[(&[u8], &[u8])] = &[(b"\x05", b"a"), (b"\x10\x50", b"z")];
    let merkle = init_merkle::<H, _, _, _>(items.iter().copied());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let range_proof = merkle
        .range_proof(Some(b"\x05".as_slice()), Some(b"\x10\x30".as_slice()), None)
        .unwrap();

    // Only `0x05` is in [0x05, 0x10\x30]; `0x10\x50` is past the bound.
    assert_eq!(range_proof.key_values().len(), 1);
    assert_eq!(range_proof.key_values()[0].0.as_ref(), b"\x05");

    verify_range_proof(
        Some(b"\x05".as_slice()),
        Some(b"\x10\x30".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap();
}

#[hash_mode]
#[test]
// Symmetric mirror of `test_divergent_terminal_past_last_kv` on the left
// edge: trie {0x05, 0x10}, range [0x07, 0x10]. `start_key = 0x07` doesn't
// exist; `prove(0x07)` walks root → leaf 0x05 (divergent), so the
// start_proof's terminal is a value-node at full key 0x05, which is
// *less than* `first_kv = 0x10`. This is the structural mirror of the
// right-edge "exclusive at terminal" case — the terminal's full key is
// outside the proven range, on the wrong side of the left boundary.
//
// The current code uses `EdgeBoundary::Left(start_key)` (always inclusive
// on the left edge); if the existing logic implicitly handles this case
// correctly, this test passes. If it doesn't, we'd need a `LeftOutOfRange`
// variant for symmetry.
fn test_divergent_terminal_before_first_kv<H: HashMode>() {
    let items: &[(&[u8], &[u8])] = &[(b"\x05", b"a"), (b"\x10", b"b")];
    let merkle = init_merkle::<H, _, _, _>(items.iter().copied());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let range_proof = merkle
        .range_proof(Some(b"\x07".as_slice()), Some(b"\x10".as_slice()), None)
        .unwrap();

    assert_eq!(range_proof.key_values().len(), 1);
    assert_eq!(range_proof.key_values()[0].0.as_ref(), b"\x10");

    verify_range_proof(
        Some(b"\x07".as_slice()),
        Some(b"\x10".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap();
}

/// The trie of `OUT_OF_RANGE_ITEMS` proved over
/// `[OUT_OF_RANGE_START, OUT_OF_RANGE_END]` has an end proof that runs from
/// the root through the branch at nibble `2`, which the start proof does not
/// share, to the leaf `0x2580`, past the proven range.
const OUT_OF_RANGE_ITEMS: &[(&[u8], &[u8])] =
    &[(b"\x10", b"a"), (b"\x20\x00", b"b"), (b"\x25\x80", b"c")];
const OUT_OF_RANGE_START: &[u8] = b"\x00";
const OUT_OF_RANGE_END: &[u8] = b"\x25";

/// Verifies the `OUT_OF_RANGE_ITEMS` range proof after `tamper` edits its end
/// proof and key-values.
fn verify_tampered_out_of_range<H: HashMode>(
    tamper: impl FnOnce(&mut Vec<ProofNode>, &mut KeyValuePairs),
) -> Result<ProvenRange, api::Error> {
    let merkle = init_merkle::<H, _, _, _>(OUT_OF_RANGE_ITEMS.iter().copied());
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let honest = merkle
        .range_proof(Some(OUT_OF_RANGE_START), Some(OUT_OF_RANGE_END), None)
        .unwrap();
    let mut end_nodes = honest.end_proof().as_ref().to_vec();
    let mut key_values: KeyValuePairs = honest
        .key_values()
        .iter()
        .map(|(k, v)| (k.as_ref().into(), v.as_ref().into()))
        .collect();
    tamper(&mut end_nodes, &mut key_values);
    let proof = RangeProof::new(
        crate::Proof::<Box<[ProofNode]>>::new(honest.start_proof().as_ref().into()),
        crate::Proof::<Box<[ProofNode]>>::new(end_nodes.into_boxed_slice()),
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );
    crate::merkle::verify_range_proof(
        Some(OUT_OF_RANGE_START),
        Some(OUT_OF_RANGE_END),
        &root_hash,
        H::ALGORITHM,
        &proof,
    )
}

#[hash_mode]
#[test]
fn test_out_of_range_terminal_honest_proof_verifies<H: HashMode>() {
    let proven = verify_tampered_out_of_range::<H>(|end_nodes, _| {
        assert_eq!(
            end_nodes.last().map(|node| node.key.clone()),
            Some(nibble_path(&[2, 5, 8, 0])),
            "the end proof ends at the leaf past the proven range",
        );
    })
    .unwrap();
    assert_eq!(proven.end.as_deref(), Some(OUT_OF_RANGE_END));
}

#[hash_mode]
#[test]
fn test_tampered_out_of_range_terminal_rejected<H: HashMode>() {
    // `verify_edge` never runs on an out-of-range end proof, so the walk to
    // its terminal is what authenticates these fields. The root-hash
    // reconstruction recomputes the parent's on-path slot rather than reading
    // it, so only the walk catches the "parent's on-path child" edit.
    type Tamper = fn(&mut [ProofNode]);
    let tampers: [(&str, Tamper); 4] = [
        ("parent's on-path child", |nodes| {
            let [.., parent, _] = nodes else {
                panic!("the end proof descends below the root");
            };
            parent
                .child_hashes
                .insert(U4::new_masked(5), TrieHash::from([0xab; 32]).into());
        }),
        ("terminal key", |nodes| {
            let terminal = nodes.last_mut().unwrap();
            *terminal.key.last_mut().unwrap() = PathComponent(U4::new_masked(9));
        }),
        ("terminal value", |nodes| {
            nodes.last_mut().unwrap().value_digest =
                Some(ValueDigest::Value(b"forged".to_vec().into_boxed_slice()));
        }),
        ("terminal child", |nodes| {
            nodes
                .last_mut()
                .unwrap()
                .child_hashes
                .insert(U4::new_masked(3), TrieHash::from([0xab; 32]).into());
        }),
    ];
    for (field, tamper) in tampers {
        let result = verify_tampered_out_of_range::<H>(|end_nodes, _| tamper(end_nodes));
        assert!(
            matches!(
                result,
                Err(api::Error::ProofError(ProofError::EdgeProofHashMismatch {
                    edge: ProofEdge::Right,
                    ..
                }))
            ),
            "tampered {field}: {result:?}",
        );
    }
}

#[hash_mode]
#[test]
fn test_key_value_under_out_of_range_terminal_rejected<H: HashMode>() {
    // `0x25` sorts below the terminal `0x2580` but shares its slot under the
    // branch at nibble `2`, so the reconstruction must hash it alongside the
    // terminal.
    let result = verify_tampered_out_of_range::<H>(|_, key_values| {
        key_values.push((b"\x25".as_slice().into(), b"forged".as_slice().into()));
    });
    assert!(
        matches!(
            result,
            Err(api::Error::ProofError(ProofError::UnexpectedHash { .. }))
        ),
        "forged key-value accepted: {result:?}",
    );
}

#[hash_mode]
#[test]
fn test_key_value_beside_out_of_range_root_terminal_rejected<H: HashMode>() {
    // A one-key trie's end proof is the root leaf `0x28` alone, with no
    // parent. The forged `0x20` falls in the proven range, and the
    // reconstruction hashes it together with that leaf, so the root hash
    // rejects it.
    let merkle = init_merkle::<H, _, _, _>([(b"\x28", b"b")]);
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let honest = merkle
        .range_proof(Some(OUT_OF_RANGE_START), Some(OUT_OF_RANGE_END), None)
        .unwrap();
    assert_eq!(honest.end_proof().as_ref().len(), 1);
    let forged: KeyValuePairs = vec![(b"\x20".as_slice().into(), b"forged".as_slice().into())];
    let proof = RangeProof::new(
        crate::Proof::<Box<[ProofNode]>>::new(honest.start_proof().as_ref().into()),
        crate::Proof::<Box<[ProofNode]>>::new(honest.end_proof().as_ref().into()),
        forged.into_boxed_slice(),
        H::ALGORITHM,
    );
    let result = verify_range_proof(
        Some(OUT_OF_RANGE_START),
        Some(OUT_OF_RANGE_END),
        &root_hash,
        H::ALGORITHM,
        &proof,
    );
    assert!(
        matches!(
            result,
            Err(api::Error::ProofError(ProofError::UnexpectedHash { .. }))
        ),
        "forged key-value accepted: {result:?}",
    );
}

#[hash_mode]
#[test]
fn test_key_value_under_divergent_start_terminal_rejected<H: HashMode>() {
    // Mirrors `test_key_value_under_out_of_range_terminal_rejected` on the
    // left edge: the start proof for `0x07` ends at the leaf `0x05` in slot
    // `0`, and a forged `0x08` shares that slot. The reconstruction hashes it
    // alongside the leaf, so the root hash rejects it.
    let merkle = init_merkle::<H, _, _, _>([(b"\x05", b"a"), (b"\x10", b"b")]);
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let (start, end): (&[u8], &[u8]) = (b"\x07", b"\x10");
    let honest = merkle.range_proof(Some(start), Some(end), None).unwrap();
    let mut key_values: KeyValuePairs = honest
        .key_values()
        .iter()
        .map(|(k, v)| (k.as_ref().into(), v.as_ref().into()))
        .collect();
    key_values.insert(
        0,
        (
            b"\x08".as_slice().into(),
            b"forged".to_vec().into_boxed_slice(),
        ),
    );
    let proof = RangeProof::new(
        crate::Proof::<Box<[ProofNode]>>::new(honest.start_proof().as_ref().into()),
        crate::Proof::<Box<[ProofNode]>>::new(honest.end_proof().as_ref().into()),
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );
    let result = verify_range_proof(Some(start), Some(end), &root_hash, H::ALGORITHM, &proof);
    assert!(
        matches!(
            result,
            Err(api::Error::ProofError(ProofError::UnexpectedHash { .. }))
        ),
        "forged key-value accepted: {result:?}",
    );
}

#[hash_mode]
#[test]
// Tests normal range proof with both edge proofs as the existent proof.
// The test cases are generated randomly.
#[expect(clippy::arithmetic_side_effects)]
fn test_range_proof<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 4096);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());

    for _ in 0..10 {
        let start = rng.random_range(0..items.len() - 1);
        let end = rng.random_range(start + 1..items.len());

        let start_proof = merkle.prove(items[start].0).unwrap();
        let end_proof = merkle.prove(items[end - 1].0).unwrap();

        let key_values = stored_key_values(&merkle, items[start..end].iter().map(|(k, _)| *k));

        let range_proof = RangeProof::new(
            start_proof,
            end_proof,
            key_values.into_boxed_slice(),
            H::ALGORITHM,
        );

        let root_hash = merkle.nodestore().root_hash().unwrap();

        verify_range_proof(
            Some(items[start].0),
            Some(items[end - 1].0),
            &root_hash,
            H::ALGORITHM,
            &range_proof,
        )
        .unwrap();
    }
}

#[hash_mode]
#[test]
// Tests that out-of-order key-value pairs in a range proof are rejected.
#[expect(clippy::arithmetic_side_effects)]
fn test_bad_range_proof_out_of_order<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 4096);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());

    for _ in 0..10 {
        let start = rng.random_range(0..items.len() - 2);
        let end = rng.random_range(start + 2..items.len());

        let mut keys: Vec<[u8; 32]> = Vec::new();
        let mut vals: Vec<[u8; 20]> = Vec::new();
        for item in &items[start..end] {
            keys.push(*item.0);
            vals.push(*item.1);
        }

        let index_1 = rng.random_range(0..end - start);
        let index_2 = rng.random_range(0..end - start);
        if index_1 == index_2 {
            continue;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "index_1 and index_2 are in 0..end-start, which is the vec length"
        )]
        keys.swap(index_1, index_2);
        #[expect(
            clippy::disallowed_methods,
            reason = "index_1 and index_2 are in 0..end-start, which is the vec length"
        )]
        vals.swap(index_1, index_2);

        let key_values: KeyValuePairs = keys
            .iter()
            .zip(vals.iter())
            .map(|(k, v)| (k.to_vec().into_boxed_slice(), v.to_vec().into_boxed_slice()))
            .collect();

        let start_proof = merkle.prove(items[start].0).unwrap();
        let end_proof = merkle.prove(items[end - 1].0).unwrap();

        let range_proof = RangeProof::new(
            start_proof,
            end_proof,
            key_values.into_boxed_slice(),
            H::ALGORITHM,
        );

        let root_hash = merkle.nodestore().root_hash().unwrap();

        assert!(
            verify_range_proof(
                Some(items[start].0),
                Some(items[end - 1].0),
                &root_hash,
                H::ALGORITHM,
                &range_proof
            )
            .is_err()
        );
    }
}

#[hash_mode]
#[test]
// Detects a modified key via trie reconstruction and root hash mismatch.
fn test_bad_range_proof_modified_key<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 4096);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let start = 100;
    let end = 200;

    let start_proof = merkle.prove(items[start].0).unwrap();
    let end_proof = merkle.prove(items[end - 1].0).unwrap();

    let mut kvs: KeyValuePairs = items[start..end]
        .iter()
        .map(|(k, v)| (k.to_vec().into_boxed_slice(), v.to_vec().into_boxed_slice()))
        .collect();

    let mid = kvs.len() / 2;
    let mut key = kvs[mid].0.to_vec();
    key[0] ^= 0x01;
    kvs[mid].0 = key.into_boxed_slice();
    kvs.sort_by(|(a, _), (b, _)| a.cmp(b));

    let range_proof = RangeProof::new(start_proof, end_proof, kvs.into_boxed_slice(), H::ALGORITHM);
    assert!(
        verify_range_proof(
            Some(items[start].0),
            Some(items[end - 1].0),
            &root_hash,
            H::ALGORITHM,
            &range_proof
        )
        .is_err(),
        "modified key should be detected"
    );
}

// Detects a modified value via trie reconstruction and root hash mismatch.
// In ethhash mode, account values at depth 32 have their storageRoot field
// replaced with a computed hash during hashing. A blind XOR on the raw value
// may only affect the storageRoot (or the RLP header that wraps it), making
// the modification invisible to the hash. This test is not meaningful under
// ethhash because the hashing intentionally ignores part of the value, so it
// is pinned to `MerkleDbHash` rather than dualized.
#[test]
fn test_bad_range_proof_modified_value_merkledb() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 4096);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<MerkleDbHash, _, _, _>(items.clone());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let start = 100;
    let end = 200;

    let start_proof = merkle.prove(items[start].0).unwrap();
    let end_proof = merkle.prove(items[end - 1].0).unwrap();

    let mut kvs: KeyValuePairs = items[start..end]
        .iter()
        .map(|(k, v)| (k.to_vec().into_boxed_slice(), v.to_vec().into_boxed_slice()))
        .collect();

    let mid = kvs.len() / 2;
    let mut val = kvs[mid].1.to_vec();
    val[0] ^= 0x01;
    kvs[mid].1 = val.into_boxed_slice();

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        kvs.into_boxed_slice(),
        MerkleDbHash::ALGORITHM,
    );
    assert!(
        verify_range_proof(
            Some(items[start].0),
            Some(items[end - 1].0),
            &root_hash,
            MerkleDbHash::ALGORITHM,
            &range_proof
        )
        .is_err(),
        "modified value should be detected"
    );
}

#[hash_mode]
#[test]
// Detects gapped entries (missing middle element) via trie reconstruction
// and root hash mismatch.
fn test_bad_range_proof_gapped_entries<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 4096);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let start = 100;
    let end = 200;

    let start_proof = merkle.prove(items[start].0).unwrap();
    let end_proof = merkle.prove(items[end - 1].0).unwrap();

    let mut kvs: KeyValuePairs = items[start..end]
        .iter()
        .map(|(k, v)| (k.to_vec().into_boxed_slice(), v.to_vec().into_boxed_slice()))
        .collect();

    let mid = kvs.len() / 2;
    kvs.remove(mid);

    let range_proof = RangeProof::new(start_proof, end_proof, kvs.into_boxed_slice(), H::ALGORITHM);
    assert!(
        verify_range_proof(
            Some(items[start].0),
            Some(items[end - 1].0),
            &root_hash,
            H::ALGORITHM,
            &range_proof
        )
        .is_err(),
        "gapped entries should be detected"
    );
}

#[hash_mode]
#[test]
// Tests normal range proof with two non-existent proofs.
// The test cases are generated randomly.
#[expect(clippy::arithmetic_side_effects)]
fn test_range_proof_with_non_existent_proof<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 4096);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());

    for _ in 0..10 {
        let start = rng.random_range(1..items.len() - 2);
        let end = rng.random_range(start + 1..items.len());

        // Short circuit if the decreased key is same with the previous key
        let first = decrease_key(items[start].0);
        if start != 0 && first.as_ref() == items[start - 1].0.as_ref() {
            continue;
        }
        // Short circuit if the decreased key is underflow
        if &first > items[start].0 {
            continue;
        }
        // Short circuit if the increased key is same with the next key
        let last = increase_key(items[end - 1].0);
        if end != items.len() && last.as_ref() == items[end].0.as_ref() {
            continue;
        }
        // Short circuit if the increased key is overflow
        if &last < items[end - 1].0 {
            continue;
        }

        let start_proof = merkle.prove(&first).unwrap();
        let end_proof = merkle.prove(&last).unwrap();

        let key_values = stored_key_values(&merkle, items[start..end].iter().map(|(k, _)| *k));

        let range_proof = RangeProof::new(
            start_proof,
            end_proof,
            key_values.into_boxed_slice(),
            H::ALGORITHM,
        );

        let root_hash = merkle.nodestore().root_hash().unwrap();

        verify_range_proof(
            Some(&first),
            Some(&last),
            &root_hash,
            H::ALGORITHM,
            &range_proof,
        )
        .unwrap();
    }

    // Special case, two edge proofs for two edge key.
    let first = &[0; 32];
    let last = &[255; 32];

    let start_proof = merkle.prove(first).unwrap();
    let end_proof = merkle.prove(last).unwrap();

    let key_values = stored_key_values(&merkle, items.iter().map(|(k, _)| *k));

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let root_hash = merkle.nodestore().root_hash().unwrap();

    verify_range_proof(
        Some(first),
        Some(last),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap();
}

#[hash_mode]
#[test]
// Tests such scenarios:
// - There exists a gap between the first element and the left edge proof
// - There exists a gap between the last element and the right edge proof
// Detecting gaps requires full trie reconstruction, not yet implemented.
#[expect(clippy::arithmetic_side_effects)]
fn test_range_proof_with_invalid_non_existent_proof<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 4096);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());

    // Case 1
    let mut start = 100;
    let mut end = 200;
    let first = decrease_key(items[start].0);

    let start_proof = merkle.prove(&first).unwrap();
    let end_proof = merkle.prove(items[end - 1].0).unwrap();

    start = 105; // Gap created
    let key_values: KeyValuePairs = items[start..end]
        .iter()
        .map(|(k, v)| (k.to_vec().into_boxed_slice(), v.to_vec().into_boxed_slice()))
        .collect();

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let root_hash = merkle.nodestore().root_hash().unwrap();

    assert!(
        verify_range_proof(
            Some(&first),
            Some(items[end - 1].0),
            &root_hash,
            H::ALGORITHM,
            &range_proof
        )
        .is_err()
    );

    // Case 2
    start = 100;
    end = 200;
    let last = increase_key(items[end - 1].0);

    let start_proof_2 = merkle.prove(items[start].0).unwrap();
    let end_proof_2 = merkle.prove(&last).unwrap();

    end = 195; // Capped slice
    let key_values_2: KeyValuePairs = items[start..end]
        .iter()
        .map(|(k, v)| (k.to_vec().into_boxed_slice(), v.to_vec().into_boxed_slice()))
        .collect();

    let range_proof_2 = RangeProof::new(
        start_proof_2,
        end_proof_2,
        key_values_2.into_boxed_slice(),
        H::ALGORITHM,
    );

    let root_hash_2 = merkle.nodestore().root_hash().unwrap();

    assert!(
        verify_range_proof(
            Some(items[start].0),
            Some(&last),
            &root_hash_2,
            H::ALGORITHM,
            &range_proof_2
        )
        .is_err()
    );
}

#[hash_mode]
#[test]
// Tests the proof with only one element. The first edge proof can be existent one or
// non-existent one.
fn test_one_element_range_proof<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 4096);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());

    // One element with existent edge proof, both edge proofs
    // point to the SAME key.
    let start = 1000;
    let proof = merkle.prove(items[start].0).unwrap();
    assert!(!proof.is_empty());

    let key_values = stored_key_values(&merkle, std::iter::once(*items[start].0));

    let range_proof = RangeProof::new(
        proof.clone(), // Same proof for start and end
        proof,
        key_values.into(),
        H::ALGORITHM,
    );

    let root_hash = merkle.nodestore().root_hash().unwrap();

    verify_range_proof(
        Some(items[start].0),
        Some(items[start].0),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap();

    // One element with left non-existent edge proof
    let first = decrease_key(items[start].0);
    let start_proof_2 = merkle.prove(&first).unwrap();
    let end_proof_2 = merkle.prove(items[start].0).unwrap();

    let key_values_2 = stored_key_values(&merkle, std::iter::once(*items[start].0));

    let range_proof_2 = RangeProof::new(
        start_proof_2,
        end_proof_2,
        key_values_2.into(),
        H::ALGORITHM,
    );

    verify_range_proof(
        Some(&first),
        Some(items[start].0),
        &root_hash,
        H::ALGORITHM,
        &range_proof_2,
    )
    .unwrap();

    // One element with right non-existent edge proof
    let last = increase_key(items[start].0);
    let start_proof_3 = merkle.prove(items[start].0).unwrap();
    let end_proof_3 = merkle.prove(&last).unwrap();

    let key_values_3 = stored_key_values(&merkle, std::iter::once(*items[start].0));

    let range_proof_3 = RangeProof::new(
        start_proof_3,
        end_proof_3,
        key_values_3.into(),
        H::ALGORITHM,
    );

    verify_range_proof(
        Some(items[start].0),
        Some(&last),
        &root_hash,
        H::ALGORITHM,
        &range_proof_3,
    )
    .unwrap();

    // One element with two non-existent edge proofs
    let start_proof_4 = merkle.prove(&first).unwrap();
    let end_proof_4 = merkle.prove(&last).unwrap();

    let key_values_4 = stored_key_values(&merkle, std::iter::once(*items[start].0));

    let range_proof_4 = RangeProof::new(
        start_proof_4,
        end_proof_4,
        key_values_4.into(),
        H::ALGORITHM,
    );

    verify_range_proof(
        Some(&first),
        Some(&last),
        &root_hash,
        H::ALGORITHM,
        &range_proof_4,
    )
    .unwrap();

    // Test the mini trie with only a single element.
    let key = rng.random::<[u8; 32]>();
    let val = rng.random::<[u8; 20]>();
    let merkle_mini = init_merkle::<H, _, _, _>(vec![(key, val)]);

    let first = &[0; 32];
    let start_proof_5 = merkle_mini.prove(first).unwrap();
    let end_proof_5 = merkle_mini.prove(&key).unwrap();

    let key_values_5 = stored_key_values(&merkle_mini, std::iter::once(key));

    let range_proof_5 = RangeProof::new(
        start_proof_5,
        end_proof_5,
        key_values_5.into(),
        H::ALGORITHM,
    );

    let root_hash_mini = merkle_mini.nodestore().root_hash().unwrap();

    verify_range_proof(
        Some(first),
        Some(&key),
        &root_hash_mini,
        H::ALGORITHM,
        &range_proof_5,
    )
    .unwrap();
}

#[hash_mode]
#[test]
// Tests the range proof with all elements.
// The edge proofs can be nil.
#[expect(clippy::arithmetic_side_effects)]
fn test_all_elements_proof<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 4096);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());

    let root_hash = merkle.nodestore().root_hash().unwrap();

    // With edge proofs, all elements proof should work.
    let start = 0;
    let end = &items.len() - 1;
    let start_proof_2 = merkle.prove(items[start].0).unwrap();
    let end_proof_2 = merkle.prove(items[end].0).unwrap();

    let key_values_2 = stored_key_values(&merkle, items.iter().map(|(k, _)| *k));

    let range_proof_2 = RangeProof::new(
        start_proof_2,
        end_proof_2,
        key_values_2.into_boxed_slice(),
        H::ALGORITHM,
    );

    verify_range_proof(
        Some(items[start].0),
        Some(items[end].0),
        &root_hash,
        H::ALGORITHM,
        &range_proof_2,
    )
    .unwrap();

    // Even with non-existent edge proofs, it should still work.
    let first = &[0; 32];
    let last = &[255; 32];
    let start_proof_3 = merkle.prove(first).unwrap();
    let end_proof_3 = merkle.prove(last).unwrap();

    let key_values_3 = stored_key_values(&merkle, items.iter().map(|(k, _)| *k));

    let range_proof_3 = RangeProof::new(
        start_proof_3,
        end_proof_3,
        key_values_3.into_boxed_slice(),
        H::ALGORITHM,
    );

    verify_range_proof(
        Some(first),
        Some(last),
        &root_hash,
        H::ALGORITHM,
        &range_proof_3,
    )
    .unwrap();
}

#[hash_mode]
#[test]
// Empty key_values with a non-existent boundary key past the last entry.
#[expect(clippy::arithmetic_side_effects)]
fn test_empty_range_proof<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 4096);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let first = increase_key(items[items.len() - 1].0);
    let proof = merkle.prove(&first).unwrap();
    assert!(!proof.is_empty());

    let key_values: KeyValuePairs = Vec::new();
    let range_proof = RangeProof::new(
        proof.clone(),
        proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    verify_range_proof(
        Some(&first),
        Some(&first),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap();
}

#[hash_mode]
#[test]
// Focuses on the small trie with embedded nodes. If the gapped
// node is embedded in the trie, it should be detected too.
#[expect(clippy::arithmetic_side_effects)]
fn test_gapped_range_proof<H: HashMode>() {
    let mut items = Vec::new();
    // Sorted entries
    for i in 0..10_u32 {
        let mut key = [0; 32];
        for (index, d) in i.to_be_bytes().iter().enumerate() {
            key[index] = *d;
        }
        items.push((key, i.to_be_bytes()));
    }
    let merkle = init_merkle::<H, _, _, _>(items.clone());

    let first = 2;
    let last = 8;
    let start_proof = merkle.prove(&items[first].0).unwrap();
    let end_proof = merkle.prove(&items[last - 1].0).unwrap();

    let middle = usize::midpoint(first, last) - first;
    let key_values: KeyValuePairs = items[first..last]
        .iter()
        .enumerate()
        .filter(|(pos, _)| *pos != middle)
        .map(|(_, item)| {
            (
                item.0.to_vec().into_boxed_slice(),
                item.1.to_vec().into_boxed_slice(),
            )
        })
        .collect();

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let root_hash = merkle.nodestore().root_hash().unwrap();

    assert!(
        verify_range_proof(
            Some(&items[first].0),
            Some(&items[last - 1].0),
            &root_hash,
            H::ALGORITHM,
            &range_proof
        )
        .is_err(),
        "gapped entries should be detected in small trie"
    );
}

#[hash_mode]
#[test]
// Tests the element is not in the range covered by proofs.
fn test_same_side_proof<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 4096);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());

    let pos = 1000;
    let mut last = decrease_key(items[pos].0);
    let mut first = last;
    first = decrease_key(&first);

    let start_proof = merkle.prove(&first).unwrap();
    let end_proof = merkle.prove(&last).unwrap();

    let key_values = vec![(
        items[pos].0.to_vec().into_boxed_slice(),
        items[pos].1.to_vec().into_boxed_slice(),
    )];

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let root_hash = merkle.nodestore().root_hash().unwrap();

    assert!(
        verify_range_proof(
            Some(&first),
            Some(&last),
            &root_hash,
            H::ALGORITHM,
            &range_proof
        )
        .is_err()
    );

    first = increase_key(items[pos].0);
    last = first;
    last = increase_key(&last);

    let start_proof_2 = merkle.prove(&first).unwrap();
    let end_proof_2 = merkle.prove(&last).unwrap();

    let key_values_2 = vec![(
        items[pos].0.to_vec().into_boxed_slice(),
        items[pos].1.to_vec().into_boxed_slice(),
    )];

    let range_proof_2 = RangeProof::new(
        start_proof_2,
        end_proof_2,
        key_values_2.into_boxed_slice(),
        H::ALGORITHM,
    );

    assert!(
        verify_range_proof(
            Some(&first),
            Some(&last),
            &root_hash,
            H::ALGORITHM,
            &range_proof_2
        )
        .is_err()
    );
}

#[hash_mode]
#[test]
// Tests the range starts from zero.
#[expect(clippy::arithmetic_side_effects)]
fn test_single_side_range_proof<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    for _ in 0..10 {
        let mut set = HashMap::new();
        for _ in 0..4096_u32 {
            let key = rng.random::<[u8; 32]>();
            let val = rng.random::<[u8; 20]>();
            set.insert(key, val);
        }
        let mut items = set.iter().collect::<Vec<_>>();
        items.sort_unstable();
        let merkle = init_merkle::<H, _, _, _>(items.clone());

        let cases = vec![0, 1, 100, 1000, items.len() - 1];
        for case in cases {
            let start = &[0; 32];
            let start_proof = merkle.prove(start).unwrap();
            let end_proof = merkle.prove(items[case].0).unwrap();

            let key_values =
                stored_key_values(&merkle, items.iter().take(case + 1).map(|(k, _)| *k));

            let range_proof = RangeProof::new(
                start_proof,
                end_proof,
                key_values.into_boxed_slice(),
                H::ALGORITHM,
            );

            let root_hash = merkle.nodestore().root_hash().unwrap();

            verify_range_proof(
                Some(start),
                Some(items[case].0),
                &root_hash,
                H::ALGORITHM,
                &range_proof,
            )
            .unwrap();
        }
    }
}

#[hash_mode]
#[test]
// Tests the range ends with 0xffff...fff.
#[expect(clippy::arithmetic_side_effects)]
fn test_reverse_single_side_range_proof<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    for _ in 0..10 {
        let mut set = HashMap::new();
        for _ in 0..1024_u32 {
            let key = rng.random::<[u8; 32]>();
            let val = rng.random::<[u8; 20]>();
            set.insert(key, val);
        }
        let mut items = set.iter().collect::<Vec<_>>();
        items.sort_unstable();
        let merkle = init_merkle::<H, _, _, _>(items.clone());

        let cases = vec![0, 1, 100, 1000, items.len() - 1];
        for case in cases {
            let end = &[255; 32];

            let start_proof = merkle.prove(items[case].0).unwrap();
            let end_proof = merkle.prove(end).unwrap();

            let key_values = stored_key_values(&merkle, items.iter().skip(case).map(|(k, _)| *k));

            let range_proof = RangeProof::new(
                start_proof,
                end_proof,
                key_values.into_boxed_slice(),
                H::ALGORITHM,
            );

            let root_hash = merkle.nodestore().root_hash().unwrap();

            verify_range_proof(
                Some(items[case].0),
                Some(end),
                &root_hash,
                H::ALGORITHM,
                &range_proof,
            )
            .unwrap();
        }
    }
}

#[hash_mode]
#[test]
// Tests the range starts with zero and ends with 0xffff...fff.
fn test_both_sides_range_proof<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    for _ in 0..10 {
        let mut set = HashMap::new();
        for _ in 0..4096_u32 {
            let key = rng.random::<[u8; 32]>();
            let val = rng.random::<[u8; 20]>();
            set.insert(key, val);
        }
        let mut items = set.iter().collect::<Vec<_>>();
        items.sort_unstable();
        let merkle = init_merkle::<H, _, _, _>(items.clone());

        let start = &[0; 32];
        let end = &[255; 32];
        let start_proof = merkle.prove(start).unwrap();
        let end_proof = merkle.prove(end).unwrap();

        let key_values = stored_key_values(&merkle, items.iter().map(|(k, _)| *k));

        let range_proof = RangeProof::new(
            start_proof,
            end_proof,
            key_values.into_boxed_slice(),
            H::ALGORITHM,
        );

        let root_hash = merkle.nodestore().root_hash().unwrap();

        verify_range_proof(
            Some(start),
            Some(end),
            &root_hash,
            H::ALGORITHM,
            &range_proof,
        )
        .unwrap();
    }
}

#[hash_mode]
#[test]
// Tests normal range proof with both edge proofs
// as the existent proof, but with an extra empty value included, which is a
// noop technically, but practically should be rejected.
#[expect(clippy::arithmetic_side_effects)]
fn test_empty_value_range_proof<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 512);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());

    // Create a new entry with a slightly modified key
    let mid_index = items.len() / 2;
    let key = increase_key(items[mid_index - 1].0);
    let empty_value: [u8; 20] = [0; 20];
    items.splice(mid_index..mid_index, [(&key, &empty_value)].iter().copied());

    let start = 1;
    let end = items.len() - 1;

    let start_proof = merkle.prove(items[start].0).unwrap();
    let end_proof = merkle.prove(items[end - 1].0).unwrap();

    let key_values: KeyValuePairs = items
        .iter()
        .skip(start)
        .take(end - start)
        .map(|(k, v)| (k.to_vec().into_boxed_slice(), v.to_vec().into_boxed_slice()))
        .collect();

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let root_hash = merkle.nodestore().root_hash().unwrap();

    assert!(
        verify_range_proof(
            Some(items[start].0),
            Some(items[end - 1].0),
            &root_hash,
            H::ALGORITHM,
            &range_proof
        )
        .is_err()
    );
}

#[hash_mode]
#[test]
// Tests the range proof with all elements,
// but with an extra empty value included, which is a noop technically, but
// practically should be rejected.
#[expect(clippy::arithmetic_side_effects)]
fn test_all_elements_empty_value_range_proof<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    let set = fixed_and_pseudorandom_data(&rng, 512);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());

    // Create a new entry with a slightly modified key
    let mid_index = items.len() / 2;
    let key = increase_key(items[mid_index - 1].0);
    let empty_value: [u8; 20] = [0; 20];
    items.splice(mid_index..mid_index, [(&key, &empty_value)].iter().copied());

    let start = 0;
    let end = items.len() - 1;

    let start_proof = merkle.prove(items[start].0).unwrap();
    let end_proof = merkle.prove(items[end].0).unwrap();

    let key_values: KeyValuePairs = items
        .iter()
        .map(|(k, v)| (k.to_vec().into_boxed_slice(), v.to_vec().into_boxed_slice()))
        .collect();

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let root_hash = merkle.nodestore().root_hash().unwrap();

    assert!(
        verify_range_proof(
            Some(items[start].0),
            Some(items[end].0),
            &root_hash,
            H::ALGORITHM,
            &range_proof
        )
        .is_err()
    );
}

#[hash_mode]
#[test]
fn test_range_proof_keys_with_shared_prefix<H: HashMode>() {
    let items = vec![
        (
            hex::decode("aa10000000000000000000000000000000000000000000000000000000000000")
                .expect("Decoding failed"),
            hex::decode("02").expect("Decoding failed"),
        ),
        (
            hex::decode("aa20000000000000000000000000000000000000000000000000000000000000")
                .expect("Decoding failed"),
            hex::decode("03").expect("Decoding failed"),
        ),
    ];
    let merkle = init_merkle::<H, _, _, _>(items.clone());

    let start = hex::decode("0000000000000000000000000000000000000000000000000000000000000000")
        .expect("Decoding failed");
    let end = hex::decode("ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff")
        .expect("Decoding failed");

    let start_proof = merkle.prove(&start).unwrap();
    let end_proof = merkle.prove(&end).unwrap();

    let key_values = stored_key_values(&merkle, items.iter().map(|(k, _)| k.as_slice()));

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let root_hash = merkle.nodestore().root_hash().unwrap();

    verify_range_proof(
        Some(&start),
        Some(&end),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap();
}

#[hash_mode]
#[test]
// Tests a malicious proof, where the proof is more or less the
// whole trie. This is to match corresponding test in geth.
fn test_bloated_range_proof<H: HashMode>() {
    // Use a small trie
    let mut items = Vec::new();
    for i in 0..100_u32 {
        let mut key: [u8; 32] = [0; 32];
        let mut value: [u8; 20] = [0; 20];
        for (index, d) in i.to_be_bytes().iter().enumerate() {
            key[index] = *d;
            value[index] = *d;
        }
        items.push((key, value));
    }
    let merkle = init_merkle::<H, _, _, _>(items.clone());

    // In the 'malicious' case, we add proofs for every single item
    // (but only one key/value pair used as leaf)
    let mut proof = Proof::empty().into_mutable();
    for item in &items {
        let cur_proof = merkle.prove(&item.0).unwrap();
        assert!(!cur_proof.is_empty());
        proof.extend(cur_proof);
    }

    let target = &items[50];

    // Create start and end proofs (same key in this case since only one key-value pair)
    let start_proof = merkle.prove(&target.0).unwrap();
    let end_proof = merkle.prove(&target.0).unwrap();

    let key_values = stored_key_values(&merkle, std::iter::once(target.0));

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let root_hash = merkle.nodestore().root_hash().unwrap();

    verify_range_proof(
        Some(&target.0),
        Some(&target.0),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap();
}

#[hash_mode]
#[test]
// Rejects a range proof containing keys below the requested start key.
fn test_bad_range_proof_key_below_start<H: HashMode>() {
    let items = [("bb", "v1"), ("cc", "v2"), ("dd", "v3")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let start_proof = merkle.prove(b"cc").unwrap();
    let end_proof = merkle.prove(b"dd").unwrap();

    // Include "bb" which is below the claimed start key "cc"
    let key_values: KeyValuePairs = items
        .iter()
        .map(|(k, v)| {
            (
                k.as_bytes().to_vec().into_boxed_slice(),
                v.as_bytes().to_vec().into_boxed_slice(),
            )
        })
        .collect();

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let result = verify_range_proof(
        Some(b"cc".as_slice()),
        Some(b"dd".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    );
    assert!(
        matches!(
            result,
            Err(crate::api::Error::ProofError(ProofError::KeyOutsideRange))
        ),
        "expected KeyOutsideRange, got {result:?}"
    );
}

#[hash_mode]
#[test]
// Rejects a range proof containing keys above the requested end key.
fn test_bad_range_proof_key_above_end<H: HashMode>() {
    let items = [("bb", "v1"), ("cc", "v2"), ("dd", "v3")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let start_proof = merkle.prove(b"bb").unwrap();
    let end_proof = merkle.prove(b"cc").unwrap();

    // Include "dd" which is above the claimed end key "cc"
    let key_values: KeyValuePairs = items
        .iter()
        .map(|(k, v)| {
            (
                k.as_bytes().to_vec().into_boxed_slice(),
                v.as_bytes().to_vec().into_boxed_slice(),
            )
        })
        .collect();

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let result = verify_range_proof(
        Some(b"bb".as_slice()),
        Some(b"cc".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    );
    assert!(
        matches!(
            result,
            Err(crate::api::Error::ProofError(ProofError::KeyOutsideRange))
        ),
        "expected KeyOutsideRange, got {result:?}"
    );
}

#[hash_mode]
#[test]
// Rejects a range proof with key-value pairs but no end proof.
fn test_bad_range_proof_missing_end_proof<H: HashMode>() {
    let items = [("bb", "v1"), ("cc", "v2")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let start_proof = merkle.prove(b"bb").unwrap();

    let key_values: KeyValuePairs = items
        .iter()
        .map(|(k, v)| {
            (
                k.as_bytes().to_vec().into_boxed_slice(),
                v.as_bytes().to_vec().into_boxed_slice(),
            )
        })
        .collect();

    let empty_end: Proof<Box<[ProofNode]>> = Proof::new(Vec::new().into_boxed_slice());
    let range_proof = RangeProof::new(
        start_proof,
        empty_end,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let result = verify_range_proof(
        Some(b"bb".as_slice()),
        Some(b"cc".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    );
    assert!(
        matches!(
            result,
            Err(crate::api::Error::ProofError(ProofError::NoEndProof))
        ),
        "expected NoEndProof, got {result:?}"
    );
}

#[hash_mode]
#[test]
// Rejects a start proof when no start key is specified.
fn test_bad_range_proof_unexpected_start_proof<H: HashMode>() {
    let items = [("bb", "v1"), ("cc", "v2")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let start_proof = merkle.prove(b"bb").unwrap();
    let end_proof = merkle.prove(b"cc").unwrap();

    let key_values: KeyValuePairs = items
        .iter()
        .map(|(k, v)| {
            (
                k.as_bytes().to_vec().into_boxed_slice(),
                v.as_bytes().to_vec().into_boxed_slice(),
            )
        })
        .collect();

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    // Pass None as start key but provide a start proof — should be rejected
    let result = verify_range_proof(
        None::<&[u8]>,
        Some(b"cc".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    );
    assert!(
        matches!(
            result,
            Err(crate::api::Error::ProofError(
                ProofError::UnexpectedStartProof
            ))
        ),
        "expected UnexpectedStartProof, got {result:?}"
    );
}
#[hash_mode]
#[test]
// Fuzz-style test that generates random data, creates range proofs for random
// subranges, and verifies them standalone using only the root hash.
// Covers: both-existent edges, left-nonexistent, right-nonexistent,
// both-nonexistent, single-element, and full-range scenarios.
#[expect(clippy::arithmetic_side_effects, clippy::too_many_lines)]
fn test_range_proof_fuzz<H: HashMode>() {
    let rng = firewood_storage::SeededRng::from_env_or_random();

    // 64 is big enough to provide a signal; 2048 starts to slow things down
    let num_keys = rng.random_range(64..=2048u32);
    let set = fixed_and_pseudorandom_data(&rng, num_keys);
    let mut items = set.iter().collect::<Vec<_>>();
    items.sort_unstable();
    let merkle = init_merkle::<H, _, _, _>(items.clone());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    for _ in 0..50 {
        let scenario = rng.random_range(0..5u8);
        match scenario {
            // Both edges are existing keys
            0 => {
                let start = rng.random_range(0..items.len() - 1);
                let end = rng.random_range((start + 1)..items.len());
                let range_proof = merkle
                    .range_proof(Some(items[start].0), Some(items[end].0), None)
                    .unwrap();
                verify_range_proof(
                    Some(items[start].0),
                    Some(items[end].0),
                    &root_hash,
                    H::ALGORITHM,
                    &range_proof,
                )
                .unwrap();
            }
            // Left edge is non-existent
            1 => {
                let start = rng.random_range(1..items.len() - 1);
                let end = rng.random_range((start + 1)..items.len());
                let first = decrease_key(items[start].0);
                if &first >= items[start].0 || (start > 0 && first.as_ref() == items[start - 1].0) {
                    continue;
                }
                let range_proof = merkle
                    .range_proof(Some(&first), Some(items[end].0), None)
                    .unwrap();
                verify_range_proof(
                    Some(&first),
                    Some(items[end].0),
                    &root_hash,
                    H::ALGORITHM,
                    &range_proof,
                )
                .unwrap();
            }
            // Right edge is non-existent
            2 => {
                let start = rng.random_range(0..items.len() - 1);
                let end = rng.random_range(start..items.len() - 1);
                let last = increase_key(items[end].0);
                if &last <= items[end].0
                    || (end + 1 < items.len() && last.as_ref() == items[end + 1].0)
                {
                    continue;
                }
                let range_proof = merkle
                    .range_proof(Some(items[start].0), Some(&last), None)
                    .unwrap();
                verify_range_proof(
                    Some(items[start].0),
                    Some(&last),
                    &root_hash,
                    H::ALGORITHM,
                    &range_proof,
                )
                .unwrap();
            }
            // Both edges are non-existent
            3 => {
                let start = rng.random_range(1..items.len() - 1);
                let end = rng.random_range(start..items.len() - 1);
                let first = decrease_key(items[start].0);
                let last = increase_key(items[end].0);
                if &first >= items[start].0
                    || &last <= items[end].0
                    || (start > 0 && first.as_ref() == items[start - 1].0)
                    || (end + 1 < items.len() && last.as_ref() == items[end + 1].0)
                {
                    continue;
                }
                let range_proof = merkle.range_proof(Some(&first), Some(&last), None).unwrap();
                verify_range_proof(
                    Some(&first),
                    Some(&last),
                    &root_hash,
                    H::ALGORITHM,
                    &range_proof,
                )
                .unwrap();
            }
            // Single element
            4 => {
                let idx = rng.random_range(0..items.len());
                let range_proof = merkle
                    .range_proof(Some(items[idx].0), Some(items[idx].0), None)
                    .unwrap();
                verify_range_proof(
                    Some(items[idx].0),
                    Some(items[idx].0),
                    &root_hash,
                    H::ALGORITHM,
                    &range_proof,
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
    }
}

#[hash_mode]
#[test]
// Rejects a range proof where the end proof has been truncated (missing last node).
fn test_bad_range_proof_truncated_end_proof<H: HashMode>() {
    let items = [("aa", "v1"), ("bb", "v2"), ("cc", "v3")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let start_proof = merkle.prove(b"aa").unwrap();
    let end_proof = merkle.prove(b"cc").unwrap();

    // Truncate the end proof by removing the last node
    let mut truncated_end = end_proof.into_mutable();
    truncated_end.pop();
    let truncated_end = truncated_end.into_immutable();

    let key_values: KeyValuePairs = items
        .iter()
        .map(|(k, v)| {
            (
                k.as_bytes().to_vec().into_boxed_slice(),
                v.as_bytes().to_vec().into_boxed_slice(),
            )
        })
        .collect();

    let range_proof = RangeProof::new(
        start_proof,
        truncated_end,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let result = verify_range_proof(
        Some(b"aa".as_slice()),
        Some(b"cc".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    );
    assert!(result.is_err(), "truncated end proof should be rejected");
}

#[hash_mode]
#[test]
// Rejects a range proof where the start proof has been truncated (missing last node).
fn test_bad_range_proof_truncated_start_proof<H: HashMode>() {
    let items = [("aa", "v1"), ("bb", "v2"), ("cc", "v3")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let start_proof = merkle.prove(b"aa").unwrap();
    let end_proof = merkle.prove(b"cc").unwrap();

    // Truncate the start proof by removing the last node
    let mut truncated_start = start_proof.into_mutable();
    truncated_start.pop();
    let truncated_start = truncated_start.into_immutable();

    let key_values: KeyValuePairs = items
        .iter()
        .map(|(k, v)| {
            (
                k.as_bytes().to_vec().into_boxed_slice(),
                v.as_bytes().to_vec().into_boxed_slice(),
            )
        })
        .collect();

    let range_proof = RangeProof::new(
        truncated_start,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let result = verify_range_proof(
        Some(b"aa".as_slice()),
        Some(b"cc".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    );
    assert!(result.is_err(), "truncated start proof should be rejected");
}

#[hash_mode]
#[test]
// Rejects a range proof containing a proof node with a value at an odd nibble length.
// The odd-nibble-with-value check is defense-in-depth: in practice, corrupting a proof
// node to have an odd-nibble key breaks its hash, so UnexpectedHash is returned first.
// This test verifies the corruption is detected regardless of which check fires.
fn test_bad_range_proof_value_at_odd_nibble<H: HashMode>() {
    let items = [("aa", "v1"), ("bb", "v2"), ("cc", "v3")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let start_proof = merkle.prove(b"aa").unwrap();
    let end_proof = merkle.prove(b"cc").unwrap();

    // Corrupt the end proof: set a value on a node with an odd-length key.
    let mut corrupt_end = end_proof.into_mutable();
    if let Some(node) = corrupt_end.last_mut() {
        // Extend the key by one nibble to make it odd length
        node.key.push(firewood_storage::PathComponent::ALL[0]);
        node.value_digest = Some(ValueDigest::Value(b"bad".to_vec().into()));
    }
    let corrupt_end = corrupt_end.into_immutable();

    let key_values: KeyValuePairs = items
        .iter()
        .map(|(k, v)| {
            (
                k.as_bytes().to_vec().into_boxed_slice(),
                v.as_bytes().to_vec().into_boxed_slice(),
            )
        })
        .collect();

    let range_proof = RangeProof::new(
        start_proof,
        corrupt_end,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let result = verify_range_proof(
        Some(b"aa".as_slice()),
        Some(b"cc".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    );
    assert!(
        result.is_err(),
        "proof with value at odd nibble length should be rejected"
    );
}

// Tampering an edge proof's terminal value node corrupts its hash relative to
// the hash its parent commits to, so `verify_range_proof` rejects it with
// `EdgeProofHashMismatch`. These two tests pin that the annotation names the
// edge that actually tripped: corrupting the start proof reports `Left`, the
// end proof reports `Right`. Without them, swapping `ProofEdge::{Left,Right}`
// at the `verify_edge` call sites would go unnoticed.
#[hash_mode]
#[test]
fn test_range_proof_left_edge_hash_mismatch<H: HashMode>() {
    let items = [("aa", "v1"), ("bb", "v2"), ("cc", "v3")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let end_proof = merkle.prove(b"cc").unwrap();

    // Corrupt only the start (left) edge proof's terminal node.
    let mut corrupt_start = merkle.prove(b"aa").unwrap().into_mutable();
    if let Some(node) = corrupt_start.last_mut() {
        node.value_digest = Some(ValueDigest::Value(b"tampered".to_vec().into()));
    }
    let corrupt_start = corrupt_start.into_immutable();

    let key_values: KeyValuePairs = items
        .iter()
        .map(|(k, v)| {
            (
                k.as_bytes().to_vec().into_boxed_slice(),
                v.as_bytes().to_vec().into_boxed_slice(),
            )
        })
        .collect();

    let range_proof = RangeProof::new(
        corrupt_start,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let err = verify_range_proof(
        Some(b"aa".as_slice()),
        Some(b"cc".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            api::Error::ProofError(crate::ProofError::EdgeProofHashMismatch {
                edge: crate::ProofEdge::Left,
                ..
            })
        ),
        "expected Left EdgeProofHashMismatch, got: {err:?}"
    );
}

#[hash_mode]
#[test]
fn test_range_proof_right_edge_hash_mismatch<H: HashMode>() {
    let items = [("aa", "v1"), ("bb", "v2"), ("cc", "v3")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let start_proof = merkle.prove(b"aa").unwrap();

    // Corrupt only the end (right) edge proof's terminal node; the start proof
    // stays honest so the left edge passes and the failure lands on the right.
    let mut corrupt_end = merkle.prove(b"cc").unwrap().into_mutable();
    if let Some(node) = corrupt_end.last_mut() {
        node.value_digest = Some(ValueDigest::Value(b"tampered".to_vec().into()));
    }
    let corrupt_end = corrupt_end.into_immutable();

    let key_values: KeyValuePairs = items
        .iter()
        .map(|(k, v)| {
            (
                k.as_bytes().to_vec().into_boxed_slice(),
                v.as_bytes().to_vec().into_boxed_slice(),
            )
        })
        .collect();

    let range_proof = RangeProof::new(
        start_proof,
        corrupt_end,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let err = verify_range_proof(
        Some(b"aa".as_slice()),
        Some(b"cc".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            api::Error::ProofError(crate::ProofError::EdgeProofHashMismatch {
                edge: crate::ProofEdge::Right,
                ..
            })
        ),
        "expected Right EdgeProofHashMismatch, got: {err:?}"
    );
}

#[hash_mode]
#[test]
// Rejects a range proof that hides a key-value pair on an edge proof path by
// omitting it from key_values.
fn test_bad_range_proof_hidden_value_on_edge_path<H: HashMode>() {
    // Create a trie where "b" is an intermediate branch on the path to "ba" and "bc".
    // "b" has a value AND is on the edge proof path for "bc".
    // The range ["a", "bc"] should include "b" and "ba", but we omit "b" from key_values.
    let items = [("b", "v1"), ("ba", "v2"), ("bc", "v3")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    // Use a non-existent start key so the start proof is an exclusion proof
    let start_proof = merkle.prove(b"a").unwrap();
    let end_proof = merkle.prove(b"bc").unwrap();

    // Include "ba" and "bc" but omit "b" — "b" is on the end proof path
    let key_values: KeyValuePairs = vec![
        (
            b"ba".to_vec().into_boxed_slice(),
            b"v2".to_vec().into_boxed_slice(),
        ),
        (
            b"bc".to_vec().into_boxed_slice(),
            b"v3".to_vec().into_boxed_slice(),
        ),
    ];

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let result = verify_range_proof(
        Some(b"a".as_slice()),
        Some(b"bc".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    );
    assert!(
        matches!(
            result,
            Err(crate::api::Error::ProofError(
                ProofError::ProofNodeHasUnincludedValue
            ))
        ),
        "expected ProofNodeHasUnincludedValue, got {result:?}"
    );
}

#[hash_mode]
#[test]
// Rejects a range proof with a non-existent edge proof that has its final node removed.
// This is the subtle case: since the bound doesn't match any key in key_values,
// verify_edge passes the truncated proof as an exclusion proof (expected_value=None).
// The corruption must be caught by the final root hash check.
#[expect(clippy::arithmetic_side_effects)]
fn test_bad_range_proof_truncated_non_existent_edge<H: HashMode>() {
    let items: Vec<([u8; 32], [u8; 32])> = (0..10_u32)
        .map(|i| {
            let mut key = [0u8; 32];
            let mut value = [0u8; 32];
            #[expect(
                clippy::disallowed_methods,
                reason = "to_be_bytes() returns [u8; 4], matching [..4]"
            )]
            key[..4].copy_from_slice(&i.to_be_bytes());
            #[expect(
                clippy::disallowed_methods,
                reason = "to_be_bytes() returns [u8; 4], matching [..4]"
            )]
            value[..4].copy_from_slice(&(i + 100).to_be_bytes());
            (key, value)
        })
        .collect();

    let merkle = init_merkle::<H, _, _, _>(items.clone());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    // Use a non-existent start key (before the first item)
    let start_bound = {
        let mut k = items[2].0;
        k[31] = k[31].wrapping_sub(1);
        k
    };
    let end_bound = items[7].0;

    let start_proof = merkle.prove(&start_bound).unwrap();
    let end_proof = merkle.prove(&end_bound).unwrap();

    // Truncate the start proof (non-existent edge)
    let mut truncated_start = start_proof.into_mutable();
    truncated_start.pop();
    let truncated_start = truncated_start.into_immutable();

    let key_values: KeyValuePairs = items[2..=7]
        .iter()
        .map(|(k, v)| (k.to_vec().into_boxed_slice(), v.to_vec().into_boxed_slice()))
        .collect();

    let range_proof = RangeProof::new(
        truncated_start,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let result = verify_range_proof(
        Some(start_bound.as_slice()),
        Some(end_bound.as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    );
    assert!(
        result.is_err(),
        "truncated non-existent edge proof should be rejected"
    );
}

#[hash_mode]
#[test]
// Rejects a range proof when start key > end key during verification.
fn test_bad_range_proof_start_after_end<H: HashMode>() {
    let items = [("bb", "v1"), ("cc", "v2"), ("dd", "v3")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let range_proof = merkle
        .range_proof(Some(b"bb".as_slice()), Some(b"dd".as_slice()), None)
        .unwrap();

    // Verify with start > end
    let result = verify_range_proof(
        Some(b"dd".as_slice()),
        Some(b"bb".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    );
    assert!(
        matches!(
            result,
            Err(crate::api::Error::ProofError(ProofError::StartAfterEnd))
        ),
        "expected StartAfterEnd, got {result:?}"
    );
}

#[hash_mode]
#[test]
// Tests range_proof() with a limit parameter. When limit truncates, the
// end proof should anchor at the last returned key, not the requested end_key.
#[expect(clippy::arithmetic_side_effects)]
fn test_range_proof_with_limit<H: HashMode>() {
    let items: Vec<([u8; 32], [u8; 20])> = (0..10u32)
        .map(|i| {
            let mut key = [0u8; 32];
            let mut value = [0u8; 20];
            #[expect(
                clippy::disallowed_methods,
                reason = "to_be_bytes() returns [u8; 4], matching [..4]"
            )]
            key[..4].copy_from_slice(&i.to_be_bytes());
            #[expect(
                clippy::disallowed_methods,
                reason = "to_be_bytes() returns [u8; 4], matching [..4]"
            )]
            value[..4].copy_from_slice(&(i + 100).to_be_bytes());
            (key, value)
        })
        .collect();

    let merkle = init_merkle::<H, _, _, _>(items.clone());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    // Request range [items[0], items[9]] with limit=3. Should return items[0..3].
    let limit = NonZeroUsize::new(3).unwrap();
    let range_proof = merkle
        .range_proof(Some(&items[0].0), Some(&items[9].0), Some(limit))
        .unwrap();

    assert_eq!(range_proof.key_values().len(), 3);

    // The end proof should anchor at items[2] (last returned), not items[9].
    // Verify the truncated proof against the last returned key.
    verify_range_proof(
        Some(&items[0].0),
        Some(&items[2].0),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    )
    .unwrap();

    // Full range (no limit) should return all 10.
    let full_proof = merkle
        .range_proof(Some(&items[0].0), Some(&items[9].0), None)
        .unwrap();
    assert_eq!(full_proof.key_values().len(), 10);

    verify_range_proof(
        Some(&items[0].0),
        Some(&items[9].0),
        &root_hash,
        H::ALGORITHM,
        &full_proof,
    )
    .unwrap();
}

#[hash_mode]
#[test]
// A malicious prover can supply correct proof nodes (carrying the real value)
// alongside incorrect key_values at an intermediate proof-path position.
// Verification rejects this with `ProofNodeValueMismatch` rather than letting
// reconciliation overwrite the tampered value and pass the hash check.
//
// Trie: ("b", "v1"), ("ba", "v2"), ("bc", "v3")
// Range: ["a", "bc"]
// The end proof for "bc" traverses the "b" node (which carries "v1"), and "b"'s
// value in key_values is changed to "WRONG".
fn test_bad_range_proof_value_mismatch_on_proof_path<H: HashMode>() {
    let items = [("b", "v1"), ("ba", "v2"), ("bc", "v3")];
    let merkle = init_merkle::<H, _, _, _>(items);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    // "a" is not in the trie → exclusion proof for start
    let start_proof = merkle.prove(b"a").unwrap();
    // "bc" is in the trie → inclusion proof for end
    let end_proof = merkle.prove(b"bc").unwrap();

    // Tampered key_values: "b" has the wrong value, others are correct
    let key_values: KeyValuePairs = vec![
        (
            b"b".to_vec().into_boxed_slice(),
            b"WRONG".to_vec().into_boxed_slice(), // should be "v1"
        ),
        (
            b"ba".to_vec().into_boxed_slice(),
            b"v2".to_vec().into_boxed_slice(),
        ),
        (
            b"bc".to_vec().into_boxed_slice(),
            b"v3".to_vec().into_boxed_slice(),
        ),
    ];

    let range_proof = RangeProof::new(
        start_proof,
        end_proof,
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    );

    let result = verify_range_proof(
        Some(b"a".as_slice()),
        Some(b"bc".as_slice()),
        &root_hash,
        H::ALGORITHM,
        &range_proof,
    );
    assert!(
        matches!(
            result,
            Err(crate::api::Error::ProofError(
                ProofError::ProofNodeValueMismatch
            ))
        ),
        "expected ProofNodeValueMismatch, got {result:?}"
    );
}

/// Create and validate a range proof with no left edge and an `end_key` at
/// a branch node with children. Keys are \x10, \x20, and \x20\xab. Proof is
/// generated from None to \x20. Children of the \x20 node should not be
/// included in the proof.
#[hash_mode]
#[test]
fn test_right_edge_boundary_prefix_of_terminal<H: HashMode>() {
    let merkle = init_merkle::<H, _, _, _>([
        (b"\x10" as &[u8], b"a"),
        (b"\x20", b"b"),
        (b"\x20\xab", b"c"),
    ]);
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let proof = merkle.range_proof(None, Some(b"\x20"), None).unwrap();
    // Proof should only have 2 keys.
    assert_eq!(proof.key_values().len(), 2);
    // Child of \x20 not in proof.
    assert!(
        !proof
            .key_values()
            .iter()
            .any(|(k, _)| k.as_ref() == b"\x20\xab"),
        "child of end key should not be included in the proof"
    );
    // End proof should only have 2 proof nodes.
    assert_eq!(proof.end_proof().len(), 2);
    verify_range_proof(
        None::<&[u8]>,
        Some(b"\x20"),
        &root_hash,
        H::ALGORITHM,
        &proof,
    )
    .unwrap();
}

/// Regression test: range proof verification must handle `ValueDigest::Hash`
/// correctly. In merkledb mode (non-ethhash), values >= 32 bytes are stored
/// as hashes in serialized proof nodes. When a branch node has both a value
/// and children (prefix key), the deserialized proof node carries Hash
/// instead of Value. The reconcile step must not clear the branch value
/// when the hash matches.
///
/// Setup: \x10 is a prefix of \x10\x20, making \x10 a branch with a value
/// AND children. The 32-byte value at \x10 triggers `ValueDigest::Hash` after
/// serialization round-trip.
// `ValueDigest::Hash` only arises from MerkleDB's ≥32-byte value capping,
// which never happens under Ethereum hashing, so this stays MerkleDB-only.
#[test]
fn test_range_proof_with_hashed_value_merkledb() {
    // Value >= 32 bytes triggers ValueDigest::Hash in merkledb mode
    let big_value = vec![0xab_u8; 32];
    let merkle = init_merkle::<MerkleDbHash, _, _, _>([
        (b"\x10" as &[u8], big_value.as_slice()),
        (b"\x10\x20", b"child"),
        (b"\x30", b"other"),
    ]);
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let proof = merkle
        .range_proof(Some(b"\x10"), Some(b"\x30"), None)
        .unwrap();

    // Serialize and deserialize to convert large values to Hash digests,
    // simulating a proof received from a peer over the network.
    let mut serialized = Vec::new();
    proof
        .write_to_vec(&mut serialized)
        .expect("serialize proof");
    let deserialized = crate::api::FrozenRangeProof::from_slice(&serialized).unwrap();

    // Confirm the start proof node carries a Hash digest after round-trip.
    let start_node = deserialized.start_proof().as_ref().last().unwrap();
    assert!(
        matches!(
            start_node.value_digest,
            Some(firewood_storage::ValueDigest::Hash(_))
        ),
        "expected Hash digest for large value after deserialization, got {:?}",
        start_node.value_digest
    );

    // This must pass — the Hash digest matches the branch value.
    crate::merkle::verify_range_proof(
        Some(b"\x10"),
        Some(b"\x30"),
        &root_hash,
        MerkleDbHash::ALGORITHM,
        &deserialized,
    )
    .map(drop)
    .unwrap();
}

/// Builds a MerkleDB range proof over `keys` and round-trips it through
/// serialization, as a peer sends it. `long_key` gets a value that is sent as a
/// hash, and every other key gets a short value. Asserts that `long_key`'s node
/// carries a hash and that the honest proof verifies.
fn round_tripped_proof(
    keys: &[&[u8]],
    start: &[u8],
    end: &[u8],
    long_key: &[u8],
) -> (TrieHash, crate::api::FrozenRangeProof) {
    let long_value = [0xab_u8; 32];
    let merkle = init_merkle::<MerkleDbHash, _, _, _>(keys.iter().map(|&key| {
        let value: &[u8] = if key == long_key { &long_value } else { b"v" };
        (key, value)
    }));
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let proof = merkle.range_proof(Some(start), Some(end), None).unwrap();
    let mut serialized = Vec::new();
    proof
        .write_to_vec(&mut serialized)
        .expect("serialize proof");
    let proof = crate::api::FrozenRangeProof::from_slice(&serialized).unwrap();

    let long_key_node = proof
        .start_proof()
        .as_ref()
        .iter()
        .chain(proof.end_proof().as_ref())
        .find(|node| {
            node.key
                .iter()
                .map(|c| c.as_u8())
                .eq(NibblesIterator::new(long_key))
        })
        .expect("`long_key` must be on an edge proof path");
    assert!(
        matches!(long_key_node.value_digest, Some(ValueDigest::Hash(_))),
        "expected a Hash digest after the round trip, got {:?}",
        long_key_node.value_digest
    );
    verify_range_proof(
        Some(start),
        Some(end),
        &root_hash,
        MerkleDbHash::ALGORITHM,
        &proof,
    )
    .expect("the honest proof must verify");
    (root_hash, proof)
}

/// Returns `proof` with `key_values` in place of its own.
fn with_key_values(
    proof: &crate::api::FrozenRangeProof,
    key_values: KeyValuePairs,
) -> crate::api::FrozenRangeProof {
    crate::api::FrozenRangeProof::new(
        crate::Proof::new(proof.start_proof().as_ref().into()),
        crate::Proof::new(proof.end_proof().as_ref().into()),
        key_values.into_boxed_slice(),
        MerkleDbHash::ALGORITHM,
    )
}

/// Returns `proof` without the key-value for `key`.
fn without_key(proof: &crate::api::FrozenRangeProof, key: &[u8]) -> crate::api::FrozenRangeProof {
    let key_values = proof
        .key_values()
        .iter()
        .filter(|(k, _)| k.as_ref() != key)
        .cloned()
        .collect();
    with_key_values(proof, key_values)
}

// Rejects a proof that omits an in-range key whose edge proof node carries a
// hashed value. `ValueDigest::Hash` only arises in MerkleDB mode.
#[test_case(&[b"\x05", b"\x10", b"\x10\x20", b"\x30"], b"\x08", b"\x10\x20", b"\x10"; "prefix of the end key")]
#[test_case(&[b"\x12", b"\x30"], b"\x11", b"\x30", b"\x12"; "start proof diverges at the key")]
#[test_case(&[b"\x12", b"\x30"], b"\x11", b"\x13", b"\x12"; "only key in the range")]
#[test_case(&[b"\x10", b"\x20", b"\x20\x80\x00"], b"\x00", b"\x20\x80", b"\x20"; "ancestor of an end proof terminal past the end key")]
fn test_hidden_hashed_value_on_edge_path_rejected_merkledb(
    keys: &[&[u8]],
    start: &[u8],
    end: &[u8],
    hidden: &[u8],
) {
    let (root_hash, proof) = round_tripped_proof(keys, start, end, hidden);
    let forged = without_key(&proof, hidden);

    let result = verify_range_proof(
        Some(start),
        Some(end),
        &root_hash,
        MerkleDbHash::ALGORITHM,
        &forged,
    );
    assert!(
        matches!(
            result,
            Err(crate::api::Error::ProofError(
                ProofError::ProofNodeHasUnincludedValue
            ))
        ),
        "expected ProofNodeHasUnincludedValue, got {result:?}"
    );
}

// Accepts honest proofs whose hashed value sits on an edge path outside the range.
#[test_case(&[b"\x10", b"\x20", b"\x20\x80\x00"], b"\x00", b"\x20\x80", b"\x20\x80\x00"; "end proof terminal past the end key")]
#[test_case(&[b"\x05", b"\x1a"], b"\x10", b"\x15", b"\x1a"; "start proof terminal past the end key")]
fn test_out_of_range_hashed_value_on_edge_path_accepted_merkledb(
    keys: &[&[u8]],
    start: &[u8],
    end: &[u8],
    long_key: &[u8],
) {
    drop(round_tripped_proof(keys, start, end, long_key));
}

// Rejects a proof whose value does not match the hashed value on its edge
// proof node.
#[test]
fn test_mismatched_hashed_value_on_edge_path_rejected_merkledb() {
    let (start, end): (&[u8], &[u8]) = (b"\x08", b"\x10\x20");
    let (root_hash, proof) = round_tripped_proof(
        &[b"\x05", b"\x10", b"\x10\x20", b"\x30"],
        start,
        end,
        b"\x10",
    );
    let key_values = proof
        .key_values()
        .iter()
        .map(|(k, v)| {
            let v = if k.as_ref() == b"\x10" {
                vec![0xcd_u8; 32].into_boxed_slice()
            } else {
                v.clone()
            };
            (k.clone(), v)
        })
        .collect();
    let forged = with_key_values(&proof, key_values);

    let result = verify_range_proof(
        Some(start),
        Some(end),
        &root_hash,
        MerkleDbHash::ALGORITHM,
        &forged,
    );
    assert!(
        matches!(
            result,
            Err(crate::api::Error::ProofError(
                ProofError::ProofNodeValueMismatch
            ))
        ),
        "expected ProofNodeValueMismatch, got {result:?}"
    );
}

// `verify_range_proof_root_hash` alone rejects an in-range hashed node that
// `key_values` omits.
#[test]
fn test_reconcile_rejects_in_range_hashed_value_merkledb() {
    let (start, end): (&[u8], &[u8]) = (b"\x08", b"\x10\x20");
    let (root_hash, proof) = round_tripped_proof(
        &[b"\x05", b"\x10", b"\x10\x20", b"\x30"],
        start,
        end,
        b"\x10",
    );
    let forged = without_key(&proof, b"\x10");
    let all_proof_nodes: Box<[&ProofNode]> = forged
        .start_proof()
        .as_ref()
        .iter()
        .chain(forged.end_proof().as_ref())
        .collect();
    let last_kv = forged.key_values().last().map(|(k, _)| k.as_ref());
    let right_boundary = crate::merkle::right_edge(forged.end_proof().as_ref(), last_kv, Some(end));

    let result = crate::merkle::verify_range_proof_root_hash::<_, MerkleDbHash>(
        &all_proof_nodes,
        forged.key_values(),
        &forged,
        Some(start),
        right_boundary,
        &root_hash,
    );
    assert!(
        matches!(
            result,
            Err(crate::api::Error::ProofError(ProofError::UnexpectedValue))
        ),
        "expected UnexpectedValue, got {result:?}"
    );
}

/// Regression test: empty range proof with a Hash digest at an out-of-range
/// proof node. The proving trie has no value at that position (no key-value
/// pairs inserted). The Hash proof node is out of range, so its value
/// contribution comes from the parent's proof child hash — the branch value
/// doesn't matter and reconcile should not reject.
// `ValueDigest::Hash` only arises from MerkleDB's ≥32-byte value capping, so
// this stays MerkleDB-only (see `test_range_proof_with_hashed_value`).
#[test]
fn test_empty_range_proof_with_hashed_value_merkledb() {
    // \x10 has a large value (>= 32 bytes), \x10\x20 makes \x10 a branch.
    // Range is past all keys — empty key-value list.
    let big_value = vec![0xab_u8; 32];
    let merkle = init_merkle::<MerkleDbHash, _, _, _>([
        (b"\x10" as &[u8], big_value.as_slice()),
        (b"\x10\x20", b"child"),
    ]);
    let root_hash = merkle.nodestore().root_hash().unwrap();

    // Range starts past all keys — empty proof
    let proof = merkle
        .range_proof(Some(b"\x30"), Some(b"\x40"), None)
        .unwrap();
    assert_eq!(proof.key_values(), []);

    // Serialize/deserialize to convert Value to Hash
    let mut serialized = Vec::new();
    proof
        .write_to_vec(&mut serialized)
        .expect("serialize proof");
    let deserialized = crate::api::FrozenRangeProof::from_slice(&serialized).unwrap();

    // This must pass — the Hash proof node is out of range.
    crate::merkle::verify_range_proof(
        Some(b"\x30"),
        Some(b"\x40"),
        &root_hash,
        MerkleDbHash::ALGORITHM,
        &deserialized,
    )
    .map(drop)
    .unwrap();
}

/// Multi-level trie with hashed values at multiple branch depths.
/// Tests that both in-range and out-of-range branches with Hash digests
/// are handled correctly after serialization round-trip.
///
/// Trie structure:
///   root
///   └── "abc" (value: [0;64], Hash after serialize)      // out-of-range branch
///       ├── "123" → leaf (value: [1;64], Hash)           // in-range
///       └── "def" (value: [2;64], Hash after serialize)  // in-range branch
///           └── "123" → leaf (value: [3;64], Hash)       // in-range
///
/// Range ["abc123"..): "abc" is out-of-range (< `start_key`), its Hash comes
/// from the proof node fallback in `compute_root_hash_with_proofs`. "abcdef"
/// is in-range, its Hash matches the branch value via the fast path in
/// `reconcile_branch_proof_node`.
// `ValueDigest::Hash` only arises from MerkleDB's ≥32-byte value capping, so
// this stays MerkleDB-only (see `test_range_proof_with_hashed_value`).
#[test]
fn test_multi_level_range_proof_with_hashed_values_merkledb() {
    let merkle = init_merkle::<MerkleDbHash, _, _, _>([
        (b"abc" as &[u8], [0; 64].as_slice()),
        (b"abc123", [1; 64].as_slice()),
        (b"abcdef", [2; 64].as_slice()),
        (b"abcdef123", [3; 64].as_slice()),
    ]);
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let proof = merkle
        .range_proof(Some(b"abc123"), Some(b"\xff"), None)
        .unwrap();

    // All 3 in-range keys should be in the proof
    assert_eq!(proof.key_values().len(), 3);

    // Serialize/deserialize to convert large values to Hash digests
    let mut serialized = Vec::new();
    proof
        .write_to_vec(&mut serialized)
        .expect("serialize proof");
    let deserialized = crate::api::FrozenRangeProof::from_slice(&serialized).unwrap();

    // Confirm all proof nodes with values carry Hash, not Value (all values >= 32 bytes).
    for proof_node in deserialized
        .start_proof()
        .as_ref()
        .iter()
        .chain(deserialized.end_proof().as_ref())
    {
        if let Some(digest) = &proof_node.value_digest {
            assert!(
                matches!(digest, firewood_storage::ValueDigest::Hash(_)),
                "expected Hash digest after deserialization, got Value at key {:?}",
                proof_node.key
            );
        }
    }

    // This exercises:
    // - "abc" out-of-range: Hash fallback in compute_root_hash_with_proofs
    // - "abcdef" in-range: Hash fast path in reconcile_branch_proof_node
    crate::merkle::verify_range_proof(
        Some(b"abc123"),
        Some(b"\xff"),
        &root_hash,
        MerkleDbHash::ALGORITHM,
        &deserialized,
    )
    .map(drop)
    .unwrap();
}

#[test]
fn test_proven_right_edge() {
    use std::borrow::Cow;

    use crate::merkle::ProvenRange;
    use crate::merkle::RightBoundary;
    use crate::merkle::proven_right_edge;

    // InRange(Some) — the end proof anchors at a real key, so that key is
    // the inclusive proven bound. This is the truncated-reply shape.
    assert_eq!(
        proven_right_edge(
            &RightBoundary::InRange(Some(b"\x10")),
            Some(b"\x10"),
            Some(b"\x10\x30")
        ),
        Some(Box::from(b"\x10".as_slice()))
    );

    // InRange(None) — an unbounded request stays unbounded.
    assert_eq!(
        proven_right_edge(&RightBoundary::InRange(None), Some(b"\x10"), None),
        None
    );

    // OutOfRange with the requested bound below the terminal: the request is
    // fully covered, so the requested bound is proven.
    assert_eq!(
        proven_right_edge(
            &RightBoundary::OutOfRange(Cow::Borrowed(b"\x10\x50")),
            Some(b"\x10\x10"),
            Some(b"\x10\x30")
        ),
        Some(Box::from(b"\x10\x30".as_slice()))
    );

    // OutOfRange with the requested bound exactly equal to the terminal: the
    // guard is `end < k`, strictly, so equality does not count as covered.
    // This strictness is load-bearing: with `<=` here, a `requested_end`
    // exactly equal to the end-proof terminal would report as proven a key
    // that provably *exists* in the source trie and was withheld —
    // authorizing its local deletion.
    assert_eq!(
        proven_right_edge(
            &RightBoundary::OutOfRange(Cow::Borrowed(b"\x10\x50")),
            Some(b"\x10\x10"),
            Some(b"\x10\x50")
        ),
        Some(Box::from(b"\x10\x10".as_slice()))
    );

    // OutOfRange with the requested bound at or above the terminal: fall back
    // to last_kv rather than claim the unrepresentable predecessor of the
    // terminal. Conservative on purpose.
    assert_eq!(
        proven_right_edge(
            &RightBoundary::OutOfRange(Cow::Borrowed(b"\x10\x50")),
            Some(b"\x10\x10"),
            Some(b"\x99")
        ),
        Some(Box::from(b"\x10\x10".as_slice()))
    );

    // OutOfRange with no requested bound: same conservative fallback.
    assert_eq!(
        proven_right_edge(
            &RightBoundary::OutOfRange(Cow::Borrowed(b"\x10\x50")),
            Some(b"\x10\x10"),
            None
        ),
        Some(Box::from(b"\x10\x10".as_slice()))
    );

    // The type is constructible and comparable — pins the field names.
    let pr = ProvenRange {
        start: Some(Box::from(b"\x05".as_slice())),
        end: Some(Box::from(b"\x10".as_slice())),
    };
    assert_eq!(pr.start.as_deref(), Some(b"\x05".as_slice()));
    assert_eq!(pr.end.as_deref(), Some(b"\x10".as_slice()));
}

#[hash_mode]
#[test]
fn test_verification_context_reports_truncated_right_edge<H: HashMode>() {
    use std::num::NonZeroUsize;

    use crate::verify_range_proof_structure;

    let items: &[(&[u8], &[u8])] = &[
        (b"\x05", b"a"),
        (b"\x10", b"b"),
        (b"\x20", b"c"),
        (b"\x30", b"d"),
    ];
    let merkle = init_merkle::<H, _, _, _>(items.iter().copied());
    let root_hash = merkle.nodestore().root_hash().unwrap();

    // Ask for the whole keyspace but cap the reply at two pairs, so the
    // responder truncates and the proof anchors at its own last key.
    let limit = NonZeroUsize::new(2).unwrap();
    let proof = merkle.range_proof(None, None, Some(limit)).unwrap();
    assert_eq!(proof.key_values().len(), 2);

    let ctx =
        verify_range_proof_structure(&proof, root_hash, None, None, H::ALGORITHM, Some(limit))
            .unwrap();

    // The request was unbounded, but only `[.., 0x10]` is proven.
    assert_eq!(ctx.end_key(), None);
    assert_eq!(ctx.right_edge_key(), Some(b"\x10".as_slice()));
}

/// Rebuilds a range proof from its parts so a test can alter one of them.
fn rebuild_range_proof<H: HashMode>(
    start: &[ProofNode],
    end: Vec<ProofNode>,
    key_values: KeyValuePairs,
) -> crate::api::FrozenRangeProof {
    RangeProof::new(
        crate::Proof::<Box<[ProofNode]>>::new(start.into()),
        crate::Proof::<Box<[ProofNode]>>::new(end.into_boxed_slice()),
        key_values.into_boxed_slice(),
        H::ALGORITHM,
    )
}

/// A range proof whose end-proof terminal lies past the last key-value pair is
/// anchored on the right by hash reconstruction, and the right-edge walk is
/// skipped. The end proof's nodes must still pass the shape checks. Here the
/// terminal, the leaf for `0x10 0x50`, is moved two nibbles deeper, which adds
/// two to its parent-prefix length, and `0x10 0x50` is dropped from the
/// key-value pairs. Accepting the proof would prove `0x10 0x50` absent from a
/// range that contains it. The position check runs before any hashing,
/// so the expected error is the same under both schemes.
#[hash_mode]
#[test]
fn test_relabelled_out_of_range_terminal_rejected<H: HashMode>() {
    let items: &[(&[u8], &[u8])] = &[(b"\x05", b"a"), (b"\x10\x50", b"z")];
    let merkle = init_merkle::<H, _, _, _>(items.iter().copied());
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let first = Some(b"\x05".as_slice());
    let last = Some(b"\x10\x60".as_slice());
    let honest = merkle.range_proof(first, last, None).unwrap();

    let mut end = honest.end_proof().as_ref().to_vec();
    let terminal = end.last_mut().unwrap();
    let parent_prefix_len = terminal.partial_len;
    let mut key: Vec<PathComponent> = terminal.key.iter().copied().collect();
    key.splice(
        parent_prefix_len..parent_prefix_len,
        [
            PathComponent::try_new(0xa).unwrap(),
            PathComponent::try_new(0xb).unwrap(),
        ],
    );
    terminal.key = key.into_iter().collect();
    terminal.partial_len = parent_prefix_len.saturating_add(2);
    let key_values: KeyValuePairs = honest
        .key_values()
        .iter()
        .filter(|(k, _)| k.as_ref() != b"\x10\x50")
        .map(|(k, v)| (k.as_ref().into(), v.as_ref().into()))
        .collect();
    let forged = rebuild_range_proof::<H>(honest.start_proof().as_ref(), end, key_values);

    let result = verify_range_proof(first, last, &root_hash, H::ALGORITHM, &forged);
    assert!(
        matches!(
            result,
            Err(crate::api::Error::ProofError(
                ProofError::UnexpectedParentPrefixLength
            ))
        ),
        "relabelled out-of-range terminal must be rejected, got: {result:?}"
    );
}

/// An end proof whose terminal lies past the last pair, with an empty value
/// placed on its root branch, which has none. Under the Ethereum scheme an empty
/// value hashes the same as no value, so only the shape check can refuse it.
#[hash_mode]
#[test]
fn test_empty_value_in_out_of_range_end_proof_rejected<H: HashMode>() {
    let items: &[(&[u8], &[u8])] = &[(b"\x05", b"a"), (b"\x10\x50", b"z")];
    let merkle = init_merkle::<H, _, _, _>(items.iter().copied());
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let first = Some(b"\x05".as_slice());
    let last = Some(b"\x10\x30".as_slice());
    let honest = merkle.range_proof(first, last, None).unwrap();

    let mut end = honest.end_proof().as_ref().to_vec();
    let root = end.first_mut().unwrap();
    assert!(root.value_digest.is_none());
    root.value_digest = Some(ValueDigest::Value(Box::default()));
    let key_values: KeyValuePairs = honest
        .key_values()
        .iter()
        .map(|(k, v)| (k.as_ref().into(), v.as_ref().into()))
        .collect();
    let forged = rebuild_range_proof::<H>(honest.start_proof().as_ref(), end, key_values);

    let result = verify_range_proof(first, last, &root_hash, H::ALGORITHM, &forged);
    if H::ALGORITHM.is_ethereum() {
        assert!(
            matches!(
                result,
                Err(crate::api::Error::ProofError(ProofError::EmptyValue))
            ),
            "empty value in the end proof must be rejected, got: {result:?}"
        );
    } else {
        assert!(
            result.is_err(),
            "the value changes the root hash under merkledb, got: {result:?}"
        );
    }
}

/// With no end key and no key-value pairs, nothing walks the end proof. Under
/// the Ethereum scheme, the shape check rejects an empty value there.
#[test]
fn test_empty_value_in_end_proof_without_end_key_rejected_ethhash() {
    let items: &[(&[u8], &[u8])] = &[(b"\x05", b"a"), (b"\x10\x50", b"y"), (b"\x10\x60", b"z")];
    let merkle = init_merkle::<EthHash, _, _, _>(items.iter().copied());
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let first = Some(b"\x20".as_slice());
    let honest = merkle.range_proof(first, None, None).unwrap();
    assert_eq!(honest.key_values(), []);

    // A proof of `0x10 0x60` holds the value-less branch at `0x10`.
    let mut end = merkle.prove(b"\x10\x60").unwrap().as_ref().to_vec();
    let branch = end.iter_mut().find(|node| node.key.len() == 2).unwrap();
    assert!(branch.value_digest.is_none());
    branch.value_digest = Some(ValueDigest::Value(Box::default()));
    let forged = rebuild_range_proof::<EthHash>(honest.start_proof().as_ref(), end, Vec::new());

    let result = verify_range_proof(
        first,
        None::<&[u8]>,
        &root_hash,
        EthHash::ALGORITHM,
        &forged,
    );
    assert!(
        matches!(
            result,
            Err(crate::api::Error::ProofError(ProofError::EmptyValue))
        ),
        "empty value in the end proof must be rejected, got: {result:?}"
    );
}

/// Simulates a syncer that fetches one key per range proof, starting from no
/// start key and resuming wherever [`find_next_key_after_range_proof`] says,
/// and checks that it retrieves every key up to the end bound once, in order.
///
/// [`find_next_key_after_range_proof`]: crate::find_next_key_after_range_proof
#[firewood_macros::hash_mode]
#[test]
fn test_range_proof_walk_resumes_after_last_proven_key<H: HashMode>() {
    use std::num::NonZeroUsize;

    use crate::find_next_key_after_range_proof;
    use crate::proofs::lex_successor;
    use crate::verify_range_proof_structure;

    let keys: [&[u8]; 6] = [b"a", b"a\0", b"a\0\0", b"ab", b"b", b"c"];
    let end_key: &[u8] = b"b";
    let store: NodeStore<Committed, MemStore, H> = NodeStore::new_empty_committed(
        Arc::new(MemStore::new(Vec::new())),
        DeletedNodeTracking::Enabled,
    );
    let mut proposal = Merkle::from(store).fork().unwrap();
    for key in keys {
        proposal.insert(key, b"v".as_slice().into()).unwrap();
    }
    let merkle = proposal.hash();
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let limit_one = NonZeroUsize::new(1);
    let expected: Vec<Box<[u8]>> = keys
        .iter()
        .filter(|&&key| key <= end_key)
        .map(|&key| Box::from(key))
        .collect();

    let mut start_key: Option<Box<[u8]>> = None;
    let mut fetched: Vec<Box<[u8]>> = Vec::new();
    for _ in 0..expected.len() {
        let proof = merkle
            .range_proof(start_key.as_deref(), Some(end_key), limit_one)
            .unwrap();
        let ctx = verify_range_proof_structure(
            &proof,
            root_hash.clone(),
            start_key.as_deref(),
            Some(end_key),
            H::ALGORITHM,
            limit_one,
        )
        .unwrap();
        fetched.extend(proof.key_values().iter().map(|(key, _)| key.clone()));

        let (last_key, _) = proof.key_values().last().unwrap();
        start_key =
            find_next_key_after_range_proof(&proof, &ctx)
                .unwrap()
                .map(|(next_start, next_end)| {
                    assert_eq!(next_start, lex_successor(last_key));
                    assert_eq!(next_end.as_deref(), Some(end_key));
                    next_start
                });
    }

    assert_eq!(fetched, expected, "keys missing, repeated or out of order");
    assert_eq!(start_key, None, "the sync continues past the end bound");
}

/// A trie as deep as the key-length bound allows survives a default stack.
///
/// The key-length bound exists to cap trie depth, because the walks that build
/// and hash a trie during proof verification run once per level and a peer's
/// keys decide how many levels there are. The bound is only worth its number if
/// the deepest key it still admits is one the code survives, so this builds
/// exactly that trie and proves the whole generate-and-verify round trip
/// completes.
#[hash_mode]
#[test]
fn test_max_bounded_depth_survives_default_stack<H: HashMode>() {
    spawn_on_stack(DEFAULT_THREAD_STACK, || {
        let mut items: KeyValuePairs = prefix_chain_keys(MAX_KEY_BYTES, 0x11)
            .into_iter()
            .map(|key| (key.into_boxed_slice(), Box::from(b"v".as_slice())))
            .collect();
        items.sort_unstable();
        let merkle = init_merkle::<H, _, _, _>(items);
        let root_hash = merkle.nodestore().root_hash().unwrap();
        let proof = merkle.range_proof(None, None, None).unwrap();
        verify_range_proof(
            None::<&[u8]>,
            None::<&[u8]>,
            &root_hash,
            H::ALGORITHM,
            &proof,
        )
        .unwrap();
    });
}

/// Paging past the byte budget fetches every key once, in order.
#[hash_mode]
#[test_case(None, None ; "no limit")]
#[test_case(Some(128), None ; "limit covers every key")]
#[test_case(None, Some(100) ; "end key")]
fn test_range_proof_stops_at_byte_budget<H: HashMode>(limit: Option<usize>, end: Option<u8>) {
    use crate::find_next_key_after_range_proof;
    use crate::verify_range_proof_structure;

    // 8 MiB of values (128 of 64 KiB), more than one proof body can hold.
    const KEYS: u8 = 128;
    // Two proofs cover the range, so a walk that stops advancing fails fast.
    const MAX_ROUNDS: usize = 4;
    let limit = limit.and_then(NonZeroUsize::new);
    let end_key: Option<Box<[u8]>> = end.map(|k| Box::from([k].as_slice()));
    let merkle = init_merkle::<H, _, _, _>((0..KEYS).map(|k| ([k], vec![k; 64 * 1024])));
    let root_hash = merkle.nodestore().root_hash().unwrap();

    let mut start_key: Option<Box<[u8]>> = None;
    let mut fetched: Vec<Box<[u8]>> = Vec::new();
    let mut rounds = 0usize;
    loop {
        rounds = rounds.saturating_add(1);
        assert!(rounds <= MAX_ROUNDS, "the walk did not converge");
        let proof = merkle
            .range_proof(start_key.as_deref(), end_key.as_deref(), limit)
            .unwrap();
        proof.write_to_vec(&mut Vec::new()).unwrap();
        let ctx = verify_range_proof_structure(
            &proof,
            root_hash.clone(),
            start_key.as_deref(),
            end_key.as_deref(),
            H::ALGORITHM,
            limit,
        )
        .unwrap();
        fetched.extend(proof.key_values().iter().map(|(key, _)| key.clone()));
        start_key = find_next_key_after_range_proof(&proof, &ctx)
            .unwrap()
            .map(|(next_start, _)| next_start);
        if start_key.is_none() {
            break;
        }
    }

    let last = end.unwrap_or(KEYS - 1);
    let expected: Vec<Box<[u8]>> = (0..=last).map(|k| Box::from([k].as_slice())).collect();
    assert_eq!(fetched, expected, "keys missing, repeated or out of order");
    assert!(
        rounds > 1,
        "a request for more than the budget must be split"
    );
}

/// For every truncated proof over a trie with branch values and mid-byte
/// branches, the remaining subtrees list, in key order, disjoint non-empty
/// subtrees that hold every key after the proven right edge up to the
/// requested end exactly once. Only the last may hold no key in that range.
#[hash_mode]
#[test]
fn test_remaining_subtrees_cover_unfetched_keys<H: HashMode>() {
    use crate::proofs::range::remaining_subtrees_after_range_proof;
    use crate::verify_range_proof_structure;

    let keys: [&[u8]; 12] = [
        b"\x01",
        b"\x01\x00",
        b"\x01\x10",
        b"\x01\x11",
        b"\x01\x12\x34",
        b"\x02",
        b"\x20",
        b"\x21",
        b"\x30\x00",
        b"\x30\x01",
        b"\x3f",
        b"\xf0",
    ];
    let merkle = init_merkle::<H, _, _, _>(keys.iter().map(|k| (*k, b"v".as_slice())));
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let nibbles = |key: &[u8]| NibblesIterator::new(key).collect::<Vec<u8>>();
    let under = |key: &[u8], prefix: &PathBuf| {
        nibbles(key).starts_with(&prefix.iter().map(|c| c.as_u8()).collect::<Vec<_>>())
    };

    let absent_ends: [&[u8]; 5] = [b"\x00", b"\x01\x13", b"\x25", b"\x30", b"\xff"];
    let ends = keys
        .iter()
        .chain(&absent_ends)
        .map(|&k| Some(k))
        .chain([None]);
    let limits = (NonZeroUsize::MIN..=NonZeroUsize::new(keys.len() + 1).unwrap())
        .map(Some)
        .chain([None]);
    let pairs = [None, Some(b"\x01\x10".as_slice())]
        .into_iter()
        .flat_map(|start| ends.clone().map(move |end| (start, end)))
        .filter(|(start, end)| start.zip(*end).is_none_or(|(s, e)| s <= e));
    for (start_key, end_key) in pairs {
        for limit in limits.clone() {
            let proof = merkle.range_proof(start_key, end_key, limit).unwrap();
            let ctx = verify_range_proof_structure(
                &proof,
                root_hash.clone(),
                start_key,
                end_key,
                H::ALGORITHM,
                limit,
            )
            .unwrap();
            let subtrees = remaining_subtrees_after_range_proof(&proof, &ctx).unwrap();
            let unfetched: Vec<&[u8]> = keys
                .iter()
                .copied()
                .filter(|&k| ctx.right_edge_key().is_some_and(|edge| k > edge))
                .filter(|&k| end_key.is_none_or(|end| k <= end))
                .collect();
            let context = format!(
                "start {start_key:?}, end {end_key:?}, limit {limit:?}, subtrees {subtrees:?}"
            );

            if ctx.right_edge_key() == end_key {
                assert!(subtrees.is_empty(), "proof covers the request: {context}");
            }
            assert!(subtrees.is_sorted(), "{context}");
            for key in &unfetched {
                let holders = subtrees.iter().filter(|p| under(key, p)).count();
                assert_eq!(holders, 1, "{key:?} in {holders} subtrees: {context}");
            }
            for prefix in &subtrees {
                assert!(
                    keys.iter().any(|k| under(k, prefix)),
                    "empty {prefix:?}: {context}"
                );
            }
            for prefix in subtrees.split_last().map_or(&[][..], |(_, init)| init) {
                assert!(
                    unfetched.iter().any(|k| under(k, prefix)),
                    "{prefix:?} holds nothing unfetched: {context}"
                );
            }
        }
    }
}

/// An end proof whose terminal sorts past the proven right edge lists the
/// terminal itself, since its own value is unfetched.
#[hash_mode]
#[test]
fn test_remaining_subtrees_include_out_of_range_terminal<H: HashMode>() {
    use crate::proofs::range::remaining_subtrees_after_range_proof;
    use crate::verify_range_proof_structure;

    let merkle = init_merkle::<H, _, _, _>(OUT_OF_RANGE_ITEMS.iter().copied());
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let proof = merkle
        .range_proof(Some(OUT_OF_RANGE_START), Some(OUT_OF_RANGE_END), None)
        .unwrap();
    let wider_end: &[u8] = b"\x30";
    let ctx = verify_range_proof_structure(
        &proof,
        root_hash,
        Some(OUT_OF_RANGE_START),
        Some(wider_end),
        H::ALGORITHM,
        None,
    )
    .unwrap();

    assert_eq!(ctx.right_edge_key(), Some(b"\x20\x00".as_slice()));
    assert_eq!(
        remaining_subtrees_after_range_proof(&proof, &ctx).unwrap(),
        [nibble_path(&[2, 5, 8, 0])]
    );
}

/// With no end key and no key-values there is nothing for an end proof to
/// anchor, so verification must refuse one. Otherwise a proof for a key below
/// the start, here `\x00`, marks every child to the right of its path outside
/// the range and takes their hashes from the proof, hiding `\x12\x10`, which
/// lies in `[\x12\x00, +inf)`.
#[hash_mode]
#[test]
fn test_unanchored_end_proof_with_no_key_values_is_rejected<H: HashMode>() {
    let merkle = init_merkle::<H, _, _, _>([
        (b"\x00".as_slice(), b"v0".as_slice()),
        (b"\x12", b"v1"),
        (b"\x12\x10", b"v2"),
    ]);
    let root_hash = merkle.nodestore().root_hash().unwrap();
    let start_key: &[u8] = b"\x12\x00";

    let proof: RangeProof<Box<[u8]>, Box<[u8]>, _> = RangeProof::new(
        merkle.prove(start_key).unwrap(),
        merkle.prove(b"\x00").unwrap(),
        Box::new([]),
        H::ALGORITHM,
    );

    let result = verify_range_proof(
        Some(start_key),
        None::<&[u8]>,
        &root_hash,
        H::ALGORITHM,
        &proof,
    );
    assert!(
        matches!(
            result,
            Err(Error::ProofError(ProofError::UnexpectedEndProof))
        ),
        "a range proof hiding `\\x12\\x10` must be rejected, got: {result:?}"
    );
}

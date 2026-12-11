// Copyright (C) 2026, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! Counts allocations while a range proof is verified. The counter sees every
//! thread, so this binary must hold only this one test.

#![expect(
    unsafe_code,
    reason = "a counting global allocator needs `unsafe impl GlobalAlloc`"
)]

use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use firewood::Proof;
use firewood::ProofError;
use firewood::ProofNode;
use firewood::api::Error;
use firewood::api::FrozenRangeProof;
use firewood::api::MAX_KEY_BYTES;
use firewood::verify_range_proof;
use firewood_storage::NodeHashAlgorithm;
use firewood_storage::TrieHash;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

struct CountingAllocator;

// SAFETY: `alloc` and `dealloc` forward to `System` with the same arguments.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `alloc` above, which got it from `System`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Nibbles in the chain of branches the long keys walk.
const CHAIN_NIBBLES: usize = 512;
/// Keys that walk the whole chain.
const LONG_KEYS: u16 = 256;
/// Allocations each key may cause. This is well above what verifying a key
/// needs, and far below one allocation per trie level.
const ALLOCATIONS_PER_KEY: usize = 32;

/// Verifying keys that walk a deep chain of branches allocates a few times per
/// key, not once per trie level per key.
#[test]
fn deep_keys_allocate_a_few_times_per_key() {
    let mut keys: Vec<Vec<u8>> = Vec::new();
    // A chain of 0xF nibbles with a branch at every nibble.
    for depth in 0..CHAIN_NIBBLES {
        let mut key = vec![0xff; depth / 2];
        key.push(if depth % 2 == 0 { 0x00 } else { 0xf0 });
        keys.push(key);
    }
    // Long keys that leave the chain at its bottom. They are `MAX_KEY_BYTES`
    // long, so the rest of each key is too long for a `Path` to hold inline.
    for i in 0..LONG_KEYS {
        let mut key = vec![0xff; CHAIN_NIBBLES / 2];
        key.extend_from_slice(&i.to_be_bytes());
        key.resize(MAX_KEY_BYTES, 0xaa);
        keys.push(key);
    }
    keys.sort();
    let key_count = keys.len();
    let proof = FrozenRangeProof::new(
        Proof::new(Box::<[ProofNode]>::default()),
        Proof::new(Box::<[ProofNode]>::default()),
        keys.into_iter()
            .map(|key| (key.into_boxed_slice(), Box::default()))
            .collect(),
        NodeHashAlgorithm::MerkleDB,
    );
    // Any root works: the inserts all run before the root hash is compared.
    let root_hash = TrieHash::from([0; 32]);

    let before = ALLOCATIONS.load(Ordering::Relaxed);
    let result = verify_range_proof(
        None::<&[u8]>,
        None::<&[u8]>,
        &root_hash,
        NodeHashAlgorithm::MerkleDB,
        &proof,
    );
    let allocations = ALLOCATIONS.load(Ordering::Relaxed).saturating_sub(before);

    assert!(
        matches!(
            result,
            Err(Error::ProofError(ProofError::UnexpectedHash { .. }))
        ),
        "every key must be inserted before the root hash check, got: {result:?}"
    );
    let limit = ALLOCATIONS_PER_KEY.saturating_mul(key_count);
    assert!(
        allocations <= limit,
        "{allocations} allocations for {key_count} keys, limit {limit}"
    );
}

// Copyright (C) 2026, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! Freeing proposals that are dropped without a commit.

use std::sync::Arc;

use firewood_macros::hash_mode;
use firewood_storage::EthHash;
use firewood_storage::HashMode;
use firewood_storage::MerkleDbHash;
use firewood_storage::rlp_encode_account;

use super::TestDb;
use crate::api::BatchOp;
use crate::api::Db as _;
use crate::api::DbView as _;
use crate::api::Proposal as _;

/// Puts a single account whose balance is `balance`. The key and value are
/// valid under both hash schemes.
fn batch(balance: u8) -> Vec<BatchOp<Vec<u8>, Vec<u8>>> {
    vec![BatchOp::Put {
        key: vec![0xAA; 32],
        value: rlp_encode_account(1, u64::from(balance), &[0; 32], &[1; 32]).into_vec(),
    }]
}

/// A proposal dropped without a commit is freed at once, with no commit
/// needed, and is no longer found by its hash.
#[hash_mode]
#[test]
fn dropped_proposal_is_freed<H: HashMode>() {
    let db = TestDb::<H>::new();

    let proposal = db.propose(batch(1)).unwrap();
    let hash = proposal.root_hash().expect("the trie is not empty");
    let nodestore = Arc::downgrade(&proposal.nodestore);
    drop(proposal);

    assert!(
        nodestore.upgrade().is_none(),
        "the dropped proposal is still held"
    );
    assert!(db.view(hash).is_err());
}

/// Proposing and dropping without committing keeps the proposal list from
/// growing.
#[hash_mode]
#[test]
fn propose_only_loop_does_not_grow_the_proposal_list<H: HashMode>() {
    let db = TestDb::<H>::new();

    for balance in 0..=200 {
        drop(db.propose(batch(balance)).unwrap());
    }

    // `add_proposal` removes the entries of dropped proposals whenever the
    // list is full, so it never grows past its first allocation.
    assert!(db.manager.proposal_entry_count() < 16);
}

/// A dropped proposal stays findable by its hash while a view of it is held.
#[hash_mode]
#[test]
fn dropped_proposal_is_found_while_a_view_holds_it<H: HashMode>() {
    let db = TestDb::<H>::new();

    let proposal = db.propose(batch(1)).unwrap();
    let hash = proposal.root_hash().expect("the trie is not empty");
    let view = proposal.view();
    drop(proposal);

    assert!(db.view(hash.clone()).is_ok());
    drop(view);
    assert!(db.view(hash).is_err());
}

/// A child proposal still reads what its dropped parent wrote, and can be
/// found by its own hash.
#[hash_mode]
#[test]
fn child_reads_through_a_dropped_parent<H: HashMode>() {
    let db = TestDb::<H>::new();

    let parent_batch = batch(1);
    let BatchOp::Put { key, value } = &parent_batch[0] else {
        unreachable!("batch puts one account")
    };
    let (key, value) = (key.clone(), value.clone());
    let parent = db.propose(parent_batch).unwrap();
    let child = parent
        .propose(vec![BatchOp::Put {
            key: vec![0xBB; 32],
            value: value.clone(),
        }])
        .unwrap();
    let child_hash = child.root_hash().expect("the trie is not empty");
    let stored = parent
        .val(&key)
        .unwrap()
        .expect("the parent holds the account");
    drop(parent);

    assert_eq!(child.val(&key).unwrap(), Some(stored));
    assert_eq!(
        db.view(child_hash.clone()).unwrap().root_hash(),
        Some(child_hash)
    );
}

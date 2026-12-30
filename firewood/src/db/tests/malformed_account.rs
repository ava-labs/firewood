// Copyright (C) 2026, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! Under the Ethereum hash scheme, the root hash covers the keys below a 32-byte
//! key only through the storage root in that key's value. The value must
//! therefore be an account.

use firewood_macros::hash_mode;
use firewood_storage::EthHash;
use firewood_storage::HashMode;
use firewood_storage::MerkleDbHash;
use firewood_storage::NodeHashAlgorithm;
use test_case::test_case;
use test_case::test_matrix;

use super::TestDb;
use super::rebase_account::account;
use crate::ChangeProof;
use crate::ProofError;
use crate::RangeProof;
use crate::api::BatchOp;
use crate::api::Db as _;
use crate::api::DbView as _;
use crate::api::Error;
use crate::api::FrozenChangeProof;
use crate::api::FrozenRangeProof;
use crate::api::HashKey;
use crate::api::Proposal as _;
use crate::api::Reconstructible as _;
use crate::db::DbConfig;
use crate::db::UseParallel;
use crate::merkle::verify_range_proof;

type Op = BatchOp<Vec<u8>, Vec<u8>>;

const ACCOUNT_KEY: [u8; 32] = [0x42; 32];
const NOT_AN_ACCOUNT: &[u8] = b"not an account";

fn put(key: &[u8], value: &[u8]) -> Op {
    BatchOp::Put {
        key: key.to_vec(),
        value: value.to_vec(),
    }
}

fn put_account() -> Op {
    put(&ACCOUNT_KEY, &account(1))
}

fn put_malformed() -> Op {
    put(&ACCOUNT_KEY, NOT_AN_ACCOUNT)
}

fn slot_key(slot: u8) -> Vec<u8> {
    [ACCOUNT_KEY, [slot; 32]].concat()
}

fn put_slot(slot: u8) -> Op {
    put(&slot_key(slot), b"slot")
}

fn delete_slot(slot: u8) -> Op {
    BatchOp::Delete {
        key: slot_key(slot),
    }
}

fn delete_below(prefix: &[u8]) -> Op {
    BatchOp::DeleteRange {
        prefix: prefix.to_vec(),
    }
}

/// Puts a key that differs from the account key only in the last nibble. The
/// account node then has no partial path.
fn put_near() -> Op {
    let mut key = ACCOUNT_KEY;
    key[31] ^= 1;
    put(&key, b"near")
}

/// Keys on both sides of the account.
fn neighbors() -> Vec<Op> {
    vec![put(&[0x41; 32], b"left"), put(&[0x43; 32], b"right")]
}

fn commit<H: HashMode>(db: &TestDb<H>, batch: Vec<Op>) -> HashKey {
    db.propose(batch).unwrap().commit().unwrap();
    db.root_hash().unwrap()
}

fn is_malformed_account<T>(result: &Result<T, Error>) -> bool {
    matches!(result, Err(Error::MalformedAccountValue { key }) if **key == ACCOUNT_KEY)
}

/// The ways to apply a batch.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Write {
    Serial,
    Parallel,
    OnProposal,
    Rebase,
    Reconstruct,
    ReconstructChain,
}

impl Write {
    const ALL: [Self; 6] = [
        Self::Serial,
        Self::Parallel,
        Self::OnProposal,
        Self::Rebase,
        Self::Reconstruct,
        Self::ReconstructChain,
    ];

    /// Applies `base` and then `batch` to a database that holds [`neighbors`].
    /// Returns the root hash, or the error from applying `batch`.
    fn apply<H: HashMode>(self, base: Vec<Op>, batch: Vec<Op>) -> Result<Option<HashKey>, Error> {
        let use_parallel = match self {
            Self::Parallel => UseParallel::Always,
            _ => UseParallel::Never,
        };
        let config = DbConfig::builder().use_parallel(use_parallel).build();
        let db = TestDb::<H>::new_with_config(config);
        let start = commit(&db, neighbors());
        match self {
            Self::Serial | Self::Parallel => {
                commit(&db, base);
                Ok(db.propose(batch)?.root_hash())
            }
            Self::OnProposal => {
                let parent = db.propose(base).unwrap();
                Ok(parent.propose(batch)?.root_hash())
            }
            Self::Rebase => {
                let winner = db.propose(base).unwrap();
                let proposal = db.propose(batch)?;
                winner.commit().unwrap();
                proposal.commit_with_rebase()
            }
            Self::Reconstruct => {
                let view = db.reconstructible_view(commit(&db, base)).unwrap();
                Ok(db.reconstruct_from_view(&view, batch)?.root_hash())
            }
            Self::ReconstructChain => {
                let view = db.reconstructible_view(start).unwrap();
                let first = db.reconstruct_from_view(&view, base).unwrap();
                Ok(first.reconstruct(batch)?.root_hash())
            }
        }
    }
}

/// The Ethereum hash scheme rejects every one of these batches. MerkleDB accepts
/// them, because its hash always covers the slots.
#[hash_mode]
#[test_case(vec![], vec![put_malformed(), put_slot(1)]; "value then slot")]
#[test_case(vec![], vec![put_slot(1), put_malformed()]; "slot then value")]
#[test_case(vec![], vec![delete_below(&[]), put_malformed(), put_slot(1)]; "account is the trie root")]
#[test_case(vec![], vec![put(&[[0x40; 32], [1; 32]].concat(), b"slot"), put_malformed(), put_slot(1)]; "after a slot of another account")]
#[test_case(vec![put_malformed()], vec![put_slot(1)]; "slot below a stored value")]
#[test_case(vec![put_malformed()], vec![put(&slot_key(1), &account(1))]; "slot that holds an account")]
#[test_case(vec![put_malformed()], vec![put(&[&ACCOUNT_KEY[..], &[1]].concat(), &account(1))]; "short key below a stored value")]
#[test_case(vec![put_slot(1)], vec![put_malformed()]; "value above a stored slot")]
#[test_case(vec![put_account(), put_slot(1), put_slot(2)], vec![put_malformed()]; "value replaces an account")]
#[test_case(vec![put_account(), put_slot(1), put_slot(2)], vec![put_malformed(), delete_slot(1)]; "one slot remains")]
#[test_case(vec![put_near()], vec![put(&ACCOUNT_KEY, &[0x03]), put_slot(1)]; "byte string")]
#[test_case(vec![put_near()], vec![put(&ACCOUNT_KEY, &[0xc0]), put_slot(1)]; "empty list")]
#[test_case(vec![put_near()], vec![put(&ACCOUNT_KEY, &[0xc2, 1, 2]), put_slot(1)]; "two fields")]
#[test_case(vec![put_near()], vec![put(&ACCOUNT_KEY, &[0xc3, 1, 2, 0xc0]), put_slot(1)]; "third field is a list")]
#[test_case(vec![put_near()], vec![put(&ACCOUNT_KEY, &[0xc3, 1, 2, 3, 4]), put_slot(1)]; "trailing byte")]
fn slots_below_a_non_account_value_follow_the_hash_scheme<H: HashMode>(
    base: Vec<Op>,
    batch: Vec<Op>,
) {
    for write in Write::ALL {
        let result = write.apply::<H>(base.clone(), batch.clone());
        if H::ALGORITHM.is_ethereum() {
            assert!(is_malformed_account(&result), "{write:?}: {result:?}");
        } else {
            assert!(result.is_ok(), "{write:?}: {result:?}");
        }
    }
}

/// Only the state after the whole batch counts. A value that is not an account is
/// allowed while there are no slots below it.
#[test_case(vec![], vec![put_account(), put_slot(1), put_slot(2)]; "account")]
#[test_case(vec![], vec![put_malformed()]; "value only")]
#[test_case(vec![], vec![put_slot(1), put_slot(2)]; "no value")]
#[test_case(vec![put_malformed()], vec![put_account(), put_slot(1)]; "value replaced before the slot")]
#[test_case(vec![put_malformed()], vec![put_slot(1), put_account()]; "value replaced after the slot")]
#[test_case(vec![put_account(), put_slot(1), put_slot(2)], vec![put_malformed(), delete_slot(1), delete_slot(2)]; "slots deleted")]
#[test_case(vec![put_account(), put_slot(1), put_slot(2)], vec![delete_below(&ACCOUNT_KEY), put_malformed()]; "account deleted")]
fn batches_without_slots_below_a_non_account_value_are_accepted(base: Vec<Op>, batch: Vec<Op>) {
    let expected = Write::Serial
        .apply::<EthHash>(base.clone(), batch.clone())
        .unwrap();
    for write in Write::ALL {
        // A rebase replays only what the proposal changed. Deleting a slot that
        // its parent does not have changes nothing, so the delete is lost.
        if write != Write::Rebase {
            let root = write.apply::<EthHash>(base.clone(), batch.clone());
            assert_eq!(root.unwrap(), expected, "{write:?}");
        }
    }
}

#[test_case(UseParallel::Never)]
#[test_case(UseParallel::Always)]
fn a_rejected_batch_leaves_the_database_usable(use_parallel: UseParallel) {
    let config = DbConfig::builder().use_parallel(use_parallel).build();
    let db = TestDb::<EthHash>::new_with_config(config);
    let root = commit(&db, neighbors());
    let result = db.propose(vec![put_malformed(), put_slot(1)]).map(drop);
    assert!(is_malformed_account(&result), "{result:?}");
    assert_eq!(db.root_hash(), Some(root));
    commit(&db, vec![put_account(), put_slot(1)]);
}

/// A peer cannot add a slot below a value that is not an account. The slot does
/// not change the root hash, so comparing root hashes would not catch it.
#[test]
fn change_proof_adding_a_slot_below_a_non_account_value_is_rejected() {
    let source = TestDb::<EthHash>::new();
    let start = commit(&source, neighbors());
    let end = commit(&source, vec![put_malformed(), put(&[0x44; 32], b"last")]);
    let honest = source
        .change_proof(start, end.clone(), None, None, None)
        .unwrap();

    let target = TestDb::<EthHash>::new();
    commit(&target, neighbors());
    target
        .verify_change_proof(&honest, end.clone(), None, None, None)
        .expect("the honest proof verifies");

    let mut ops = honest.batch_ops().to_vec();
    ops.insert(
        1,
        BatchOp::Put {
            key: slot_key(1).into(),
            value: b"forged".as_slice().into(),
        },
    );
    let forged: FrozenChangeProof = ChangeProof::new(
        honest.start_proof().clone(),
        honest.end_proof().clone(),
        ops.into(),
        NodeHashAlgorithm::Ethereum,
    );
    let result = target
        .verify_change_proof(&forged, end, None, None, None)
        .map(drop);
    assert!(is_malformed_account(&result), "{result:?}");
}

/// The same for a range proof, with and without boundary proofs. The slots differ
/// in their first nibble, so each is a separate child of the account node.
#[test_matrix(
    [(None, None), (Some([0x40; 32]), Some([0x50; 32])), (Some(ACCOUNT_KEY), Some([0x43; 32]))],
    [&[0x10], &[0x10, 0x20]]
)]
fn range_proof_adding_slots_below_a_non_account_value_is_rejected(
    (first, last): (Option<[u8; 32]>, Option<[u8; 32]>),
    slots: &[u8],
) {
    let db = TestDb::<EthHash>::new();
    commit(&db, neighbors());
    let root = commit(&db, vec![put_malformed()]);
    let honest: FrozenRangeProof = db
        .revision(root.clone())
        .unwrap()
        .range_proof(first, last, None)
        .unwrap();
    let verify = |proof: &FrozenRangeProof| {
        verify_range_proof(first, last, &root, NodeHashAlgorithm::Ethereum, proof).map(drop)
    };
    verify(&honest).expect("the honest proof verifies");

    let mut key_values = honest.key_values().to_vec();
    key_values.extend(
        slots
            .iter()
            .map(|slot| (slot_key(*slot).into(), b"forged".as_slice().into())),
    );
    key_values.sort();
    let forged = RangeProof::new(
        honest.start_proof().clone(),
        honest.end_proof().clone(),
        key_values.into(),
        NodeHashAlgorithm::Ethereum,
    );
    let result = verify(&forged);
    assert!(
        matches!(
            result,
            Err(Error::ProofError(ProofError::MalformedAccountValue))
        ),
        "{result:?}"
    );
}

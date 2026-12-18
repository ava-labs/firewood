// Copyright (C) 2026, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! A reconstructed view hashes lazily, so the nodes a reconstruction changed
//! have no hash until something asks for its root hash. Proofs from the view
//! must verify against that root whether or not it was asked for first.

use firewood_macros::hash_mode;
use firewood_storage::EthHash;
use firewood_storage::HashMode;
use firewood_storage::MerkleDbHash;

use super::TestDb;
use crate::api::BatchOp;
use crate::api::Db as _;
use crate::api::DbView as _;
use crate::api::Proposal as _;
use crate::api::Reconstructible as _;
use crate::db::ReconstructedView;
use crate::merkle::verify_range_proof;

type Op = BatchOp<Vec<u8>, Vec<u8>>;

const ACCOUNT: [u8; 32] = [0x10; 32];

/// An account RLP with a zero storageRoot, the way avalanchego writes
/// accounts. Under ethhash Firewood fills in the real root when it hashes.
fn account(nonce: u64) -> Vec<u8> {
    // [nonce, balance, storageRoot, codeHash]
    let mut rlp = rlp::RlpStream::new_list(4);
    rlp.append(&nonce);
    rlp.append(&nonce);
    rlp.append(&[0u8; 32].as_slice());
    rlp.append(&[0x22u8; 32].as_slice());
    rlp.out().to_vec()
}

fn slot(i: u8) -> [u8; 32] {
    [i; 32]
}

fn slot_key(i: u8) -> Vec<u8> {
    [ACCOUNT, slot(i)].concat()
}

fn put(key: Vec<u8>, value: Vec<u8>) -> Op {
    BatchOp::Put { key, value }
}

/// The committed state, holding the account and one storage slot.
fn base() -> Vec<Op> {
    vec![
        put(ACCOUNT.to_vec(), account(1)),
        put(slot_key(0xaa), vec![5]),
    ]
}

/// Updates the account and adds a second slot, so the account node and the
/// storage subtree under it change.
fn update(nonce: u64, new_slot: u8) -> Vec<Op> {
    vec![
        put(ACCOUNT.to_vec(), account(nonce)),
        put(slot_key(new_slot), vec![new_slot]),
    ]
}

fn committed_base<H: HashMode>() -> TestDb<H> {
    let db = TestDb::<H>::new();
    db.propose(base()).unwrap().commit().unwrap();
    db
}

fn reconstruct<H: HashMode>(db: &TestDb<H>, batch: Vec<Op>) -> ReconstructedView<'_> {
    let root = db.root_hash().unwrap();
    let base = db.reconstructible_view(root).unwrap();
    db.reconstruct_from_view(&base, batch).unwrap()
}

#[hash_mode]
#[test]
fn single_key_proof_from_an_unhashed_reconstruction_verifies<H: HashMode>() {
    let db = committed_base::<H>();
    let recon = reconstruct(&db, update(2, 0x55));

    let proof = recon.single_key_proof(slot_key(0x55)).unwrap();
    let root = recon.root_hash().unwrap();
    proof
        .verify(slot_key(0x55), Some([0x55u8]), &root, H::ALGORITHM)
        .expect("a single-key proof verifies against the view's root");
}

#[hash_mode]
#[test]
fn range_proof_from_an_unhashed_reconstruction_verifies<H: HashMode>() {
    let db = committed_base::<H>();
    let recon = reconstruct(&db, update(2, 0x55));

    let (first, last) = (slot_key(0x00), slot_key(0xff));
    let proof = recon.range_proof(Some(&first), Some(&last), None).unwrap();
    let root = recon.root_hash().unwrap();
    let proven = verify_range_proof(Some(&first), Some(&last), &root, H::ALGORITHM, &proof)
        .expect("a range proof verifies against the view's root");
    assert_eq!(proven.end.as_deref(), Some(last.as_slice()));
}

/// The second step of a chain starts from an unhashed reconstruction and is
/// itself unhashed.
#[hash_mode]
#[test]
fn single_key_proof_from_an_unhashed_reconstruction_chain_verifies<H: HashMode>() {
    let db = committed_base::<H>();
    let recon = reconstruct(&db, update(2, 0x55))
        .reconstruct(update(3, 0x66))
        .unwrap();

    let proof = recon.single_key_proof(slot_key(0x66)).unwrap();
    let root = recon.root_hash().unwrap();
    proof
        .verify(slot_key(0x66), Some([0x66u8]), &root, H::ALGORITHM)
        .expect("a single-key proof verifies against the view's root");
}

/// `eth_get_proof` on a reconstruction returns what it returns on a proposal
/// holding the same state, including the storage root it reads from the
/// account.
#[test]
fn eth_get_proof_from_an_unhashed_reconstruction_matches_a_proposal() {
    let db = committed_base::<EthHash>();
    let slots = [slot(0xaa), slot(0x55)];

    let proposal = db.propose(update(2, 0x55)).unwrap();
    let want = crate::eth_get_proof(&proposal, &ACCOUNT, &slots).unwrap();

    let recon = reconstruct(&db, update(2, 0x55));
    let got = crate::eth_get_proof(&recon, &ACCOUNT, &slots).unwrap();

    assert_eq!(recon.root_hash(), proposal.root_hash());
    assert_eq!(got, want);
}

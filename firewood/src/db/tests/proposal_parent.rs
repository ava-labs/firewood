// Copyright (C) 2026, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! A proposal shares the nodes it did not change with its committed parent,
//! so it has to keep that parent from being reaped for as long as it can be
//! read. Each test commits enough revisions to reap the parent and the
//! revision after it, which is when the shared nodes would go back on the
//! free list and be reused.

use firewood_macros::hash_mode;
use firewood_storage::EthHash;
use firewood_storage::HashMode;
use firewood_storage::MerkleDbHash;
use firewood_storage::TrieHash;

use super::TestDb;
use crate::api::ArcDynDbView;
use crate::api::BatchOp;
use crate::api::Db as _;
use crate::api::DbView as _;
use crate::api::Proposal as _;
use crate::db::DbConfig;
use crate::manager::RevisionManagerConfig;

type Op = BatchOp<Vec<u8>, Vec<u8>>;

const MAX_REVISIONS: usize = 4;

/// Enough commits to reap a proposal's parent and the revision after it.
const ROUNDS: u8 = 2 * MAX_REVISIONS as u8;

/// A 32-byte key, valid under both hash schemes.
fn key(i: u8) -> Vec<u8> {
    let mut key = vec![0u8; 32];
    key[0] = i;
    key[1] = i.wrapping_mul(37);
    key
}

/// Root of an empty storage trie. Under ethhash the stored account value
/// carries the real storage root, so the expected values use it too.
const EMPTY_STORAGE_ROOT: &str = "56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421";

/// A well-formed account under ethhash whose nonce records the round that
/// wrote it.
fn value(i: u8, round: u8) -> Vec<u8> {
    // [nonce, balance, storageRoot, codeHash]
    let mut rlp = rlp::RlpStream::new_list(4);
    rlp.append(&u64::from(round));
    rlp.append(&u64::from(i));
    rlp.append(&hex::decode(EMPTY_STORAGE_ROOT).unwrap().as_slice());
    rlp.append(&[i; 32].as_slice());
    rlp.out().to_vec()
}

/// Rewrites every seeded key, so each commit replaces most of the trie.
fn rewrite_all(round: u8) -> Vec<Op> {
    (0..=u8::MAX)
        .map(|i| BatchOp::Put {
            key: key(i),
            value: value(i, round),
        })
        .collect()
}

/// A key outside the seeded set, written by the proposals under test.
fn extra(tag: u8) -> Vec<u8> {
    let mut key = vec![0xffu8; 32];
    key[31] = tag;
    key
}

fn put_extra(tag: u8) -> Vec<Op> {
    vec![BatchOp::Put {
        key: extra(tag),
        value: value(tag, 0),
    }]
}

fn seeded<H: HashMode>() -> TestDb<H> {
    let cfg = DbConfig::builder()
        .manager(
            RevisionManagerConfig::builder()
                .max_revisions(MAX_REVISIONS)
                .build(),
        )
        .build();
    let db = TestDb::<H>::new_with_config(cfg);
    db.propose(rewrite_all(0)).unwrap().commit().unwrap();
    db
}

fn commit_rounds<H: HashMode>(db: &TestDb<H>) {
    for round in 1..=ROUNDS {
        db.propose(rewrite_all(round)).unwrap().commit().unwrap();
    }
    db.manager.wait_persisted();
}

/// Asserts that every seeded key reads back as round 0 wrote it.
fn assert_seed(val: impl Fn(&[u8]) -> Option<Vec<u8>>) {
    for i in 0..=u8::MAX {
        assert_eq!(val(&key(i)), Some(value(i, 0)), "seeded key {i}");
    }
}

#[hash_mode]
#[test]
fn proposal_reads_its_parent_after_the_parent_is_reaped<H: HashMode>() {
    let db = seeded::<H>();
    let proposal = db.propose(put_extra(1)).unwrap();

    commit_rounds(&db);

    assert_seed(|k| proposal.val(k).unwrap().map(|v| v.to_vec()));
    assert_eq!(
        proposal.val(extra(1)).unwrap().as_deref(),
        Some(value(1, 0).as_slice())
    );
}

#[hash_mode]
#[test]
fn view_of_a_proposal_reads_its_parent_after_the_proposal_is_dropped<H: HashMode>() {
    let db = seeded::<H>();
    let proposal = db.propose(put_extra(1)).unwrap();
    let view = db.view(proposal.root_hash().unwrap()).unwrap();
    drop(proposal);

    commit_rounds(&db);

    assert_seed(|k| view.val(k).unwrap().map(|v| v.to_vec()));
}

#[hash_mode]
#[test]
fn child_proposal_reads_its_parents_after_they_are_dropped<H: HashMode>() {
    let db = seeded::<H>();
    let parent = db.propose(put_extra(1)).unwrap();
    let child = parent.propose(put_extra(2)).unwrap();
    drop(parent);

    commit_rounds(&db);

    assert_seed(|k| child.val(k).unwrap().map(|v| v.to_vec()));
    assert_eq!(
        child.val(extra(1)).unwrap().as_deref(),
        Some(value(1, 0).as_slice())
    );
    assert_eq!(
        child.val(extra(2)).unwrap().as_deref(),
        Some(value(2, 0).as_slice())
    );
}

#[hash_mode]
#[test]
fn reparented_child_reads_after_the_new_parent_is_reaped<H: HashMode>() {
    let db = seeded::<H>();
    let parent = db.propose(put_extra(1)).unwrap();
    let child = parent.propose(put_extra(2)).unwrap();
    parent.commit().unwrap();

    commit_rounds(&db);

    assert_seed(|k| child.val(k).unwrap().map(|v| v.to_vec()));
    assert_eq!(
        child.val(extra(1)).unwrap().as_deref(),
        Some(value(1, 0).as_slice())
    );
    assert_eq!(
        child.val(extra(2)).unwrap().as_deref(),
        Some(value(2, 0).as_slice())
    );
}

/// The trivial commit path returns the latest revision instead of a new one,
/// and the child is reparented onto it.
#[hash_mode]
#[test]
fn child_of_a_trivially_committed_proposal_reads_after_reaping<H: HashMode>() {
    let db = seeded::<H>();
    let parent = db.propose(rewrite_all(0)).unwrap();
    assert_eq!(
        parent.root_hash(),
        db.root_hash(),
        "precondition: the parent must take the trivial commit path"
    );
    let child = parent.propose(put_extra(2)).unwrap();
    parent.commit().unwrap();

    commit_rounds(&db);

    assert_seed(|k| child.val(k).unwrap().map(|v| v.to_vec()));
    assert_eq!(
        child.val(extra(2)).unwrap().as_deref(),
        Some(value(2, 0).as_slice())
    );
}

/// A proposal built on an older revision holds that revision, not the latest.
#[hash_mode]
#[test]
fn proposal_on_an_older_revision_reads_it_after_reaping<H: HashMode>() {
    let db = seeded::<H>();
    let old_hash = db.root_hash().unwrap();
    db.propose(put_extra(3)).unwrap().commit().unwrap();

    let old = db.revision(old_hash).unwrap();
    let proposal = db
        .merge_key_value_range_with_parent(
            Some(extra(1)),
            Some(extra(1)),
            [(extra(1), value(1, 0))],
            &old,
        )
        .unwrap();
    drop(old);

    commit_rounds(&db);

    assert_seed(|k| proposal.val(k).unwrap().map(|v| v.to_vec()));
    assert_eq!(
        proposal.val(extra(1)).unwrap().as_deref(),
        Some(value(1, 0).as_slice())
    );
    assert_eq!(proposal.val(extra(3)).unwrap(), None);
}

#[hash_mode]
#[test]
fn commit_with_rebase_after_the_parent_would_be_reaped<H: HashMode>() {
    let db = seeded::<H>();
    let proposal = db.propose(put_extra(1)).unwrap();

    commit_rounds(&db);
    proposal.commit_with_rebase().unwrap();

    let latest = db.revision(db.root_hash().unwrap()).unwrap();
    for i in 0..=u8::MAX {
        assert_eq!(
            latest.val(key(i)).unwrap().as_deref(),
            Some(value(i, ROUNDS).as_slice()),
            "seeded key {i}"
        );
    }
    assert_eq!(
        latest.val(extra(1)).unwrap().as_deref(),
        Some(value(1, 0).as_slice())
    );
}

#[hash_mode]
#[test]
fn reaping_resumes_once_the_proposal_is_dropped<H: HashMode>() {
    let db = seeded::<H>();
    let proposal = db.propose(put_extra(1)).unwrap();

    commit_rounds(&db);
    assert!(
        db.manager.in_memory_revision_count() > MAX_REVISIONS,
        "precondition: the open proposal must hold reaping"
    );

    drop(proposal);
    // The manager drops its own reference to an abandoned proposal after the
    // next commit, so the one after that reaps.
    for tag in [10, 11] {
        db.propose(put_extra(tag)).unwrap().commit().unwrap();
    }
    assert!(db.manager.in_memory_revision_count() <= MAX_REVISIONS);
}

/// Root hash of a fresh database holding the seeded keys and `extras`.
fn expected_root<H: HashMode>(extras: &[u8]) -> TrieHash {
    let db = TestDb::<H>::new();
    let mut batch = rewrite_all(0);
    batch.extend(extras.iter().flat_map(|&tag| put_extra(tag)));
    db.propose(batch).unwrap().commit().unwrap();
    db.root_hash().expect("the trie is not empty")
}

/// Asserts that `view` holds the seeded keys and exactly `extras` besides,
/// and hashes like a database written from scratch with the same contents.
fn assert_seed_and_extras<H: HashMode>(view: &ArcDynDbView, extras: &[u8]) {
    assert_seed(|k| view.val(k).unwrap().map(|v| v.to_vec()));
    for tag in 0..=u8::MAX {
        let expected = extras.contains(&tag).then(|| value(tag, 0));
        assert_eq!(
            view.val(&extra(tag)).unwrap().map(|v| v.to_vec()),
            expected,
            "extra key {tag}"
        );
    }
    assert_eq!(view.root_hash(), Some(expected_root::<H>(extras)));
}

#[hash_mode]
#[test]
fn reconstruction_from_a_proposal_reads_after_its_parent_is_reaped<H: HashMode>() {
    let db = seeded::<H>();
    let proposal = db.propose(put_extra(1)).unwrap();
    let source = db
        .reconstructible_view(proposal.root_hash().unwrap())
        .unwrap();
    drop(proposal);

    commit_rounds(&db);

    let reconstructed = db.reconstruct_from_view(&source, put_extra(2)).unwrap();
    assert_seed_and_extras::<H>(&reconstructed.view(), &[1, 2]);
}

#[hash_mode]
#[test]
fn reconstruction_from_a_committed_proposal_reads_after_reaping<H: HashMode>() {
    let db = seeded::<H>();
    let proposal = db.propose(put_extra(1)).unwrap();
    let source = db
        .reconstructible_view(proposal.root_hash().unwrap())
        .unwrap();
    proposal.commit().unwrap();

    commit_rounds(&db);

    let reconstructed = db.reconstruct_from_view(&source, put_extra(2)).unwrap();
    assert_seed_and_extras::<H>(&reconstructed.view(), &[1, 2]);
}

#[hash_mode]
#[test]
fn reconstruction_from_a_child_proposal_reads_after_reaping<H: HashMode>() {
    let db = seeded::<H>();
    let parent = db.propose(put_extra(1)).unwrap();
    let child = parent.propose(put_extra(2)).unwrap();
    let source = db.reconstructible_view(child.root_hash().unwrap()).unwrap();
    drop(child);
    drop(parent);

    commit_rounds(&db);

    let reconstructed = db.reconstruct_from_view(&source, put_extra(3)).unwrap();
    assert_seed_and_extras::<H>(&reconstructed.view(), &[1, 2, 3]);
}

#[hash_mode]
#[test]
fn reconstruction_from_a_proposal_leaves_the_proposal_unchanged<H: HashMode>() {
    let db = seeded::<H>();
    let proposal = db.propose(put_extra(1)).unwrap();
    let source = db
        .reconstructible_view(proposal.root_hash().unwrap())
        .unwrap();

    let reconstructed = db.reconstruct_from_view(&source, put_extra(2)).unwrap();
    assert_seed_and_extras::<H>(&reconstructed.view(), &[1, 2]);

    assert_seed_and_extras::<H>(&source.view(), &[1]);
    proposal.commit().unwrap();
    assert_eq!(db.root_hash(), Some(expected_root::<H>(&[1])));
}

#[hash_mode]
#[test]
fn reconstruction_from_a_proposal_holds_reaping_until_dropped<H: HashMode>() {
    let db = seeded::<H>();
    let proposal = db.propose(put_extra(1)).unwrap();
    let source = db
        .reconstructible_view(proposal.root_hash().unwrap())
        .unwrap();
    let reconstructed = db.reconstruct_from_view(&source, put_extra(2)).unwrap();
    drop(proposal);
    drop(source);

    commit_rounds(&db);
    assert!(
        db.manager.in_memory_revision_count() > MAX_REVISIONS,
        "precondition: the reconstruction must hold reaping"
    );
    assert_seed_and_extras::<H>(&reconstructed.view(), &[1, 2]);

    drop(reconstructed);
    // The manager drops its own reference to an abandoned proposal after the
    // next commit, so the one after that reaps.
    for tag in [10, 11] {
        db.propose(put_extra(tag)).unwrap().commit().unwrap();
    }
    assert!(db.manager.in_memory_revision_count() <= MAX_REVISIONS);
}

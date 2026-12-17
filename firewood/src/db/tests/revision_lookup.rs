// Copyright (C) 2026, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! Looking up a committed revision by root hash after an older revision with
//! the same root hash expires.

use firewood_macros::hash_mode;
use firewood_storage::EthHash;
use firewood_storage::HashMode;
use firewood_storage::MerkleDbHash;

use super::TestDb;
use crate::api::BatchOp;
use crate::api::Db as _;
use crate::api::HashKey;
use crate::api::Proposal as _;
use crate::db::DbConfig;
use crate::manager::RevisionManagerConfig;

const MAX_REVISIONS: usize = 3;

fn db<H: HashMode>() -> TestDb<H> {
    TestDb::new_with_config(
        DbConfig::builder()
            .manager(
                RevisionManagerConfig::builder()
                    .max_revisions(MAX_REVISIONS)
                    .build(),
            )
            .build(),
    )
}

/// Commits a single account whose balance is `balance` and returns the new
/// root hash. The key and value are valid under both hash schemes.
fn commit<H: HashMode>(db: &TestDb<H>, balance: u8) -> HashKey {
    // [nonce, balance, storageRoot, codeHash]
    let mut rlp = rlp::RlpStream::new_list(4);
    rlp.append(&1u64);
    rlp.append(&u64::from(balance));
    rlp.append(&[0u8; 32].as_slice());
    rlp.append(&[1u8; 32].as_slice());
    let batch = vec![BatchOp::Put {
        key: vec![0xAA; 32],
        value: rlp.out().to_vec(),
    }];
    db.propose(batch).unwrap().commit().unwrap();
    db.root_hash().expect("the trie is not empty")
}

/// A revision that is still in memory is found by its hash after an older
/// revision with the same root hash expires.
#[hash_mode]
#[test]
fn repeated_root_is_found_after_its_older_copy_expires<H: HashMode>() {
    let db = db::<H>();

    let a = commit(&db, 1);
    commit(&db, 2);
    assert_eq!(commit(&db, 1), a, "the state should return to A");
    // Expires the first A. The second A is the newest revision but one.
    commit(&db, 3);
    assert_eq!(db.manager.in_memory_revision_count(), MAX_REVISIONS);

    assert!(
        db.revision(a).is_ok(),
        "the second A is in memory but cannot be found by its hash"
    );
}

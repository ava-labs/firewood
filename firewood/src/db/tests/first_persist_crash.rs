// Copyright (C) 2026, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! Reopening a new database after a crash during its first persist.

use firewood_macros::hash_mode;
use firewood_storage::EthHash;
use firewood_storage::HashMode;
use firewood_storage::MerkleDbHash;

use super::TestDb;
use crate::api::Db as _;
use crate::api::Proposal as _;
use crate::db::Db;
use crate::db::DbConfig;
use crate::manager::DB_FILE_NAME;

/// The first persist writes free lists and nodes before it updates the
/// header. A crash between those writes leaves the file as the open created
/// it, followed by nodes that nothing references. That file must open as an
/// empty database.
/// A crash right after the first persist writes the free lists, before any
/// node, leaves the 216-byte prefix of an empty header.
#[hash_mode]
#[test]
fn crash_after_the_first_free_list_write_opens_empty<H: HashMode>() {
    let created = TestDb::<H>::new();
    let mut image = std::fs::read(created.path().join(DB_FILE_NAME)).unwrap();
    image.resize(image.len().max(216), 0);
    let crashed = tempfile::tempdir().unwrap();
    std::fs::write(crashed.path().join(DB_FILE_NAME), image).unwrap();
    Db::<H>::new(crashed.path(), DbConfig::builder().build())
        .expect("a crash after the first free-list write leaves a file that opens");
}

#[hash_mode]
#[test]
fn crash_before_the_first_header_update_opens_empty<H: HashMode>() {
    let created = TestDb::<H>::new();
    let mut image = std::fs::read(created.path().join(DB_FILE_NAME)).unwrap();
    image.resize(4096, 0);

    let crashed = tempfile::tempdir().unwrap();
    std::fs::write(crashed.path().join(DB_FILE_NAME), image).unwrap();
    let db = Db::<H>::new(crashed.path(), DbConfig::builder().build())
        .expect("a crash during the first persist leaves a file that opens");
    assert_eq!(db.root_hash(), created.root_hash(), "the database is empty");

    // [nonce, balance, storageRoot, codeHash], valid under both hash schemes.
    let mut rlp = rlp::RlpStream::new_list(4);
    rlp.append(&1u64);
    rlp.append(&1u64);
    rlp.append(&[0u8; 32].as_slice());
    rlp.append(&[1u8; 32].as_slice());
    let value = rlp.out().to_vec();
    db.propose(vec![(vec![0xAA; 32], value.clone())])
        .unwrap()
        .commit()
        .unwrap();
    assert_ne!(db.root_hash(), created.root_hash());
    db.close().unwrap();
}

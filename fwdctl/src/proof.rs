// Copyright (C) 2026, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

use clap::Args;
use firewood::ProofError;
use firewood::api;
use firewood::db::DbConfig;
use firewood::open;
use firewood_storage::PartialPath;
use firewood_storage::TriePath;
use firewood_storage::ValueDigest;

use crate::DatabasePath;
use crate::key::KeyArgument;

#[derive(Debug, Args)]
pub struct Options {
    #[command(flatten)]
    pub database: DatabasePath,

    #[command(flatten)]
    pub key: KeyArgument,
}

pub(super) fn run(opts: &Options) -> Result<(), api::Error> {
    log::debug!("prove key {opts:?}");
    let key = opts.key.database_key()?;
    let algorithm = opts.database.node_hash_algorithm()?;
    let cfg = DbConfig::builder().create_if_missing(false).truncate(false);

    let db = open(opts.database.dbpath.clone(), algorithm, cfg.build())?;

    let Some(root) = db.root_hash() else {
        println!("Database is empty");
        return db.close();
    };

    let rev = db.revision(root.clone())?;
    let proof = match rev.single_key_proof(&key) {
        Ok(proof) => proof,
        // The Ethereum scheme reports an empty trie with a root hash, but
        // there is no proof for it.
        Err(api::Error::ProofError(ProofError::Empty)) => {
            println!("Database is empty");
            return db.close();
        }
        Err(error) => return Err(error),
    };
    let value = rev.val(&key)?;
    proof.verify(&key, value.as_deref(), &root, algorithm)?;

    println!("root: 0x{}", hex::encode(&root));
    println!("key: 0x{}", hex::encode(&key));
    match &value {
        Some(value) => {
            println!("status: present");
            println!("value: 0x{}", hex::encode(value));
        }
        None => println!("status: absent"),
    }
    println!("proof nodes: {}", proof.len());

    for (index, node) in proof.iter().enumerate() {
        println!("node {index}:");
        println!("  path: {}", PartialPath::Borrowed(&node.key).display());
        println!("  shared_prefix_len: {}", node.partial_len);
        match &node.value_digest {
            Some(ValueDigest::Value(value)) => println!("  value: 0x{}", hex::encode(value)),
            Some(ValueDigest::Hash(hash)) => println!("  value_hash: 0x{}", hex::encode(hash)),
            None => println!("  value: none"),
        }
        println!("  children:");
        for (nibble, child) in node.child_hashes.iter_present() {
            println!("    {nibble:x}: 0x{}", hex::encode(child));
        }
    }

    db.close()
}

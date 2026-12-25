// Copyright (C) 2026, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

use clap::Args;
use clap::Subcommand;
use firewood::api;
use firewood::db::DbConfig;
use firewood::open;
use firewood_storage::ValueDigest;

use crate::DatabasePath;
use crate::key::KeyArgument;

#[derive(Debug, Args)]
pub struct Options {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Print a proof for a single key, including keys that are absent
    Key(KeyOptions),
}

#[derive(Debug, Args)]
pub struct KeyOptions {
    #[command(flatten)]
    pub database: DatabasePath,

    #[command(flatten)]
    pub key: KeyArgument,
}

pub(super) fn run(opts: &Options) -> Result<(), api::Error> {
    match &opts.command {
        Commands::Key(key_opts) => run_key(key_opts),
    }
}

/// Prints the proof for one key in the current root.
///
/// The proof is verified against the root before anything is printed, so a
/// proof that does not verify is reported as an error instead.
fn run_key(opts: &KeyOptions) -> Result<(), api::Error> {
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
        Err(api::Error::ProofError(firewood::ProofError::Empty)) => {
            println!("Database is empty");
            return db.close();
        }
        Err(error) => return Err(error),
    };
    let value = rev.val(&key)?;
    proof.verify(&key, value.as_deref(), &root, algorithm)?;

    println!("root: {}", hex_prefixed(&root));
    println!("key: {}", hex_prefixed(&key));
    match &value {
        Some(value) => {
            println!("status: present");
            println!("value: {}", hex_prefixed(value));
        }
        None => println!("status: absent"),
    }
    println!("proof nodes: {}", proof.len());

    for (index, node) in proof.iter().enumerate() {
        println!("node {index}:");
        println!("  path: {}", nibbles(&node.key));
        println!("  partial_len: {}", node.partial_len);
        match &node.value_digest {
            Some(ValueDigest::Value(value)) => println!("  value: {}", hex_prefixed(value)),
            Some(ValueDigest::Hash(hash)) => println!("  value_hash: {}", hex_prefixed(hash)),
            None => println!("  value: none"),
        }
        println!("  children:");
        for (nibble, child) in node.child_hashes.iter_present() {
            println!("    {nibble:x}: {}", hex_prefixed(child));
        }
    }

    db.close()
}

fn hex_prefixed(bytes: impl AsRef<[u8]>) -> String {
    format!("0x{}", hex::encode(bytes))
}

/// Formats a node's key path as one lowercase hex digit per nibble, or `[]`
/// for the empty path at the root.
fn nibbles(path: &[firewood_storage::PathComponent]) -> String {
    if path.is_empty() {
        return "[]".to_owned();
    }
    path.iter()
        .map(|nibble| char::from_digit(u32::from(nibble.as_u8()), 16).unwrap_or('?'))
        .collect()
}

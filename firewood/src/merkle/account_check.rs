// Copyright (C) 2026, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! Checks a batch applied to a reconstructed view for accounts that hashing
//! would reject with [`HashError::MalformedAccountValue`]. Only the Ethereum hash
//! scheme has accounts, so nothing is checked under MerkleDB.
//!
//! Only accounts that the batch writes at or below are checked. If the trie
//! already held a malformed account, changing a neighboring key can still make
//! hashing fail. The view then returns the root hash of an empty trie.

use firewood_storage::Child;
use firewood_storage::FileIoError;
use firewood_storage::HashError;
use firewood_storage::HashMode;
use firewood_storage::Mutable;
use firewood_storage::NibblesIterator;
use firewood_storage::Node;
use firewood_storage::NodeReader;
use firewood_storage::NodeStore;
use firewood_storage::Path;
use firewood_storage::PathComponent;
use firewood_storage::ReadableStorage;
use firewood_storage::ensure_stack;
use firewood_storage::has_storage_root_field;

use crate::api::BatchOp;
use crate::db::ACCOUNT_KEY_BYTES;
use crate::merkle::Key;
use crate::merkle::Value;

/// The accounts that a batch could leave malformed.
#[derive(Debug)]
pub(crate) struct AccountsToCheck(Vec<[u8; ACCOUNT_KEY_BYTES]>);

impl AccountsToCheck {
    /// Collects each account that `batch` writes below, or whose value it sets to
    /// something other than an account.
    pub(crate) fn new<H: HashMode>(batch: &[BatchOp<Key, Value>]) -> Self {
        let mut accounts = Vec::new();
        if H::ALGORITHM.is_ethereum() {
            for op in batch {
                let Some((account, below)) = op.key().split_first_chunk() else {
                    continue;
                };
                if !below.is_empty()
                    || matches!(op, BatchOp::Put { value, .. } if !has_storage_root_field(value))
                {
                    accounts.push(*account);
                }
            }
            // In a sorted batch, the slots of one account are next to each other.
            accounts.dedup();
        }
        Self(accounts)
    }

    /// Returns an error if any of the accounts is malformed. Call this after the
    /// whole batch is applied.
    pub(crate) fn check<K, S: ReadableStorage, H: HashMode>(
        &self,
        nodestore: &NodeStore<Mutable<K>, S, H>,
    ) -> Result<(), HashError> {
        let Some(root) = nodestore.root() else {
            return Ok(());
        };
        for account in &self.0 {
            let path = Path::from_nibbles_iterator(NibblesIterator::new(account));
            if is_malformed_branch(root, &path, nodestore)? {
                return Err(HashError::MalformedAccountValue {
                    key: Box::from(*account),
                });
            }
        }
        Ok(())
    }
}

/// Follows `path` down from `node`. Returns whether the node there has children
/// and a value that is not an account.
fn is_malformed_branch<R: NodeReader>(
    node: &Node,
    path: &[u8],
    storage: &R,
) -> Result<bool, FileIoError> {
    let Node::Branch(branch) = node else {
        return Ok(false);
    };
    let Some(path) = path.strip_prefix(branch.partial_path.as_ref()) else {
        return Ok(false);
    };
    let Some((&nibble, path)) = path.split_first() else {
        let value = branch.value.as_deref();
        return Ok(value.is_some_and(|value| !has_storage_root_field(value)));
    };
    match PathComponent::try_new(nibble).and_then(|nibble| branch.children[nibble].as_ref()) {
        None => Ok(false),
        // `as_shared_node` would clone this child and everything below it.
        Some(Child::Node(child)) => ensure_stack(|| is_malformed_branch(child, path, storage)),
        Some(child) => {
            let child = child.as_shared_node(storage)?;
            ensure_stack(|| is_malformed_branch(&child, path, storage))
        }
    }
}

// Copyright (C) 2023, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! # Hash Module
//!
//! This module contains all node hashing functionality for the nodestore, including
//! specialized support for Ethereum-compatible hash processing.

use std::ops::Deref;
use std::ops::DerefMut;

use sha3::Digest;
use sha3::Keccak256;

use super::NodeReader;
use crate::Child;
use crate::Children;
use crate::HashMode;
use crate::HashType;
use crate::HashableShunt;
use crate::JoinedPath;
use crate::MaybePersistedNode;
use crate::NodeStore;
use crate::Path;
use crate::PathComponent;
use crate::ReadableStorage;
use crate::SharedNode;
use crate::SplitPath;
use crate::TrieHash;
use crate::ValueDigest;
use crate::hashednode::hash_node;
use crate::linear::FileIoError;
use crate::logger::trace;
use crate::node::BranchNode;
use crate::node::Node;
use crate::rlp::EMPTY_TRIE_ROOT;
use crate::rlp::RlpItem;
use crate::rlp::RlpList;
use crate::rlp::encode_list;
use crate::rlp::replace_list_field;

/// An error from hashing a trie.
#[derive(Debug, thiserror::Error)]
pub enum HashError {
    /// A node could not be read.
    #[error(transparent)]
    FileIo(#[from] FileIoError),

    /// A 32-byte key has longer keys below it, but its value is not an account.
    /// The hash would leave the longer keys out. Only the Ethereum hash scheme
    /// returns this.
    #[error(
        "under the Ethereum hash scheme, the value at key {} must be an account because longer keys start with it",
        hex::encode(key)
    )]
    MalformedAccountValue {
        /// The 32-byte key.
        key: Box<[u8]>,
    },
}

/// Wrapper around a path that makes sure we truncate what gets extended to the path after it goes out of scope
/// This allows the same memory space to be reused for different path prefixes
#[derive(Debug)]
struct PathGuard<'a> {
    path: &'a mut Path,
    original_length: usize,
}

impl<'a> PathGuard<'a> {
    fn new(path: &'a mut PathGuard<'_>) -> Self {
        Self {
            original_length: path.0.len(),
            path: &mut *path.path,
        }
    }

    fn from_path(path: &'a mut Path) -> Self {
        Self {
            original_length: path.0.len(),
            path,
        }
    }
}

impl Drop for PathGuard<'_> {
    fn drop(&mut self) {
        self.path.0.truncate(self.original_length);
    }
}

impl Deref for PathGuard<'_> {
    type Target = Path;
    fn deref(&self) -> &Self::Target {
        self.path
    }
}

impl DerefMut for PathGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.path
    }
}

/// Classified children for ethereum hash processing
pub(super) struct ClassifiedChildren<'a> {
    pub(super) unhashed: Vec<PathComponent>,
    pub(super) hashed: Vec<(PathComponent, (MaybePersistedNode, &'a mut HashType))>,
}

impl<T, S: ReadableStorage, H: HashMode> NodeStore<T, S, H>
where
    NodeStore<T, S, H>: NodeReader,
{
    /// Helper function to classify children for ethereum hash processing
    /// We have some special cases based on the number of children
    /// and whether they are hashed or unhashed, so we need to classify them.
    pub(super) fn ethhash_classify_children<'a>(
        &self,
        children: &'a mut Children<Option<Child>>,
    ) -> ClassifiedChildren<'a> {
        children.into_iter().fold(
            ClassifiedChildren {
                unhashed: Vec::new(),
                hashed: Vec::new(),
            },
            |mut acc, (idx, child)| {
                match child {
                    None => {}
                    Some(Child::AddressWithHash(a, h)) => {
                        // Convert address to MaybePersistedNode
                        let maybe_persisted_node = MaybePersistedNode::from(*a);
                        acc.hashed.push((idx, (maybe_persisted_node, h)));
                    }
                    Some(Child::Node(_)) => acc.unhashed.push(idx),
                    Some(Child::MaybePersisted(maybe_persisted, h)) => {
                        // For MaybePersisted, it's important to remember that we've already hashed it
                        acc.hashed.push((idx, (maybe_persisted.clone(), h)));
                    }
                }
                acc
            },
        )
    }

    /// Hashes the given `node` and the subtree rooted at it. The `root_path` should be empty
    /// if this is called from the root, or it should include the partial path if this is called
    /// on a subtrie. Returns the hashed node and its hash.
    ///
    /// # Errors
    ///
    /// Returns [`HashError::FileIo`] if a node cannot be read. Under the Ethereum hash
    /// scheme, returns [`HashError::MalformedAccountValue`] if a 32-byte key has longer keys
    /// below it and its value is not an account.
    pub fn hash_helper(
        &self,
        node: Node,
        mut root_path: Path,
    ) -> Result<(MaybePersistedNode, HashType), HashError> {
        self.hash_helper_inner(node, PathGuard::from_path(&mut root_path), None)
    }

    /// Recursive helper that hashes the given `node` and the subtree rooted at it.
    /// This function takes a mut `node` to update the hash in place.
    /// The `path_prefix` is also mut because we will extend it to the path of the child we are hashing in recursive calls - it will be restored after the recursive call returns.
    ///
    /// `fake_root_extra_nibble` carries an Ethereum account branch's child nibble
    /// when folding a single storage child into its storage-trie root.
    fn hash_helper_inner(
        &self,
        mut node: Node,
        mut path_prefix: PathGuard<'_>,
        fake_root_extra_nibble: Option<PathComponent>,
    ) -> Result<(MaybePersistedNode, HashType), HashError> {
        // If this is a branch, find all unhashed children and recursively hash them.
        trace!("hashing {node:?} at {path_prefix:?}");
        if let Node::Branch(ref mut b) = node {
            // special case code for ethereum hashes at the account level
            // Both lengths are usize counts of nibbles in a trie path, so their
            // sum cannot overflow on any platform firewood targets.
            let make_fake_root = if H::ALGORITHM.is_ethereum()
                && path_prefix.0.len().wrapping_add(b.partial_path.0.len()) == 64
            {
                // looks like we're at an account branch
                // tally up how many hashes we need to deal with
                let ClassifiedChildren {
                    unhashed,
                    mut hashed,
                } = self.ethhash_classify_children(&mut b.children);
                trace!("hashed {hashed:?} unhashed {unhashed:?}");
                // we were left with one hashed node that must be rehashed
                if let [(child_idx, (child_node, child_hash))] = &mut hashed[..] {
                    let shared = child_node.as_shared_node(&self)?;
                    let hash = {
                        let mut path_guard = PathGuard::new(&mut path_prefix);
                        path_guard.0.extend(b.partial_path.0.iter().copied());
                        if unhashed.is_empty() {
                            hash_node_as_storage_trie_root_for_node::<H>(
                                path_guard.as_components(),
                                *child_idx,
                                &shared,
                            )
                        } else {
                            path_guard.0.push(child_idx.as_u8());
                            hash_node::<H>(&shared, &path_guard)
                        }
                    };
                    **child_hash = hash;
                }
                // handle the single-child case for an account special below
                if hashed.is_empty() && unhashed.len() == 1 {
                    Some(*unhashed.last().expect("only one"))
                } else {
                    None
                }
            } else {
                // not a single child
                None
            };

            // branch children cases:
            // 1. 1 child, already hashed
            // 2. >1 child, already hashed,
            // 3. 1 hashed child, 1 unhashed child
            // 4. 0 hashed, 1 unhashed <-- handle child special
            // 5. 1 hashed, >0 unhashed <-- rehash case
            // 6. everything already hashed

            for (nibble, child) in &mut b.children {
                // If this is empty or already hashed, we're done
                // Empty matches None, and non-Node types match Some(None) here, so we want
                // Some(Some(node))
                let Some(child_node) = child.as_mut().and_then(|child| child.as_mut_node()) else {
                    continue;
                };

                // remove the child from the children array, we will replace it with a hashed variant
                let child_node = std::mem::take(child_node);

                // Hash this child and update
                let (child_node, child_hash) = {
                    // we extend and truncate path_prefix to reduce memory allocations]
                    let mut child_path_prefix = PathGuard::new(&mut path_prefix);
                    child_path_prefix.0.extend(b.partial_path.0.iter().copied());
                    // Under the Ethereum scheme, when an account branch has a
                    // single unhashed child we don't push the nibble (it is
                    // folded into the storage-trie-root hash instead).
                    if !(H::ALGORITHM.is_ethereum() && make_fake_root.is_some()) {
                        child_path_prefix.0.push(nibble.as_u8());
                    }
                    crate::stack::ensure_stack(|| {
                        self.hash_helper_inner(child_node, child_path_prefix, make_fake_root)
                    })?
                };

                *child = Some(Child::MaybePersisted(child_node, child_hash));
                trace!("child now {child:?}");
            }
        }

        // For account-depth nodes (branch or leaf), persist the computed
        // storageRoot into the node's RLP-encoded value. Ethereum scheme only.
        if H::ALGORITHM.is_ethereum() {
            update_account_storage_root(&mut node, &path_prefix)?;
        }

        // At this point, we either have a leaf or a branch with all children hashed.
        // if the encoded child hash <32 bytes then we use that RLP
        let hash = match fake_root_extra_nibble {
            Some(nibble) if H::ALGORITHM.is_ethereum() => {
                hash_node_as_storage_trie_root_for_node::<H>(
                    path_prefix.as_components(),
                    nibble,
                    &node,
                )
            }
            _ => hash_node::<H>(&node, &path_prefix),
        };

        Ok((SharedNode::new(node).into(), hash))
    }

    /// Hash `node` at `path_prefix`, applying the Ethereum storage-trie-root
    /// fold for an account branch's single storage child when the scheme is
    /// Ethereum. Under the MerkleDB scheme `H::ALGORITHM.is_ethereum()` is a
    /// compile-time `false`, so this reduces to a plain [`hash_node`].
    pub(crate) fn compute_node_ethhash(
        node: &Node,
        path_prefix: &Path,
        have_peers: bool,
    ) -> HashType {
        let components = path_prefix.as_components();
        // 64 nibbles for the account prefix + 1 for this node's slot in the
        // account branch = 65. !have_peers means this is the only storage child.
        if H::ALGORITHM.is_ethereum() && components.len() == 65 && !have_peers {
            let (branch_nibble, account_prefix) = components
                .split_last()
                .expect("len == 65 implies non-empty");
            hash_node_as_storage_trie_root_for_node::<H>(account_prefix, *branch_nibble, node)
        } else {
            hash_node::<H>(node, path_prefix)
        }
    }
}

/// Convenience wrapper around [`hash_node_as_storage_trie_root_parts`] that
/// extracts that function's parts — the partial path, value digest, and child
/// hashes — from a [`Node`] directly: a branch contributes its value and its
/// children's hashes, a leaf contributes its value and no children.
pub fn hash_node_as_storage_trie_root_for_node<H: HashMode>(
    account_full_prefix: &[PathComponent],
    branch_nibble: PathComponent,
    node: &Node,
) -> HashType {
    let (value_digest, children) = match node {
        Node::Branch(b) => (
            b.value.as_deref().map(ValueDigest::Value),
            b.children_hashes(),
        ),
        Node::Leaf(l) => (Some(ValueDigest::Value(l.value.as_ref())), Children::new()),
    };
    hash_node_as_storage_trie_root_parts::<H, _, _>(
        account_full_prefix,
        branch_nibble,
        node.partial_path().as_components(),
        value_digest,
        children,
    )
}

/// Compute the root hash of an Ethereum storage trie from an account branch's
/// already-hashed children.
///
/// - 0 children → empty trie root (`keccak256(0x80)`)
/// - 1 child → that child's hash directly. The caller is responsible for having
///   produced that hash via `hash_node_as_storage_trie_root_parts` (which folds
///   the account's branch nibble into the child's partial path so the child hashes
///   as a standalone storage-trie root). Only relevant when the database uses
///   Ethereum hashing.
/// - ≥2 children → the 17-element branch RLP, hashed.
///
/// A child whose encoding is shorter than 32 bytes arrives as inline RLP. A
/// storage trie's root is hashed whatever its size, so a single inline child
/// is hashed here, and an inline child of a branch goes into the branch RLP
/// as raw bytes. Under MerkleDB hashing the single-child case returns the
/// child hash unchanged.
#[must_use]
fn compute_storage_trie_root(child_hashes: &Children<Option<HashType>>) -> TrieHash {
    if child_hashes.count() == 0 {
        return TrieHash::from(EMPTY_TRIE_ROOT);
    }
    let mut child_hashes = child_hashes.clone();
    if let Some((_, child)) = child_hashes.take_only_child() {
        return child.into();
    }
    let mut items: [RlpItem<'_>; BranchNode::MAX_CHILDREN + 1] =
        [RlpItem::Empty; BranchNode::MAX_CHILDREN + 1];
    for ((_, child), slot) in (&child_hashes).into_iter().zip(items.iter_mut()) {
        *slot = child_to_rlp_item(child.as_ref());
    }
    TrieHash::from(Keccak256::digest(encode_list(&items)))
}

/// Given an account node's value and its children's hashes, return the value with the
/// storageRoot field replaced by the computed hash of the storage sub-trie.
///
/// For leaf accounts (no children), the storage root is the empty trie hash.
/// For branch accounts, the storage root is computed from the children's hashes.
///
/// Returns `None` if the value is not well-formed account RLP.
#[must_use]
pub fn fix_account_storage_root_value(
    value: &[u8],
    child_hashes: &Children<Option<HashType>>,
) -> Option<Box<[u8]>> {
    let storage_root = compute_storage_trie_root(child_hashes);
    replace_list_field(value, 2, storage_root.as_slice()).ok()
}

/// Returns whether `value` has a field for a storage root, which means that it is
/// an RLP list whose first three fields are byte strings. Under the Ethereum hash
/// scheme, the hash of a 32-byte key covers the keys below it only through that
/// field.
#[must_use]
pub fn has_storage_root_field(value: &[u8]) -> bool {
    RlpList::parse(value)
        .and_then(|fields| fields.nth_bytes(2))
        .is_ok()
}

/// Hash a node as the standalone root of an Ethereum storage trie.
///
/// In Ethereum, an account with exactly one storage entry has a storage trie
/// consisting of just that leaf, whose partial path is the full 64-nibble
/// storage key. Firewood stores that leaf as a child of the account branch
/// at depth 64, with only 63 nibbles of partial path — the first nibble is
/// the parent's child-slot index. This function folds the missing nibble
/// back onto the front of the child's partial path and hashes the result as
/// if the child were a standalone root.
///
/// Single source of truth for the storage-trie-root fold; prefer this over
/// inline folding so live hashing and proof verification cannot drift.
pub fn hash_node_as_storage_trie_root_parts<H: HashMode, Prefix: SplitPath, Partial: SplitPath>(
    account_full_prefix: Prefix,
    branch_nibble: PathComponent,
    partial_path: Partial,
    value_digest: Option<ValueDigest<&[u8]>>,
    children: Children<Option<HashType>>,
) -> HashType {
    let folded = JoinedPath::new(std::slice::from_ref(&branch_nibble), partial_path);
    H::to_hash(&HashableShunt::new(
        account_full_prefix,
        folded,
        value_digest,
        children,
    ))
}

/// Persist the computed storageRoot into an account node's RLP-encoded value,
/// in place. Only acts on nodes at account depth (64 nibbles). A leaf whose value
/// is not Ethereum account RLP is left unchanged.
///
/// For branch accounts, the storage root is computed from the children's hashes.
/// For leaf accounts (no storage sub-trie), the storage root is the empty trie hash.
///
/// # Errors
///
/// Returns [`HashError::MalformedAccountValue`] if the node has children and its
/// value is not an account.
fn update_account_storage_root(node: &mut Node, path_prefix: &Path) -> Result<(), HashError> {
    // Both lengths are usize counts of nibbles in a trie path, so their
    // sum cannot overflow on any platform firewood targets.
    let total_depth = path_prefix
        .0
        .len()
        .wrapping_add(node.partial_path().0.len());
    if total_depth != 64 {
        return Ok(());
    }

    match node {
        Node::Branch(b) => {
            let Some(old_value) = b.value.as_ref() else {
                return Ok(());
            };
            if !has_storage_root_field(old_value) {
                let mut key = path_prefix.clone();
                key.extend(b.partial_path.iter().copied());
                return Err(HashError::MalformedAccountValue {
                    key: key.bytes_iter().collect(),
                });
            }
            let child_hashes = b.children_hashes();
            if let Some(new_value) = fix_account_storage_root_value(old_value, &child_hashes) {
                b.value = Some(new_value);
            }
        }
        Node::Leaf(l) => {
            let empty_children: Children<Option<HashType>> = Children::new();
            if let Some(new_value) = fix_account_storage_root_value(&l.value, &empty_children) {
                l.value = new_value;
            }
        }
    }
    Ok(())
}

/// Encode one child slot of an account's storage branch as an [`RlpItem`].
/// Mirrors the dispatch the Ethereum-mode hasher does inline (see
/// `storage/src/hashers/ethhash.rs::EthHash::write_preimage`).
fn child_to_rlp_item(child: Option<&HashType>) -> RlpItem<'_> {
    match child {
        Some(HashType::Hash(hash)) => RlpItem::Bytes(hash.as_slice()),
        Some(HashType::Rlp(rlp_bytes)) => RlpItem::Raw(rlp_bytes),
        None => RlpItem::Empty,
    }
}

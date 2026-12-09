// Copyright (C) 2023, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! Core types for Merkle trie proofs.
//!
//! This module defines the fundamental types used to construct, verify, and represent
//! cryptographic proofs in Firewood's Merkle trie implementation. Proofs allow efficient
//! verification that specific key-value pairs exist (or don't exist) in a trie without
//! requiring access to the entire trie structure.
//!
//! # Key Types
//!
//! - [`Proof`]: A generic wrapper around a collection of proof nodes that can verify
//!   the presence or absence of a key-value pair in a trie with a given root hash.
//! - [`ProofNode`]: Represents a single node in a proof path, containing the node's
//!   key, value digest, and child hashes necessary for verification.
//! - [`ProofError`]: Comprehensive error type describing all possible proof validation
//!   failures.
//! - [`ProofCollection`]: Trait for collections that can store proof nodes, enabling
//!   flexible proof representations (e.g., `Vec<ProofNode>`, `Box<[ProofNode]>`).
//! - [`ProofType`]: Internal enum identifying the type of serialized proof (single,
//!   range, or change proof).
//!
//! # Proof Verification
//!
//! Proofs work by providing a path from the root to a target node, where each node
//! includes cryptographic hashes of its children. This allows verification that:
//! 1. The path is valid (each hash matches the computed hash of the next node)
//! 2. The path leads to the claimed key-value pair (inclusion proof)
//! 3. No such key exists (exclusion proof)
//!
//! # Examples
//!
//! ```rust,ignore
//! use firewood::Proof;
//!
//! // Verify that a key-value pair exists in the trie
//! let proof: Proof<Vec<ProofNode>> = /* ... */;
//! proof.verify(b"key", Some(b"value"), &root_hash)?;
//!
//! // Verify that a key does not exist (exclusion proof)
//! proof.verify(b"missing_key", None, &root_hash)?;
//! ```

#![expect(
    clippy::missing_errors_doc,
    reason = "Found 1 occurrences after enabling the lint."
)]

use firewood_storage::Children;
use firewood_storage::DenseChildren;
use firewood_storage::EthHash;
use firewood_storage::FileIoError;
use firewood_storage::HashMode;
use firewood_storage::HashType;
use firewood_storage::Hashable;
use firewood_storage::IntoSplitPath;
use firewood_storage::MerkleDbHash;
use firewood_storage::NibblesIterator;
use firewood_storage::NodeHashAlgorithm;
use firewood_storage::Path;
use firewood_storage::PathBuf;
use firewood_storage::PathComponent;
use firewood_storage::PathIterItem;
use firewood_storage::RlpError;
use firewood_storage::RlpList;
use firewood_storage::SplitPath;
use firewood_storage::TrieHash;
use firewood_storage::TriePath;
use firewood_storage::ValueDigest;
use firewood_storage::check_inline_node;
use firewood_storage::hash_node_as_storage_trie_root_parts;
use thiserror::Error;

use crate::merkle::Value;
use crate::proofs::eth::ACCOUNT_DEPTH_NIBBLES;

/// Which edge of a range proof was being verified when an error occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProofEdge {
    /// The start (lower-bound) proof.
    Left,
    /// The end (upper-bound) proof.
    Right,
}

impl std::fmt::Display for ProofEdge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProofEdge::Left => f.write_str("left"),
            ProofEdge::Right => f.write_str("right"),
        }
    }
}

#[derive(Debug, Error)]
#[non_exhaustive]
/// Reasons why a proof is invalid
pub enum ProofError {
    /// Non-monotonic range decrease
    #[error("non-monotonic range increase")]
    NonMonotonicIncreaseRange,

    /// A node's hash did not match the hash expected by its parent (or the
    /// root hash for the first proof node).
    #[error("hash mismatch (expected {expected}, was {actual})")]
    UnexpectedHash {
        /// Hash the verifier expected (from the parent node or `root_hash`).
        expected: HashType,
        /// Hash actually computed from the proof node.
        actual: HashType,
    },

    /// Hash mismatch while verifying one of a range or change proof's edge
    /// proofs. Carries which edge tripped, so callers can tell a tampered
    /// start boundary apart from a tampered end boundary.
    #[error("hash mismatch on {edge} edge proof (expected {expected}, was {actual})")]
    EdgeProofHashMismatch {
        /// Which edge of the proof failed.
        edge: ProofEdge,
        /// Hash the verifier expected.
        expected: HashType,
        /// Hash actually computed from the edge proof node.
        actual: HashType,
    },

    /// Unexpected value
    #[error("unexpected value")]
    UnexpectedValue,

    /// A proof contained a hashed value digest under a hashing mode that only
    /// supports literal values.
    #[error("hashed value digest is not supported by the active hash mode")]
    UnexpectedValueDigest,

    /// Value mismatch
    #[error("value mismatch")]
    ValueMismatch,

    /// Expected value but got None
    #[error("expected value but got None")]
    ExpectedValue,

    /// Proof is empty
    #[error("proof can't be empty")]
    Empty,

    /// Each proof node key should be a prefix of the proven key
    #[error("each proof node key should be a prefix of the proven key")]
    ShouldBePrefixOfProvenKey,

    /// Each proof node key should be a prefix of the next key
    #[error("each proof node key should be a prefix of the next key")]
    ShouldBePrefixOfNextKey,

    /// A node's parent prefix is not the one its position in the proof implies.
    #[error("node's parent prefix length does not match its position in the proof")]
    UnexpectedParentPrefixLength,

    /// An inline child is not exactly one RLP list shorter than 32 bytes.
    #[error("inline child is not one RLP list of 1 to 31 bytes")]
    MalformedInlineChild,

    /// A node at account depth has children but holds a value that is not an
    /// RLP list with a storage-root field, so its hash commits to no children.
    #[error("account value is not an RLP list with a storage root field")]
    MalformedAccountValue,

    /// A node holds a zero-length value, which the Ethereum scheme hashes the
    /// same as no value.
    #[error(
        "proof node carries an empty value, which the Ethereum hash scheme encodes as no value"
    )]
    EmptyValue,

    /// Child index is out of bounds
    #[error("child index is out of bounds")]
    ChildIndexOutOfBounds,

    /// Only nodes with even length key can have values
    #[error("only nodes with even length key can have values")]
    ValueAtOddNibbleLength,

    /// Node not in trie
    #[error("node not in trie")]
    NodeNotInTrie,

    /// Error from the merkle package
    #[error("{0:?}")]
    IO(#[from] FileIoError),

    /// Error deserializing a proof
    #[error("error deserializing a proof: {0}")]
    Deserialization(super::ReadError),

    /// The serialized proof body exceeds the size cap
    /// (see `proofs::frame::MAX_DECOMPRESSED_LEN`).
    #[error("serialized proof body is {len} bytes, exceeding the {limit}-byte limit")]
    BodyTooLarge {
        /// Length of the canonical (uncompressed) proof body.
        len: usize,
        /// The wire-format cap on a decoded proof body.
        limit: usize,
    },

    /// zstd failed to compress the proof body (allocation failure; zstd
    /// cannot otherwise fail on in-memory input).
    #[error("zstd compression failed: {0}")]
    Compression(std::io::Error),

    /// Empty range
    #[error("empty range")]
    EmptyRange,

    /// The proof has not yet been verified.
    #[error("the proof has not yet been verified")]
    Unverified,

    /// Invalid Ethereum account value format
    #[error("invalid Ethereum account value format: {source}")]
    InvalidAccountValueFormat {
        /// Underlying RLP decoding failure.
        #[source]
        source: RlpError,
    },

    /// Invalid Ethereum account code hash length
    #[error("invalid Ethereum account code hash length: expected 32 bytes, got {len}")]
    InvalidAccountCodeHashLength {
        /// Actual length of the code hash field.
        len: usize,
    },

    /// The proof holds more items than `max_length` or
    /// [`crate::api::MAX_PROOF_ITEMS`] allows.
    #[error("larger than max length")]
    ProofIsLargerThanMaxLength,

    /// Change proof keys are not sorted
    #[error("the change proof keys are not sorted")]
    ChangeProofKeysNotSorted,

    /// Start key is larger than first key
    #[error("the start key of the change proof is larger than the first key in the proof array")]
    StartKeyLargerThanFirstKey,

    /// End key is smaller than last key
    #[error("the end key of the change proof is larger than the end key in the proof array")]
    EndKeyLessThanLastKey,

    /// Range proof: requested start key is greater than the first key in the proof
    #[error("the requested start key is greater than the first key in the range proof")]
    RangeProofStartBeyondFirstKey,

    /// Range proof: requested end key is less than the last key in the proof
    #[error("the requested end key is less than the last key in the range proof")]
    RangeProofEndBeforeLastKey,

    #[error("the proof is None as it has been consumed")]
    ProofIsNone,

    // ── Range proof verification variants (from main) ──
    /// Key-value pair is outside the requested range
    #[error("key-value pair is outside the requested range")]
    KeyOutsideRange,

    /// End proof is required when key-value pairs are present or end key is specified
    #[error("no end proof")]
    NoEndProof,

    /// Start proof should be empty when no start key is specified
    #[error("unexpected start proof")]
    UnexpectedStartProof,

    /// Start and end proofs contain conflicting nodes at the same key path
    #[error("conflicting proof nodes at the same key path")]
    ConflictingProofNodes,

    /// Start key is after end key
    #[error("start key is after end key")]
    StartAfterEnd,

    /// A proof node within the range has a value not present in the key-value pairs
    #[error("proof node has a value not included in key-value pairs")]
    ProofNodeHasUnincludedValue,

    #[error("the proposal for a change proof is None as it has been consumed")]
    ProposalIsNone,

    // ── Change proof verification variants ──
    /// Computed root hash after applying `batch_ops` doesn't match expected end root
    #[error("computed root hash after applying batch_ops doesn't match the expected end root")]
    EndRootMismatch,

    /// The end proof's inclusion/exclusion result doesn't match the last
    /// batch op's type when `batch_ops` is non-empty. A Put expects the
    /// key to exist in `end_root` (inclusion); a Delete expects it to be
    /// absent (exclusion). A mismatch indicates the attacker tampered with
    /// `batch_ops` — for example, appending a spurious key changes
    /// `last_op_key`, shifting the end proof's derived key.
    #[error("end proof inclusion/exclusion result doesn't match last batch op type")]
    EndProofOperationMismatch,

    /// The start proof's inclusion/exclusion result doesn't match the first
    /// batch op's type when `first_op_key == start_key`. A Put expects the
    /// key to exist in `end_root` (inclusion); a Delete expects it to be
    /// absent (exclusion). A mismatch indicates the attacker tampered with
    /// `batch_ops` by adding a spurious key at `start_key`.
    #[error("start proof inclusion/exclusion result doesn't match first batch op type")]
    StartProofOperationMismatch,

    /// A `DeleteRange` operation was found in a change proof's batch ops.
    /// `DeleteRange` is not supported in change proofs — honest generators
    /// only produce `Put` and `Delete` operations.
    #[error("DeleteRange operation found in change proof")]
    DeleteRangeFoundInChangeProof,

    /// Bounded change proof with non-empty batch operations requires at
    /// least one boundary proof for verification. Unbounded proofs
    /// (`start_key` and `end_key` both `None`) use direct root hash
    /// comparison and do not require boundary proofs.
    #[error("bounded change proof requires at least one boundary proof")]
    MissingBoundaryProof,

    /// A proof node's value differs from the expected value
    #[error("proof node value does not match the expected value at the same key")]
    ProofNodeValueMismatch,

    /// Start and end boundary proofs share no common prefix — they
    /// disagree on the very first node. Since both proofs have already
    /// passed hash chain verification against the same `end_root`, their
    /// first nodes must be identical. This is unreachable without a hash
    /// collision.
    #[error("boundary proofs diverge at the root node")]
    BoundaryProofsDivergeAtRoot,

    /// Non-empty end proof with no end key and nothing for it to bound, meaning
    /// no key-values in a range proof or no batch operations in a change proof.
    #[error("unexpected non-empty end proof with no end key and no key-values or batch operations")]
    UnexpectedEndProof,

    /// In-range child hash mismatch between proof and proposal.
    #[error("in-range child hash mismatch")]
    InRangeChildMismatch,

    /// Empty end proof when `end_key` is set or `batch_ops` is non-empty.
    #[error("missing end proof: end_key is set or batch_ops is non-empty")]
    MissingEndProof,

    /// Proof node is unreachable in the proving trie during collapse
    #[error("proof node unreachable in proving trie")]
    ProofNodeUnreachable,

    /// Exclusion proof is incomplete — the terminal node has a child at the
    /// boundary index, so the proof must include that child.
    #[error("exclusion proof missing child at boundary index")]
    ExclusionProofMissingChild,

    /// The proof's self-describing hash mode (from its header byte) does not
    /// match the mode the verifier was asked to verify against. Distinct from
    /// [`InvalidHeader::UnsupportedHashMode`](super::InvalidHeader::UnsupportedHashMode),
    /// which means the header byte maps to no known algorithm at all.
    #[error("proof hash mode mismatch (expected {expected:?}, found {found:?})")]
    HashModeMismatch {
        /// The hash algorithm the verifier was asked to verify against.
        expected: NodeHashAlgorithm,
        /// The hash algorithm the proof was actually encoded with.
        found: NodeHashAlgorithm,
    },
}

#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
/// A node in a proof.
pub struct ProofNode {
    /// The key this node is at. Each byte is a nibble.
    pub key: PathBuf,
    /// The length of the key prefix that is shared with the previous node.
    pub partial_len: usize,
    /// None if the node does not have a value.
    /// Otherwise, the node's value or the hash of its value.
    pub value_digest: Option<ValueDigest<Value>>,
    /// The hash of each child, or None if the child does not exist.
    pub child_hashes: DenseChildren<HashType>,
}

impl std::fmt::Debug for ProofNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Filter the missing children and only show the present ones with their indices
        let child_hashes = self.child_hashes.iter_present().collect::<Vec<_>>();
        f.debug_struct("ProofNode")
            .field("key", &self.key)
            .field("partial_len", &self.partial_len)
            .field("value_digest", &self.value_digest)
            .field("child_hashes", &child_hashes)
            .finish()
    }
}

impl Hashable for ProofNode {
    type LeadingPath<'a>
        = &'a [PathComponent]
    where
        Self: 'a;

    type PartialPath<'a>
        = &'a [PathComponent]
    where
        Self: 'a;

    type FullPath<'a>
        = &'a [PathComponent]
    where
        Self: 'a;

    fn parent_prefix_path(&self) -> Self::LeadingPath<'_> {
        #[expect(
            clippy::disallowed_methods,
            reason = "partial_len is validated <= key.len() during deserialization"
        )]
        let (prefix, _) = self.key.split_at(self.partial_len);
        prefix
    }

    fn partial_path(&self) -> Self::PartialPath<'_> {
        #[expect(
            clippy::disallowed_methods,
            reason = "partial_len is validated <= key.len() during deserialization"
        )]
        let (_, suffix) = self.key.split_at(self.partial_len);
        suffix
    }

    fn full_path(&self) -> Self::FullPath<'_> {
        &self.key
    }

    fn value_digest(&self) -> Option<ValueDigest<&[u8]>> {
        self.value_digest.as_ref().map(ValueDigest::as_ref)
    }

    fn children(&self) -> Children<Option<HashType>> {
        Children::from(&self.child_hashes)
    }
}

/// Hash `node` as a standalone storage-trie root via the shared fold helper:
/// the account branch's nibble is folded onto the front of the child's partial
/// path, matching what live hashing wrote. Used for the lone storage child of a
/// depth-64 account branch.
///
/// `None` only when the node's parent prefix is empty (`partial_len == 0`),
/// which a real storage child never has, so it signals a malformed proof.
fn compute_node_hash_as_storage_trie_root<H: HashMode, N: Hashable>(node: &N) -> Option<HashType> {
    let (branch_nibble, account_prefix) =
        node.parent_prefix_path().into_split_path().split_last()?;
    let partial_path = node.partial_path().into_split_path();
    let value_digest = node.value_digest();
    let children = node.children();
    Some(hash_node_as_storage_trie_root_parts::<H, _, _>(
        account_prefix,
        branch_nibble,
        partial_path,
        value_digest,
        children,
    ))
}

impl ProofNode {
    /// Builds a proof node from a path item, recomputing legacy Ethereum
    /// storage roots when required.
    pub(crate) fn from_path_item(item: PathIterItem, algorithm: NodeHashAlgorithm) -> Self {
        let child_hashes = if let Some(branch) = item.node.as_branch() {
            branch.children_hashes()
        } else {
            Children::new()
        };

        let partial_len = item
            .key_nibbles
            .len()
            .saturating_sub(item.node.partial_path().len());

        let value_digest = item
            .node
            .value()
            .map(|value| ValueDigest::Value(Box::from(value)));

        // For account-depth nodes on databases that need storageRoot
        // recomputation, fix the value from the node's children. Newer
        // databases (firewood-v1-hfix) persist the correct storageRoot during
        // hashing, so we skip the RLP decode/re-encode on those.
        let value_digest = if algorithm.is_ethereum() && item.must_recompute_storage_hash {
            fix_account_storage_root(value_digest, &item.key_nibbles, &child_hashes)
        } else {
            value_digest
        };

        Self {
            key: item.key_nibbles,
            partial_len,
            value_digest,
            child_hashes: child_hashes.to_dense(),
        }
    }
}

/// For account-depth nodes (64 nibbles), replace the storageRoot field in the
/// value with the hash computed from the node's children. This ensures proofs
/// from older databases (before firewood-v1-hfix) contain a valid storageRoot.
fn fix_account_storage_root(
    value_digest: Option<ValueDigest<Box<[u8]>>>,
    key_nibbles: &PathBuf,
    child_hashes: &Children<Option<HashType>>,
) -> Option<ValueDigest<Box<[u8]>>> {
    if key_nibbles.len() != 64 {
        return value_digest;
    }

    let Some(ValueDigest::Value(value)) = value_digest else {
        return value_digest;
    };

    match firewood_storage::fix_account_storage_root_value(&value, child_hashes) {
        Some(fixed) => Some(ValueDigest::Value(fixed)),
        None => Some(ValueDigest::Value(value)),
    }
}

/// A proof that a given key-value pair either exists or does not exist in a trie.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Proof<T: ?Sized>(T);

impl<T> std::fmt::Debug for Proof<T>
where
    T: ProofCollection + ?Sized,
    T::Node: std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        struct Indexed<'a, N>(&'a [N]);
        impl<N: std::fmt::Debug> std::fmt::Debug for Indexed<'_, N> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_map().entries(self.0.iter().enumerate()).finish()
            }
        }
        let nodes = self.0.as_ref();
        f.debug_struct("Proof")
            .field("len", &nodes.len())
            .field("nodes", &Indexed(nodes))
            .finish()
    }
}

impl<T: ProofCollection + ?Sized> Proof<T> {
    /// Verify a proof
    pub fn verify<K: AsRef<[u8]>, V: AsRef<[u8]>>(
        &self,
        key: K,
        expected_value: Option<V>,
        root_hash: &TrieHash,
        algorithm: NodeHashAlgorithm,
    ) -> Result<(), ProofError> {
        verify_opt_value_digest(
            expected_value,
            self.value_digest(key, root_hash, algorithm)?,
        )
    }

    /// Checks the shape of every node in the proof without walking to a key:
    /// the parent prefix each node declares, the parity rule for values, and
    /// under the Ethereum scheme the value, account, and inline-child rules.
    /// [`Self::value_digest`] applies the same checks node by node during its
    /// walk. This method covers a proof the verifier anchors by hash
    /// reconstruction instead of by that walk.
    ///
    /// # Errors
    ///
    /// Returns the error [`Self::value_digest`] would return for the first node
    /// whose shape is wrong.
    pub(crate) fn check_node_shapes(&self, algorithm: NodeHashAlgorithm) -> Result<(), ProofError> {
        match algorithm {
            NodeHashAlgorithm::Ethereum => self.check_node_shapes_in_mode::<EthHash>(),
            NodeHashAlgorithm::MerkleDB => self.check_node_shapes_in_mode::<MerkleDbHash>(),
        }
    }

    fn check_node_shapes_in_mode<H: HashMode>(&self) -> Result<(), ProofError> {
        let mut prev_full_path_len = None;
        for node in self.0.as_ref() {
            check_node_shape::<H, _>(node, &node.children(), prev_full_path_len)?;
            prev_full_path_len = Some(node.full_path().len());
        }
        Ok(())
    }

    /// Verify this proof against `root_hash` for the given `key` and return the
    /// value digest at that key.
    ///
    /// # Returns
    ///
    /// - `Ok(Some(digest))` — **inclusion proof**: the key exists in the trie
    ///   and `digest` is its value digest.
    /// - `Ok(None)` — **exclusion proof**: the proof is valid but the key does
    ///   not exist in the trie revision.
    ///
    /// # Errors
    ///
    /// - [`ProofError::Empty`] — the proof contains no nodes.
    /// - [`ProofError::UnexpectedHash`] — a node's hash does not match the
    ///   expected hash from its parent (or `root_hash` for the first node).
    /// - [`ProofError::UnexpectedParentPrefixLength`] — a node's parent prefix is
    ///   not the one its position in the proof implies, so it claims to sit
    ///   somewhere it does not.
    /// - [`ProofError::MalformedInlineChild`] — under the Ethereum scheme, an
    ///   inline child is not exactly one RLP list shorter than 32 bytes.
    /// - [`ProofError::MalformedAccountValue`] — under the Ethereum scheme, a
    ///   node at account depth has children but holds a value that is not an
    ///   RLP list with a storage-root field.
    /// - [`ProofError::EmptyValue`] — under the Ethereum scheme, a node holds a
    ///   zero-length value, which hashes the same as no value.
    /// - [`ProofError::ValueAtOddNibbleLength`] — a node whose key has an odd
    ///   number of nibbles carries a value digest, which is structurally invalid.
    /// - [`ProofError::UnexpectedValueDigest`] — a node carries a hashed value
    ///   digest under a scheme that only produces literal values.
    /// - [`ProofError::ShouldBePrefixOfProvenKey`] — an intermediate node's key
    ///   is not a prefix of `key`.
    /// - [`ProofError::ShouldBePrefixOfNextKey`] — a node's key is not a prefix
    ///   of the next node's key in the proof.
    /// - [`ProofError::NodeNotInTrie`] — the child pointer from one node to the
    ///   next is absent, meaning the proof path does not exist in the trie.
    ///
    /// # Note
    ///
    /// Callers verifying a range or change proof's edge proof (e.g.
    /// `verify_edge`, `verify_boundary_proof`) intercept
    /// [`ProofError::UnexpectedHash`] from this walk and surface
    /// [`ProofError::EdgeProofHashMismatch`] instead, annotated with which edge
    /// tripped.
    pub fn value_digest<K: AsRef<[u8]>>(
        &self,
        key: K,
        root_hash: &TrieHash,
        algorithm: NodeHashAlgorithm,
    ) -> Result<Option<ValueDigest<&[u8]>>, ProofError> {
        match algorithm {
            NodeHashAlgorithm::Ethereum => self.value_digest_in_mode::<EthHash, _>(key, root_hash),
            NodeHashAlgorithm::MerkleDB => {
                self.value_digest_in_mode::<MerkleDbHash, _>(key, root_hash)
            }
        }
    }

    fn value_digest_in_mode<H: HashMode, K: AsRef<[u8]>>(
        &self,
        key: K,
        root_hash: &TrieHash,
    ) -> Result<Option<ValueDigest<&[u8]>>, ProofError> {
        let key = Path(NibblesIterator::new(key.as_ref()).collect());

        let Some(last_node) = self.0.as_ref().last() else {
            return Err(ProofError::Empty);
        };

        let mut expected_hash = HashType::from(root_hash.clone());

        // Indicates whether the current node is hashed as a standalone storage-trie
        // root: set to true one iteration prior to reaching the lone storage child
        // of a depth-64 account branch.
        let mut hash_as_storage_root = false;

        // Full path length of the previous node, or `None` at the first node.
        // It gives the parent prefix each node must declare.
        let mut prev_full_path_len: Option<usize> = None;

        let mut iter = self.0.as_ref().iter().peekable();
        while let Some(node) = iter.next() {
            let computed = if H::ALGORITHM.is_ethereum() && hash_as_storage_root {
                compute_node_hash_as_storage_trie_root::<H, _>(node)
            } else {
                Some(H::to_hash(node))
            };
            // A malformed node yields `None`; reject it as an unexpected hash.
            let Some(actual_hash) = computed else {
                return Err(ProofError::UnexpectedHash {
                    expected: expected_hash,
                    actual: H::to_hash(node),
                });
            };
            if actual_hash != expected_hash {
                return Err(ProofError::UnexpectedHash {
                    expected: expected_hash,
                    actual: actual_hash,
                });
            }

            let children = node.children();
            check_node_shape::<H, _>(node, &children, prev_full_path_len)?;
            prev_full_path_len = Some(node.full_path().len());

            if let Some(next_node) = iter.peek() {
                // Assert that every non-terminal node's key is a prefix of
                // `key`, and that the proof follows the branch toward `key`.
                let Some(key_nibble) = next_nibble(node.full_path(), key.as_components()) else {
                    return Err(ProofError::ShouldBePrefixOfProvenKey);
                };

                // Assert that every node's key is a prefix of the next node's
                // key, and that the next node is on the path toward `key`.
                if next_nibble(node.full_path(), next_node.full_path()) != Some(key_nibble) {
                    return Err(ProofError::ShouldBePrefixOfNextKey);
                }

                expected_hash = children[key_nibble]
                    .as_ref()
                    .ok_or(ProofError::NodeNotInTrie)?
                    .clone();

                hash_as_storage_root =
                    node.full_path().len() == ACCOUNT_DEPTH_NIBBLES && children.count() == 1;
            }
        }

        if last_node.full_path().path_eq(key.as_components()) {
            return Ok(last_node.value_digest());
        }

        // Exclusion proof validation.
        //
        // If the last node is an ancestor of the key (its key is a strict
        // prefix of the proven key), check whether a child exists at the
        // next nibble. If a child exists there, the proof is incomplete —
        // it must include that child to demonstrate the key's absence.
        // Without the child, the verifier cannot tell whether the key
        // exists deeper in the trie.
        //
        // When no child exists at the next nibble, the ancestor alone is
        // sufficient: the absence of a child proves the key cannot exist.
        //
        // When the last node's key is NOT an ancestor of the key (it
        // extends past or diverges from the key), this is the valid
        // "divergent child" case — the node occupies the position where
        // the key would be, proving it cannot exist.
        if let Some(next_idx) = next_nibble(last_node.full_path(), key.as_components())
            && last_node.children()[next_idx].is_some()
        {
            return Err(ProofError::ExclusionProofMissingChild);
        }

        Ok(None)
    }

    /// Returns the length of the proof.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.as_ref().len()
    }

    /// Returns true if the proof is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.as_ref().is_empty()
    }
}

impl<T: ProofCollection + ?Sized> std::ops::Deref for Proof<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: ProofCollection + ?Sized> std::ops::DerefMut for Proof<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T: ProofCollection> Proof<T> {
    /// Constructs a new proof from a collection of proof nodes.
    #[inline]
    #[must_use]
    pub const fn new(proof: T) -> Self {
        Self(proof)
    }
}

impl Proof<EmptyProofCollection> {
    /// Constructs a new empty proof.
    #[inline]
    #[must_use]
    pub const fn empty() -> Self {
        Self::new(EmptyProofCollection)
    }

    /// Converts an empty immutable proof into an empty mutable proof.
    #[inline]
    #[must_use]
    pub const fn into_mutable<T: Hashable>(self) -> Proof<Vec<T>> {
        Proof::new(Vec::new())
    }
}

impl<T: Hashable> Proof<Box<[T]>> {
    /// Converts an immutable proof into a mutable proof.
    #[inline]
    #[must_use]
    pub fn into_mutable(self) -> Proof<Vec<T>> {
        Proof::new(self.0.into_vec())
    }
}

impl<T: Hashable> Proof<Vec<T>> {
    /// Converts a mutable proof into an immutable proof.
    #[inline]
    #[must_use]
    pub fn into_immutable(self) -> Proof<Box<[T]>> {
        Proof::new(self.0.into_boxed_slice())
    }
}

impl<T, V> Proof<V>
where
    T: Hashable,
    V: ProofCollection<Node = T> + IntoIterator<Item = T> + FromIterator<T>,
{
    /// Joins two proofs into one.
    #[inline]
    #[must_use]
    pub fn join<O: ProofCollection<Node = T> + IntoIterator<Item = T>>(
        self,
        other: Proof<O>,
    ) -> Proof<V> {
        self.into_iter().chain(other).collect()
    }
}

impl<V: ProofCollection + FromIterator<V::Node>> FromIterator<V::Node> for Proof<V> {
    #[inline]
    fn from_iter<I: IntoIterator<Item = V::Node>>(iter: I) -> Self {
        Proof(iter.into_iter().collect())
    }
}

impl<V: ProofCollection + Extend<V::Node>> Extend<V::Node> for Proof<V> {
    #[inline]
    fn extend<I: IntoIterator<Item = V::Node>>(&mut self, iter: I) {
        self.0.extend(iter);
    }
}

impl<V: ProofCollection + IntoIterator<Item = V::Node>> IntoIterator for Proof<V> {
    type Item = V::Node;
    type IntoIter = V::IntoIter;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// Checks one node's shape against what its position in the proof and the hash
/// scheme require. `children` is the node's own child table, passed in so a
/// caller that needs it afterwards builds it once. `prev_full_path_len` is the
/// full-path length of the previous node, or `None` at the first node.
///
/// Under the Ethereum scheme the node hash covers the partial path, the value,
/// and the child slots, and nothing else. It does not cover the parent prefix
/// length, whether an inline child is a well-formed list, the shape of an
/// account value, or the difference between an empty value and no value, so
/// each of those is checked here. The position and parity checks apply under
/// both schemes.
fn check_node_shape<H: HashMode, N: Hashable>(
    node: &N,
    children: &Children<Option<HashType>>,
    prev_full_path_len: Option<usize>,
) -> Result<(), ProofError> {
    // The first node is the trie root, so it has no parent prefix. Every later
    // node is one level below the previous one, so its parent prefix is one
    // nibble longer than the previous node's key. This compares lengths only.
    // `Proof::value_digest` separately checks that each key extends the
    // previous one. Without this check a node can claim a fabricated
    // position while keeping its partial path, and therefore its hash,
    // unchanged, and the declared key decides inclusion and exclusion.
    let parent_prefix_len = node
        .full_path()
        .len()
        .checked_sub(node.partial_path().len())
        .ok_or(ProofError::UnexpectedParentPrefixLength)?;
    let position_matches = match prev_full_path_len {
        None => parent_prefix_len == 0,
        Some(prev) => parent_prefix_len.checked_sub(1) == Some(prev),
    };
    if !position_matches {
        return Err(ProofError::UnexpectedParentPrefixLength);
    }

    // Only nodes whose keys are an even number of nibbles may hold a value.
    if !node.full_path().len().is_multiple_of(2) && node.value_digest().is_some() {
        return Err(ProofError::ValueAtOddNibbleLength);
    }

    if !H::ALGORITHM.is_ethereum() {
        return Ok(());
    }

    // The Ethereum scheme only ever emits literal values.
    if matches!(node.value_digest(), Some(ValueDigest::Hash(_))) {
        return Err(ProofError::UnexpectedValueDigest);
    }

    // An empty value encodes exactly as no value, so a proof of an empty value
    // could be restated as a proof of absence. No Ethereum client writes an
    // empty value, so no honest proof carries one.
    if let Some(ValueDigest::Value(value)) = node.value_digest()
        && value.is_empty()
    {
        return Err(ProofError::EmptyValue);
    }

    // A value at account depth is the account's RLP list, and the storage root
    // the hasher splices into its third field is the only place the hash
    // commits to the node's children. A value the splice cannot handle is
    // hashed as raw bytes, so two nodes with different children would hash the
    // same. Without children the hash still commits to the path and value, so
    // such a node is allowed.
    if node.full_path().len() == ACCOUNT_DEPTH_NIBBLES
        && children.count() > 0
        && let Some(ValueDigest::Value(account)) = node.value_digest()
        && RlpList::parse(account)
            .and_then(|fields| fields.nth_bytes(2))
            .is_err()
    {
        return Err(ProofError::MalformedAccountValue);
    }

    // An inline child is exactly one RLP list shorter than 32 bytes. Anything
    // else lets a peer re-partition a branch's payload into different children
    // with the same hash.
    for (_, child) in children {
        if let Some(HashType::Rlp(inline)) = child
            && check_inline_node(inline).is_err()
        {
            return Err(ProofError::MalformedInlineChild);
        }
    }

    Ok(())
}

/// A trait representing a collection of proof nodes.
///
/// This allows [`Proof`] to be generic over different types of collections such
/// a `Box<[T]>` or `Vec<T>`, where `T` implements the `Hashable` trait.
pub trait ProofCollection: AsRef<[Self::Node]> {
    /// The type of nodes in the proof collection.
    type Node: Hashable;
}

impl<T: Hashable> ProofCollection for [T] {
    type Node = T;
}

impl<T: Hashable> ProofCollection for Box<[T]> {
    type Node = T;
}

impl<T: Hashable> ProofCollection for Vec<T> {
    type Node = T;
}

/// A zero-sized type to represent an empty proof collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct EmptyProofCollection;

impl AsRef<[ProofNode]> for EmptyProofCollection {
    #[inline]
    fn as_ref(&self) -> &[ProofNode] {
        &[]
    }
}

impl ProofCollection for EmptyProofCollection {
    type Node = ProofNode;
}

/// Returns the next nibble in `c` after `b`.
/// Returns None if `b` is not a strict prefix of `c`.
fn next_nibble(b: impl IntoSplitPath, c: impl IntoSplitPath) -> Option<PathComponent> {
    let b = b.into_split_path();
    let c = c.into_split_path();
    match b.longest_common_prefix(c).split_first_parts() {
        (None, Some((c, _)), _) => Some(c),
        _ => None,
    }
}

fn verify_opt_value_digest(
    expected_value: Option<impl AsRef<[u8]>>,
    found_value: Option<ValueDigest<impl AsRef<[u8]>>>,
) -> Result<(), ProofError> {
    match (expected_value, found_value) {
        (None, None) => Ok(()),
        (Some(_), None) => Err(ProofError::ExpectedValue),
        (None, Some(_)) => Err(ProofError::UnexpectedValue),
        (Some(ref expected), Some(found)) if found.verify(expected) => Ok(()),
        (Some(_), Some(_)) => Err(ProofError::ValueMismatch),
    }
}

/// The type of serialized proof.
///
/// This enum is used internally during proof serialization and deserialization to
/// identify the format and contents of a proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProofType {
    /// A proof for a single key/value pair.
    ///
    /// A proof is a sequence of nodes from the root to a specific node.
    /// Each node in the path includes the hash of its child nodes, allowing
    /// for verification of the integrity of the path.
    ///
    /// A single proof includes the full key and value (if present) of the target
    /// node.
    Single = 0,
    /// A range proof for all key/value pairs over a specific key range.
    ///
    /// A range proof includes a key proof for the beginning and end of the
    /// range, as well as all key/value pairs in the range.
    Range = 1,
    /// A change proof for all key/value pairs that changed between two
    /// versions of the tree.
    ///
    /// A change proof includes a key proof for the beginning and end of the
    /// changed range, as well as all key/value pairs that changed.
    Change = 2,
}

impl ProofType {
    /// Parse a byte into a [`ProofType`].
    #[must_use]
    pub const fn new(v: u8) -> Option<Self> {
        match v {
            0 => Some(ProofType::Single),
            1 => Some(ProofType::Range),
            2 => Some(ProofType::Change),
            _ => None,
        }
    }

    /// Human readable name for the [`ProofType`]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ProofType::Single => "single",
            ProofType::Range => "range",
            ProofType::Change => "change",
        }
    }
}

#[cfg(test)]
mod tests {
    use firewood_macros::hash_mode;
    use firewood_storage::EthHash;
    use firewood_storage::HashMode;
    use firewood_storage::MerkleDbHash;

    use super::*;

    /// An absent value and a present zero-length value hash identically, so the
    /// verifier rejects a node that carries an empty value.
    #[test]
    fn empty_value_is_rejected() {
        let absent = make_node(&[1, 2], 0, None, DenseChildren::new());
        let empty = make_node(&[1, 2], 0, Some(b""), DenseChildren::new());
        assert_eq!(EthHash::to_hash(&absent), EthHash::to_hash(&empty));

        let root_hash: TrieHash = EthHash::to_hash(&absent).into_triehash();
        let key = [0x12u8];
        assert!(matches!(
            Proof::new(vec![absent]).value_digest(
                key.as_slice(),
                &root_hash,
                NodeHashAlgorithm::Ethereum
            ),
            Ok(None)
        ));
        assert!(matches!(
            Proof::new(vec![empty]).value_digest(
                key.as_slice(),
                &root_hash,
                NodeHashAlgorithm::Ethereum
            ),
            Err(ProofError::EmptyValue)
        ));
    }

    /// A later node moved two nibbles deeper, with its partial path and so its
    /// hash unchanged, still hangs off the same nibble of its parent, so the
    /// prefix-of-next-key check does not notice. The verifier rejects the node
    /// because its parent prefix is not the previous key plus one nibble.
    #[test]
    fn relabelled_later_node_is_rejected() {
        use firewood_storage::U4;
        let value = [0x55u8; 40];
        let honest_leaf = make_node(&[3, 0], 1, Some(&value), DenseChildren::new());
        let forged_leaf = make_node(&[3, 0xa, 0xb, 0], 3, Some(&value), DenseChildren::new());
        assert_eq!(
            EthHash::to_hash(&honest_leaf),
            EthHash::to_hash(&forged_leaf)
        );

        let mut children = DenseChildren::new();
        children.insert(U4::new_masked(3), EthHash::to_hash(&honest_leaf));
        let root = make_node(&[], 0, None, children);
        let root_hash: TrieHash = EthHash::to_hash(&root).into_triehash();

        let honest = Proof::new(vec![root.clone(), honest_leaf]);
        let forged = Proof::new(vec![root, forged_leaf]);
        assert!(matches!(
            honest.value_digest([0x30u8].as_slice(), &root_hash, NodeHashAlgorithm::Ethereum),
            Ok(Some(ValueDigest::Value(v))) if v == value.as_slice()
        ));
        assert!(matches!(
            forged.value_digest([0x30u8].as_slice(), &root_hash, NodeHashAlgorithm::Ethereum),
            Err(ProofError::UnexpectedParentPrefixLength)
        ));
    }

    /// Relabelling a node's declared position leaves its hash unchanged, so a
    /// diverging first nibble would read as an exclusion proof. The verifier
    /// rejects the node because its parent prefix does not match its position.
    #[test]
    fn relabelled_node_position_is_rejected() {
        use firewood_storage::U4;
        let mk = || {
            let mut c = DenseChildren::new();
            c.insert(U4::new_masked(3), HashType::from([0xABu8; 32]));
            c
        };
        let honest = make_node(&[], 0, None, mk());
        let forged = make_node(&[0xa, 0xb], 2, None, mk());
        assert_eq!(EthHash::to_hash(&honest), EthHash::to_hash(&forged));

        let root_hash: TrieHash = EthHash::to_hash(&honest).into_triehash();
        let hp = Proof::new(vec![honest]);
        let fp = Proof::new(vec![forged]);
        assert!(matches!(
            hp.value_digest([0x30u8].as_slice(), &root_hash, NodeHashAlgorithm::Ethereum),
            Err(ProofError::ExclusionProofMissingChild)
        ));
        assert!(matches!(
            fp.value_digest([0x30u8].as_slice(), &root_hash, NodeHashAlgorithm::Ethereum),
            Err(ProofError::UnexpectedParentPrefixLength)
        ));
    }

    /// Zero-length inline children contribute nothing to the preimage, so the
    /// payload can be re-partitioned to hide a present child with the hash
    /// unchanged. The verifier rejects the malformed children.
    #[test]
    fn zero_length_inline_children_are_rejected() {
        use firewood_storage::U4;
        let (h1, h2) = ([0xAAu8; 32], [0xBBu8; 32]);
        let mut honest_ch = DenseChildren::new();
        honest_ch.insert(U4::new_masked(3), HashType::from(h1));
        honest_ch.insert(U4::new_masked(5), HashType::from(h2));
        let honest = make_node(&[], 0, None, honest_ch);

        let mut payload: Vec<u8> = Vec::new();
        for i in 0..16u8 {
            match i {
                3 => {
                    payload.push(0xa0);
                    payload.extend_from_slice(&h1);
                }
                5 => {
                    payload.push(0xa0);
                    payload.extend_from_slice(&h2);
                }
                _ => payload.push(0x80),
            }
        }
        payload.push(0x80);
        assert_eq!(payload.len(), 81);

        let mut forged_ch = DenseChildren::new();
        for i in 0..16u8 {
            if i == 3 {
                continue;
            }
            let inline: smallvec::SmallVec<[u8; 32]> = if i == 4 {
                payload[1..80].iter().copied().collect()
            } else {
                smallvec::SmallVec::new()
            };
            forged_ch.insert(U4::new_masked(i), HashType::Rlp(inline));
        }
        let forged = make_node(&[], 0, None, forged_ch);
        assert_eq!(EthHash::to_hash(&honest), EthHash::to_hash(&forged));

        let root_hash: TrieHash = EthHash::to_hash(&honest).into_triehash();
        let fp = Proof::new(vec![forged]);
        assert!(matches!(
            fp.value_digest([0x30u8].as_slice(), &root_hash, NodeHashAlgorithm::Ethereum),
            Err(ProofError::MalformedInlineChild)
        ));
    }

    /// A length bound alone is not enough. Here the honest payload is
    /// re-partitioned into raw items of 1 to 31 bytes, with the hidden child
    /// declared absent where the honest stream has a 0x80 byte, so the hash is
    /// unchanged. None of the items is a complete RLP list, so the verifier
    /// rejects them.
    #[test]
    fn repartitioned_inline_children_are_rejected() {
        use firewood_storage::U4;
        let (h1, h2) = ([0xAAu8; 32], [0xBBu8; 32]);
        let mut honest_ch = DenseChildren::new();
        honest_ch.insert(U4::new_masked(3), HashType::from(h1));
        honest_ch.insert(U4::new_masked(5), HashType::from(h2));
        let honest = make_node(&[], 0, None, honest_ch);

        // Honest child stream: 80 80 80 | a0 h1 | 80 | a0 h2 | 80 x10, then the value 80.
        let mut stream: Vec<u8> = vec![0x80, 0x80, 0x80, 0xa0];
        stream.extend_from_slice(&h1);
        stream.push(0x80);
        stream.push(0xa0);
        stream.extend_from_slice(&h2);
        stream.extend(std::iter::repeat_n(0x80, 10));
        assert_eq!(stream.len(), 80);

        // Items 0..2 cover bytes 0..36 as 1 + 4 + 31. Item 3 is absent and lands on
        // the honest 0x80 at byte 36. Items 4 and 5 split the a0 h2 run as 31 + 2.
        // The remaining ten children are one 0x80 each.
        let raw = |r: std::ops::Range<usize>| HashType::Rlp(stream[r].iter().copied().collect());
        let mut forged_ch = DenseChildren::new();
        forged_ch.insert(U4::new_masked(0), raw(0..1));
        forged_ch.insert(U4::new_masked(1), raw(1..5));
        forged_ch.insert(U4::new_masked(2), raw(5..36));
        // slot 3: declared absent, emits 0x80 = stream[36]
        forged_ch.insert(U4::new_masked(4), raw(37..68));
        forged_ch.insert(U4::new_masked(5), raw(68..70));
        for i in 6..16u8 {
            forged_ch.insert(
                U4::new_masked(i),
                raw(70 + usize::from(i) - 6..71 + usize::from(i) - 6),
            );
        }
        let forged = make_node(&[], 0, None, forged_ch);
        for (_, child) in &forged.child_hashes {
            if let Some(HashType::Rlp(r)) = child {
                assert!(
                    (1..=31).contains(&r.len()),
                    "every raw item is within 1..=31"
                );
            }
        }
        assert_eq!(EthHash::to_hash(&honest), EthHash::to_hash(&forged));

        let root_hash: TrieHash = EthHash::to_hash(&honest).into_triehash();
        let fp = Proof::new(vec![forged]);
        assert!(matches!(
            fp.value_digest([0x30u8].as_slice(), &root_hash, NodeHashAlgorithm::Ethereum),
            Err(ProofError::MalformedInlineChild)
        ));
    }

    /// At account depth, a value the storage-root splice cannot handle is hashed
    /// as raw bytes, so two nodes with different children hash the same. The
    /// verifier rejects the value.
    #[test]
    fn malformed_account_value_is_rejected() {
        use firewood_storage::U4;
        let not_an_account: &[u8] = b"\x83abc";
        let key64: Vec<u8> = vec![1u8; 64];
        let mk = |a: u8, b: u8| {
            let mut c = DenseChildren::new();
            c.insert(U4::new_masked(a), HashType::from([a; 32]));
            c.insert(U4::new_masked(b), HashType::from([b; 32]));
            c
        };
        let x = make_node(&key64, 0, Some(not_an_account), mk(1, 2));
        let y = make_node(&key64, 0, Some(not_an_account), mk(7, 9));
        assert_eq!(EthHash::to_hash(&x), EthHash::to_hash(&y));

        let root_hash: TrieHash = EthHash::to_hash(&x).into_triehash();
        let proof = Proof::new(vec![x]);
        assert!(matches!(
            proof.value_digest(
                [1u8; 32].as_slice(),
                &root_hash,
                NodeHashAlgorithm::Ethereum
            ),
            Err(ProofError::MalformedAccountValue)
        ));
    }

    /// Build a `ProofNode` at the given nibble path with the given children and value.
    fn make_node(
        nibbles: &[u8],
        parent_prefix_len: usize,
        value: Option<&[u8]>,
        child_hashes: DenseChildren<HashType>,
    ) -> ProofNode {
        let key: PathBuf = nibbles
            .iter()
            .map(|&b| PathComponent(firewood_storage::U4::new_masked(b)))
            .collect();
        ProofNode {
            key,
            partial_len: parent_prefix_len,
            value_digest: value.map(|v| ValueDigest::Value(v.to_vec().into_boxed_slice())),
            child_hashes,
        }
    }

    /// A storage-child proof node at the single-storage-child fold position with
    /// `partial_len == 0` (empty parent prefix) is rejected with `UnexpectedHash`.
    /// `partial_len` is an independent wire field, so a proof can carry a
    /// correctly sized key and set only `partial_len` to 0.
    #[test]
    fn fold_rejects_zero_partial_len_storage_child() {
        use firewood_storage::U4;

        // Account branch at depth 64 (64 nibbles) with exactly one child at nibble 1.
        let account_nibbles: Vec<u8> = vec![1u8; 64];
        // Storage child: full 128-nibble key (account ++ branch nibble ++ slot),
        // i.e. the correct fixed size — but with a tampered parent-prefix length.
        let mut child_nibbles = account_nibbles.clone();
        child_nibbles.push(1); // branch nibble
        child_nibbles.extend([0u8; 63]);
        let storage_child = make_node(&child_nibbles, 0, Some(b"v"), DenseChildren::new());

        let mut account_children = DenseChildren::new();
        account_children.insert(U4::new_masked(1), HashType::from([0xABu8; 32]));
        let account = make_node(&account_nibbles, 0, None, account_children);
        let root_hash: TrieHash = EthHash::to_hash(&account).into_triehash();

        let proof = Proof::new(vec![account, storage_child]);

        // Proven key bytes whose nibble expansion equals `child_nibbles`:
        // [0x11; 32] => 64 nibbles of 1, then 0x10 => nibbles 1,0, then zeros.
        let mut proven_key = vec![0x11u8; 32];
        proven_key.push(0x10);
        proven_key.extend([0x00u8; 31]);

        assert!(matches!(
            proof.value_digest(proven_key.as_slice(), &root_hash, EthHash::ALGORITHM,),
            Err(ProofError::UnexpectedHash { .. })
        ));
    }

    /// A proof for key B (nibble 3) must not be accepted as an exclusion
    /// proof for key C (nibble 5).
    #[hash_mode]
    #[test]
    fn proof_for_wrong_branch_is_rejected<H: HashMode>() {
        // Leaf at nibble path [3, 0] with a value.
        let leaf = make_node(&[3, 0], 1, Some(b"val_b"), DenseChildren::new());
        let leaf_hash = H::to_hash(&leaf);

        // Root branch with children at nibbles 3 and 5.
        let mut root_children = DenseChildren::new();
        root_children.insert(firewood_storage::U4::new_masked(3), leaf_hash);
        root_children.insert(
            firewood_storage::U4::new_masked(5),
            HashType::from([0xCC; 32]),
        );
        let root = make_node(&[], 0, None, root_children);
        let root_hash: TrieHash = H::to_hash(&root).into_triehash();

        let proof = Proof::new(vec![root, leaf]);

        // Verifying against key [0x30] (nibble path [3, 0]) should succeed
        // — this is the key the proof was built for.
        assert!(
            proof
                .value_digest([0x30u8], &root_hash, H::ALGORITHM,)
                .is_ok()
        );

        // Verifying against key [0x50] (nibble path [5, 0]) must fail
        // — the proof goes to nibble 3, not nibble 5.
        assert!(matches!(
            proof.value_digest([0x50u8], &root_hash, H::ALGORITHM,),
            Err(ProofError::ShouldBePrefixOfNextKey),
        ));
    }

    /// Under the Ethereum scheme a hashed value digest must be rejected
    /// outright. It cannot be caught by the root-hash check: eth's preimage
    /// encoding ignores a `Hash` digest, so a node carrying one hashes exactly
    /// like the valueless node it was forged from. Without the guard, such a
    /// proof would verify as asserting a value the trie does not hold.
    #[test]
    fn eth_hashed_value_digest_is_rejected() {
        use firewood_storage::U4;

        // Honest trie: a root branch with two children and no value.
        let leaf = make_node(&[3, 0], 1, Some(b"val_b"), DenseChildren::new());
        let mut root_children = DenseChildren::new();
        root_children.insert(U4::new_masked(3), EthHash::to_hash(&leaf));
        root_children.insert(U4::new_masked(5), HashType::from([0xCCu8; 32]));
        let honest_root = make_node(&[], 0, None, root_children.clone());
        let root_hash: TrieHash = EthHash::to_hash(&honest_root).into_triehash();

        // Forged root: same structure, plus a fabricated hashed digest for the
        // empty key.
        let mut forged_root = make_node(&[], 0, None, root_children);
        forged_root.value_digest = Some(ValueDigest::Hash(HashType::from([0xABu8; 32])));

        // The forgery is invisible to the hash check.
        assert_eq!(
            EthHash::to_hash(&forged_root),
            EthHash::to_hash(&honest_root),
            "eth preimage encoding must ignore a Hash digest for this test to be meaningful"
        );

        // So the guard has to reject it explicitly.
        assert!(matches!(
            Proof::new(vec![forged_root]).value_digest(
                b"",
                &root_hash,
                NodeHashAlgorithm::Ethereum,
            ),
            Err(ProofError::UnexpectedValueDigest),
        ));
    }
}

// Copyright (C) 2023, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! # `NodeStore` Module
//!
//! The main module for nodestore functionality, containing core types, traits, and operations
//! for managing merkle trie data in Firewood.
//!
//! ## Module Structure
//!
//! The nodestore module is organized into several specialized submodules:
//!
//! - [`alloc`] - Memory allocation and area management for nodes in the linear store
//! - [`hash`] - Node hashing functionality, including specialized ethereum hash processing
//! - [`header`] - `NodeStore` header structure and validation logic
//! - [`persist`] - Persistence operations for writing nodes and metadata to storage
//!
//! ## Types
//!
//! This module defines the primary types for nodestore operations:
//!
//! - [`NodeStore<T, S>`] - The main nodestore container parameterized by state type and storage
//!
//! `T` is one of the following state types:
//! - [`Committed`] - For a committed revision with no in-memory changes
//! - [`Mutable<Propose>`] - For a proposal being actively modified with in-memory nodes
//! - [`ImmutableProposal`] - For a proposal that has been hashed and assigned addresses
//! - [`Mutable<Recon>`] - For a reconstruction workspace being actively modified
//! - [`Reconstructed`] - For a reconstructed read-only view created by applying a batch linearly
//!
//! The nodestore follows two lifecycle patterns:
//! ```text
//! Proposal:       Committed -> Mutable<Propose> -> Arc<ImmutableProposal> -> Committed
//! Reconstruction: Committed/Reconstructed -> Mutable<Recon> -> Reconstructed
//! ```
//!
//! ## Traits
//!
//! - **`NodeReader`** - Interface for reading nodes by address
//! - **`RootReader`** - Interface for accessing the root node
//! - **`HashedNodeReader`** - Interface for immutable merkle trie access
//! - **`Parentable`** - Trait for nodestores that can have children

pub(crate) mod alloc;
pub(crate) mod hash;
pub(crate) mod hash_algo;
pub(crate) mod header;
pub(crate) mod persist;
pub(crate) mod primitives;

// Re-export types from alloc module
pub use alloc::NodeAllocator;
use std::fmt::Debug;
use std::io::Error;
use std::io::ErrorKind;
/// The [`NodeStore`] handles the serialization of nodes and
/// free space management of nodes in the page store. It lays out the format
/// of the [`PageStore`]. More specifically, it places a [`FileIdentifyingMagic`]
/// and a [`FreeSpaceHeader`] at the beginning
///
/// Nodestores represent a revision of the trie. There are four types of nodestores:
/// - `Committed`: A committed revision of the trie. It has no in-memory changes.
/// - `Mutable<Propose>`: A proposal that is still being modified. It has some nodes in memory, a delete list, and a parent.
/// - `Mutable<Recon>`: A reconstruction workspace being actively modified. It has in-memory nodes but no delete list or parent.
/// - `ImmutableProposal`: A proposal that has been hashed and assigned addresses. It has no in-memory changes.
/// - `Reconstructed`: A reconstructed view that supports read operations and linear reconstruction.
///
/// See [NodeStore Lifecycle](https://ava-labs.github.io/firewood/concepts/nodestore-lifecycle.html)
/// in the Firewood book for a diagram of how these states convert into each other.
use std::marker::PhantomData;
use std::mem::take;
use std::num::NonZeroU64;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Instant;

use firewood_metrics::firewood_counter;
use firewood_metrics::firewood_histogram;
pub use hash::fix_account_storage_root_value;
pub use hash::hash_node_as_storage_trie_root_for_node;
pub use hash::hash_node_as_storage_trie_root_parts;
pub use hash_algo::NodeHashAlgorithm;
pub use hash_algo::NodeHashAlgorithmTryFromIntError;
// Re-export types from header module
pub use header::{CargoVersion, GitDescribe, NodeStoreHeader};
pub use primitives::AreaIndex;
pub use primitives::LinearAddress;
use smallvec::SmallVec;

use super::linear::WritableStorage;
use crate::CacheReadStrategy;
use crate::Child;
use crate::FileIoError;
use crate::HashMode;
use crate::HashType;
use crate::Path;
use crate::ReadableStorage;
use crate::SharedNode;
use crate::TrieHash;
use crate::arc_swap_triomphe::TriompheArc;
use crate::hashednode::hash_node;
use crate::linear::OffsetReader;
use crate::linear::ReadableNodeMode;
use crate::logger::debug;
use crate::logger::trace;
use crate::node::Node;
use crate::node::branch::ReadSerializable as _;
use crate::node::persist::MaybePersistedNode;

/// Initial size for the bump allocator used in node serialization batches.
/// Set to the maximum area size to minimize allocations for large nodes.
const INITIAL_BUMP_SIZE: usize = AreaIndex::MAX_AREA_SIZE as usize;

impl<S, H> NodeStore<Committed, S, H> {
    /// Returns the [`CommittedId`] that uniquely identifies this committed
    /// revision. This is the identity used to validate a proposal's parent
    /// at commit time; root hash alone would not distinguish hash-equal
    /// revisions like the two ends of an A→B→A round-trip.
    #[must_use]
    pub const fn committed_id(&self) -> CommittedId {
        self.kind.id
    }
}

impl<S: ReadableStorage, H: HashMode> NodeStore<Committed, S, H> {
    /// Creates a new `NodeStore` using the provided header and storage.
    ///
    /// The header should be read using [`NodeStoreHeader::read_from_storage`] before calling this.
    /// This separation allows callers to manage the header lifecycle independently.
    ///
    /// `deleted_node_tracking` controls whether proposals record removed and
    /// replaced nodes in the future-delete log; see [`DeletedNodeTracking`]. It is
    /// propagated to every nodestore derived from this one.
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if the root node cannot be read from storage.
    pub fn open(
        header: &NodeStoreHeader,
        storage: Arc<S>,
        deleted_node_tracking: DeletedNodeTracking,
    ) -> Result<Self, FileIoError> {
        let mut nodestore = Self {
            kind: Committed::default(),
            storage,
            must_recompute_storage_hash: header.must_recompute_storage_hash(),
            deleted_node_tracking,
            _hash_mode: PhantomData,
        };

        if let Some(root_address) = header.root_address() {
            let root_hash = if let Some(hash) = header.root_hash() {
                HashType::from(hash)
            } else {
                debug!("No root hash in header; computing from disk");
                nodestore
                    .read_node_from_disk(root_address, ReadableNodeMode::Open)
                    .map(|n| hash_node::<H>(&n, &Path(SmallVec::default())))?
            };

            nodestore.kind.root = Some(Child::AddressWithHash(root_address, root_hash));
        }

        Ok(nodestore)
    }

    /// Create a new, empty, Committed [`NodeStore`].
    ///
    /// `deleted_node_tracking` controls whether proposals build the future-delete
    /// log; see [`DeletedNodeTracking`].
    #[must_use]
    pub fn new_empty_committed(
        storage: Arc<S>,
        deleted_node_tracking: DeletedNodeTracking,
    ) -> Self {
        Self {
            storage,
            kind: Committed::default(),
            // Fresh in-memory store: writes go through current code, which
            // persists correct storageRoots at hash time, so proofs do not
            // need to recompute them.
            must_recompute_storage_hash: header::Version::new().must_recompute_storage_hash(),
            deleted_node_tracking,
            _hash_mode: PhantomData,
        }
    }

    /// Create a new Committed [`NodeStore`] with a specified root node.
    ///
    /// This constructor is used when you have an existing root node at a known
    /// address and hash, typically when reconstructing a [`NodeStore`] from
    /// a committed state.
    ///
    /// ## Errors
    ///
    /// This method reads the root node and verifies that it matches the expected
    /// value. If this read fails or if the hash does not match, an error is
    /// returned
    pub(crate) fn with_root(
        root_hash: HashType,
        root_address: LinearAddress,
        storage: Arc<S>,
        deleted_node_tracking: DeletedNodeTracking,
    ) -> Result<Self, FileIoError> {
        // Read the on-disk version so account-storage-root recomputation at
        // proof time happens iff the persisted data predates the hfix.
        let header = NodeStoreHeader::read_from_storage(&*storage, H::ALGORITHM)?;
        // first construct a nodestore without a root
        let mut nodestore = NodeStore {
            kind: Committed::default(),
            storage,
            must_recompute_storage_hash: header.must_recompute_storage_hash(),
            deleted_node_tracking,
            _hash_mode: PhantomData,
        };

        let node = nodestore.read_node(root_address)?;

        if hash_node::<H>(node.as_ref(), &Path::new()) == root_hash {
            nodestore.kind.root = Some(Child::AddressWithHash(root_address, root_hash));
            Ok(nodestore)
        } else {
            Err(FileIoError::new(
                std::io::Error::other("hash verification failed"),
                None,
                root_address.get(),
                None,
            ))
        }
    }

    /// Returns the length of the deleted list for this `NodeStore`.
    #[must_use]
    pub fn deleted_len(&self) -> usize {
        self.kind.deleted.len()
    }
}

impl<S: ReadableStorage, H> NodeStore<Committed, S, H> {
    /// Get the underlying storage for a `NodeStore`.
    #[must_use]
    pub const fn storage(&self) -> &Arc<S> {
        &self.storage
    }
}

/// Some nodestore kinds implement Parentable.
///
/// This means that the nodestore can have children.
/// Only [`ImmutableProposal`] and [Committed] implement this trait.
/// [`Mutable<Propose>`] and [`Mutable<Recon>`] do not implement this trait because they are not valid parents.
/// [`ProposalSource`] builds the [`NodeStoreParent`] a child proposal holds.
/// TODO(rkuris): Maybe this can be renamed to `ImmutableNodestore`
pub trait Parentable {
    /// Returns the root of this nodestore as a [`Child`]
    fn root_as_child(&self) -> Option<&Child>;
    /// Returns the root hash of this nodestore. This works because all parentable nodestores have a hash
    fn root_hash(&self) -> Option<TrieHash> {
        self.root_as_child()
            .and_then(Child::hash)
            .map(TrieHash::from)
    }
    /// Returns the root node
    fn root(&self) -> Option<MaybePersistedNode> {
        self.root_as_child().map(Child::as_maybe_persisted_node)
    }
    /// Returns the persisted address of the root node, if any.
    fn root_address(&self) -> Option<LinearAddress> {
        self.root_as_child().and_then(Child::persisted_address)
    }
}

/// A [`Parentable`] nodestore kind that a proposal can be built on.
///
/// The parent is passed as the caller's `Arc` so a committed parent can be
/// held by the proposal, the same way [`ReconstructionSource::committed_anchor`]
/// pins the revision under a reconstruction. See [`NodeStoreParent::Committed`].
pub trait ProposalSource<S, H>: Parentable + Sized {
    /// Returns the parent that a proposal built on `this` holds.
    fn as_nodestore_parent(this: &Arc<NodeStore<Self, S, H>>) -> NodeStoreParent<S, H>;
}

impl<S, H> Parentable for Arc<ImmutableProposal<S, H>> {
    fn root_as_child(&self) -> Option<&Child> {
        self.root.as_ref()
    }
}

impl<S, H> ProposalSource<S, H> for Arc<ImmutableProposal<S, H>> {
    fn as_nodestore_parent(this: &Arc<NodeStore<Self, S, H>>) -> NodeStoreParent<S, H> {
        NodeStoreParent::Proposed(Arc::clone(&this.kind))
    }
}

impl<S, H> ImmutableProposalNodeStore<S, H> {
    /// When an immutable proposal commits, we need to reparent any proposal that
    /// has the committed proposal as its parent.
    ///
    /// `committed` is the revision `self` now lives in. A reparented proposal
    /// holds it as its [`NodeStoreParent::Committed`] parent.
    pub fn commit_reparent(
        &self,
        other: &ImmutableProposalNodeStore<S, H>,
        committed: &Arc<CommittedNodeStore<S, H>>,
    ) {
        other.kind.commit_reparent(&self.kind, committed);
    }
}

impl Parentable for Committed {
    fn root_as_child(&self) -> Option<&Child> {
        self.root.as_ref()
    }
}

impl<S, H> ProposalSource<S, H> for Committed {
    fn as_nodestore_parent(this: &Arc<NodeStore<Self, S, H>>) -> NodeStoreParent<S, H> {
        NodeStoreParent::Committed(Arc::clone(this))
    }
}

impl<S: ReadableStorage, H: HashMode> MutableProposalNodeStore<S, H> {
    /// Create a new proposal [`NodeStore`] from a parent [`NodeStore`].
    ///
    /// The proposal inherits the parent's hash mode `H`, so it hashes under `H`
    /// when finalized into an [`ImmutableProposal`]. A `Db<H>` builds proposals
    /// on top of its `H`-typed committed revisions, so the database's hash mode
    /// flows through into hashing.
    ///
    /// The proposal holds `parent` through [`ProposalSource::as_nodestore_parent`].
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if the parent root cannot be read.
    pub fn new<F: ProposalSource<S, H>>(
        parent: &Arc<NodeStore<F, S, H>>,
    ) -> Result<Self, FileIoError> {
        let mut deleted = Vec::default();
        let root = if let Some(ref root) = parent.kind.root() {
            // Record the replaced root in the future-delete log, unless delete
            // tracking is off because the log will never be consumed.
            if parent.deleted_node_tracking.is_enabled() {
                deleted.push(root.clone());
            }
            let root = triomphe::Arc::unwrap_or_clone(root.as_shared_node(parent)?);
            Some(root)
        } else {
            None
        };
        let kind = Mutable {
            root,
            inner: Propose {
                deleted,
                parent: F::as_nodestore_parent(parent),
            },
        };
        Ok(NodeStore {
            kind,
            storage: parent.storage.clone(),
            must_recompute_storage_hash: parent.must_recompute_storage_hash,
            deleted_node_tracking: parent.deleted_node_tracking,
            _hash_mode: PhantomData,
        })
    }

    /// Marks the node at `addr` as deleted in this proposal.
    ///
    /// No-op when delete tracking is disabled, since the future-delete log
    /// would never be consumed.
    pub fn delete_node(&mut self, node: MaybePersistedNode) {
        if self.deleted_node_tracking.is_enabled() {
            trace!("Pending delete at {node:?}");
            self.kind.inner.deleted.push(node);
        }
    }

    /// Take the nodes that have been marked as deleted in this proposal.
    pub fn take_deleted_nodes(&mut self) -> Vec<MaybePersistedNode> {
        take(&mut self.kind.inner.deleted)
    }

    /// Adds to the nodes deleted in this proposal.
    ///
    /// No-op when delete tracking is disabled, since the future-delete log
    /// would never be consumed.
    pub fn delete_nodes(&mut self, nodes: &[MaybePersistedNode]) {
        if self.deleted_node_tracking.is_enabled() {
            self.kind.inner.deleted.extend_from_slice(nodes);
        }
    }

    /// Creates a new [`NodeStore`] from a root node, inheriting the parent from another proposal.
    #[must_use]
    pub fn from_root(parent: &MutableProposalNodeStore<S, H>, root: Option<Node>) -> Self {
        NodeStore {
            kind: Mutable {
                root,
                inner: Propose {
                    deleted: Vec::default(),
                    parent: parent.kind.inner.parent.clone(),
                },
            },
            storage: parent.storage.clone(),
            must_recompute_storage_hash: parent.must_recompute_storage_hash,
            deleted_node_tracking: parent.deleted_node_tracking,
            _hash_mode: PhantomData,
        }
    }
}

impl<K: MutableKind, S: ReadableStorage, H: HashMode> NodeStore<Mutable<K>, S, H> {
    /// Reads a node for update, marking it as replaced (logically deleted).
    ///
    /// Reads the node from cache or disk, then calls [`MutableKind::track_deleted`] on the
    /// kind-specific inner state. For [`Propose`] this records the node in the delete list;
    /// for [`Recon`] it is a no-op.
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if the node cannot be read.
    #[inline]
    pub fn read_for_update(&mut self, node: MaybePersistedNode) -> Result<Node, FileIoError> {
        let arc_wrapped_node = match node.persisted_address() {
            Some(addr) => match self.storage.take_cached_node(addr) {
                Some(cached) => cached,
                None => self.read_node_uncached(addr)?,
            },
            None => node.as_shared_node(self)?,
        };
        // Skip building the future-delete log when delete tracking is off
        // (it would never be consumed). This branch is on an immutable flag
        // and is perfectly predicted.
        if self.deleted_node_tracking.is_enabled() {
            self.kind.inner.track_deleted(node);
        }
        Ok(triomphe::Arc::unwrap_or_clone(arc_wrapped_node))
    }
}

impl<S: ReadableStorage, H: HashMode> NodeStore<Mutable<Recon<S, H>>, S, H> {
    /// Create a new mutable nodestore for reconstruction from a read-capable parent.
    ///
    /// Unlike [`NodeStore::new`], this constructor does not require `Parentable`.
    /// It is intended for linear reconstruction flows (e.g. historical or reconstructed views)
    /// that should not participate in proposal parent/reparent semantics.
    ///
    /// `parent_anchor` is the committed revision to retain so it cannot be
    /// reaped while this reconstruction (and any `Reconstructed` derived from
    /// it) is alive. It is propagated to [`Reconstructed::parent_anchor`].
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if the parent root cannot be read.
    pub(crate) fn new_for_reconstruction<T>(
        parent: &NodeStore<T, S, H>,
        parent_anchor: Arc<NodeStore<Committed, S, H>>,
    ) -> Result<Self, FileIoError>
    where
        NodeStore<T, S, H>: TrieReader,
    {
        let root = if let Some(root) = parent.root_as_maybe_persisted_node() {
            let root = triomphe::Arc::unwrap_or_clone(root.as_shared_node(parent)?);
            Some(root)
        } else {
            None
        };

        Ok(NodeStore {
            kind: Mutable {
                root,
                inner: Recon { parent_anchor },
            },
            storage: parent.storage.clone(),
            must_recompute_storage_hash: parent.must_recompute_storage_hash,
            deleted_node_tracking: parent.deleted_node_tracking,
            _hash_mode: PhantomData,
        })
    }
}

impl<T: ReconstructionSource<S, H>, S: ReadableStorage, H: HashMode> NodeStore<T, S, H>
where
    NodeStore<T, S, H>: TrieReader,
    Self: Sized,
{
    /// Create a mutable reconstruction child from a committed revision, an
    /// immutable proposal, or a reconstructed parent.
    ///
    /// The [`ReconstructionSource`] bound picks the committed revision to pin
    /// against reaping for the lifetime of the resulting view.
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if the parent root cannot be read.
    pub fn reconstruction_child(
        self: &Arc<Self>,
    ) -> Result<MutableReconNodeStore<S, H>, FileIoError> {
        let anchor = T::committed_anchor(self);
        NodeStore::new_for_reconstruction(self, anchor)
    }
}

impl<T, S, H> NodeStore<Mutable<T>, S, H> {
    /// Returns the root of this mutable nodestore.
    pub const fn root_mut(&mut self) -> &mut Option<Node> {
        &mut self.kind.root
    }
}

impl<S: WritableStorage, H: HashMode> MutableProposalNodeStore<S, H> {
    /// Creates a new, empty, [`NodeStore`].
    /// This is used during testing and during the creation of an in-memory merkle for proofs.
    ///
    /// `deleted_node_tracking` controls whether proposals build the future-delete
    /// log; see [`DeletedNodeTracking`].
    pub fn new_empty_proposal(storage: Arc<S>, deleted_node_tracking: DeletedNodeTracking) -> Self {
        // A fresh empty revision stands in as the parent. Its id belongs to no
        // revision in any queue, so this proposal can never commit through
        // `commit_critical_section`.
        let parent = Arc::new(NodeStore::new_empty_committed(
            Arc::clone(&storage),
            deleted_node_tracking,
        ));
        NodeStore {
            kind: Mutable {
                root: None,
                inner: Propose {
                    deleted: Vec::default(),
                    parent: NodeStoreParent::Committed(parent),
                },
            },
            storage,
            // Fresh proposal: writes go through current code, which persists
            // correct storageRoots at hash time.
            must_recompute_storage_hash: header::Version::new().must_recompute_storage_hash(),
            deleted_node_tracking,
            _hash_mode: PhantomData,
        }
    }
}

impl<S: ReadableStorage, H: HashMode> NodeStore<Mutable<Recon<S, H>>, S, H> {
    /// Creates a new, empty, reconstruction [`NodeStore`] backed by a fresh
    /// empty committed parent. Used by tests of reconstruction workflows;
    /// production reconstructions always go through
    /// [`NodeStore::reconstruction_child`] with a real `Committed` source.
    #[cfg(any(test, feature = "test_utils"))]
    pub fn new_empty_recon(storage: Arc<S>) -> Self {
        let parent_anchor = Arc::new(NodeStore::new_empty_committed(
            Arc::clone(&storage),
            DeletedNodeTracking::Enabled,
        ));
        NodeStore {
            kind: Mutable {
                root: None,
                inner: Recon { parent_anchor },
            },
            storage,
            // Fresh reconstruction store: writes go through current code.
            must_recompute_storage_hash: header::Version::new().must_recompute_storage_hash(),
            // Reconstruction views never participate in the future-delete
            // log, so this value is irrelevant here.
            deleted_node_tracking: DeletedNodeTracking::Enabled,
            _hash_mode: PhantomData,
        }
    }
}

/// Reads from an immutable (i.e. already hashed) merkle trie.
pub trait HashedNodeReader: TrieReader {
    /// Gets the address of the root node of an immutable merkle trie.
    fn root_address(&self) -> Option<LinearAddress>;

    /// Gets the hash of the root node of an immutable merkle trie.
    fn root_hash(&self) -> Option<TrieHash>;
}

/// Reads nodes and the root address from a merkle trie.
pub trait TrieReader: NodeReader + RootReader {}
impl<T> TrieReader for T where T: NodeReader + RootReader {}

/// Trait for nodestore states that can serve as the source for reconstruction.
///
/// [`Committed`], [`Arc<ImmutableProposal>`] and [`Reconstructed`] implement
/// this trait. A [`Mutable<Propose>`] does not, because its nodes are not
/// hashed yet.
///
/// The associated [`committed_anchor`](Self::committed_anchor) method extracts
/// (or clones) the committed revision that should be pinned by any derived
/// `Reconstructed`, given the caller's `Arc` to the parent nodestore.
pub trait ReconstructionSource<S, H> {
    /// Produce the committed anchor for a `Reconstructed` derived from this
    /// parent. For [`Committed`] parents this clones the caller's `Arc`; for
    /// [`Reconstructed`] parents this clones the parent's existing anchor so
    /// every derived `Reconstructed` pins the same original committed root.
    fn committed_anchor(arc: &Arc<NodeStore<Self, S, H>>) -> Arc<NodeStore<Committed, S, H>>
    where
        Self: Sized;
}

impl<S: ReadableStorage, H> ReconstructionSource<S, H> for Committed {
    fn committed_anchor(arc: &Arc<NodeStore<Self, S, H>>) -> Arc<NodeStore<Committed, S, H>> {
        Arc::clone(arc)
    }
}

/// A proposal pins the committed revision at the bottom of its parent chain.
/// Reaping stops at the oldest revision something still holds, so that
/// revision also keeps the revision the proposal commits into, and every node
/// the proposal shares with either one.
impl<S: ReadableStorage, H> ReconstructionSource<S, H> for Arc<ImmutableProposal<S, H>> {
    fn committed_anchor(arc: &Arc<NodeStore<Self, S, H>>) -> Arc<NodeStore<Committed, S, H>> {
        arc.kind.committed_ancestor()
    }
}

impl<S: ReadableStorage, H> ReconstructionSource<S, H> for Reconstructed<S, H> {
    fn committed_anchor(arc: &Arc<NodeStore<Self, S, H>>) -> Arc<NodeStore<Committed, S, H>> {
        Arc::clone(&arc.kind.parent_anchor)
    }
}

/// Reads nodes from a merkle trie.
pub trait NodeReader {
    /// Returns the node at `addr`.
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if the node cannot be read.
    fn read_node(&self, addr: LinearAddress) -> Result<SharedNode, FileIoError>;

    /// Returns `true` if account storage-root hashes must be recomputed at
    /// proof-generation time.
    ///
    /// The default returns `true` (safe for all existing database versions).
    /// [`NodeStore`] overrides this with the value read from the database header.
    fn must_recompute_storage_hash(&self) -> bool {
        true
    }

    /// Returns the runtime [`NodeHashAlgorithm`] this reader's underlying
    /// database was created with.
    ///
    /// Proof emission (child-hash wire layout, value-digest rule, and the
    /// account storage-root fix) is governed by the source DB's runtime mode.
    fn node_hash_algorithm(&self) -> NodeHashAlgorithm;
}

impl<T> NodeReader for T
where
    T: Deref,
    T::Target: NodeReader,
{
    fn read_node(&self, addr: LinearAddress) -> Result<SharedNode, FileIoError> {
        self.deref().read_node(addr)
    }

    fn must_recompute_storage_hash(&self) -> bool {
        self.deref().must_recompute_storage_hash()
    }

    fn node_hash_algorithm(&self) -> NodeHashAlgorithm {
        self.deref().node_hash_algorithm()
    }
}

impl<T> RootReader for T
where
    T: Deref,
    T::Target: RootReader,
{
    fn root_node(&self) -> Option<SharedNode> {
        self.deref().root_node()
    }
    fn root_as_maybe_persisted_node(&self) -> Option<MaybePersistedNode> {
        self.deref().root_as_maybe_persisted_node()
    }
}

/// Reads the root of a merkle trie.
///
/// The root may be None if the trie is empty.
pub trait RootReader {
    /// Returns the root of the trie.
    /// Callers that just need the node at the root should use this function.
    fn root_node(&self) -> Option<SharedNode>;

    /// Returns the root of the trie as a `MaybePersistedNode`.
    /// Callers that might want to modify the root or know how it is stored
    /// should use this function.
    fn root_as_maybe_persisted_node(&self) -> Option<MaybePersistedNode>;
}

/// Monotonic, process-local identifier for a committed revision. Two
/// committed revisions can share a root hash (e.g. an A→B→A round-trip) but
/// always have distinct ids, so this is what proposals capture to identify
/// their committed parent. Unlike root address, ids are assigned
/// synchronously at commit time — they don't race with the persist worker.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct CommittedId(NonZeroU64);

impl CommittedId {
    /// Allocate a fresh id from the process-global counter.
    ///
    /// # Panics
    ///
    /// Panics on overflow: the counter is a `NonZeroU64` and we never want to
    /// silently wrap and collide with an earlier id. At 1 ns per commit
    /// hitting the wrap takes ≈585 years, so a panic here means a bug, not
    /// a workload we need to handle.
    #[must_use]
    pub fn next() -> Self {
        use std::sync::atomic::AtomicU64;
        use std::sync::atomic::Ordering;
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let raw = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(NonZeroU64::new(raw).expect("CommittedId counter overflowed u64"))
    }
}

/// A committed revision of a merkle trie.
#[derive(Debug, Clone)]
pub struct Committed {
    deleted: Box<[MaybePersistedNode]>,
    root: Option<Child>,
    id: CommittedId,
}

impl Default for Committed {
    /// An empty revision with a fresh [`CommittedId`].
    fn default() -> Self {
        Self {
            deleted: Box::default(),
            root: None,
            id: CommittedId::next(),
        }
    }
}

/// The revision a proposal was built on.
///
/// A proposal shares every node it did not change with its parent, by disk
/// address. The nodes of a committed revision go back on the free list when
/// the revision after it is reaped, and reaping stops at the oldest revision
/// something still references, so holding the parent keeps the shared nodes in
/// place for as long as the proposal can be read. A proposal parent holds its
/// own parent the same way. This is the proposal counterpart of
/// `Reconstructed::parent_anchor`.
#[derive(Debug)]
pub enum NodeStoreParent<S, H> {
    /// A proposal that is not yet committed.
    Proposed(Arc<ImmutableProposal<S, H>>),
    /// A committed revision. Its [`CommittedId`] identifies it beyond hash
    /// equality. Two committed revisions can share a root hash, as the two
    /// ends of a round trip from A to B and back to A do, but their ids always
    /// differ, so a proposal built on the first one must not be committable
    /// against the second. Address would also be unique per revision, but the
    /// persist worker assigns it asynchronously and races with proposal
    /// creation.
    Committed(Arc<CommittedNodeStore<S, H>>),
}

impl<S, H> NodeStoreParent<S, H> {
    /// Returns the root hash of the parent.
    #[must_use]
    pub fn root_hash(&self) -> Option<TrieHash> {
        match self {
            NodeStoreParent::Proposed(proposal) => proposal.root_hash(),
            NodeStoreParent::Committed(committed) => committed.kind.root_hash(),
        }
    }

    /// Returns the id of a committed parent, or `None` for a proposal.
    #[must_use]
    pub fn committed_id(&self) -> Option<CommittedId> {
        match self {
            NodeStoreParent::Proposed(_) => None,
            NodeStoreParent::Committed(committed) => Some(committed.kind.id),
        }
    }
}

impl<S, H> Clone for NodeStoreParent<S, H> {
    fn clone(&self) -> Self {
        match self {
            NodeStoreParent::Proposed(proposal) => NodeStoreParent::Proposed(Arc::clone(proposal)),
            NodeStoreParent::Committed(committed) => {
                NodeStoreParent::Committed(Arc::clone(committed))
            }
        }
    }
}

/// Parents are equal when they are the same allocation. Every committed
/// revision lives in exactly one `Arc`, so for a committed parent this is the
/// same as comparing [`CommittedId`]s.
impl<S, H> PartialEq for NodeStoreParent<S, H> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (NodeStoreParent::Proposed(a), NodeStoreParent::Proposed(b)) => Arc::ptr_eq(a, b),
            (NodeStoreParent::Committed(a), NodeStoreParent::Committed(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl<S, H> Eq for NodeStoreParent<S, H> {}

#[derive(Debug)]
/// Contains state for a proposed revision of the trie.
pub struct ImmutableProposal<S, H> {
    /// Nodes that have been deleted in this proposal.
    deleted: Box<[MaybePersistedNode]>,
    /// The parent of this proposal.
    parent: Arc<parking_lot::Mutex<NodeStoreParent<S, H>>>,
    /// The root of the trie in this proposal.
    root: Option<Child>,
}

impl<S, H> ImmutableProposal<S, H> {
    /// Returns true if the parent of this proposal is the committed revision
    /// identified by `id`.
    ///
    /// Hash equality alone is not sufficient: a database can produce two
    /// committed revisions with the same root hash (an A→B→A round trip),
    /// and a proposal built off the first "A" must not be committable against
    /// the second "A". The deleted list still refers to the first A's nodes,
    /// which can already have been freed and reallocated.
    #[must_use]
    fn parent_id_is(&self, id: CommittedId) -> bool {
        self.parent.lock().committed_id() == Some(id)
    }

    /// Returns the committed parent, or `None` when the parent is a proposal.
    fn committed_parent(&self) -> Option<Arc<CommittedNodeStore<S, H>>> {
        match &*self.parent.lock() {
            NodeStoreParent::Committed(committed) => Some(Arc::clone(committed)),
            NodeStoreParent::Proposed(_) => None,
        }
    }

    /// Returns the committed revision at the bottom of this proposal's parent
    /// chain.
    fn committed_ancestor(&self) -> Arc<CommittedNodeStore<S, H>> {
        let mut parent = self.parent.lock().clone();
        loop {
            match parent {
                NodeStoreParent::Committed(committed) => return committed,
                NodeStoreParent::Proposed(proposal) => parent = proposal.parent.lock().clone(),
            }
        }
    }

    /// Reparents `self` onto `committed` when its parent is `committing`, a
    /// proposal that just committed. `committed` is the revision `committing`
    /// now lives in.
    fn commit_reparent(
        self: &Arc<Self>,
        committing: &Arc<Self>,
        committed: &Arc<CommittedNodeStore<S, H>>,
    ) {
        let mut guard = self.parent.lock();
        if let NodeStoreParent::Proposed(ref parent) = *guard
            && Arc::ptr_eq(parent, committing)
        {
            *guard = NodeStoreParent::Committed(Arc::clone(committed));
            // Track reparenting events
            firewood_counter!(REPARENTED_PROPOSAL_COUNT).increment(1);
        }
    }
}

/// Contains the state of a revision of a merkle trie.
///
/// The first generic parameter `T` is the state type (see module docs for the full list).
/// The second generic parameter `S` is the storage backend (in-memory or on-disk).
///
/// See [NodeStore Lifecycle](https://ava-labs.github.io/firewood/concepts/nodestore-lifecycle.html)
/// in the Firewood book for a diagram of the lifecycle.
///
/// # Proposal lifecycle
///
/// 1. Create a new, empty, [Committed] [`NodeStore`] using [`NodeStore::new_empty_committed`] or open from disk with [`NodeStore::open`].
/// 2. Create a [`Mutable<Propose>`] from a [Committed] or [`Arc<ImmutableProposal>`] parent using [`NodeStore::new`].
/// 3. Apply batch operations to the mutable proposal via `Merkle` insert/remove.
/// 4. Convert to [`Arc<ImmutableProposal>`] via [`TryFrom`], which hashes nodes and assigns addresses.
/// 5. Commit to a new [Committed] revision via [`NodeStore::as_committed`] or [`From<ImmutableProposal>`].
///
/// # Reconstruction lifecycle
///
/// 1. Create a [`Mutable<Recon>`] from a [Committed], [`Arc<ImmutableProposal>`] or
///    [`Reconstructed`] parent using [`NodeStore::reconstruction_child`].
/// 2. Apply batch operations to the mutable reconstruction via `Merkle` insert/remove.
/// 3. Convert to [`Reconstructed`] via [`From`]. The resulting view supports reads and lazy hashing.
/// 4. Chain further reconstructions: convert back to [`Mutable<Recon>`] via [`From`] and repeat.
#[derive(Debug)]
pub struct NodeStore<T, S, H> {
    /// This is one of [Committed], [`ImmutableProposal`], [`Mutable<Propose>`], [`Mutable<Recon>`], or [`Reconstructed`].
    kind: T,
    /// Persisted storage to read nodes from.
    storage: Arc<S>,
    /// Whether account storage-root hashes must be recomputed at
    /// proof-generation time. Set from the database header version.
    must_recompute_storage_hash: bool,
    /// Whether removed and replaced nodes are recorded in the future-delete
    /// log so their space can later be reclaimed. Set at the root constructors
    /// and propagated to every derived nodestore. Disabled when the log would
    /// never be consumed (e.g. archival mode, where old nodes are preserved on
    /// disk for historical queries), so proposals skip building it entirely.
    deleted_node_tracking: DeletedNodeTracking,
    /// The node-hashing scheme ([`HashMode`]). Zero-sized; `H` is threaded
    /// through the stack and selected per database at runtime.
    _hash_mode: PhantomData<H>,
}

/// Whether removed and replaced nodes are recorded in the future-delete log
/// so their space can later be reclaimed.
///
/// Set at the [`NodeStore`] root constructors and propagated to every derived
/// nodestore. Pass [`DeletedNodeTracking::Disabled`] when the log would never be
/// consumed (e.g. archival mode, where old nodes are preserved on disk for
/// historical queries), so proposals skip building it entirely.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeletedNodeTracking {
    /// Record removed and replaced nodes in the future-delete log.
    Enabled,
    /// Skip building the future-delete log.
    Disabled,
}

impl DeletedNodeTracking {
    /// Returns true if deleted nodes should be recorded in the future-delete log.
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

/// Contains state for a reconstructed revision of the trie.
/// These are unparented, and only contain an in-memory root.
///
/// The root node is held in an [`arc_swap::ArcSwapAny`] so that
/// [`HashedNodeReader::root_hash`] can replace it atomically with the
/// fully-hashed version produced by hashing (children rewritten from
/// `Child::Node` to `Child::MaybePersisted`). Reconstruction chains that
/// never request the hash never pay for the swap.
#[derive(Debug)]
pub struct Reconstructed<S, H> {
    /// The current root node. `None` for an empty trie; otherwise an
    /// atomically-swappable `SharedNode`. After the first `root_hash` call
    /// the swapped-in value's children are all `Child::MaybePersisted`.
    root: Option<arc_swap::ArcSwapAny<TriompheArc<Node>>>,
    /// Lazily computed root hash (write-once, then lock-free reads).
    hash: OnceLock<TrieHash>,
    /// Strong reference to the committed revision whose disk addresses this
    /// view (transitively) references. Holding it prevents the
    /// `RevisionManager` from reaping that revision while this `Reconstructed`
    /// is alive.
    pub(crate) parent_anchor: Arc<NodeStore<Committed, S, H>>,
}

impl<S, H> Clone for Reconstructed<S, H> {
    fn clone(&self) -> Self {
        Self {
            root: self
                .root
                .as_ref()
                .map(|swap| arc_swap::ArcSwapAny::new(swap.load_full())),
            hash: self.hash.clone(),
            parent_anchor: Arc::clone(&self.parent_anchor),
        }
    }
}

/// Proposal-specific fields for a mutable nodestore.
#[derive(Debug)]
pub struct Propose<S, H> {
    /// Nodes that have been deleted in this proposal.
    pub(crate) deleted: Vec<MaybePersistedNode>,
    pub(crate) parent: NodeStoreParent<S, H>,
}

/// Reconstruction-specific marker for a mutable nodestore.
///
/// Carries the committed-revision anchor inherited from the source
/// `Reconstructed` (or `Committed`) so the new `Reconstructed` produced by
/// `From<Mutable<Recon<S, H>>>` can retain the same pin. No delete list or
/// parent-proposal field is needed; reconstruction chains do not participate
/// in the future-delete log.
#[derive(Debug)]
pub struct Recon<S, H> {
    /// See [`Reconstructed::parent_anchor`].
    pub(crate) parent_anchor: Arc<NodeStore<Committed, S, H>>,
}

/// A mutable reconstruction nodestore, as produced by
/// [`NodeStore::reconstruction_child`].
pub type MutableReconNodeStore<S, H> = NodeStore<Mutable<Recon<S, H>>, S, H>;

/// A committed revision.
pub type CommittedNodeStore<S, H> = NodeStore<Committed, S, H>;

/// A proposal that is still being modified, as produced by [`NodeStore::new`].
pub type MutableProposalNodeStore<S, H> = NodeStore<Mutable<Propose<S, H>>, S, H>;

/// A hashed proposal, converted from a [`MutableProposalNodeStore`].
pub type ImmutableProposalNodeStore<S, H> = NodeStore<Arc<ImmutableProposal<S, H>>, S, H>;

/// Behaviour that differs between proposal and reconstruction mutable nodestores.
///
/// Types that implement this trait can be used as the `Kind` parameter of [`Mutable`],
/// allowing [`NodeStore`] operations such as [`NodeStore::read_for_update`] and
/// `Merkle` insert/remove to work for both workflows.
pub trait MutableKind: std::fmt::Debug {
    /// Record that `node` is being replaced (i.e. logically deleted).
    ///
    /// For [`Propose`] this appends the node to the delete list so that its
    /// storage can be reclaimed when the proposal is committed.
    /// For [`Recon`] this is a no-op: reconstruction views are ephemeral and
    /// do not participate in the future-delete log.
    fn track_deleted(&mut self, node: MaybePersistedNode);
}

impl<S: std::fmt::Debug, H: std::fmt::Debug> MutableKind for Propose<S, H> {
    #[inline]
    fn track_deleted(&mut self, node: MaybePersistedNode) {
        trace!("Pending delete at {node:?}");
        self.deleted.push(node);
    }
}

impl<S: std::fmt::Debug + Send + Sync, H: HashMode> MutableKind for Recon<S, H> {
    #[inline]
    fn track_deleted(&mut self, _node: MaybePersistedNode) {
        // Reconstruction views are ephemeral; no delete list to maintain.
    }
}

/// Contains the state of a nodestore that is still being modified.
///
/// The type parameter `Kind` is either [`Propose`] (for building proposals,
/// with a delete list and parent) or [`Recon`] (for linear reconstruction
/// chains, with neither).
#[derive(Debug)]
pub struct Mutable<Kind> {
    /// The root of the trie in this mutable nodestore.
    pub(crate) root: Option<Node>,
    pub(crate) inner: Kind,
}

/// Given root from either a Committed or Reconstructed,
/// create a mutable root node for a new Reconstructed
/// with this root.
/// For reconstruct on reconstruct, this avoids cloning
impl<S: ReadableStorage, H: HashMode> From<NodeStore<Reconstructed<S, H>, S, H>>
    for NodeStore<Mutable<Recon<S, H>>, S, H>
{
    fn from(val: NodeStore<Reconstructed<S, H>, S, H>) -> Self {
        // Consume the ArcSwap to get back the SharedNode, then unwrap_or_clone to extract
        // an owned Node. In the linear M->R->M->R chain the SharedNode is uniquely held,
        // so this is a free move.
        let root = val
            .kind
            .root
            .map(|swap| triomphe::Arc::unwrap_or_clone(swap.into_inner().into_inner()));
        NodeStore {
            kind: Mutable {
                root,
                inner: Recon {
                    parent_anchor: val.kind.parent_anchor,
                },
            },
            storage: val.storage,
            must_recompute_storage_hash: val.must_recompute_storage_hash,
            deleted_node_tracking: val.deleted_node_tracking,
            _hash_mode: PhantomData,
        }
    }
}

impl<S: ReadableStorage, H: HashMode> From<NodeStore<Mutable<Recon<S, H>>, S, H>>
    for NodeStore<Reconstructed<S, H>, S, H>
{
    fn from(val: NodeStore<Mutable<Recon<S, H>>, S, H>) -> Self {
        NodeStore {
            kind: Reconstructed {
                root: val
                    .kind
                    .root
                    .map(|n| arc_swap::ArcSwapAny::new(TriompheArc::new(triomphe::Arc::new(n)))),
                hash: OnceLock::new(),
                parent_anchor: val.kind.inner.parent_anchor,
            },
            storage: val.storage,
            must_recompute_storage_hash: val.must_recompute_storage_hash,
            deleted_node_tracking: val.deleted_node_tracking,
            _hash_mode: PhantomData,
        }
    }
}

impl<S: ReadableStorage, H: HashMode> From<Arc<NodeStore<Reconstructed<S, H>, S, H>>>
    for NodeStore<Mutable<Recon<S, H>>, S, H>
where
    NodeStore<Reconstructed<S, H>, S, H>: TrieReader,
{
    fn from(val: Arc<NodeStore<Reconstructed<S, H>, S, H>>) -> Self {
        // Fast path: `try_unwrap` moves the reconstructed root out without cloning
        // when the Arc is uniquely owned.
        //
        // The shared-Arc path is reachable in two ways:
        //   1. A caller produced sibling views via `ReconstructedView::clone` and is keeping
        //      another sibling alive across this call.
        //   2. A caller is iterating over the reconstructed view (the iterator holds an Arc
        //      clone via `ReconstructedView::view`) while also deriving the next reconstructed
        //      state.
        // In the shared case, `unwrap_or_clone` on the root `SharedNode` deep-clones every
        // `Child::Node` subtree via `Node::clone`. Forcing `root_hash` first rewrites those
        // children to `Child::MaybePersisted` (Arc-shared), turning the deep walk into a
        // per-level Arc bump.
        let inner = match Arc::try_unwrap(val) {
            Ok(owned) => owned,
            Err(arc) => {
                let _ = arc.root_hash();
                Arc::unwrap_or_clone(arc)
            }
        };
        Self::from(inner)
    }
}

/// Implement clone for `NodeStore<Reconstructed, S>`.
///
/// This clones the [`SharedNode`] arc (cheap ref-count bump) and the
/// [`OnceLock`] hash (cloned if already computed, empty otherwise).
///
/// Not derived because only `Reconstructed` T may be cloned; others are
/// not safe.
impl<S, H> Clone for NodeStore<Reconstructed<S, H>, S, H> {
    fn clone(&self) -> Self {
        NodeStore {
            kind: self.kind.clone(),
            storage: self.storage.clone(),
            must_recompute_storage_hash: self.must_recompute_storage_hash,
            deleted_node_tracking: self.deleted_node_tracking,
            _hash_mode: PhantomData,
        }
    }
}

impl<S: ReadableStorage, H: HashMode> ImmutableProposalNodeStore<S, H> {
    /// Returns true if the parent of this proposal is the committed revision
    /// identified by `id`.
    ///
    /// `id` is fully unique per committed revision, so hash comparison would
    /// be redundant. Hash equality alone is not sufficient: a database can
    /// produce two committed revisions with the same root hash (an A→B→A
    /// round trip), and a proposal built off the first "A" must not be
    /// committable against the second "A" — the deleted list still refers
    /// to the *first* A's nodes, which may already have been freed and
    /// reallocated.
    #[must_use]
    pub fn parent_id_is(&self, id: CommittedId) -> bool {
        self.kind.parent_id_is(id)
    }

    /// Returns the committed revision this proposal was built on, or `None`
    /// when its parent is another proposal.
    #[must_use]
    pub fn committed_parent(&self) -> Option<Arc<CommittedNodeStore<S, H>>> {
        self.kind.committed_parent()
    }

    /// Returns this proposal with `parent`'s root in place of its own when the
    /// two have the same root hash, and unchanged otherwise.
    ///
    /// Such a proposal never becomes a revision, so any node it replaced would
    /// be on a deleted list that nothing consumes. Sharing the root leaves that
    /// list empty, and a child of the proposal replaces `parent`'s nodes itself.
    #[must_use]
    pub fn share_unchanged_root<F: Parentable>(mut self, parent: &NodeStore<F, S, H>) -> Self {
        // An empty trie has no root to share, so both roots must be present.
        // Equal hashes then mean the two tries are the same.
        if let Some(hash) = self.kind.root.as_ref().and_then(Child::hash)
            && let Some(parent_root) = parent.kind.root_as_child()
            && parent_root.hash() == Some(hash)
        {
            self.kind = Arc::new(ImmutableProposal {
                deleted: Box::default(),
                parent: Arc::clone(&self.kind.parent),
                root: Some(parent_root.clone()),
            });
        }
        self
    }
}

impl<S: WritableStorage, H: HashMode> ImmutableProposalNodeStore<S, H> {
    /// Return a Committed version of this proposal, which doesn't have any modified nodes.
    /// This function is used during commit.
    #[must_use]
    pub fn as_committed(&self) -> NodeStore<Committed, S, H> {
        NodeStore {
            kind: Committed {
                deleted: self.kind.deleted.clone(),
                root: self.kind.root.clone(),
                ..Committed::default()
            },
            storage: self.storage.clone(),
            must_recompute_storage_hash: self.must_recompute_storage_hash,
            deleted_node_tracking: self.deleted_node_tracking,
            _hash_mode: PhantomData,
        }
    }
}

impl<S: ReadableStorage, H: HashMode> TryFrom<MutableProposalNodeStore<S, H>>
    for ImmutableProposalNodeStore<S, H>
{
    type Error = FileIoError;

    fn try_from(val: MutableProposalNodeStore<S, H>) -> Result<Self, Self::Error> {
        let NodeStore {
            kind,
            storage,
            must_recompute_storage_hash,
            deleted_node_tracking,
            _hash_mode: _,
        } = val;
        let Mutable {
            root,
            inner: Propose { deleted, parent },
        } = kind;

        let mut nodestore = NodeStore {
            kind: Arc::new(ImmutableProposal {
                deleted: deleted.into(),
                parent: Arc::new(parking_lot::Mutex::new(parent)),
                root: None,
            }),
            storage,
            must_recompute_storage_hash,
            deleted_node_tracking,
            _hash_mode: PhantomData,
        };

        let Some(root) = root else {
            // This trie is now empty. Root address will be set to None during persist.
            return Ok(nodestore);
        };

        // Hashes the trie with an empty path and returns the address of the new root.
        let (root, root_hash) = nodestore.hash_helper(root, Path::new())?;

        let immutable_proposal =
            Arc::into_inner(nodestore.kind).expect("no other references to the proposal");
        nodestore.kind = Arc::new(ImmutableProposal {
            deleted: immutable_proposal.deleted,
            parent: immutable_proposal.parent,
            root: Some(Child::MaybePersisted(root, root_hash)),
        });

        Ok(nodestore)
    }
}

impl<T, S: ReadableStorage, H: HashMode> NodeReader for NodeStore<Mutable<T>, S, H> {
    fn read_node(&self, addr: LinearAddress) -> Result<SharedNode, FileIoError> {
        self.read_node_from_disk(addr, ReadableNodeMode::Write)
    }

    fn must_recompute_storage_hash(&self) -> bool {
        self.must_recompute_storage_hash
    }

    fn node_hash_algorithm(&self) -> NodeHashAlgorithm {
        H::ALGORITHM
    }
}

impl<S: ReadableStorage, H: HashMode> NodeReader for NodeStore<Reconstructed<S, H>, S, H> {
    fn read_node(&self, addr: LinearAddress) -> Result<SharedNode, FileIoError> {
        self.read_node_from_disk(addr, ReadableNodeMode::ReconRead)
    }

    fn must_recompute_storage_hash(&self) -> bool {
        self.must_recompute_storage_hash
    }

    fn node_hash_algorithm(&self) -> NodeHashAlgorithm {
        H::ALGORITHM
    }
}

impl<T: Parentable, S: ReadableStorage, H: HashMode> NodeReader for NodeStore<T, S, H> {
    fn read_node(&self, addr: LinearAddress) -> Result<SharedNode, FileIoError> {
        self.read_node_from_disk(addr, ReadableNodeMode::Read)
    }

    fn must_recompute_storage_hash(&self) -> bool {
        self.must_recompute_storage_hash
    }

    fn node_hash_algorithm(&self) -> NodeHashAlgorithm {
        H::ALGORITHM
    }
}

impl<T, S: ReadableStorage, H: HashMode> RootReader for NodeStore<Mutable<T>, S, H> {
    fn root_node(&self) -> Option<SharedNode> {
        self.kind.root.as_ref().map(|node| node.clone().into())
    }
    fn root_as_maybe_persisted_node(&self) -> Option<MaybePersistedNode> {
        self.kind
            .root
            .as_ref()
            .map(|node| SharedNode::new(node.clone()).into())
    }
}

impl<S: ReadableStorage, H: HashMode> RootReader for NodeStore<Committed, S, H> {
    fn root_node(&self) -> Option<SharedNode> {
        // TODO(rkuris): If the read_node fails, we just say there is no root; this is incorrect
        self.kind
            .root
            .as_ref()
            .map(Child::as_maybe_persisted_node)
            .and_then(|node| node.as_shared_node(self).ok())
    }
    fn root_as_maybe_persisted_node(&self) -> Option<MaybePersistedNode> {
        self.kind.root.as_ref().map(Child::as_maybe_persisted_node)
    }
}

impl<S: ReadableStorage, H: HashMode> RootReader for ImmutableProposalNodeStore<S, H> {
    fn root_node(&self) -> Option<SharedNode> {
        // Use the MaybePersistedNode's as_shared_node method to get the root
        self.kind
            .root
            .as_ref()
            .map(Child::as_maybe_persisted_node)
            .and_then(|node| node.as_shared_node(self).ok())
    }
    fn root_as_maybe_persisted_node(&self) -> Option<MaybePersistedNode> {
        self.kind.root.as_ref().map(Child::as_maybe_persisted_node)
    }
}

impl<S: ReadableStorage, H: HashMode> RootReader for NodeStore<Reconstructed<S, H>, S, H> {
    fn root_node(&self) -> Option<SharedNode> {
        self.kind
            .root
            .as_ref()
            .map(|swap| swap.load_full().into_inner())
    }

    fn root_as_maybe_persisted_node(&self) -> Option<MaybePersistedNode> {
        self.root_node().map(Into::into)
    }
}

impl<T, S, H> HashedNodeReader for NodeStore<T, S, H>
where
    NodeStore<T, S, H>: TrieReader,
    T: Parentable,
    S: ReadableStorage,
    H: HashMode,
{
    fn root_address(&self) -> Option<LinearAddress> {
        self.kind.root_address()
    }

    fn root_hash(&self) -> Option<TrieHash> {
        self.kind.root_hash()
    }
}

// This implements HashedNodeReader, can never be persisted,
// and the root_hash is computed lazily via OnceLock.
impl<S: ReadableStorage, H: HashMode> HashedNodeReader for NodeStore<Reconstructed<S, H>, S, H>
where
    NodeStore<Reconstructed<S, H>, S, H>: TrieReader,
{
    fn root_address(&self) -> Option<LinearAddress> {
        // Reconstructed views are read-only overlays and are never persisted.
        None
    }

    // Lazily compute and cache the hash. The hashed root (with children rewritten
    // to `Child::MaybePersisted`) is swapped back into `self.kind.root` so any
    // subsequent fork-then-reconstruct walks Arc-shared children instead of
    // deep-cloning every `Child::Node` subtree. We don't parallelise the hash
    // because reconstructed views don't benefit much from multiple threads.
    fn root_hash(&self) -> Option<TrieHash> {
        if let Some(hash) = self.kind.hash.get() {
            return Some(hash.clone());
        }
        let swap = self.kind.root.as_ref()?;
        let current = swap.load_full();
        let node_val: Node = Node::clone(&current);
        let (hashed_mp, hash) = self.hash_helper(node_val, Path::new()).ok()?;
        // Extract the in-memory SharedNode from the freshly-built MaybePersistedNode
        // (always the `Unpersisted` variant here, so this is a Mutex lock + Arc clone,
        // no I/O). Replace the unhashed root with the fully-hashed one. If another
        // thread raced us, the loser's swap overwrites with an equivalent tree; both
        // contain the same trie content, only the children's form differs
        // (`Child::Node` vs `Child::MaybePersisted`) and both are valid reads.
        let hashed_shared = hashed_mp.as_shared_node(self).ok()?;
        swap.store(TriompheArc::new(hashed_shared));
        let hash = hash.into_triehash();
        // If another thread raced us on the hash too, discard ours — same value.
        let _ = self.kind.hash.set(hash.clone());
        Some(hash)
    }
}

impl<T: HashedNodeReader> HashedNodeReader for &T {
    fn root_address(&self) -> Option<LinearAddress> {
        (**self).root_address()
    }

    fn root_hash(&self) -> Option<TrieHash> {
        (**self).root_hash()
    }
}

// TODO(rkuris): return only the index since we can easily get the size from the index
fn area_index_and_size<S: ReadableStorage>(
    storage: &S,
    addr: LinearAddress,
) -> Result<(AreaIndex, u64), FileIoError> {
    let index = read_area_index(storage, &mut storage.stream_from(addr.get())?)?;
    Ok((index, index.size()))
}

/// Reads the area size index from `stream`, positioned at the start of an area.
fn read_area_index<S: ReadableStorage>(
    storage: &S,
    stream: &mut impl OffsetReader,
) -> Result<AreaIndex, FileIoError> {
    let addr = stream.offset();
    AreaIndex::new(stream.read_byte().map_err(|e| {
        storage.file_io_error(
            Error::new(ErrorKind::InvalidData, e),
            addr,
            Some("read_area_index".to_owned()),
        )
    })?)
    .ok_or_else(|| {
        storage.file_io_error(
            Error::new(ErrorKind::InvalidData, "invalid area index"),
            addr,
            Some("read_area_index".to_owned()),
        )
    })
}

impl<T, S: ReadableStorage, H: HashMode> NodeStore<T, S, H> {
    /// Read a [Node] from the provided [`LinearAddress`].
    /// `addr` is the address of a `StoredArea` in the `ReadableStorage`.
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if the node cannot be read.
    pub(crate) fn read_node_from_disk(
        &self,
        addr: LinearAddress,
        mode: ReadableNodeMode,
    ) -> Result<SharedNode, FileIoError> {
        if let Some(node) = self.storage.read_cached_node(addr, mode) {
            return Ok(node);
        }

        let node = self.read_node_uncached(addr)?;

        match self.storage.cache_read_strategy() {
            CacheReadStrategy::All => {
                self.storage.cache_node(addr, node.clone());
            }
            CacheReadStrategy::BranchReads => {
                if !node.is_leaf() {
                    self.storage.cache_node(addr, node.clone());
                }
            }
            CacheReadStrategy::WritesOnly => {}
        }

        Ok(node)
    }

    /// Reads the node at `addr` without the cache.
    pub(crate) fn read_node_uncached(
        &self,
        addr: LinearAddress,
    ) -> Result<SharedNode, FileIoError> {
        debug_assert!(addr.is_aligned());
        // Skip the area size index, which this path doesn't need.
        let mut stream = self.storage.stream_from(addr.get().saturating_add(1))?;
        Ok(self.read_node_from_stream(&mut stream)?.0)
    }

    /// Opens a stream at the start of the area at `addr`.
    pub(crate) fn area_stream(
        &self,
        addr: LinearAddress,
    ) -> Result<impl OffsetReader, FileIoError> {
        debug_assert!(addr.is_aligned());
        self.storage.stream_from(addr.get())
    }

    /// Reads the area size index from `stream`, positioned at the start of an
    /// area.
    pub(crate) fn read_area_index(
        &self,
        stream: &mut impl OffsetReader,
    ) -> Result<AreaIndex, FileIoError> {
        read_area_index(self.storage.as_ref(), stream)
    }

    /// Reads a node from `stream`, positioned just after the area size index.
    /// Returns the node and its length counting the index byte.
    pub(crate) fn read_node_from_stream(
        &self,
        stream: &mut impl OffsetReader,
    ) -> Result<(SharedNode, u64), FileIoError> {
        let _span = fastrace::local::LocalSpan::enter_with_local_parent("read_and_deserialize");

        let offset_before = stream.offset();
        let node: SharedNode = Node::from_reader::<H>(stream)
            .map_err(|e| {
                self.storage.file_io_error(
                    e,
                    offset_before,
                    Some("read_node_from_stream".to_owned()),
                )
            })?
            .into();
        let length = stream.offset().checked_sub(offset_before).ok_or_else(|| {
            self.storage.file_io_error(
                Error::other("Reader offset went backwards"),
                offset_before,
                Some("read_node_from_stream".to_owned()),
            )
        })?;
        Ok((node, length.saturating_add(1))) // add 1 for the area size index byte
    }
}

impl<N> HashedNodeReader for Arc<N>
where
    N: HashedNodeReader,
{
    fn root_address(&self) -> Option<LinearAddress> {
        self.as_ref().root_address()
    }

    fn root_hash(&self) -> Option<TrieHash> {
        self.as_ref().root_hash()
    }
}

impl<S: WritableStorage, H: HashMode> ImmutableProposalNodeStore<S, H> {
    /// Returns the slice of deleted nodes in this proposal (test only).
    #[cfg(any(test, feature = "test_utils"))]
    #[must_use]
    pub fn deleted(&self) -> &[MaybePersistedNode] {
        self.kind.deleted.as_ref()
    }
}
impl<S: WritableStorage, H: HashMode> NodeStore<Committed, S, H> {
    /// Adjust the freelist to reflect the freed nodes in the oldest revision.
    ///
    /// This method takes ownership of `self` and adds its deleted nodes to the free list
    /// managed by the given header.
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if a node cannot be deleted.
    pub fn reap_deleted(mut self, header: &mut NodeStoreHeader) -> Result<(), FileIoError> {
        let reap_start = Instant::now();

        self.storage
            .invalidate_cached_nodes(self.kind.deleted.iter());
        trace!("There are {} nodes to reap", self.kind.deleted.len());
        let mut allocator = NodeAllocator::new(self.storage.as_ref(), header);
        for node in take(&mut self.kind.deleted) {
            allocator.delete_node(node)?;
        }

        firewood_histogram!(cheap: REAP_DURATION_SECONDS)
            .record(reap_start.elapsed().as_secs_f64());

        Ok(())
    }
}

// Helper functions for the checker
impl<T, S: ReadableStorage, H: HashMode> NodeStore<T, S, H>
where
    NodeStore<T, S, H>: NodeReader,
{
    // Find the area index and size of the stored area at the given address if the area is valid.
    pub(crate) fn read_leaked_area(
        &self,
        address: LinearAddress,
    ) -> Result<(AreaIndex, u64), FileIoError> {
        let info = alloc::read_stored_area_info(self.storage.as_ref(), address)?;
        if info.kind == alloc::AreaKind::Node {
            // validate that the area contains a parsable node
            self.read_node(address)?;
        }
        Ok((info.index, info.size))
    }
}

#[cfg(test)]
#[expect(clippy::cast_possible_truncation)]
mod tests {
    use std::error::Error;

    use firewood_macros::hash_mode;
    use nonzero_ext::nonzero;
    use primitives::area_size_iter;

    use super::*;
    use crate::BranchNode;
    use crate::Children;
    use crate::EthHash;
    use crate::FileBacked;
    use crate::HashMode;
    use crate::LeafNode;
    use crate::MerkleDbHash;
    use crate::NibblesIterator;
    use crate::PathComponent;
    use crate::linear::memory::MemStore;

    #[test]
    fn area_sizes_aligned() {
        for (_, area_size) in area_size_iter() {
            assert_eq!(area_size % AreaIndex::MIN_AREA_SIZE, 0);
        }
    }

    #[test]
    fn test_area_size_to_index() {
        // TODO(rkuris): rustify using: for size in AREA_SIZES
        for (i, area_size) in area_size_iter() {
            // area size is at top of range
            assert_eq!(AreaIndex::from_size(area_size).unwrap(), i);

            if i > AreaIndex::MIN {
                // 1 less than top of range stays in range
                assert_eq!(AreaIndex::from_size(area_size - 1).unwrap(), i);
            }

            if i < AreaIndex::MAX {
                // 1 more than top of range goes to next range
                assert_eq!(
                    AreaIndex::from_size(area_size + 1).unwrap(),
                    AreaIndex::try_from(i.as_usize() + 1).unwrap()
                );
            }
        }

        for i in 0..=AreaIndex::MIN_AREA_SIZE {
            assert_eq!(AreaIndex::from_size(i).unwrap(), AreaIndex::MIN);
        }

        assert!(AreaIndex::from_size(AreaIndex::MAX_AREA_SIZE + 1).is_err());
    }

    #[hash_mode]
    #[test]
    fn test_reparent<H: HashMode>() {
        // create an empty base revision
        let memstore = MemStore::new(Vec::new());
        let base: Arc<CommittedNodeStore<_, H>> = Arc::new(NodeStore::new_empty_committed(
            memstore.into(),
            DeletedNodeTracking::Enabled,
        ));

        // create an empty r1, check that it's parent is the empty committed version
        let r1 = NodeStore::new(&base).unwrap();
        let r1: Arc<ImmutableProposalNodeStore<_, H>> = Arc::new(r1.try_into().unwrap());
        assert!(matches!(
            &*r1.kind.parent.lock(),
            NodeStoreParent::Committed(parent) if Arc::ptr_eq(parent, &base)
        ));

        // create an empty r2, check that it's parent is the proposed version r1
        let r2: MutableProposalNodeStore<_, H> = NodeStore::new(&r1).unwrap();
        let r2: ImmutableProposalNodeStore<_, H> = r2.try_into().unwrap();
        assert!(matches!(
            &*r2.kind.parent.lock(),
            NodeStoreParent::Proposed(parent) if Arc::ptr_eq(parent, &r1.kind)
        ));

        // reparent r2
        let committed = Arc::new(r1.as_committed());
        r1.commit_reparent(&r2, &committed);

        // now check r2's parent is the revision r1 lives in
        let parent = r2.kind.parent.lock();
        assert!(matches!(
            &*parent,
            NodeStoreParent::Committed(parent) if Arc::ptr_eq(parent, &committed)
        ));
        assert_eq!(parent.root_hash(), r1.root_hash());
        assert_eq!(parent.root_hash(), None);
        assert_eq!(parent.committed_id(), Some(committed.committed_id()));
    }

    #[hash_mode]
    #[test]
    fn test_slow_giant_node<H: HashMode>() {
        let memstore = Arc::new(MemStore::new(Vec::new()));
        let mut header = NodeStoreHeader::new(H::ALGORITHM);
        let empty_root: Arc<CommittedNodeStore<_, H>> = Arc::new(NodeStore::new_empty_committed(
            Arc::clone(&memstore),
            DeletedNodeTracking::Enabled,
        ));

        let mut node_store = NodeStore::new(&empty_root).unwrap();

        let huge_value = vec![0u8; AreaIndex::MAX_AREA_SIZE as usize];

        let giant_leaf = Node::Leaf(LeafNode {
            partial_path: Path::from([0, 1, 2]),
            value: huge_value.into_boxed_slice(),
        });

        node_store.root_mut().replace(giant_leaf);

        let node_store = ImmutableProposalNodeStore::<_, H>::try_from(node_store).unwrap();

        let node_store = node_store.as_committed();

        let err = node_store.persist(&mut header).unwrap_err();
        let err_ctx = err.context();
        assert_eq!(err_ctx, Some("allocate_node"));

        let io_err = err
            .source()
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .unwrap();
        assert_eq!(io_err.kind(), std::io::ErrorKind::OutOfMemory);

        let io_err_source = io_err
            .get_ref()
            .unwrap()
            .downcast_ref::<primitives::AreaSizeError>()
            .unwrap();
        assert_eq!(io_err_source.0, 16_777_225);
    }

    /// Test that persisting a branch node with children succeeds.
    ///
    /// This test verifies the fix for issue #1488 where the panic
    /// "child must be hashed when serializing" occurred during persist.
    ///
    /// The bug was caused by batching nodes before writing but only calling
    /// `allocate_at` after writing. This meant when serializing a parent node,
    /// its children didn't have addresses yet (children are serialized first
    /// in depth-first order, but without `allocate_at()` being called before
    /// batching, the parent couldn't get the child's address during serialization).
    ///
    /// The fix calls `allocate_at` immediately after allocating storage for a node
    /// but before adding it to the batch, ensuring children have addresses when
    /// their parents are serialized.
    #[hash_mode]
    #[test]
    fn persist_branch_with_children<H: HashMode>() -> Result<(), Box<dyn Error>> {
        let tmpdir = tempfile::tempdir()?;
        let dbfile = tmpdir.path().join("nodestore_branch_persist_test.db");

        let storage = Arc::new(FileBacked::new(
            dbfile,
            nonzero!(10usize),
            nonzero!(10usize),
            false,
            true,
            CacheReadStrategy::WritesOnly,
        )?);
        let mut header = NodeStoreHeader::new(H::ALGORITHM);
        let nodestore: Arc<CommittedNodeStore<_, H>> = Arc::new(NodeStore::open(
            &header,
            storage,
            DeletedNodeTracking::Enabled,
        )?);

        let mut proposal = NodeStore::new(&nodestore)?;

        {
            let root = proposal.root_mut();
            assert!(root.is_none());

            let mut children = Children::new();
            children[PathComponent::ALL[0x0]] = Some(Child::Node(Node::Leaf(LeafNode {
                partial_path: Path::from_nibbles_iterator(NibblesIterator::new(b"123")),
                value: b"\x00123".to_vec().into_boxed_slice(),
            })));
            children[PathComponent::ALL[0xF]] = Some(Child::Node(Node::Leaf(LeafNode {
                partial_path: Path::from_nibbles_iterator(NibblesIterator::new(b"abc")),
                value: b"\x0Fabc".to_vec().into_boxed_slice(),
            })));
            let branch1 = Node::Branch(Box::new(BranchNode {
                partial_path: Path::new(),
                value: None,
                children,
            }));

            let mut children = Children::new();
            children[PathComponent::ALL[0x0]] = Some(Child::Node(Node::Leaf(LeafNode {
                partial_path: Path::from_nibbles_iterator(NibblesIterator::new(b"123")),
                value: b"\xF0123".to_vec().into_boxed_slice(),
            })));
            children[PathComponent::ALL[0xF]] = Some(Child::Node(Node::Leaf(LeafNode {
                partial_path: Path::from_nibbles_iterator(NibblesIterator::new(b"abc")),
                value: b"\xFFabc".to_vec().into_boxed_slice(),
            })));
            let branch2 = Node::Branch(Box::new(BranchNode {
                partial_path: Path::new(),
                value: None,
                children,
            }));

            let mut children = Children::new();
            children[PathComponent::ALL[0x0]] = Some(Child::Node(branch1));
            children[PathComponent::ALL[0xF]] = Some(Child::Node(branch2));

            *root = Some(Node::Branch(Box::new(BranchNode {
                partial_path: Path::new(),
                value: None,
                children,
            })));
        }

        let proposal = ImmutableProposalNodeStore::<_, H>::try_from(proposal)?;

        let nodestore = Arc::new(proposal.as_committed());
        nodestore.persist(&mut header)?;

        let mut proposal = NodeStore::new(&nodestore)?;

        {
            let root = proposal.root_mut();
            assert!(root.is_some());
        }

        Ok(())
    }

    #[hash_mode]
    #[test]
    fn with_root_success<H: HashMode>() -> Result<(), Box<dyn Error>> {
        let tmpdir = tempfile::tempdir()?;
        let dbfile = tmpdir.path().join("with_root_test.db");

        let storage = Arc::new(FileBacked::new(
            dbfile,
            nonzero!(10usize),
            nonzero!(10usize),
            false,
            true,
            CacheReadStrategy::WritesOnly,
        )?);
        let mut header = NodeStoreHeader::new(H::ALGORITHM);
        let base: Arc<CommittedNodeStore<_, H>> = Arc::new(NodeStore::open(
            &header,
            Arc::clone(&storage),
            DeletedNodeTracking::Enabled,
        )?);

        // Create a proposal with a leaf node and persist it
        let mut proposal = NodeStore::new(&base)?;
        proposal.root_mut().replace(Node::Leaf(LeafNode {
            partial_path: Path::from_nibbles_iterator(NibblesIterator::new(b"key")),
            value: b"value".to_vec().into_boxed_slice(),
        }));
        let proposal = ImmutableProposalNodeStore::<_, H>::try_from(proposal)?;
        let committed = proposal.as_committed();
        committed.persist(&mut header)?;

        // Retrieve root address and hash from the header
        let root_address = header.root_address().unwrap();
        let root_hash = HashType::from(header.root_hash().unwrap());

        // Reconstruct using with_root
        let restored: NodeStore<Committed, _, H> = NodeStore::with_root(
            root_hash.clone(),
            root_address,
            storage,
            DeletedNodeTracking::Enabled,
        )?;
        assert_eq!(restored.root_hash(), Some(root_hash.into_triehash()));
        assert_eq!(restored.root_address(), Some(root_address));

        Ok(())
    }

    #[hash_mode]
    #[test]
    fn with_root_wrong_hash<H: HashMode>() -> Result<(), Box<dyn Error>> {
        let tmpdir = tempfile::tempdir()?;
        let dbfile = tmpdir.path().join("with_root_bad_hash_test.db");

        let storage = Arc::new(FileBacked::new(
            dbfile,
            nonzero!(10usize),
            nonzero!(10usize),
            false,
            true,
            CacheReadStrategy::WritesOnly,
        )?);
        let mut header = NodeStoreHeader::new(H::ALGORITHM);
        let base: Arc<CommittedNodeStore<_, H>> = Arc::new(NodeStore::open(
            &header,
            Arc::clone(&storage),
            DeletedNodeTracking::Enabled,
        )?);

        // Create a proposal with a leaf node and persist it
        let mut proposal = NodeStore::new(&base)?;
        proposal.root_mut().replace(Node::Leaf(LeafNode {
            partial_path: Path::from_nibbles_iterator(NibblesIterator::new(b"key")),
            value: b"value".to_vec().into_boxed_slice(),
        }));
        let proposal = ImmutableProposalNodeStore::<_, H>::try_from(proposal)?;
        let committed = proposal.as_committed();
        committed.persist(&mut header)?;

        let root_address = header.root_address().unwrap();

        // Use a bogus hash
        let bad_hash = HashType::from([0xAB; 32]);
        let result = NodeStore::<Committed, _, H>::with_root(
            bad_hash,
            root_address,
            storage,
            DeletedNodeTracking::Enabled,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.source()
                .unwrap()
                .to_string()
                .contains("hash verification failed")
        );

        Ok(())
    }

    #[hash_mode]
    #[test]
    fn reconstructed_root_address_is_none<H: HashMode>() {
        let storage = Arc::new(MemStore::new(Vec::new()));
        let mut recon: NodeStore<Mutable<Recon<_, H>>, _, H> =
            NodeStore::new_empty_recon(Arc::clone(&storage));

        recon.root_mut().replace(Node::Leaf(LeafNode {
            partial_path: Path::new(),
            value: b"value".to_vec().into_boxed_slice(),
        }));

        let reconstructed: NodeStore<Reconstructed<_, H>, _, H> = recon.into();

        assert_eq!(reconstructed.root_address(), None);
    }

    #[hash_mode]
    #[test]
    fn reconstructed_conversion_defers_hashing<H: HashMode>() {
        let storage = Arc::new(MemStore::new(Vec::new()));
        let mut recon: NodeStore<Mutable<Recon<_, H>>, _, H> =
            NodeStore::new_empty_recon(Arc::clone(&storage));

        recon.root_mut().replace(Node::Leaf(LeafNode {
            partial_path: Path::new(),
            value: b"value".to_vec().into_boxed_slice(),
        }));

        let reconstructed: NodeStore<Reconstructed<_, H>, _, H> = recon.into();

        // Conversion should not eagerly hash reconstructed roots.
        assert!(reconstructed.kind.hash.get().is_none());
    }

    #[hash_mode]
    #[test]
    fn reconstructed_root_hash_is_memoized<H: HashMode>() {
        let storage = Arc::new(MemStore::new(Vec::new()));
        let mut recon: NodeStore<Mutable<Recon<_, H>>, _, H> =
            NodeStore::new_empty_recon(Arc::clone(&storage));

        recon.root_mut().replace(Node::Leaf(LeafNode {
            partial_path: Path::new(),
            value: b"value".to_vec().into_boxed_slice(),
        }));

        let reconstructed: NodeStore<Reconstructed<_, H>, _, H> = recon.into();

        // Before hashing, the OnceLock is empty
        assert!(reconstructed.kind.hash.get().is_none());

        let first_hash = reconstructed.root_hash();
        // After hashing, the root hash is memoized in the OnceLock
        assert!(first_hash.is_some());
        assert_eq!(reconstructed.kind.hash.get().cloned(), first_hash);
        let second_hash = reconstructed.root_hash();
        assert_eq!(first_hash, second_hash);
    }

    #[hash_mode]
    #[test]
    fn reconstructed_empty_root_hash_is_none<H: HashMode>() {
        let storage = Arc::new(MemStore::new(Vec::new()));
        let recon: NodeStore<Mutable<Recon<_, H>>, _, H> =
            NodeStore::new_empty_recon(Arc::clone(&storage));

        let reconstructed: NodeStore<Reconstructed<_, H>, _, H> = recon.into();

        assert_eq!(reconstructed.root_hash(), None);
    }

    /// A chain deeper than any key the proof bound admits is hashed on a stack
    /// far smaller than a thread's default, so the walk cannot be spending stack
    /// per level.
    #[hash_mode]
    #[test]
    fn hash_helper_survives_a_deep_chain_on_a_small_stack<H: HashMode>() {
        const DEPTH: usize = 4096;
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let storage = Arc::new(MemStore::new(Vec::new()));
                let recon: MutableReconNodeStore<_, H> =
                    NodeStore::new_empty_recon(Arc::clone(&storage));
                let reconstructed: NodeStore<Reconstructed<_, H>, _, H> = recon.into();

                let mut node = Node::Leaf(LeafNode {
                    partial_path: Path::new(),
                    value: vec![0xAB; 64].into_boxed_slice(),
                });
                for _ in 0..DEPTH {
                    let mut children = Children::new();
                    children[PathComponent::ALL[0]] = Some(Child::Node(node));
                    node = Node::Branch(Box::new(BranchNode {
                        partial_path: Path::new(),
                        value: None,
                        children,
                    }));
                }

                reconstructed
                    .hash_helper(node, Path::new())
                    .expect("hashing a deep chain must succeed");
            })
            .expect("spawning the guard thread must succeed")
            .join()
            .expect("the guard thread must not panic");
    }

    #[hash_mode]
    #[test]
    fn reconstructed_root_hash_rewrites_root_children<H: HashMode>() {
        // After root_hash() runs, the swapped-in root must have no Child::Node
        // children — they should all be Child::MaybePersisted. hash_helper works
        // bottom-up, so if no Child::Node remains at the root, none remains below.
        let storage = Arc::new(MemStore::new(Vec::new()));
        let mut recon: NodeStore<Mutable<Recon<_, H>>, _, H> =
            NodeStore::new_empty_recon(Arc::clone(&storage));

        let mut children = Children::new();
        children[PathComponent::ALL[0x0]] = Some(Child::Node(Node::Leaf(LeafNode {
            partial_path: Path::from_nibbles_iterator(NibblesIterator::new(b"abc")),
            value: b"v0".to_vec().into_boxed_slice(),
        })));
        children[PathComponent::ALL[0xF]] = Some(Child::Node(Node::Leaf(LeafNode {
            partial_path: Path::from_nibbles_iterator(NibblesIterator::new(b"xyz")),
            value: b"vf".to_vec().into_boxed_slice(),
        })));
        recon.root_mut().replace(Node::Branch(Box::new(BranchNode {
            partial_path: Path::new(),
            value: None,
            children,
        })));

        let reconstructed: NodeStore<Reconstructed<_, H>, _, H> = recon.into();

        // Sanity: pre-hash, the root branch has at least one Child::Node.
        let before = reconstructed.root_node().expect("root present");
        let Node::Branch(b) = &*before else {
            panic!("root must be a branch");
        };
        assert!(
            b.children
                .iter_present()
                .any(|(_, c)| matches!(c, Child::Node(_))),
            "fixture must start with at least one Child::Node"
        );
        drop(before);

        assert!(reconstructed.root_hash().is_some());

        // After root_hash, no Child::Node remains at the root.
        let after = reconstructed.root_node().expect("root present");
        let Node::Branch(b) = &*after else {
            panic!("root must still be a branch");
        };
        for (_, child) in b.children.iter_present() {
            assert!(
                !matches!(child, Child::Node(_)),
                "root child still Child::Node after root_hash: {child:?}"
            );
        }
    }

    #[hash_mode]
    #[test]
    fn shared_arc_advance_forces_hash_for_sibling<H: HashMode>() {
        // When `From<Arc<NodeStore<Reconstructed, _>>>` is called on a shared
        // Arc (strong_count > 1), the impl forces `root_hash()` before
        // `unwrap_or_clone` so the deep `Node::clone` fallback becomes a
        // per-level Arc bump. Verify the *sibling* Arc holder observes the
        // hashed state (children rewritten to `Child::MaybePersisted`,
        // OnceLock populated).
        let storage = Arc::new(MemStore::new(Vec::new()));
        let mut recon: NodeStore<Mutable<Recon<_, H>>, _, H> =
            NodeStore::new_empty_recon(Arc::clone(&storage));

        let mut children = Children::new();
        children[PathComponent::ALL[0x0]] = Some(Child::Node(Node::Leaf(LeafNode {
            partial_path: Path::from_nibbles_iterator(NibblesIterator::new(b"abc")),
            value: b"v0".to_vec().into_boxed_slice(),
        })));
        children[PathComponent::ALL[0xF]] = Some(Child::Node(Node::Leaf(LeafNode {
            partial_path: Path::from_nibbles_iterator(NibblesIterator::new(b"xyz")),
            value: b"vf".to_vec().into_boxed_slice(),
        })));
        recon.root_mut().replace(Node::Branch(Box::new(BranchNode {
            partial_path: Path::new(),
            value: None,
            children,
        })));

        let reconstructed: Arc<NodeStore<Reconstructed<_, H>, _, H>> = Arc::new(recon.into());
        let sibling = Arc::clone(&reconstructed);
        assert!(reconstructed.kind.hash.get().is_none());

        // Advance one Arc; the other (sibling) stays alive, so strong_count == 2.
        let _mutable: NodeStore<Mutable<Recon<_, H>>, _, H> = reconstructed.into();

        // Sibling now sees the forced hash and the rewritten children.
        assert!(
            sibling.kind.hash.get().is_some(),
            "sibling OnceLock must be populated after shared-Arc advance"
        );
        let root = sibling.root_node().expect("sibling root present");
        let Node::Branch(b) = &*root else {
            panic!("sibling root must be a branch");
        };
        for (_, child) in b.children.iter_present() {
            assert!(
                !matches!(child, Child::Node(_)),
                "sibling child still Child::Node after shared-Arc advance: {child:?}"
            );
        }
    }

    #[hash_mode]
    #[test]
    fn reconstructed_pins_committed_parent<H: HashMode>() {
        // A Reconstructed must hold a strong Arc to its committed parent so
        // the RevisionManager cannot reap the revision (and free its on-disk
        // nodes) while a derived view is still alive.
        let storage = Arc::new(MemStore::new(Vec::new()));
        let committed = Arc::new(NodeStore::<Committed, _, H>::new_empty_committed(
            Arc::clone(&storage),
            DeletedNodeTracking::Enabled,
        ));
        assert_eq!(Arc::strong_count(&committed), 1);

        let recon = NodeStore::<Mutable<Recon<_, H>>, _, H>::new_for_reconstruction(
            &*committed,
            Arc::clone(&committed),
        )
        .unwrap();
        assert_eq!(
            Arc::strong_count(&committed),
            2,
            "Mutable<Recon> should pin the committed parent"
        );

        let reconstructed: NodeStore<Reconstructed<_, H>, _, H> = recon.into();
        assert_eq!(
            Arc::strong_count(&committed),
            2,
            "Reconstructed inherits the same pin (no extra clone)"
        );

        drop(reconstructed);
        assert_eq!(
            Arc::strong_count(&committed),
            1,
            "dropping the Reconstructed releases the pin"
        );
    }
}

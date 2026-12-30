// Copyright (C) 2023, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! # Persist Module
//!
//! This module handles all persistence operations for the nodestore, including writing
//! headers, nodes, and metadata to storage with support for different I/O backends.
//!
//! ## I/O Backend Support
//!
//! This module contains no conditional compilation of its own. It batches node
//! writes and hands them to [`WritableStorage::write_batch`], and the backend is
//! chosen by whichever implementation of that method is compiled in:
//!
//! - **Standard I/O** — the trait's default `write_batch`, which issues one
//!   positioned write per node.
//! - **io-uring** — an override on
//!   [`FileBacked`](crate::linear::filebacked::FileBacked) that submits the
//!   whole batch to a ring, reducing syscall overhead on high-throughput
//!   workloads.
//!
//! The io-uring override is compiled in only under `cfg(io_uring)`, which
//! requires both the `io-uring` feature and a Linux target. The feature is not
//! enabled by default on any platform.
//!
//! ## Performance Considerations
//!
//! - Nodes are written in batches to minimize I/O overhead
//! - Metrics are collected for flush operation timing
//! - Memory-efficient serialization with pre-allocated buffers

use std::iter::FusedIterator;
use std::num::NonZeroU64;
use std::time::Instant;

use bumpalo::Bump;
use firewood_metrics::GaugeExt;
use firewood_metrics::firewood_gauge;
use firewood_metrics::firewood_histogram;

use super::Committed;
use super::NodeStore;
use super::RootFooter;
#[cfg(not(test))]
use super::RootReader;
use super::alloc::NodeAllocator;
use super::header::NodeStoreHeader;
use crate::HashMode;
use crate::MaybePersistedNode;
use crate::NodeReader;
#[cfg(test)]
use crate::RootReader;
use crate::WritableStorage;
use crate::linear::FileIoError;

impl NodeStoreHeader {
    /// Persist this header to storage.
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if the header cannot be written.
    pub fn flush_to<S: WritableStorage>(&self, storage: &S) -> Result<(), FileIoError> {
        let header_bytes = bytemuck::bytes_of(self);
        storage.write(0, header_bytes)?;
        Ok(())
    }
}

/// Iterator that returns unpersisted nodes in depth first order.
///
/// This iterator assumes the root node is unpersisted and will return it as the
/// last item. It looks at each node and traverses the children in depth first order.
/// A stack of child iterators is maintained to properly handle nested branches.
struct UnPersistedNodeIterator<'a, N> {
    store: &'a N,
    stack: Vec<MaybePersistedNode>,
    child_iter_stack: Vec<Box<dyn Iterator<Item = MaybePersistedNode> + 'a>>,
}

impl<N: NodeReader + RootReader> FusedIterator for UnPersistedNodeIterator<'_, N> {}

impl<'a, N: NodeReader + RootReader> UnPersistedNodeIterator<'a, N> {
    /// Creates a new iterator over unpersisted nodes in depth-first order.
    fn new(store: &'a N) -> Self {
        let root = store.root_as_maybe_persisted_node();

        // we must have an unpersisted root node to use this iterator
        // It's hard to tell at compile time if this is the case, so we assert it here
        // TODO(rkuris): can we use another trait or generic to enforce this?
        debug_assert!(root.as_ref().is_none_or(|r| r.unpersisted().is_some()));
        let (child_iter_stack, stack) = if let Some(root) = root {
            if let Some(branch) = root
                .as_shared_node(store)
                .expect("in memory, so no io")
                .as_branch()
            {
                // Create an iterator over unpersisted children
                let unpersisted_children: Vec<MaybePersistedNode> = branch
                    .children
                    .iter_present()
                    .filter_map(|(_, child)| child.unpersisted().cloned())
                    .collect();

                (
                    vec![Box::new(unpersisted_children.into_iter())
                        as Box<dyn Iterator<Item = MaybePersistedNode> + 'a>],
                    vec![root],
                )
            } else {
                // root is a leaf
                (vec![], vec![root])
            }
        } else {
            (vec![], vec![])
        };

        Self {
            store,
            stack,
            child_iter_stack,
        }
    }
}

impl<N: NodeReader + RootReader> Iterator for UnPersistedNodeIterator<'_, N> {
    type Item = MaybePersistedNode;

    fn next(&mut self) -> Option<Self::Item> {
        // Try to get the next child from the current child iterator
        while let Some(current_iter) = self.child_iter_stack.last_mut() {
            if let Some(next_child) = current_iter.next() {
                let shared_node = next_child
                    .as_shared_node(self.store)
                    .expect("in memory, so IO is impossible");

                // It's a branch, so we need to get its children
                if let Some(branch) = shared_node.as_branch() {
                    // Create an iterator over unpersisted children
                    let unpersisted_children: Vec<MaybePersistedNode> = branch
                        .children
                        .iter_present()
                        .filter_map(|(_, child)| child.unpersisted().cloned())
                        .collect();

                    // Push new child iterator to the stack
                    if !unpersisted_children.is_empty() {
                        self.child_iter_stack
                            .push(Box::new(unpersisted_children.into_iter()));
                    }
                    self.stack.push(next_child); // visit this node after the children
                } else {
                    // leaf
                    return Some(next_child);
                }
            } else {
                // Current iterator is exhausted, remove it
                self.child_iter_stack.pop();
            }
        }

        // No more children to process, pop the next node from the stack
        self.stack.pop()
    }
}

/// Helper function to serialize a node into a bump allocator and allocate storage for it
///
/// # Errors
///
/// Returns a [`FileIoError`] if the node cannot be allocated in storage.
fn serialize_node_to_bump<'a, H: HashMode>(
    bump: &'a bumpalo::Bump,
    shared_node: &crate::SharedNode,
    footer: Option<&RootFooter>,
    node_allocator: &mut NodeAllocator<'_, impl WritableStorage>,
) -> Result<(&'a [u8], crate::LinearAddress, usize), FileIoError> {
    let mut bytes = bumpalo::collections::Vec::new_in(bump);
    let area_size_index = shared_node
        .as_bytes_with_trailer::<H, _>(&mut bytes, |out| {
            if let Some(footer) = footer {
                footer.write_to(out);
            }
        })
        .map_err(|e| node_allocator.io_error(e, 0, Some("allocate_node".to_owned())))?;
    let (persisted_address, _) = node_allocator.allocate_node(bytes.as_slice())?;
    bytes.shrink_to_fit();
    let slice = bytes.into_bump_slice();
    Ok((slice, persisted_address, area_size_index.size() as usize))
}

impl<S: WritableStorage, H: HashMode> NodeStore<Committed, S, H> {
    /// Persist all the nodes of a proposal to storage, updating the header with new allocations.
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if any node cannot be written to storage.
    #[fastrace::trace(short_name = true)]
    fn flush_nodes(
        &self,
        header: &mut NodeStoreHeader,
        footer: Option<RootFooter>,
    ) -> Result<(), FileIoError> {
        let flush_start = Instant::now();

        let mut node_allocator = NodeAllocator::new(self.storage.as_ref(), header);
        let mut bump = Bump::with_capacity(super::INITIAL_BUMP_SIZE);

        self.process_unpersisted_nodes(
            &mut bump,
            &mut node_allocator,
            super::INITIAL_BUMP_SIZE,
            footer.as_ref(),
        )?;

        firewood_histogram!(cheap: FLUSH_DURATION_SECONDS)
            .record(flush_start.elapsed().as_secs_f64());
        firewood_gauge!(DATABASE_SIZE_BYTES).set_integer(header.size());

        Ok(())
    }

    /// Helper function to process unpersisted nodes with batching and overflow detection
    ///
    /// This function iterates through all unpersisted nodes, serializes them into a bump allocator,
    /// and flushes them in batches when the bump allocator is about to overflow.
    /// The root, which the iterator returns last, is written with `footer`.
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if any node cannot be serialized, allocated, or written to storage.
    fn process_unpersisted_nodes(
        &self,
        bump: &mut bumpalo::Bump,
        node_allocator: &mut NodeAllocator<'_, S>,
        bump_size_limit: usize,
        footer: Option<&RootFooter>,
    ) -> Result<(), FileIoError> {
        let mut allocated_objects = Vec::new();
        let mut allocated_len = 0_usize;

        // Process each unpersisted node directly from the iterator
        let mut nodes = UnPersistedNodeIterator::new(self).peekable();
        while let Some(node) = nodes.next() {
            let shared_node = node.as_shared_node(self).expect("in memory, so no IO");
            let node_footer = footer.filter(|_| nodes.peek().is_none());

            // Serialize the node into the bump allocator
            let (slice, persisted_address, idx_size) =
                serialize_node_to_bump::<H>(bump, &shared_node, node_footer, node_allocator)?;

            // NOTE(#1488): we need to set the address so that the parent node can
            // reference it when they are serialized within the same batch.
            node.allocate_at(persisted_address);
            allocated_len = allocated_len.saturating_add(idx_size);
            allocated_objects.push((slice, persisted_address, node));

            // we pause if we can't allocate another node of the same size as the last one
            // This isn't a guarantee that we won't exceed bump_size_limit
            // but it's a good enough approximation
            let might_overflow = allocated_len > bump_size_limit.saturating_sub(idx_size);
            if might_overflow {
                // must persist freelist before writing anything
                node_allocator.flush_freelist()?;
                self.write_batch(allocated_objects)?;
                #[expect(
                    clippy::new_instead_of_clear,
                    reason = "false positive: vec was consumed and ends bump borrow"
                )]
                {
                    allocated_objects = Vec::new();
                }
                bump.reset();
                allocated_len = 0;
            }
        }

        if !allocated_objects.is_empty() {
            // Flush the freelist using the node_allocator before the final write
            node_allocator.flush_freelist()?;
            self.write_batch(allocated_objects)?;
        }

        Ok(())
    }

    /// Write a batch of serialized nodes to storage
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if any node cannot be written to storage.
    fn write_batch(
        &self,
        allocated_objects: Vec<(&[u8], crate::LinearAddress, MaybePersistedNode)>,
    ) -> Result<(), FileIoError> {
        self.storage.write_batch(
            allocated_objects
                .iter()
                .map(|&(data, addr, _)| (addr.get(), data)),
        )?;

        self.storage
            .write_cached_nodes(allocated_objects.into_iter().map(|(_, _, node)| node))?;

        Ok(())
    }

    /// Persist the entire nodestore to storage.
    ///
    /// This method performs a complete persistence operation by:
    /// 1. Flushing all nodes to storage (updates header with allocations)
    /// 2. Setting the root address in the header
    /// 3. Flushing the header to storage
    ///
    /// # Errors
    ///
    /// Returns a [`FileIoError`] if any of the persistence operations fail.
    #[fastrace::trace(short_name = true)]
    pub fn persist(&self, header: &mut NodeStoreHeader) -> Result<(), FileIoError> {
        // Backends without a node cache leave written nodes unpersisted, so
        // persisting the head again would otherwise chain it to itself.
        if let Some(seq) = self.kind.persisted_seq.get()
            && header.last_seq() == Some(*seq)
            && header.head_has_footer()
        {
            return Ok(());
        }
        let new_root = self
            .kind
            .root
            .as_ref()
            .is_some_and(|root| root.unpersisted().is_some());
        // Archive mode keeps revisions in the `RootStore` and tracks no
        // deleted nodes; its roots carry no footer. Neither does a root whose
        // owner never supplied an expiry cutoff, nor one after `u64::MAX`,
        // which only a corrupt header can reach.
        let head_footer_seq = header.last_seq().filter(|_| header.head_has_footer());
        let footer = header
            .last_seq()
            .map_or(Some(NonZeroU64::MIN), |last| last.checked_add(1))
            .filter(|_| {
                new_root && self.kind.expiry_tracked && self.deleted_node_tracking.is_enabled()
            })
            .map(|seq| RootFooter {
                seq,
                prior: header.root_address().filter(|_| head_footer_seq.is_some()),
                expired: self.kind.expired,
            });
        self.flush_nodes(header, footer)?;

        // Set the root address in the header based on the persisted root
        let root_location = self.kind.root.as_ref().and_then(|child| {
            let (addr, hash) = child.persist_info()?;
            Some((addr, hash.clone().into_triehash()))
        });
        let unchanged_root = root_location.as_ref().map(|(addr, _)| *addr) == header.root_address();
        if footer.is_some() {
            // A pre-v1.2 header ignores the footer flag and sequence number on
            // reopen, so the chain would be lost.
            header.upgrade_to_v1_2(root_location.as_ref().map(|(_, hash)| hash.clone()));
        }
        let head_footer_seq = footer
            .map(|footer| footer.seq)
            .or(head_footer_seq.filter(|_| unchanged_root));
        header.set_root_location(root_location);
        header.set_head_footer_seq(head_footer_seq);
        if let Some(footer) = footer {
            // Set once: only a new root gets a footer.
            let _ = self.kind.persisted_seq.set(footer.seq);
        }

        // Finally persist the header
        header.flush_to(self.storage.as_ref())?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use firewood_macros::hash_mode;

    use super::*;
    use crate::Child;
    use crate::Children;
    use crate::DeletedNodeTracking;
    use crate::EthHash;
    use crate::HashMode;
    use crate::HashType;
    use crate::ImmutableProposalNodeStore;
    use crate::LinearAddress;
    use crate::MerkleDbHash;
    use crate::NodeStore;
    use crate::NodeStoreHeader;
    use crate::Path;
    use crate::PathComponent;
    use crate::SharedNode;
    use crate::linear::memory::MemStore;
    use crate::node::BranchNode;
    use crate::node::LeafNode;
    use crate::node::Node;
    use crate::nodestore::MutableProposalNodeStore;

    fn into_committed<H: HashMode>(
        ns: ImmutableProposalNodeStore<MemStore, H>,
        header: &mut NodeStoreHeader,
    ) -> NodeStore<Committed, MemStore, H> {
        let ns = ns.as_committed();
        ns.persist(header).unwrap();
        ns
    }

    /// Helper to create a test node store with a specific root
    fn create_test_store_with_root<H: HashMode>(
        root: Node,
    ) -> MutableProposalNodeStore<MemStore, H> {
        let mem_store = MemStore::new(Vec::new()).into();
        let mut store = NodeStore::new_empty_proposal(mem_store, DeletedNodeTracking::Enabled);
        store.root_mut().replace(root);
        store
    }

    /// Helper to create a leaf node
    fn create_leaf(path: &[u8], value: &[u8]) -> Node {
        Node::Leaf(LeafNode {
            partial_path: Path::from(path),
            value: value.to_vec().into_boxed_slice(),
        })
    }

    /// Helper to create a branch node with children
    fn create_branch(
        path: &[u8],
        value: Option<&[u8]>,
        children: Vec<(PathComponent, Node)>,
    ) -> Node {
        let mut branch = BranchNode {
            partial_path: Path::from(path),
            value: value.map(|v| v.to_vec().into_boxed_slice()),
            children: Children::new(),
        };

        for (index, child) in children {
            let shared_child = SharedNode::new(child);
            let maybe_persisted = MaybePersistedNode::from(shared_child);
            let hash = HashType::empty();
            branch.children[index] = Some(Child::MaybePersisted(maybe_persisted, hash));
        }

        Node::Branch(Box::new(branch))
    }

    #[hash_mode]
    #[test]
    fn test_empty_nodestore<H: HashMode>() {
        let mem_store = MemStore::new(Vec::new()).into();
        let store: MutableProposalNodeStore<_, H> =
            NodeStore::new_empty_proposal(mem_store, DeletedNodeTracking::Enabled);
        let mut iter = UnPersistedNodeIterator::new(&store);

        assert!(iter.next().is_none());
    }

    #[hash_mode]
    #[test]
    fn test_single_leaf_node<H: HashMode>() {
        let leaf = create_leaf(&[1, 2, 3], &[4, 5, 6]);
        let store = create_test_store_with_root::<H>(leaf.clone());
        let mut iter =
            UnPersistedNodeIterator::new(&store).map(|node| node.as_shared_node(&store).unwrap());

        // Should return the leaf node
        let node = iter.next().unwrap();
        assert_eq!(*node, leaf);

        // Should be exhausted
        assert!(iter.next().is_none());
    }

    #[hash_mode]
    #[test]
    fn test_branch_with_single_child<H: HashMode>() {
        let leaf = create_leaf(&[7, 8], &[9, 10]);
        let branch = create_branch(
            &[1, 2],
            Some(&[3, 4]),
            vec![(PathComponent::ALL[5], leaf.clone())],
        );
        let store = create_test_store_with_root::<H>(branch.clone());
        let mut iter =
            UnPersistedNodeIterator::new(&store).map(|node| node.as_shared_node(&store).unwrap());

        // Should return child first (depth-first)
        let node = iter.next().unwrap();
        assert_eq!(*node, leaf);

        // Then the branch
        let node = iter.next().unwrap();
        assert_eq!(&*node, &branch);

        assert!(iter.next().is_none());

        // verify iterator is fused
        assert!(iter.next().is_none());
    }

    #[hash_mode]
    #[test]
    fn test_branch_with_multiple_children<H: HashMode>() {
        let leaves = [
            create_leaf(&[1], &[10]),
            create_leaf(&[2], &[20]),
            create_leaf(&[3], &[30]),
        ];
        let branch = create_branch(
            &[0],
            None,
            vec![
                (PathComponent::ALL[1], leaves[0].clone()),
                (PathComponent::ALL[5], leaves[1].clone()),
                (PathComponent::ALL[10], leaves[2].clone()),
            ],
        );
        let store = create_test_store_with_root::<H>(branch.clone());

        // Collect all nodes
        let nodes: Vec<_> = UnPersistedNodeIterator::new(&store)
            .map(|node| node.as_shared_node(&store).unwrap())
            .collect();

        // Should have 4 nodes total (3 leaves + 1 branch)
        assert_eq!(nodes.len(), 4);

        // The branch should be last (depth-first)
        assert_eq!(&*nodes[3], &branch);

        // Children should come first - verify all expected leaf nodes are present
        let children_nodes = &nodes[0..3];
        assert!(children_nodes.iter().any(|n| **n == leaves[0]));
        assert!(children_nodes.iter().any(|n| **n == leaves[1]));
        assert!(children_nodes.iter().any(|n| **n == leaves[2]));
    }

    #[hash_mode]
    #[test]
    fn test_nested_branches<H: HashMode>() {
        let leaves = [
            create_leaf(&[1], &[100]),
            create_leaf(&[2], &[200]),
            create_leaf(&[3], &[255]),
        ];

        // Create a nested structure: root -> branch1 -> leaf[0]
        //                                -> leaf[1]
        //                                -> branch2 -> leaf[2]
        let inner_branch = create_branch(
            &[10],
            Some(&[50]),
            vec![(PathComponent::ALL[0], leaves[2].clone())],
        );

        let mut children = Children::new();
        for (value, (_, slot)) in [
            // unpersisted leaves
            Child::MaybePersisted(
                MaybePersistedNode::from(SharedNode::new(leaves[0].clone())),
                HashType::empty(),
            ),
            Child::MaybePersisted(
                MaybePersistedNode::from(SharedNode::new(leaves[1].clone())),
                HashType::empty(),
            ),
            // unpersisted branch
            Child::MaybePersisted(
                MaybePersistedNode::from(SharedNode::new(inner_branch.clone())),
                HashType::empty(),
            ),
            // persisted branch
            Child::MaybePersisted(
                MaybePersistedNode::from(LinearAddress::new(42).unwrap()),
                HashType::empty(),
            ),
        ]
        .into_iter()
        .zip(children.iter_mut())
        {
            slot.replace(value);
        }

        let root_branch: Node = BranchNode {
            partial_path: Path::new(),
            value: None,
            children,
        }
        .into();

        let store = create_test_store_with_root::<H>(root_branch.clone());

        // Collect all nodes
        let nodes: Vec<_> = UnPersistedNodeIterator::new(&store)
            .map(|node| node.as_shared_node(&store).unwrap())
            .collect();

        // Should have 5 nodes total (3 leaves + 2 branches)
        assert_eq!(nodes.len(), 5);

        // The root branch should be last (depth-first)
        assert_eq!(**nodes.last().unwrap(), root_branch);

        // Find positions of some nodes
        let root_pos = nodes.iter().position(|n| **n == root_branch).unwrap();
        let inner_branch_pos = nodes.iter().position(|n| **n == inner_branch).unwrap();
        let leaf3_pos = nodes.iter().position(|n| **n == leaves[2]).unwrap();

        // Verify depth-first ordering: leaf3 should come before inner_branch,
        // inner_branch should come before root_branch
        assert!(leaf3_pos < inner_branch_pos);
        assert!(inner_branch_pos < root_pos);
    }

    fn persisted_leaf_store<H: HashMode>(
        base: &Arc<NodeStore<Committed, MemStore, H>>,
        value: &[u8],
    ) -> NodeStore<Committed, MemStore, H> {
        let mut store = NodeStore::new(base).unwrap();
        store.root_mut().replace(create_leaf(&[1], value));
        let store: ImmutableProposalNodeStore<_, H> = store.try_into().unwrap();
        let mut committed = store.as_committed();
        committed.set_expired(None);
        committed
    }

    /// An owner that supplies no expiry cutoff cannot keep a chain readable as
    /// it frees revisions, so its roots carry no footer.
    #[hash_mode]
    #[test]
    fn persisting_without_a_cutoff_writes_no_footer<H: HashMode>() {
        let mut header = NodeStoreHeader::new(H::ALGORITHM);
        let base = Arc::new(NodeStore::<Committed, _, H>::new_empty_committed(
            MemStore::new(Vec::new()).into(),
            DeletedNodeTracking::Enabled,
        ));
        let mut store = NodeStore::new(&base).unwrap();
        store.root_mut().replace(create_leaf(&[1], b"a"));
        let store: ImmutableProposalNodeStore<_, H> = store.try_into().unwrap();
        let committed = store.as_committed();

        committed.persist(&mut header).unwrap();

        assert_eq!(committed.persisted_seq(), None);
        assert_eq!(header.last_seq(), None);
        assert!(!header.head_has_footer());
    }

    /// Persisting the head again must not chain it to itself, even though a
    /// `MemStore` leaves its nodes unpersisted.
    #[hash_mode]
    #[test]
    fn persisting_the_head_twice_is_a_no_op<H: HashMode>() {
        let mut header = NodeStoreHeader::new(H::ALGORITHM);
        let base = Arc::new(NodeStore::<Committed, _, H>::new_empty_committed(
            MemStore::new(Vec::new()).into(),
            DeletedNodeTracking::Enabled,
        ));
        let committed = persisted_leaf_store(&base, b"a");

        committed.persist(&mut header).unwrap();
        let after_first = bytemuck::bytes_of(&header).to_vec();
        committed.persist(&mut header).unwrap();

        assert_eq!(bytemuck::bytes_of(&header), after_first.as_slice());
        assert_eq!(committed.persisted_seq(), NonZeroU64::new(1));
        assert_eq!(header.last_seq(), NonZeroU64::new(1));
    }

    /// A footer written under a pre-v1.2 header must be recorded in a header
    /// that reopens with it.
    #[hash_mode]
    #[test]
    fn persisting_a_footer_upgrades_a_pre_v1_2_header<H: HashMode>() {
        let mut header = NodeStoreHeader::new(H::ALGORITHM);
        header.downgrade_to_v1();
        let base = Arc::new(NodeStore::<Committed, _, H>::new_empty_committed(
            MemStore::new(Vec::new()).into(),
            DeletedNodeTracking::Enabled,
        ));
        let committed = persisted_leaf_store(&base, b"a");

        committed.persist(&mut header).unwrap();

        let storage = MemStore::new(bytemuck::bytes_of(&header).to_vec());
        let reopened = NodeStoreHeader::read_from_storage(&storage, H::ALGORITHM).unwrap();
        assert!(reopened.head_has_footer());
        assert_eq!(reopened.last_seq(), NonZeroU64::new(1));
    }

    #[hash_mode]
    #[test]
    fn test_into_committed_with_generic_storage<H: HashMode>() {
        // Create a base committed store with MemStore
        let mem_store = MemStore::new(Vec::new());
        let mut header = NodeStoreHeader::new(H::ALGORITHM);
        let base_committed: Arc<NodeStore<Committed, _, H>> = Arc::new(
            NodeStore::new_empty_committed(mem_store.into(), DeletedNodeTracking::Enabled),
        );

        // Create a mutable proposal from the base
        let mut mutable_store = NodeStore::new(&base_committed).unwrap();

        // Add some nodes to the mutable store
        let leaf1 = create_leaf(&[1, 2, 3], b"value1");
        let leaf2 = create_leaf(&[4, 5, 6], b"value2");
        let branch = create_branch(
            &[0],
            Some(b"branch_value"),
            vec![
                (PathComponent::ALL[1], leaf1.clone()),
                (PathComponent::ALL[2], leaf2.clone()),
            ],
        );

        mutable_store.root_mut().replace(branch.clone());

        // Convert to immutable proposal
        let immutable_store: ImmutableProposalNodeStore<_, H> = mutable_store.try_into().unwrap();

        // Commit the immutable store
        let committed_store = into_committed(immutable_store, &mut header);

        // Verify the committed store has the expected values
        let root = committed_store.kind.root.as_ref().unwrap();
        let root_maybe_persisted = root.as_maybe_persisted_node();
        let root_node = root_maybe_persisted
            .as_shared_node(&committed_store)
            .unwrap();
        assert_eq!(*root_node.partial_path(), Path::from(&[0]));
        assert_eq!(root_node.value(), Some(&b"branch_value"[..]));
        assert!(root_node.is_branch());
        let root_branch = root_node.as_branch().unwrap();
        assert_eq!(root_branch.children.count(), 2);

        let child1 = root_branch.children[PathComponent::ALL[1]]
            .as_ref()
            .unwrap();
        let child1_maybe_persisted = child1.as_maybe_persisted_node();
        let child1_node = child1_maybe_persisted
            .as_shared_node(&committed_store)
            .unwrap();
        assert_eq!(*child1_node.partial_path(), Path::from(&[1, 2, 3]));
        assert_eq!(child1_node.value(), Some(&b"value1"[..]));

        let child2 = root_branch.children[PathComponent::ALL[2]]
            .as_ref()
            .unwrap();
        let child2_maybe_persisted = child2.as_maybe_persisted_node();
        let child2_node = child2_maybe_persisted
            .as_shared_node(&committed_store)
            .unwrap();
        assert_eq!(*child2_node.partial_path(), Path::from(&[4, 5, 6]));
        assert_eq!(child2_node.value(), Some(&b"value2"[..]));
    }
}

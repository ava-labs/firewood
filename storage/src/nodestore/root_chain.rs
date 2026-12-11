// Copyright (C) 2023, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! # Root Chain Module
//!
//! Outside archive mode, every persisted root node is followed by a
//! [`RootFooter`] that links it to the previous persisted root. On open,
//! following these links from the head rebuilds the revisions that were live
//! before shutdown.
//!
//! Every commit takes the next sequence number, persisted or not, and
//! revisions expire oldest first. A footer therefore marks every expired
//! revision by recording the newest one's sequence number. The walk stops
//! before any root at or below it, deciding from the link alone: an expired
//! root's area may already be freed and reused by a newer root at the same
//! address.
//!
//! Only the head may lack a footer; [`NodeStoreHeader::head_footer_seq`] says
//! whether it has one. A root links `prior` only to a head that has a footer,
//! so every root reached through `prior` has one too.
//!
//! A head with no root ends the chain: the next root starts a new one, so a
//! reopen after the trie is emptied recovers no older revisions.

use std::io::Error;
use std::io::ErrorKind;
use std::io::Read;

use integer_encoding::VarIntReader as _;

use super::Committed;
use super::NodeStore;
use super::header::NodeStoreHeader;
use super::primitives::LinearAddress;
use crate::Child;
use crate::FileIoError;
use crate::HashMode;
use crate::HashType;
use crate::Path;
use crate::ReadableStorage;
use crate::SharedNode;
use crate::hashednode::hash_node;
use crate::logger::warn;
use crate::node::ExtendableBytes;
use crate::node::branch::ReadSerializable as _;

/// Tag byte of a chain footer. Zero is never a valid tag, so reading
/// zero-filled space fails.
const TAG_CHAIN: u8 = 0x01;

/// Fields stored after a root node's bytes, inside the root's area.
///
/// The sequence numbers of `prior` and `expired` are stored as distances back
/// from `seq`, with zero meaning none, so they usually take one byte each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootFooter {
    /// The commit sequence number of this root's revision.
    pub seq: u64,
    /// The previously persisted root and its sequence number, if it had a
    /// footer.
    pub prior: Option<(LinearAddress, u64)>,
    /// The sequence number of the newest expired revision. Recovery stops
    /// before any root at or below it.
    pub expired: Option<u64>,
}

impl RootFooter {
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "persisting roots writes footers in a later change"
        )
    )]
    pub(crate) fn write_to<T: ExtendableBytes>(&self, out: &mut T) {
        let distance = |older: u64| {
            debug_assert!(older < self.seq, "linked sequence numbers are older");
            self.seq.saturating_sub(older)
        };
        out.push(TAG_CHAIN);
        out.extend_var_int(self.prior.map_or(0, |(addr, _)| addr.get()));
        out.extend_var_int(self.seq);
        out.extend_var_int(self.prior.map_or(0, |(_, seq)| distance(seq)));
        out.extend_var_int(self.expired.map_or(0, distance));
    }

    fn read_from(reader: &mut impl Read) -> Result<Self, Error> {
        let tag = reader.read_byte()?;
        if tag != TAG_CHAIN {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("unknown root footer tag {tag:#04x}"),
            ));
        }
        let prior_addr = LinearAddress::new(reader.read_varint()?);
        let seq: u64 = reader.read_varint()?;
        // Zero means none; otherwise the distance must stay at or above zero.
        let older = |distance: u64| match distance {
            0 => Ok(None),
            _ => seq.checked_sub(distance).map(Some).ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidData,
                    format!("root footer links {distance} back from sequence {seq}"),
                )
            }),
        };
        let prior_seq = older(reader.read_varint()?)?;
        let expired = older(reader.read_varint()?)?;
        let prior = match (prior_addr, prior_seq) {
            (Some(addr), Some(prior_seq)) => Some((addr, prior_seq)),
            (None, None) => None,
            _ => {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "root footer has a prior address or sequence number without the other",
                ));
            }
        };
        Ok(Self {
            seq,
            prior,
            expired,
        })
    }
}

/// Why a walk of the root chain stopped before reaching its end.
#[derive(Debug, thiserror::Error)]
pub enum RootChainError {
    /// A `prior` link is misaligned or past the end of the database.
    #[error("root chain links to invalid address {0:?}")]
    InvalidAddress(LinearAddress),
    /// The root at a link has a different sequence number than the link
    /// expects, so the area no longer holds the linked root.
    #[error("root chain expects sequence {expected} at {address:?} but found {found}")]
    SeqMismatch {
        /// The root's address.
        address: LinearAddress,
        /// The sequence number the link records.
        expected: u64,
        /// The sequence number in the root's footer.
        found: u64,
    },
    /// A root or its footer could not be read.
    #[error("cannot read chained root at {address:?}: {error}")]
    Read {
        /// The root's address.
        address: LinearAddress,
        /// The read error.
        #[source]
        error: FileIoError,
    },
}

/// Roots linked from the head, newest first, excluding the head.
#[derive(Debug, Default)]
pub(crate) struct RootChain {
    /// Each root's address, hash and sequence number.
    pub older: Vec<(LinearAddress, HashType, u64)>,
    /// The head's sequence number and newest expired sequence number, once
    /// its footer has been read.
    pub head: Option<(u64, Option<u64>)>,
}

impl<T, S: ReadableStorage, H: HashMode> NodeStore<T, S, H> {
    /// Reads the root node at `addr` and the footer that follows it inside the
    /// root's area.
    fn read_root_with_footer(
        &self,
        addr: LinearAddress,
    ) -> Result<(SharedNode, RootFooter), FileIoError> {
        let (_, area_size) = self.area_index_and_size(addr)?;
        let (node, len) = self.read_node_with_num_bytes_from_disk(addr)?;
        let footer_addr = addr.get().saturating_add(len);
        let mut footer_bytes = self
            .storage
            .stream_from(footer_addr)?
            .take(area_size.saturating_sub(len));
        let footer = RootFooter::read_from(&mut footer_bytes).map_err(|e| {
            self.storage
                .file_io_error(e, footer_addr, Some("read_root_footer".to_owned()))
        })?;
        Ok((node, footer))
    }

    /// Follows root footers from the head, collecting at most `max_older`
    /// roots besides the head. Stops before the head's expired revisions or
    /// at a missing link.
    ///
    /// # Errors
    ///
    /// Returns why the walk broke, with the roots collected before it.
    pub(crate) fn root_chain(
        &self,
        header: &NodeStoreHeader,
        max_older: usize,
    ) -> Result<RootChain, (RootChainError, RootChain)> {
        let mut chain = RootChain::default();
        let (Some(head), Some(head_seq)) = (header.root_address(), header.head_footer_seq()) else {
            return Ok(chain);
        };
        // Sequence numbers fall at every link, so the walk cannot loop.
        let mut next = Some((head, head_seq));
        while let Some((addr, expected)) = next {
            if !addr.is_aligned() || addr.get() >= header.size() {
                return Err((RootChainError::InvalidAddress(addr), chain));
            }
            let (node, footer) = match self.read_root_with_footer(addr) {
                Ok(read) => read,
                Err(error) => {
                    return Err((
                        RootChainError::Read {
                            address: addr,
                            error,
                        },
                        chain,
                    ));
                }
            };
            if footer.seq != expected {
                return Err((
                    RootChainError::SeqMismatch {
                        address: addr,
                        expected,
                        found: footer.seq,
                    },
                    chain,
                ));
            }
            let expired = if let Some((_, expired)) = chain.head {
                chain
                    .older
                    .push((addr, hash_node::<H>(&node, &Path::new()), footer.seq));
                expired
            } else {
                chain.head = Some((footer.seq, footer.expired));
                footer.expired
            };
            if chain.older.len() >= max_older {
                break;
            }
            // The usual end: the prior root has expired, so its area may
            // already hold something else.
            next = footer
                .prior
                .filter(|&(_, prior_seq)| expired.is_none_or(|expired| prior_seq > expired));
        }
        Ok(chain)
    }
}

impl<S: ReadableStorage, H: HashMode> NodeStore<Committed, S, H> {
    /// Rebuilds the revisions linked from this head through root footers.
    ///
    /// `self` must be the revision at `header.root_address()`; it takes its
    /// sequence number and expired revisions from its footer. Returns at most
    /// `max_revisions - 1` older revisions, oldest first. They start with
    /// empty deleted lists.
    ///
    /// If the head's footer can't be read, this clears the header's record of
    /// it, so the next root starts a new chain instead of linking to a head
    /// whose expired revisions are unknown.
    #[must_use]
    pub fn recover_prior_revisions(
        &mut self,
        header: &mut NodeStoreHeader,
        max_revisions: usize,
    ) -> Vec<Self> {
        let chain = self
            .root_chain(header, max_revisions.saturating_sub(1))
            .unwrap_or_else(|(error, chain)| {
                warn!("{error}; recovered only the revisions newer than the break");
                chain
            });
        match chain.head {
            Some((seq, expired)) => {
                self.kind.seq = seq;
                self.kind.expired = expired;
            }
            None => header.set_head_footer_seq(None),
        }
        chain
            .older
            .into_iter()
            .rev()
            .map(|(addr, hash, seq)| NodeStore {
                kind: Committed {
                    root: Some(Child::AddressWithHash(addr, hash)),
                    seq,
                    ..Committed::default()
                },
                storage: self.storage.clone(),
                must_recompute_storage_hash: self.must_recompute_storage_hash,
                deleted_node_tracking: self.deleted_node_tracking,
                _hash_mode: std::marker::PhantomData,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use firewood_macros::hash_mode;
    use test_case::test_case;

    use super::*;
    use crate::DeletedNodeTracking;
    use crate::EthHash;
    use crate::HashedNodeReader as _;
    use crate::LeafNode;
    use crate::MemStore;
    use crate::MerkleDbHash;
    use crate::Node;
    use crate::TrieHash;
    use crate::WritableStorage as _;

    fn addr(addr: u64) -> LinearAddress {
        LinearAddress::new(addr).unwrap()
    }

    #[test_case(0, None, None; "no links")]
    #[test_case(100, Some((4096, 99)), Some(50); "every field")]
    #[test_case(u64::MAX, Some((u64::MAX - 15, 0)), Some(0); "largest values")]
    fn footer_round_trips(seq: u64, prior: Option<(u64, u64)>, expired: Option<u64>) {
        let footer = RootFooter {
            seq,
            prior: prior.map(|(prior, prior_seq)| (addr(prior), prior_seq)),
            expired,
        };
        let mut bytes = Vec::new();
        footer.write_to(&mut bytes);
        assert_eq!(
            RootFooter::read_from(&mut bytes.as_slice()).unwrap(),
            footer
        );
    }

    // Fields: tag, prior address, seq, prior distance, expired distance.
    #[test_case(&[0, 0, 5, 0, 0]; "unknown tag")]
    #[test_case(&[TAG_CHAIN, 0x80, 0x20, 1, 2, 0]; "prior past sequence zero")]
    #[test_case(&[TAG_CHAIN, 0, 1, 0, 2]; "expired past sequence zero")]
    #[test_case(&[TAG_CHAIN, 0x80, 0x20, 5, 0, 0]; "prior address without a sequence")]
    #[test_case(&[TAG_CHAIN, 0, 5, 1, 0]; "prior sequence without an address")]
    #[test_case(&[TAG_CHAIN, 0, 5, 0]; "truncated")]
    fn rejects_invalid_footer(mut bytes: &[u8]) {
        assert!(RootFooter::read_from(&mut bytes).is_err());
    }

    /// Persisted one-leaf roots holding the values `0..count` in order, each
    /// linked to the one before it, with the newest as the head. Root `i` has
    /// sequence number `2i + 1`, as if every second commit were persisted.
    struct Chain<H> {
        memstore: Arc<MemStore>,
        header: NodeStoreHeader,
        head: NodeStore<Committed, MemStore, H>,
        roots: Vec<(LinearAddress, TrieHash, u64)>,
    }

    impl<H: HashMode> Chain<H> {
        /// Persists the roots and writes their footers. The head's footer
        /// records `expired` as its newest expired sequence number.
        fn new(count: u8, expired: Option<u64>) -> Self {
            use crate::ImmutableProposalNodeStore;

            let memstore = Arc::new(MemStore::new(Vec::new()));
            let mut header = NodeStoreHeader::new(H::ALGORITHM);
            let mut head =
                NodeStore::new_empty_committed(Arc::clone(&memstore), DeletedNodeTracking::Enabled);
            let mut roots = Vec::new();
            for value in 0..count {
                let mut proposal = NodeStore::new(&Arc::new(head)).unwrap();
                proposal.root_mut().replace(Node::Leaf(LeafNode {
                    partial_path: Path::from([1]),
                    value: Box::new([value]),
                }));
                head = ImmutableProposalNodeStore::try_from(proposal)
                    .unwrap()
                    .as_committed();
                head.persist(&mut header).unwrap();
                let seq = u64::from(value).saturating_mul(2).saturating_add(1);
                roots.push((head.root_address().unwrap(), head.root_hash().unwrap(), seq));
            }

            let mut chain = Self {
                memstore,
                header,
                head,
                roots,
            };
            let mut prior = None;
            for &(root, _, seq) in &chain.roots {
                let is_head = Some(root) == chain.header.root_address();
                chain.write_footer(
                    root,
                    RootFooter {
                        seq,
                        prior,
                        expired: expired.filter(|_| is_head),
                    },
                );
                prior = Some((root, seq));
            }
            chain.header.set_head_footer_seq(prior.map(|(_, seq)| seq));
            chain
        }

        /// Returns where `root`'s footer starts.
        fn footer_addr(&self, root: LinearAddress) -> u64 {
            let (_, node_len) = self.head.read_node_with_num_bytes_from_disk(root).unwrap();
            root.get().saturating_add(node_len)
        }

        fn write_footer(&self, root: LinearAddress, footer: RootFooter) {
            let (_, area_size) = self.head.area_index_and_size(root).unwrap();
            let mut bytes = Vec::new();
            footer.write_to(&mut bytes);
            let footer_addr = self.footer_addr(root);
            assert!(
                footer_addr.saturating_add(bytes.len() as u64)
                    <= root.get().saturating_add(area_size),
                "the footer does not fit in the root's area"
            );
            self.memstore.write(footer_addr, &bytes).unwrap();
        }

        fn head_addr(&self) -> LinearAddress {
            self.header.root_address().unwrap()
        }

        /// The recovered revisions' roots and sequence numbers, oldest first.
        fn recover(&mut self, max_revisions: usize) -> Vec<(LinearAddress, TrieHash, u64)> {
            self.head
                .recover_prior_revisions(&mut self.header, max_revisions)
                .iter()
                .map(|revision| {
                    (
                        revision.root_address().unwrap(),
                        revision.root_hash().unwrap(),
                        revision.seq(),
                    )
                })
                .collect()
        }
    }

    #[hash_mode]
    #[test]
    fn recovers_linked_roots_oldest_first<H: HashMode>() {
        let mut chain = Chain::<H>::new(4, None);

        let recovered = chain.recover(usize::MAX);
        assert_eq!(recovered, chain.roots[..3]);
        assert_eq!(chain.head.seq(), 7);
        assert_eq!(chain.head.expired(), None);
    }

    #[hash_mode]
    #[test]
    fn recovers_at_most_the_revision_limit<H: HashMode>() {
        let mut chain = Chain::<H>::new(4, None);

        // The head counts toward the limit, so two older roots are recovered.
        let recovered = chain.recover(3);
        assert_eq!(recovered, chain.roots[1..3]);
    }

    /// The newest expired revision, sequence 2, was never persisted. Root 0,
    /// sequence 1, is older, so it is expired and may be freed or reused.
    #[hash_mode]
    #[test]
    fn stops_before_the_expired_root<H: HashMode>() {
        let mut chain = Chain::<H>::new(4, Some(2));
        let (expired_root, _, _) = chain.roots[0];
        // An invalid size index makes the expired root unreadable, so the walk
        // fails if it reads it.
        chain
            .memstore
            .write(expired_root.get(), &[u8::MAX])
            .unwrap();

        let walk = chain.head.root_chain(&chain.header, usize::MAX);
        assert!(walk.is_ok(), "{:?}", walk.err());
        let recovered = chain.recover(usize::MAX);
        assert_eq!(recovered, chain.roots[1..3]);
        assert_eq!(chain.head.expired(), Some(2));
    }

    /// A link to an area whose root has a different sequence number, as when
    /// the linked root was freed and the area reused, ends the walk.
    #[test]
    fn walk_reports_a_sequence_mismatch() {
        let chain = Chain::<MerkleDbHash>::new(2, None);
        let (root, _, seq) = chain.roots[0];
        chain.write_footer(
            chain.head_addr(),
            RootFooter {
                seq: 3,
                prior: Some((root, seq.saturating_add(1))),
                expired: None,
            },
        );

        let (error, walked) = chain
            .head
            .root_chain(&chain.header, usize::MAX)
            .unwrap_err();
        assert!(
            matches!(error, RootChainError::SeqMismatch { address, expected: 2, found: 1 } if address == root),
            "{error}"
        );
        assert_eq!(walked.older, []);
    }

    #[test]
    fn walk_reports_an_invalid_address() {
        let chain = Chain::<MerkleDbHash>::new(2, None);
        let (root, _, seq) = chain.roots[0];
        let unaligned = addr(root.get().saturating_add(1));
        chain.write_footer(
            chain.head_addr(),
            RootFooter {
                seq: 3,
                prior: Some((unaligned, seq)),
                expired: None,
            },
        );

        let (error, _) = chain
            .head
            .root_chain(&chain.header, usize::MAX)
            .unwrap_err();
        assert!(
            matches!(error, RootChainError::InvalidAddress(address) if address == unaligned),
            "{error}"
        );
    }

    /// Without the head's footer the expired revisions are unknown, so the
    /// next root must not link to the head: if the footer became readable
    /// again, a walk through it would pass the stop point.
    #[test]
    fn unreadable_head_footer_starts_a_new_chain() {
        let mut chain = Chain::<MerkleDbHash>::new(3, Some(1));
        let footer_addr = chain.footer_addr(chain.head_addr());
        chain.memstore.write(footer_addr, &[0x02]).unwrap();

        assert_eq!(chain.recover(usize::MAX), []);
        assert_eq!(chain.header.head_footer_seq(), None);
    }

    /// The footer fills the root's area except for its last byte, so a reader
    /// past the area would take that byte from the next area's size index.
    #[test]
    fn rejects_a_footer_cut_off_by_its_area() {
        use crate::AreaIndex;

        let mut footer = Vec::new();
        RootFooter {
            seq: 0,
            prior: None,
            expired: None,
        }
        .write_to(&mut footer);
        footer.pop();
        let slack = footer.len() as u64;

        // Find a leaf that leaves exactly `slack` bytes of its area free.
        let (node_bytes, area) = (1..64)
            .find_map(|len| {
                let mut bytes = Vec::new();
                Node::Leaf(LeafNode {
                    partial_path: Path::from([1]),
                    value: vec![1; len].into_boxed_slice(),
                })
                .as_bytes::<MerkleDbHash, _>(&mut bytes)
                .unwrap();
                let area_size = (bytes.len() as u64).saturating_add(slack);
                let area = AreaIndex::from_size(area_size).unwrap();
                (area.size() == area_size).then(|| {
                    *bytes.first_mut().unwrap() = area.get();
                    (bytes, area)
                })
            })
            .unwrap();

        let mut bytes = vec![0; NodeStoreHeader::SIZE as usize];
        bytes.extend_from_slice(&node_bytes);
        bytes.extend_from_slice(&footer);
        // The next area's size index, which a reader past the area takes as
        // the footer's last field.
        bytes.push(0);
        let root = addr(NodeStoreHeader::SIZE);
        let mut header = NodeStoreHeader::new(MerkleDbHash::ALGORITHM);
        header.set_root_location(Some((root, TrieHash::empty())));
        header.set_head_footer_seq(Some(0));
        header.set_size(NodeStoreHeader::SIZE.saturating_add(area.size()));
        let store: NodeStore<Committed, _, MerkleDbHash> = NodeStore::new_empty_committed(
            Arc::new(MemStore::new(bytes)),
            DeletedNodeTracking::Enabled,
        );

        let (error, _) = store.root_chain(&header, usize::MAX).unwrap_err();
        assert!(
            matches!(error, RootChainError::Read { address, .. } if address == root),
            "{error}"
        );
    }
}

// Copyright (C) 2023, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! # Root Chain Module
//!
//! Outside archive mode, every persisted root is followed by a [`RootFooter`]
//! linking it to the previous persisted root. On open, following these links
//! from the head rebuilds the revisions that were live before shutdown.
//!
//! Linked roots are numbered consecutively. The walk stops before any root at
//! or below the head's `expired` number without reading it, because an expired
//! root's area may already hold a newer root.
//!
//! Only the head may lack a footer. A root links `prior` only to a head that
//! has one, so every root reached through `prior` has one too. A head with no
//! root, after the trie is emptied, ends the chain.

use std::io::Error;
use std::io::ErrorKind;
use std::io::Read;
use std::num::NonZeroU64;

use integer_encoding::VarIntReader as _;

use super::Committed;
use super::NodeStore;
use super::header::NodeStoreHeader;
use super::primitives::LinearAddress;
use crate::Child;
use crate::FileIoError;
use crate::HashMode;
use crate::HashType;
use crate::MaybePersistedNode;
use crate::Path;
use crate::ReadableStorage;
use crate::SharedNode;
use crate::hashednode::hash_node;
use crate::linear::OffsetReader as _;
use crate::logger::warn;
use crate::node::ExtendableBytes;
use crate::node::branch::ReadSerializable as _;

/// Never zero, so reading zero-filled space fails.
const TAG_CHAIN: u8 = 0x01;

/// Stored after a root's node bytes, inside its area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootFooter {
    pub seq: NonZeroU64,
    /// The previous persisted root, numbered `seq - 1`, if it had a footer.
    pub prior: Option<LinearAddress>,
    /// The newest expired root's number; stored on disk as a distance from `seq`.
    pub expired: Option<NonZeroU64>,
}

impl RootFooter {
    pub(crate) fn write_to<T: ExtendableBytes>(&self, out: &mut T) {
        // `expired` comes from a root persisted earlier, so it is below `seq`.
        out.push(TAG_CHAIN);
        out.extend_var_int(self.prior.map_or(0, LinearAddress::get));
        out.extend_var_int(self.seq.get());
        out.extend_var_int(
            self.expired
                .map_or(0, |expired| self.seq.get().saturating_sub(expired.get())),
        );
    }

    fn read_from(reader: &mut impl Read) -> Result<Self, Error> {
        fn invalid_err(msg: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Error {
            Error::new(ErrorKind::InvalidData, msg)
        }
        let tag = reader.read_byte()?;
        if tag != TAG_CHAIN {
            return Err(invalid_err(format!("unknown root footer tag 0x{tag:x}")));
        }
        let prior = LinearAddress::new(reader.read_varint()?);
        let seq = NonZeroU64::new(reader.read_varint()?)
            .ok_or_else(|| invalid_err("root footer has sequence zero"))?;
        if prior.is_some() && seq == NonZeroU64::MIN {
            return Err(invalid_err("root footer at sequence 1 links a prior root"));
        }
        let expired = match reader.read_varint()? {
            0 => None,
            distance => Some(
                seq.get()
                    .checked_sub(distance)
                    .and_then(NonZeroU64::new)
                    .ok_or_else(|| {
                        invalid_err(format!(
                            "root footer at {seq} expires {distance} back, below 1"
                        ))
                    })?,
            ),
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
    /// A link is misaligned or past the end of the database.
    #[error("root chain links to invalid address {0:?}")]
    InvalidAddress(LinearAddress),
    /// A linked area holds a root with the wrong number, so it was reused.
    #[error("root chain expects sequence {expected} at {address:?} but found {found}")]
    SeqMismatch {
        /// The linked area.
        address: LinearAddress,
        /// The number the link implies.
        expected: NonZeroU64,
        /// The number found there.
        found: NonZeroU64,
    },
    /// A corrupt header flags a head footer but records no sequence number.
    #[error("header marks the head as having a root footer but records no sequence number")]
    HeadWithoutSeq,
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
    pub older: Vec<(LinearAddress, HashType, NonZeroU64)>,
    /// The head's `seq` and `expired`; `None` if its footer wasn't read.
    pub head: Option<(NonZeroU64, Option<NonZeroU64>)>,
}

impl<T, S: ReadableStorage, H: HashMode> NodeStore<T, S, H> {
    fn read_root_with_footer(
        &self,
        addr: LinearAddress,
    ) -> Result<(SharedNode, RootFooter), FileIoError> {
        let mut stream = self.area_stream(addr)?;
        let area_size = self.read_area_index(&mut stream)?.size();
        let (node, len) = self.read_node_from_stream(&mut stream)?;
        let footer_addr = stream.offset();
        let mut footer_bytes = stream.by_ref().take(area_size.saturating_sub(len));
        let footer = RootFooter::read_from(&mut footer_bytes).map_err(|e| {
            self.storage
                .file_io_error(e, footer_addr, Some("read_root_footer".to_owned()))
        })?;
        Ok((node, footer))
    }

    /// Walks back from the head, collecting at most `max_older` older roots.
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
        let Some(head) = header.root_address().filter(|_| header.head_has_footer()) else {
            return Ok(chain);
        };
        let Some(head_seq) = header.last_seq() else {
            return Err((RootChainError::HeadWithoutSeq, chain));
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
            // The reader rejects `prior` at sequence 1, so `seq - 1` is nonzero.
            next = footer.prior.and_then(|prior| {
                let prior_seq = NonZeroU64::new(footer.seq.get().saturating_sub(1))?;
                expired
                    .is_none_or(|expired| prior_seq > expired)
                    .then_some((prior, prior_seq))
            });
        }
        Ok(chain)
    }
}

impl<S: ReadableStorage, H: HashMode> NodeStore<Committed, S, H> {
    /// Rebuilds up to `max_revisions - 1` revisions linked from this head, the
    /// revision at `header.root_address()`, oldest first.
    ///
    /// Each revision, the head included, records the next older recovered
    /// root as deleted, so reaping it frees the root it replaced. The other
    /// nodes it replaced are not on disk and leak. The oldest recovered
    /// revision records nothing: its prior root may have expired, and a
    /// revision between the two that was never persisted may already have
    /// freed it.
    ///
    /// If the head's footer can't be read, its `expired` is unknown, so this
    /// clears the header's footer flag and the next root starts a new chain.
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
                self.kind.persisted_seq = seq.into();
                self.kind.expired = expired;
            }
            None => header.set_head_footer_seq(None),
        }
        let tracking = self.deleted_node_tracking.is_enabled();
        let deleted = |replaced: Option<LinearAddress>| -> Box<[MaybePersistedNode]> {
            replaced
                .filter(|_| tracking)
                .map(MaybePersistedNode::from)
                .into_iter()
                .collect()
        };
        let mut replaced = None;
        let older = chain
            .older
            .into_iter()
            .rev()
            .map(|(addr, hash, seq)| NodeStore {
                kind: Committed {
                    deleted: deleted(replaced.replace(addr)),
                    root: Some(Child::AddressWithHash(addr, hash)),
                    persisted_seq: seq.into(),
                    ..Committed::default()
                },
                storage: self.storage.clone(),
                must_recompute_storage_hash: self.must_recompute_storage_hash,
                deleted_node_tracking: self.deleted_node_tracking,
                _hash_mode: std::marker::PhantomData,
            })
            .collect();
        self.kind.deleted = deleted(replaced);
        older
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

    fn seq(seq: u64) -> NonZeroU64 {
        NonZeroU64::new(seq).unwrap()
    }

    #[test_case(1, None, None; "no links")]
    #[test_case(100, Some(4096), Some(50); "every field")]
    #[test_case(u64::MAX, Some(u64::MAX - 15), Some(1); "largest values")]
    fn footer_round_trips(footer_seq: u64, prior: Option<u64>, expired: Option<u64>) {
        let footer = RootFooter {
            seq: seq(footer_seq),
            prior: prior.map(addr),
            expired: expired.map(seq),
        };
        let mut bytes = Vec::new();
        footer.write_to(&mut bytes);
        assert_eq!(
            RootFooter::read_from(&mut bytes.as_slice()).unwrap(),
            footer
        );
    }

    // Fields: tag, prior address, seq, expired distance.
    #[test_case(&[0, 0, 5, 0]; "unknown tag")]
    #[test_case(&[TAG_CHAIN, 0, 0, 0]; "sequence zero")]
    #[test_case(&[TAG_CHAIN, 0x80, 0x20, 1, 0]; "prior before sequence one")]
    #[test_case(&[TAG_CHAIN, 0, 1, 1]; "expired at sequence zero")]
    #[test_case(&[TAG_CHAIN, 0, 1, 2]; "expired past sequence zero")]
    #[test_case(&[TAG_CHAIN, 0, 5]; "truncated")]
    fn rejects_invalid_footer(mut bytes: &[u8]) {
        assert!(RootFooter::read_from(&mut bytes).is_err());
    }

    /// One-leaf roots holding `0..count`, newest as the head. Root `i` is
    /// numbered `i + 1`.
    struct Chain<H> {
        memstore: Arc<MemStore>,
        header: NodeStoreHeader,
        head: NodeStore<Committed, MemStore, H>,
        roots: Vec<(LinearAddress, TrieHash, NonZeroU64)>,
    }

    impl<H: HashMode> Chain<H> {
        /// Links each root to the one before it; the head's footer records
        /// `expired`.
        fn new(count: u8, expired: Option<NonZeroU64>) -> Self {
            let mut chain = Self::persisted(count);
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
                prior = Some(root);
            }
            let head_seq = chain.roots.last().map(|&(_, _, seq)| seq);
            chain.header.set_head_footer_seq(head_seq);
            chain
        }

        /// Persists the roots without writing footers of its own.
        fn persisted(count: u8) -> Self {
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
                head.set_expired(None);
                head.persist(&mut header).unwrap();
                let root_seq = seq(u64::from(value).saturating_add(1));
                roots.push((
                    head.root_address().unwrap(),
                    head.root_hash().unwrap(),
                    root_seq,
                ));
            }
            Self {
                memstore,
                header,
                head,
                roots,
            }
        }

        fn footer_addr(&self, root: LinearAddress) -> u64 {
            let mut stream = self.head.area_stream(root).unwrap();
            self.head.read_area_index(&mut stream).unwrap();
            self.head.read_node_from_stream(&mut stream).unwrap();
            stream.offset()
        }

        fn area_end(&self, root: LinearAddress) -> u64 {
            let mut stream = self.head.area_stream(root).unwrap();
            let area_size = self.head.read_area_index(&mut stream).unwrap().size();
            root.get().saturating_add(area_size)
        }

        fn write_footer(&self, root: LinearAddress, footer: RootFooter) {
            let mut bytes = Vec::new();
            footer.write_to(&mut bytes);
            let footer_addr = self.footer_addr(root);
            assert!(
                footer_addr.saturating_add(bytes.len() as u64) <= self.area_end(root),
                "the footer does not fit in the root's area"
            );
            self.memstore.write(footer_addr, &bytes).unwrap();
        }

        fn head_addr(&self) -> LinearAddress {
            self.header.root_address().unwrap()
        }

        fn walk_error(&self) -> RootChainError {
            self.head
                .root_chain(&self.header, usize::MAX)
                .unwrap_err()
                .0
        }

        fn recover(&mut self, max_revisions: usize) -> Vec<(LinearAddress, TrieHash, NonZeroU64)> {
            self.head
                .recover_prior_revisions(&mut self.header, max_revisions)
                .iter()
                .map(|revision| {
                    (
                        revision.root_address().unwrap(),
                        revision.root_hash().unwrap(),
                        revision.persisted_seq().unwrap(),
                    )
                })
                .collect()
        }
        /// Recovers like [`Self::recover`], returning the root each revision
        /// frees when reaped, oldest first and ending with the head.
        fn recover_replaced(&mut self, max_revisions: usize) -> Vec<Option<LinearAddress>> {
            fn replaced<H: HashMode>(
                revision: &NodeStore<Committed, MemStore, H>,
            ) -> Option<LinearAddress> {
                match &*revision.kind.deleted {
                    [] => None,
                    [node] => node.as_linear_address(),
                    nodes => panic!("expected at most one deleted root, found {nodes:?}"),
                }
            }
            let older = self
                .head
                .recover_prior_revisions(&mut self.header, max_revisions);
            older
                .iter()
                .map(replaced)
                .chain([replaced(&self.head)])
                .collect()
        }
    }

    #[hash_mode]
    #[test]
    fn recovers_linked_roots_oldest_first<H: HashMode>() {
        let mut chain = Chain::<H>::new(4, None);

        let recovered = chain.recover(usize::MAX);
        assert_eq!(recovered, chain.roots[..3]);
        assert_eq!(chain.head.persisted_seq(), Some(seq(4)));
        assert_eq!(chain.head.expired(), None);
    }

    fn root_addrs<H>(chain: &Chain<H>) -> Vec<LinearAddress> {
        chain.roots.iter().map(|&(root, _, _)| root).collect()
    }

    #[hash_mode]
    #[test]
    fn each_recovered_revision_frees_the_root_it_replaced<H: HashMode>() {
        let mut chain = Chain::<H>::new(4, None);
        let roots = root_addrs(&chain);

        assert_eq!(
            chain.recover_replaced(usize::MAX),
            [None, Some(roots[0]), Some(roots[1]), Some(roots[2])]
        );
    }

    /// The oldest recovered revision frees nothing, whatever ended the walk.
    #[hash_mode]
    #[test_case(Some(seq(1)), usize::MAX; "expired prior")]
    #[test_case(None, 3; "revision limit")]
    fn oldest_recovered_revision_frees_nothing<H: HashMode>(
        expired: Option<NonZeroU64>,
        max_revisions: usize,
    ) {
        let mut chain = Chain::<H>::new(4, expired);
        let roots = root_addrs(&chain);

        assert_eq!(
            chain.recover_replaced(max_revisions),
            [None, Some(roots[1]), Some(roots[2])]
        );
    }

    /// A head whose link leads to a reused area frees nothing.
    #[test]
    fn head_frees_nothing_past_a_broken_link() {
        let mut chain = Chain::<MerkleDbHash>::new(2, None);
        let (root, _, _) = chain.roots[0];
        chain.write_footer(
            chain.head_addr(),
            RootFooter {
                seq: seq(3),
                prior: Some(root),
                expired: None,
            },
        );
        chain.header.set_head_footer_seq(Some(seq(3)));

        assert_eq!(chain.recover_replaced(usize::MAX), [None]);
    }

    /// A caller that persists roots directly, without numbering anything, gets
    /// roots that `persist` numbered and linked.
    #[hash_mode]
    #[test]
    fn persist_numbers_and_links_roots<H: HashMode>() {
        let mut chain = Chain::<H>::persisted(3);
        assert_eq!(chain.head.persisted_seq(), Some(seq(3)));
        assert!(chain.header.head_has_footer());
        assert_eq!(chain.header.last_seq(), Some(seq(3)));

        let recovered = chain.recover(usize::MAX);
        assert_eq!(recovered, chain.roots[..2]);
    }

    #[hash_mode]
    #[test]
    fn recovers_at_most_the_revision_limit<H: HashMode>() {
        let mut chain = Chain::<H>::new(4, None);

        // The head counts toward the limit, so two older roots are recovered.
        let recovered = chain.recover(3);
        assert_eq!(recovered, chain.roots[1..3]);
    }

    /// Root 0, sequence 1, has expired, so its area may be freed or reused.
    #[hash_mode]
    #[test]
    fn stops_before_the_expired_root<H: HashMode>() {
        let mut chain = Chain::<H>::new(4, Some(seq(1)));
        let (expired_root, _, _) = chain.roots[0];
        // Unreadable, so the walk fails if it reads it.
        chain
            .memstore
            .write(expired_root.get(), &[u8::MAX])
            .unwrap();

        let walk = chain.head.root_chain(&chain.header, usize::MAX);
        assert!(walk.is_ok(), "{:?}", walk.err());
        let recovered = chain.recover(usize::MAX);
        assert_eq!(recovered, chain.roots[1..3]);
        assert_eq!(chain.head.expired(), Some(seq(1)));
    }

    /// A link into a reused area, whose root has another number, ends the walk.
    #[test]
    fn walk_reports_a_sequence_mismatch() {
        let mut chain = Chain::<MerkleDbHash>::new(2, None);
        let (root, _, _) = chain.roots[0];
        // The head claims sequence 3, so it expects its prior at 2; root 0 is 1.
        chain.write_footer(
            chain.head_addr(),
            RootFooter {
                seq: seq(3),
                prior: Some(root),
                expired: None,
            },
        );
        chain.header.set_head_footer_seq(Some(seq(3)));

        let error = chain.walk_error();
        assert!(
            matches!(error, RootChainError::SeqMismatch { address, expected, found } if address == root && expected == seq(2) && found == seq(1)),
            "{error}"
        );
    }

    #[test]
    fn walk_reports_an_invalid_address() {
        let chain = Chain::<MerkleDbHash>::new(2, None);
        let (root, _, _) = chain.roots[0];
        let unaligned = addr(root.get().saturating_add(1));
        chain.write_footer(
            chain.head_addr(),
            RootFooter {
                seq: seq(2),
                prior: Some(unaligned),
                expired: None,
            },
        );

        let error = chain.walk_error();
        assert!(
            matches!(error, RootChainError::InvalidAddress(address) if address == unaligned),
            "{error}"
        );
    }

    /// Without the head's footer its `expired` is unknown, so the next root
    /// must not link to it.
    #[test]
    fn unreadable_head_footer_starts_a_new_chain() {
        let mut chain = Chain::<MerkleDbHash>::new(3, Some(seq(1)));
        let footer_addr = chain.footer_addr(chain.head_addr());
        chain.memstore.write(footer_addr, &[0x02]).unwrap();

        assert_eq!(chain.recover(usize::MAX), []);
        assert!(!chain.header.head_has_footer());
        assert_eq!(chain.header.last_seq(), Some(seq(3)));
    }

    /// After an archive root or an emptied trie, the head has no footer but
    /// `last_seq` is kept; the walk must not read a footer there.
    #[test]
    fn head_without_footer_starts_no_walk() {
        let mut chain = Chain::<MerkleDbHash>::new(3, None);
        chain.header.set_head_footer_seq(None);

        let walked = chain.head.root_chain(&chain.header, usize::MAX).unwrap();
        assert_eq!(walked.older, []);
        assert!(walked.head.is_none());
    }

    /// A footer flag with no sequence number breaks the chain.
    #[test]
    fn head_flag_without_seq_breaks_the_chain() {
        let mut chain = Chain::<MerkleDbHash>::new(3, None);
        chain.header.set_head_has_footer_without_seq();

        let error = chain.walk_error();
        assert!(matches!(error, RootChainError::HeadWithoutSeq), "{error}");
        assert_eq!(chain.recover(usize::MAX), []);
        assert!(!chain.header.head_has_footer());
    }

    /// The footer fills the root's area but its last byte, so a reader past
    /// the area would take that byte from what follows.
    #[test]
    fn rejects_a_footer_cut_off_by_its_area() {
        let mut chain = Chain::<MerkleDbHash>::persisted(1);
        let root = chain.head_addr();
        let footer_addr = chain.footer_addr(root);
        let area_end = chain.area_end(root);
        // Tag, no prior, and a `seq` long enough to leave `expired` outside.
        let seq_len = area_end.saturating_sub(footer_addr).saturating_sub(2);
        let footer_seq = seq(1u64.checked_shl(7 * (seq_len as u32 - 1)).unwrap());
        let mut footer = Vec::new();
        RootFooter {
            seq: footer_seq,
            prior: None,
            expired: None,
        }
        .write_to(&mut footer);
        footer.pop();
        chain.memstore.write(footer_addr, &footer).unwrap();
        chain.memstore.write(area_end, &[0]).unwrap();
        chain.header.set_head_footer_seq(Some(footer_seq));

        let error = chain.walk_error();
        assert!(
            matches!(error, RootChainError::Read { address, .. } if address == root),
            "{error}"
        );
    }
}

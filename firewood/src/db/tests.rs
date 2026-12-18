// Copyright (C) 2023, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

mod concurrent_rebase;
mod first_persist_crash;
mod merge;
mod proposal_parent;
mod rebase_account;
mod revision_lookup;
mod trivial_commit;

use super::test::TestDb;

mod empty_values {
    use firewood_macros::hash_mode;
    use firewood_storage::EthHash;
    use firewood_storage::HashMode;
    use firewood_storage::MerkleDbHash;

    use super::TestDb;
    use crate::api::BatchOp;
    use crate::api::Db as _;
    use crate::api::DbView as _;
    use crate::api::Error;
    use crate::api::Proposal as _;
    use crate::db::DbConfig;
    use crate::db::UseParallel;

    /// Under the Ethereum hash scheme a put with an empty value is refused on both
    /// batch paths, since the scheme hashes an empty value the same as no value.
    /// Under merkledb it is stored.
    #[hash_mode]
    #[test]
    fn empty_value_put_follows_the_hash_scheme<H: HashMode>() {
        for use_parallel in [UseParallel::Never, UseParallel::Always] {
            let label = format!("{use_parallel:?}");
            let db = TestDb::<H>::new_with_config(
                DbConfig::builder().use_parallel(use_parallel).build(),
            );
            let batch = vec![BatchOp::Put {
                key: b"k".to_vec(),
                value: Vec::<u8>::new(),
            }];
            let result = db.propose(batch);
            if H::ALGORITHM.is_ethereum() {
                assert!(
                    matches!(result, Err(Error::EmptyValue)),
                    "({label}) expected EmptyValue, got {:?}",
                    result.map(drop)
                );
            } else {
                let proposal = result.unwrap_or_else(|err| panic!("({label}) {err}"));
                let stored = proposal
                    .val(b"k")
                    .unwrap_or_else(|err| panic!("({label}) {err}"));
                assert_eq!(
                    stored.as_deref(),
                    Some(b"".as_slice()),
                    "({label}) the empty value was not stored"
                );
                proposal
                    .commit()
                    .unwrap_or_else(|err| panic!("({label}) {err}"));
            }
        }
    }
}

mod key_length {
    use firewood_macros::hash_mode;
    use firewood_storage::EthHash;
    use firewood_storage::HashMode;
    use firewood_storage::MerkleDbHash;
    use test_case::test_matrix;

    use super::TestDb;
    use crate::api::BatchOp;
    use crate::api::Db as _;
    use crate::api::Error;
    use crate::api::MAX_KEY_BYTES;
    use crate::api::Proposal as _;
    use crate::db::DbConfig;
    use crate::db::UseParallel;

    type Op = BatchOp<Vec<u8>, Vec<u8>>;

    fn put(len: usize) -> Op {
        BatchOp::Put {
            key: vec![0xAB; len],
            value: b"v".to_vec(),
        }
    }

    fn delete(len: usize) -> Op {
        BatchOp::Delete {
            key: vec![0xAB; len],
        }
    }

    fn delete_range(len: usize) -> Op {
        BatchOp::DeleteRange {
            prefix: vec![0xAB; len],
        }
    }

    /// Both batch paths, serial and parallel, accept a key at the limit and
    /// reject one a byte over, for every kind of operation.
    #[hash_mode]
    #[test_matrix(
        [put, delete, delete_range],
        [MAX_KEY_BYTES, MAX_KEY_BYTES + 1],
        [UseParallel::Never, UseParallel::Always]
    )]
    fn propose_enforces_the_key_length_limit<H: HashMode>(
        op: fn(usize) -> Op,
        len: usize,
        use_parallel: UseParallel,
    ) {
        let db =
            TestDb::<H>::new_with_config(DbConfig::builder().use_parallel(use_parallel).build());
        let result = db.propose(vec![op(len)]).map(drop);
        if len <= MAX_KEY_BYTES {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert!(
                matches!(result, Err(Error::KeyTooLong { len: got, max }) if got == len && max == MAX_KEY_BYTES),
                "{result:?}"
            );
        }
    }

    /// A proposal built on another proposal goes through the same check.
    #[hash_mode]
    #[test]
    fn proposing_on_a_proposal_enforces_the_key_length_limit<H: HashMode>() {
        let db = TestDb::<H>::new();
        let base = db.propose(vec![put(1)]).unwrap();
        let err = base
            .propose(vec![put(MAX_KEY_BYTES + 1)])
            .map(drop)
            .unwrap_err();
        assert!(
            matches!(err, Error::KeyTooLong { len, max } if len == MAX_KEY_BYTES + 1 && max == MAX_KEY_BYTES),
            "unexpected error: {err}"
        );
    }
}

mod value_length {
    use firewood_macros::hash_mode;
    use firewood_storage::BranchNode;
    use firewood_storage::EthHash;
    use firewood_storage::HashMode;
    use firewood_storage::MerkleDbHash;
    use test_case::test_matrix;

    use super::TestDb;
    use crate::api::BatchOp;
    use crate::api::Db as _;
    use crate::api::DbView as _;
    use crate::api::Error;
    use crate::api::MAX_KEY_BYTES;
    use crate::api::Proposal as _;
    use crate::api::max_value_bytes;
    use crate::db::DbConfig;
    use crate::db::UseParallel;

    type Op = BatchOp<Vec<u8>, Vec<u8>>;

    fn put(key: &[u8], value_len: usize) -> Op {
        BatchOp::Put {
            key: key.to_vec(),
            value: vec![0xCD; value_len],
        }
    }

    /// Both batch paths, serial and parallel, accept a value at the limit and
    /// reject one a byte over. The empty key takes its own path in a parallel
    /// batch.
    #[hash_mode]
    #[test_matrix(
        [b"k", b""],
        [0, 1],
        [UseParallel::Never, UseParallel::Always]
    )]
    fn propose_enforces_the_value_length_limit<H: HashMode>(
        key: &[u8],
        over: usize,
        use_parallel: UseParallel,
    ) {
        let limit = max_value_bytes(H::ALGORITHM);
        let len = limit.saturating_add(over);
        let db =
            TestDb::<H>::new_with_config(DbConfig::builder().use_parallel(use_parallel).build());
        let result = db.propose(vec![put(key, len)]).map(drop);
        if len <= limit {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert!(
                matches!(result, Err(Error::ValueTooLarge { len: got, max }) if got == len && max == limit),
                "{result:?}"
            );
        }
    }

    /// Builds an Ethereum account value with an empty storage root field that is
    /// `len` bytes long. Hashing stores it 32 bytes longer.
    fn account_with_empty_root(len: usize) -> Vec<u8> {
        let encode = |filler: usize| {
            let mut stream = rlp::RlpStream::new_list(4);
            stream.append(&1u64);
            stream.append(&vec![0x11u8; filler].as_slice());
            stream.append(&Vec::<u8>::new().as_slice());
            stream.append(&[1u8; 32].as_slice());
            stream.out().to_vec()
        };
        let filler = (0..len)
            .rev()
            .find(|&filler| encode(filler).len() <= len)
            .expect("a short filler fits");
        let value = encode(filler);
        assert_eq!(value.len(), len, "no filler gives exactly {len} bytes");
        value
    }

    /// The Ethereum limit applies to an account value as hashing stores it,
    /// with its storage root filled in. An account that would be stored over
    /// the limit is rejected, and one stored at the limit is accepted again
    /// when another node proposes the stored value, as importing a proof does.
    #[test]
    fn account_limit_counts_the_stored_storage_root() {
        let limit = max_value_bytes(EthHash::ALGORITHM);
        let key = vec![0xAA; 32];

        let db = TestDb::<EthHash>::new();
        let too_long = account_with_empty_root(limit);
        let result = db
            .propose(vec![BatchOp::Put {
                key: key.clone(),
                value: too_long,
            }])
            .map(drop);
        assert!(
            matches!(result, Err(Error::ValueTooLarge { len, max }) if len == limit + 32 && max == limit),
            "{result:?}"
        );

        db.propose(vec![BatchOp::Put {
            key: key.clone(),
            value: account_with_empty_root(limit - 32),
        }])
        .unwrap()
        .commit()
        .unwrap();
        let root = db.root_hash().unwrap();
        let stored = db.revision(root).unwrap().val(&key).unwrap().unwrap();
        assert_eq!(stored.len(), limit);

        let other = TestDb::<EthHash>::new();
        other
            .propose(vec![BatchOp::Put {
                key,
                value: stored.to_vec(),
            }])
            .expect("a value stored at the limit is accepted again")
            .commit()
            .unwrap();
    }

    /// A value at the limit is persisted even in the largest node that can hold
    /// it, a branch with the longest partial path and every child.
    #[hash_mode]
    #[test]
    fn value_at_the_limit_survives_reopen<H: HashMode>() {
        let limit = max_value_bytes(H::ALGORITHM);
        let db = TestDb::<H>::new();
        let branch_key = vec![0xAB; MAX_KEY_BYTES - 1];
        let mut batch = vec![put(&branch_key, limit)];
        batch.extend((0..BranchNode::MAX_CHILDREN as u8).map(|nibble| {
            let mut key = branch_key.clone();
            key.push(nibble << 4);
            put(&key, 1)
        }));
        db.propose(batch).unwrap().commit().unwrap();

        let db = db.reopen();
        let root = db.root_hash().expect("the revision was persisted");
        let stored = db.revision(root).unwrap().val(&branch_key).unwrap();
        assert!(
            stored.is_some_and(|value| *value == *vec![0xCD; limit]),
            "the value did not survive the reopen"
        );
    }

    /// Range and change proofs over values at the limit serialize at every page
    /// of a walk over the whole trie. Half of the keys sit below another key, the
    /// way a storage slot sits below its account, so a boundary proof can carry
    /// two values under the Ethereum hash scheme.
    #[hash_mode]
    #[test]
    fn values_at_the_limit_fit_in_proofs<H: HashMode>() {
        let db = TestDb::<H>::new();
        db.propose(vec![put(b"", 1)]).unwrap().commit().unwrap();
        let before = db.root_hash().unwrap();

        let limit = max_value_bytes(H::ALGORITHM);
        // Enough values for more than two pages under either limit.
        let pairs: u8 = if H::ALGORITHM.is_ethereum() { 50 } else { 3 };
        let keys: Vec<Vec<u8>> = (0..pairs).flat_map(|i| [vec![i; 8], vec![i; 16]]).collect();
        let batch: Vec<Op> = keys.iter().map(|key| put(key, limit)).collect();
        db.propose(batch).unwrap().commit().unwrap();
        let after = db.root_hash().unwrap();
        let view = db.revision(after.clone()).unwrap();

        let mut start = Vec::new();
        for page in 0.. {
            let range = view
                .range_proof(Some(&start), None::<&Vec<u8>>, None)
                .unwrap();
            range
                .write_to_vec(&mut Vec::new())
                .unwrap_or_else(|err| panic!("range proof page {page}: {err}"));
            db.change_proof(before.clone(), after.clone(), Some(&start), None, None)
                .unwrap()
                .write_to_vec(&mut Vec::new())
                .unwrap_or_else(|err| panic!("change proof page {page}: {err}"));

            let (last, _) = range.key_values().last().expect("keys remain");
            if keys.last().is_some_and(|key| **key == **last) {
                assert!(page > 0, "the values must not fit in one proof");
                break;
            }
            start = [last.as_ref(), &[0]].concat();
        }
    }
}

mod account_depth_inline_storage {
    use firewood_storage::EthHash;
    use firewood_storage::HashMode;
    use test_case::test_matrix;

    use super::TestDb;
    use crate::api::BatchOp;
    use crate::api::Db as _;
    use crate::api::FrozenChangeProof;
    use crate::api::Proposal as _;
    use crate::db::DbConfig;
    use crate::db::UseParallel;
    use crate::merkle::Key;
    use crate::merkle::Value;

    /// A change proof is applied and hashed before its root is compared. Each
    /// case adds puts for a 32-byte key and 33-byte keys extending it, one per
    /// suffix byte, which give that account inline storage children. One child
    /// reaches the single-child storage root and two reach the storage branch.
    /// Each case runs on the serial and the parallel batch path. The forged
    /// proof must fail verification rather than abort hashing.
    #[test_matrix(
        [&[0xAB], &[0x0B, 0xAB]],
        [UseParallel::Never, UseParallel::Always]
    )]
    fn change_proof_with_short_storage_keys_is_rejected(
        suffixes: &[u8],
        use_parallel: UseParallel,
    ) {
        let k_lo = vec![0x10; 32];
        let k_hi = vec![0xf0; 32];
        let source = TestDb::<EthHash>::new();
        let target = TestDb::<EthHash>::new_with_config(
            DbConfig::builder().use_parallel(use_parallel).build(),
        );
        for db in [&source, &target] {
            db.propose(vec![
                BatchOp::Put {
                    key: k_lo.clone(),
                    value: b"lo".to_vec(),
                },
                BatchOp::Put {
                    key: k_hi.clone(),
                    value: b"hi".to_vec(),
                },
            ])
            .unwrap()
            .commit()
            .unwrap();
        }
        let start_root = source.root_hash().unwrap();
        source
            .propose(vec![BatchOp::Put {
                key: k_hi.clone(),
                value: b"hi2".to_vec(),
            }])
            .unwrap()
            .commit()
            .unwrap();
        let end_root = source.root_hash().unwrap();
        let honest = source
            .change_proof(start_root, end_root.clone(), None, None, None)
            .unwrap();

        let account = vec![0x50; 32];
        let mut forged_ops: Vec<BatchOp<Key, Value>> = vec![BatchOp::Put {
            key: account.clone().into(),
            value: vec![0x01].into(),
        }];
        for &suffix in suffixes {
            forged_ops.push(BatchOp::Put {
                key: [account.as_slice(), &[suffix]].concat().into(),
                value: vec![0x02].into(),
            });
        }
        let mut ops: Vec<BatchOp<Key, Value>> = honest.batch_ops().to_vec();
        let last_op = ops.pop().expect("the honest proof changes k_hi");
        ops.extend(forged_ops);
        ops.push(last_op);
        let forged = FrozenChangeProof::new(
            crate::Proof::new(honest.start_proof().as_ref().into()),
            crate::Proof::new(honest.end_proof().as_ref().into()),
            ops.into_boxed_slice(),
            EthHash::ALGORITHM,
        );

        assert!(
            target
                .verify_change_proof(&honest, end_root.clone(), None, None, None)
                .is_ok()
        );
        let result = target
            .verify_change_proof(&forged, end_root, None, None, None)
            .map(drop);
        assert!(result.is_err(), "the forged change proof must be rejected");
    }
}

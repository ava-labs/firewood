// Copyright (C) 2025, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! Proof deserialization implementation.
//!
//! This module handles the deserialization of proofs from the binary format.
//! It supports parsing proof headers, proof nodes, and range proofs with full
//! validation of the format.

use std::num::NonZeroUsize;

use firewood_storage::HashType;
use firewood_storage::InlineRlp;
use firewood_storage::NodeHashAlgorithm;
use firewood_storage::PathBuf;
use firewood_storage::TrieHash;
use firewood_storage::TriePathFromUnpackedBytes;
use firewood_storage::ValueDigest;
use firewood_storage::check_inline_node;
use integer_encoding::VarInt;

use super::header::Header;
use super::header::InvalidHeader;
use super::reader::ProofReader;
use super::reader::ReadError;
use super::reader::ReadItem;
use super::reader::V0Reader;
use super::reader::Version0;
use super::types::Proof;
use super::types::ProofError;
use super::types::ProofNode;
use super::types::ProofType;
use crate::api::FrozenChangeProof;
use crate::api::FrozenRangeProof;
use crate::api::MAX_KEY_BYTES;
use crate::api::MAX_PROOF_ITEMS;
use crate::db::BatchOp;
use crate::merkle::Key;
use crate::merkle::Value;
use crate::merkle::childmask::ChildMask;
use crate::proofs::magic::BATCH_DELETE;
use crate::proofs::magic::BATCH_DELETE_RANGE;
use crate::proofs::magic::BATCH_PUT;

impl FrozenRangeProof {
    /// Parses a `FrozenRangeProof` from the given byte slice, enforcing the
    /// proof-decode size limits (see `proofs::frame`).
    ///
    /// Currently only V0 proofs are supported. See [`FrozenRangeProof::write_to_vec`]
    /// for the serialization format.
    ///
    /// # Errors
    ///
    /// Returns a [`ReadError`] if the data is invalid or exceeds a limit. See
    /// the enum variants for the possible reasons.
    pub fn from_slice(data: &[u8]) -> Result<Self, ReadError> {
        let mut reader = ProofReader::new(data);

        let header = reader.read_header()?;
        let validated_header = header
            .validate(Some(ProofType::Range))
            .map_err(ReadError::InvalidHeader)?;

        match header.version {
            0 => {
                // Decompress the framed body, then dispatch body reads on the
                // proof's own self-describing mode so this binary reads either
                // wire format.
                let body = super::frame::decompress_body(reader.remainder(), size_of::<Header>())?;
                let mut reader = V0Reader::new(
                    ProofReader::new(&body).into_body(validated_header.node_hash_algorithm),
                    header,
                );
                let this = reader.read_v0_item()?;
                if !reader.remainder().is_empty() {
                    return Err(reader.invalid_item(
                        "trailing bytes",
                        "no data after the proof",
                        format!("{} bytes", reader.remainder().len()),
                    ));
                }
                Ok(this)
            }
            found => Err(ReadError::InvalidHeader(
                InvalidHeader::UnsupportedVersion { found },
            )),
        }
    }

    /// Parses a `FrozenRangeProof` like [`FrozenRangeProof::from_slice`], but
    /// rejects a proof whose header advertises a hash mode other than
    /// `expected` before decompressing its body.
    ///
    /// # Errors
    ///
    /// Returns [`ProofError::HashModeMismatch`] if the header's hash mode is
    /// not `expected`, and [`ProofError::Deserialization`] if the data is
    /// otherwise invalid or exceeds a limit.
    pub fn from_slice_in_mode(
        data: &[u8],
        expected: NodeHashAlgorithm,
    ) -> Result<Self, ProofError> {
        check_header_hash_mode(data, ProofType::Range, expected)?;
        Self::from_slice(data).map_err(ProofError::Deserialization)
    }
}

/// [`MAX_KEY_BYTES`] in nibbles, for proof-node keys.
///
/// A proof node's key is a prefix of some key below it, so this is the most a
/// proof-node key may hold, not a length every one must have.
pub(crate) const MAX_KEY_NIBBLES: usize = MAX_KEY_BYTES * 2;

/// Rejects a key longer than [`MAX_KEY_BYTES`] bytes.
fn check_key_bytes(reader: &V0Reader<'_>, key: &[u8]) -> Result<(), ReadError> {
    if key.len() > MAX_KEY_BYTES {
        return Err(reader.invalid_item(
            "key length",
            "at most 1024 bytes",
            format!("{} bytes", key.len()),
        ));
    }
    Ok(())
}

impl<T: Version0> Version0 for Box<[T]> {
    fn read_v0_item(reader: &mut V0Reader<'_>) -> Result<Self, ReadError> {
        let num_items = reader
            .read_item::<usize>()
            .map_err(|err| err.set_item("array length"))?;

        if num_items > reader.remainder().len() / T::MIN_BYTES_PER_ITEM {
            return Err(reader.invalid_item(
                "array length",
                "length less than or equal to the maximum possible items in remaining bytes",
                format!(
                    "{} > ({} / {})",
                    num_items,
                    reader.remainder().len(),
                    T::MIN_BYTES_PER_ITEM
                ),
            ));
        }
        if num_items > T::MAX_ITEMS {
            return Err(reader.invalid_item(
                "array length",
                "length less than or equal to the item type's maximum count",
                format!(
                    "{num_items} > {} ({})",
                    T::MAX_ITEMS,
                    std::any::type_name::<T>()
                ),
            ));
        }
        (0..num_items).map(|_| reader.read_v0_item()).collect()
    }
}

impl FrozenChangeProof {
    /// Parses a `FrozenChangeProof` from the given byte slice, enforcing the
    /// proof-decode size limits (see `proofs::frame`).
    ///
    /// Currently only V0 proofs are supported. See [`FrozenChangeProof::write_to_vec`]
    /// for the serialization format.
    ///
    /// # Errors
    ///
    /// Returns a [`ReadError`] if the data is invalid or exceeds a limit. See
    /// the enum variants for the possible reasons.
    pub fn from_slice(data: &[u8]) -> Result<Self, ReadError> {
        let mut reader = ProofReader::new(data);

        let header = reader.read_header()?;
        let validated_header = header
            .validate(Some(ProofType::Change))
            .map_err(ReadError::InvalidHeader)?;

        if header.version != 0 {
            return Err(ReadError::InvalidHeader(
                InvalidHeader::UnsupportedVersion {
                    found: header.version,
                },
            ));
        }

        // Decompress the framed body, then dispatch body reads on the proof's
        // own self-describing mode so this binary reads either wire format.
        let body = super::frame::decompress_body(reader.remainder(), size_of::<Header>())?;
        let mut reader = V0Reader::new(
            ProofReader::new(&body).into_body(validated_header.node_hash_algorithm),
            header,
        );
        let this = reader.read_v0_item()?;
        if !reader.remainder().is_empty() {
            return Err(reader.invalid_item(
                "trailing bytes",
                "no data after the proof",
                format!("{} bytes", reader.remainder().len()),
            ));
        }
        Ok(this)
    }

    /// Parses a `FrozenChangeProof` like [`FrozenChangeProof::from_slice`],
    /// but rejects a proof whose header advertises a hash mode other than
    /// `expected` before decompressing its body.
    ///
    /// # Errors
    ///
    /// Returns [`ProofError::HashModeMismatch`] if the header's hash mode is
    /// not `expected`, and [`ProofError::Deserialization`] if the data is
    /// otherwise invalid or exceeds a limit.
    pub fn from_slice_in_mode(
        data: &[u8],
        expected: NodeHashAlgorithm,
    ) -> Result<Self, ProofError> {
        check_header_hash_mode(data, ProofType::Change, expected)?;
        Self::from_slice(data).map_err(ProofError::Deserialization)
    }
}

/// Validates the header of a serialized `proof_type` proof and rejects it
/// unless it advertises hash mode `expected`. Reads only the header.
fn check_header_hash_mode(
    data: &[u8],
    proof_type: ProofType,
    expected: NodeHashAlgorithm,
) -> Result<(), ProofError> {
    let found = ProofReader::new(data)
        .read_header()
        .and_then(|header| {
            header
                .validate(Some(proof_type))
                .map_err(ReadError::InvalidHeader)
        })
        .map_err(ProofError::Deserialization)?
        .node_hash_algorithm;
    if found == expected {
        Ok(())
    } else {
        Err(ProofError::HashModeMismatch { expected, found })
    }
}

impl Version0 for FrozenRangeProof {
    fn read_v0_item(reader: &mut V0Reader<'_>) -> Result<Self, ReadError> {
        let start_proof = reader.read_v0_item()?;
        let end_proof = reader.read_v0_item()?;
        let key_values = reader.read_v0_item()?;

        Ok(Self::new(
            Proof::new(start_proof),
            Proof::new(end_proof),
            key_values,
            reader.node_hash_algorithm(),
        ))
    }
}

impl Version0 for FrozenChangeProof {
    fn read_v0_item(reader: &mut V0Reader<'_>) -> Result<Self, ReadError> {
        let start_proof = reader.read_v0_item()?;
        let end_proof = reader.read_v0_item()?;
        let key_values = reader.read_v0_item()?;

        Ok(Self::new(
            Proof::new(start_proof),
            Proof::new(end_proof),
            key_values,
            reader.node_hash_algorithm(),
        ))
    }
}

impl Version0 for BatchOp<Key, Value> {
    const MIN_BYTES_PER_ITEM: NonZeroUsize = NonZeroUsize::new(2).unwrap();
    const MAX_ITEMS: usize = MAX_PROOF_ITEMS;

    fn read_v0_item(reader: &mut V0Reader<'_>) -> Result<Self, ReadError> {
        match reader
            .read_item::<u8>()
            .map_err(|err| err.set_item("option discriminant"))?
        {
            BATCH_PUT => {
                let key: Key = reader.read_item()?;
                check_key_bytes(reader, &key)?;
                Ok(BatchOp::Put {
                    key,
                    value: reader.read_item()?,
                })
            }
            BATCH_DELETE => {
                let key: Key = reader.read_item()?;
                check_key_bytes(reader, &key)?;
                Ok(BatchOp::Delete { key })
            }
            BATCH_DELETE_RANGE => {
                let prefix: Key = reader.read_item()?;
                check_key_bytes(reader, &prefix)?;
                Ok(BatchOp::DeleteRange { prefix })
            }
            found => Err(reader.invalid_item("option discriminant", "0, 1, or 2", found)),
        }
    }
}

impl Version0 for ProofNode {
    const MIN_BYTES_PER_ITEM: NonZeroUsize = NonZeroUsize::new(5).unwrap();
    // A valid proof is one path down from the root, so each node's key is longer
    // than the key of the node before it. No key is longer than `MAX_KEY_NIBBLES`
    // nibbles. So a valid proof holds at most `MAX_KEY_NIBBLES + 1` nodes.
    const MAX_ITEMS: usize = MAX_KEY_NIBBLES + 1;

    fn read_v0_item(reader: &mut V0Reader<'_>) -> Result<Self, ReadError> {
        let key = reader.read_v0_item::<PathBuf>()?;
        let partial_len = reader.read_item()?;
        if partial_len > key.len() {
            return Err(reader.invalid_item(
                "partial key length",
                "value less than or equal to the key length",
                partial_len,
            ));
        }
        let value_digest = reader.read_item()?;

        let children_map = reader.read_item::<ChildMask>()?;

        let mut child_hashes =
            arity_arrays::FixedArray::<Option<HashType>, arity_arrays::Arity16>::new();
        for idx in children_map.iter_indices() {
            child_hashes.replace(idx.0, Some(reader.read_item()?));
        }
        let child_hashes = firewood_storage::DenseChildren::from(child_hashes);

        Ok(ProofNode {
            key,
            partial_len,
            value_digest,
            child_hashes,
        })
    }
}

impl Version0 for PathBuf {
    fn read_v0_item(reader: &mut V0Reader<'_>) -> Result<Self, ReadError> {
        let bytes = reader.read_item::<&[u8]>()?;
        // Each wire byte holds one nibble, so the byte count is the path length.
        // Checking it first keeps an oversized path from being built at all.
        if bytes.len() > MAX_KEY_NIBBLES {
            return Err(reader.invalid_item(
                "path length",
                "at most 2048 nibbles",
                format!("{} nibbles", bytes.len()),
            ));
        }
        let path: PathBuf =
            TriePathFromUnpackedBytes::path_from_unpacked_bytes(bytes).map_err(|_| {
                reader.invalid_item(
                    "path",
                    "valid nibbles",
                    format!("invalid nibbles: {}", hex::encode(bytes)),
                )
            })?;
        Ok(path)
    }
}

impl Version0 for (Box<[u8]>, Box<[u8]>) {
    const MIN_BYTES_PER_ITEM: NonZeroUsize = NonZeroUsize::new(2).unwrap();
    const MAX_ITEMS: usize = MAX_PROOF_ITEMS;

    fn read_v0_item(reader: &mut V0Reader<'_>) -> Result<Self, ReadError> {
        let key: Box<[u8]> = reader.read_item()?;
        check_key_bytes(reader, &key)?;
        Ok((key, reader.read_item()?))
    }
}

impl<'a> ReadItem<'a> for usize {
    fn read_item(reader: &mut ProofReader<'a>) -> Result<Self, ReadError> {
        match u64::decode_var(reader.remainder()) {
            Some((n, size)) => {
                reader.advance(size);
                Ok(n as usize)
            }
            None if reader.remainder().is_empty() => Err(reader.incomplete_item("varint", 1)),
            #[expect(clippy::indexing_slicing)]
            None => Err(reader.invalid_item(
                "varint",
                "byte with no MSB within 9 bytes",
                format!(
                    "{:?}",
                    &reader.remainder()[..reader.remainder().len().min(10)]
                ),
            )),
        }
    }
}

impl<'a> ReadItem<'a> for &'a [u8] {
    fn read_item(reader: &mut ProofReader<'a>) -> Result<Self, ReadError> {
        let len = reader.read_item::<usize>()?;
        reader.read_slice(len)
    }
}

impl<'a> ReadItem<'a> for Box<[u8]> {
    fn read_item(reader: &mut ProofReader<'a>) -> Result<Self, ReadError> {
        reader.read_item::<&[u8]>().map(Box::from)
    }
}

impl<'a> ReadItem<'a> for u8 {
    fn read_item(reader: &mut ProofReader<'a>) -> Result<Self, ReadError> {
        reader
            .read_chunk::<1>()
            .map(|&[b]| b)
            .map_err(|err| err.set_item("u8"))
    }
}

impl<'a, T: ReadItem<'a>> ReadItem<'a> for Option<T> {
    fn read_item(reader: &mut ProofReader<'a>) -> Result<Self, ReadError> {
        match reader
            .read_item::<u8>()
            .map_err(|err| err.set_item("option discriminant"))?
        {
            0 => Ok(None),
            1 => Ok(Some(reader.read_item::<T>()?)),
            found => Err(reader.invalid_item("option discriminant", "0 or 1", found)),
        }
    }
}

impl<'a> ReadItem<'a> for ValueDigest<&'a [u8]> {
    fn read_item(reader: &mut ProofReader<'a>) -> Result<Self, ReadError> {
        match reader
            .read_item::<u8>()
            .map_err(|err| err.set_item("value digest discriminant"))?
        {
            0 => {
                let value: &[u8] = reader.read_item()?;
                // The writer emits any value `make_hash` would hash as a
                // `Hash` digest, so an inline copy of one is a second
                // encoding of the same proof.
                if matches!(
                    ValueDigest::Value(value).make_hash(reader.node_hash_algorithm()),
                    ValueDigest::Hash(_)
                ) {
                    return Err(reader.invalid_item(
                        "value digest",
                        "an inline value shorter than 32 bytes in MerkleDB mode",
                        format!("{} bytes", value.len()),
                    ));
                }
                Ok(ValueDigest::Value(value))
            }
            1 => Ok(ValueDigest::Hash(reader.read_item()?)),
            found => Err(reader.invalid_item(
                "value digest discriminant",
                "0 (value) or 1 (hash)",
                found,
            )),
        }
    }
}

impl<'a> ReadItem<'a> for ValueDigest<Box<[u8]>> {
    fn read_item(reader: &mut ProofReader<'a>) -> Result<Self, ReadError> {
        reader.read_item::<ValueDigest<&[u8]>>().map(|vd| match vd {
            ValueDigest::Value(v) => ValueDigest::Value(v.into()),
            ValueDigest::Hash(h) => ValueDigest::Hash(h),
        })
    }
}

impl<'a> ReadItem<'a> for TrieHash {
    fn read_item(reader: &mut ProofReader<'a>) -> Result<Self, ReadError> {
        reader
            .read_chunk::<{ size_of::<TrieHash>() }>()
            .map_err(|err| err.set_item("trie hash"))
            .copied()
            .map(TrieHash::from)
    }
}

impl<'a> ReadItem<'a> for ChildMask {
    fn read_item(reader: &mut ProofReader<'a>) -> Result<Self, ReadError> {
        reader
            .read_chunk::<2>()
            .map_err(|err| err.set_item("children map"))
            .copied()
            .map(ChildMask::from_le_bytes)
    }
}

impl<'a> ReadItem<'a> for HashType {
    fn read_item(reader: &mut ProofReader<'a>) -> Result<Self, ReadError> {
        // Child-hash wire layouts differ by hash mode. Decode using the
        // self-describing mode resolved from the proof header.
        if reader.node_hash_algorithm().is_ethereum() {
            match reader
                .read_item::<u8>()
                .map_err(|err| err.set_item("hash type discriminant"))?
            {
                0 => Ok(HashType::Hash(reader.read_item()?)),
                1 => {
                    let inline = reader.read_item::<&[u8]>()?;
                    check_inline_node(inline).map_err(|err| {
                        reader.invalid_item("inline child", "one RLP list of 1 to 31 bytes", err)
                    })?;
                    InlineRlp::new(inline).map(HashType::Rlp).ok_or_else(|| {
                        reader.invalid_item(
                            "inline child",
                            "one RLP list of 1 to 31 bytes",
                            format!("{} bytes", inline.len()),
                        )
                    })
                }
                found => {
                    Err(reader.invalid_item("hash type discriminant", "0 (hash) or 1 (rlp)", found))
                }
            }
        } else {
            // MerkleDB child hashes are a bare 32-byte hash, no discriminant.
            Ok(HashType::from(reader.read_item::<TrieHash>()?))
        }
    }
}

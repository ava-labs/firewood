// Copyright (C) 2023, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! # Header Module
//!
//! This module defines the nodestore header structure and validation logic for ensuring
//! database compatibility across different versions and configurations.
//!
//! ## Header Structure
//!
//! The `NodeStoreHeader` is stored at the beginning of every nodestore file and contains:
//!
//! - **Version String** - Human-readable firewood version (e.g., "firewood 0.1.0")
//! - **Endianness Test** - Detects byte order mismatches between platforms
//! - **Root Address** - Points to the merkle trie root node (if any)
//! - **Storage Size** - Total allocated storage space
//! - **Free Lists** - Array of free space linked list heads for each area size
//!
//! ## Storage Layout
//!
//! The header occupies the first 2048 bytes of storage:
//! - Fixed size for alignment with disk block boundaries
//! - Zero-padded to full size for consistent layout
//! - Uses C-compatible representation for cross-language access

use std::fs::File;
use std::io::Error;
use std::io::Read;
use std::num::NonZeroU64;
use std::path::Path;

use bitfield::bitfield;
use bytemuck_derive::Pod;
use bytemuck_derive::Zeroable;

use super::alloc::FreeLists;
use super::primitives::AREA_SIZES_HASH;
use super::primitives::LinearAddress;
use crate::NodeHashAlgorithm;
use crate::TrieHash;
use crate::logger::debug;
use crate::logger::trace;

/// A tuple indicating the address and hash of a node (the root node).
pub type RootNodeInfo = (LinearAddress, TrieHash);

/// Can be used by filesystem tooling such as "file" to identify the version of
/// firewood used to create this `NodeStore` file.
///
/// From firewood v0.0.4 to sometime between v0.0.18, the 16 bytes "firewood 0.0.x"
/// followed by enought NUL bytes to pad to 16 bytes. Between v0.0.18 and v0.1.0,
/// the string was change to the literal "firewood-v1" plus padding. The version
/// number in the string will stay fixed at `v1` and will be updated independently
/// from the package version in the event of a major data format change.
///
/// The firewood version information stored is now stored in a different
/// location in the header. The fixed string prevents issues where the version
/// string length may overflow the allocated space truncating the string and
/// losing relevant information.
///
/// Validation will continue to accept the old format for compatibility with
/// existing databases. This change is purely cosmetic and does not affect any
/// other functionality or data structures.
///
/// When a major data format is changed, this string should be updated to
/// indicate the new major version. A change that older databases upgrade into
/// in place bumps the minor version instead: `firewood-v1.2` adds the header
/// flags and commit sequence number. `firewood-v1-hfix` is the unnumbered v1.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Zeroable, Pod)]
#[repr(transparent)]
pub struct Version {
    bytes: [u8; 16],
}

impl Version {
    /// The current on-disk format. Its header carries [`NodeStoreHeader`] flags.
    const V1_2: Self = Self::from_static(b"firewood-v1.2\0\0\0");

    /// Construct a [`Version`] instance for the current build of firewood.
    pub const fn new() -> Self {
        Self::V1_2
    }

    const fn is_v1_2(self) -> bool {
        self.as_u128() == Self::V1_2.as_u128()
    }

    /// Validates that the version identifier is valid and compatible with the current
    /// build of firewood.
    ///
    /// # Errors
    ///
    /// Returns an error if the version is not recognized as one of the known
    /// valid versions.
    pub fn validate(self) -> Result<(), Error> {
        if self.is_v1_2() || Self::VALID_V1_VERSIONS.contains(&self) {
            debug!("Database version {:?} is valid.", self.as_str());
            Ok(())
        } else {
            Err(invalid_data(format!(
                "Database cannot be opened due to incompatible version: {:?}",
                self.as_str()
            )))
        }
    }

    /// Returns the version string as a `&str`, trimming any trailing null bytes.
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes)
            .unwrap_or("<invalid utf8>")
            .trim_matches('\0')
    }

    /// Returns a u128 representation of the version bytes.
    ///
    /// This is useful for comparisons and hashing as we can use integer
    /// operations which are more efficient than byte-wise operations.
    pub const fn as_u128(self) -> u128 {
        u128::from_ne_bytes(self.bytes)
    }

    const fn has_extended_header_fields(self) -> bool {
        self.is_v1_2()
            || self.as_u128() == const { Self::VALID_V1_VERSIONS[0].as_u128() }
            || self.as_u128() == const { Self::VALID_V1_VERSIONS[1].as_u128() }
    }

    /// Returns `true` if databases written by this version need their account
    /// storage-root hashes recomputed at proof-generation time.
    ///
    /// The `firewood-v1-hfix` version persists correct storageRoot values
    /// during hashing, so recomputation is not needed. All older versions
    /// require it. A `firewood-v1.2` database records the answer in its header
    /// flags instead; see [`NodeStoreHeader::must_recompute_storage_hash`].
    pub(crate) const fn must_recompute_storage_hash(self) -> bool {
        !self.is_v1_2() && self.as_u128() != const { Self::VALID_V1_VERSIONS[0].as_u128() }
    }

    const fn from_static(bytes: &'static [u8; 16]) -> Self {
        Self { bytes: *bytes }
    }

    /// After making the version a static string, there is no need to use semver
    /// to parse the valid version strings since there are a finite set of valid
    /// strings.
    const VALID_V1_VERSIONS: [Version; 17] = [
        Version::from_static(b"firewood-v1-hfix"),
        Version::from_static(b"firewood-v1\0\0\0\0\0"),
        Version::from_static(b"firewood 0.0.18\0"),
        Version::from_static(b"firewood 0.0.17\0"),
        Version::from_static(b"firewood 0.0.16\0"),
        Version::from_static(b"firewood 0.0.15\0"),
        Version::from_static(b"firewood 0.0.14\0"),
        Version::from_static(b"firewood 0.0.13\0"),
        Version::from_static(b"firewood 0.0.12\0"),
        Version::from_static(b"firewood 0.0.11\0"),
        Version::from_static(b"firewood 0.0.10\0"),
        Version::from_static(b"firewood 0.0.9\0\0"),
        Version::from_static(b"firewood 0.0.8\0\0"),
        Version::from_static(b"firewood 0.0.7\0\0"),
        Version::from_static(b"firewood 0.0.6\0\0"),
        Version::from_static(b"firewood 0.0.5\0\0"),
        Version::from_static(b"firewood 0.0.4\0\0"),
    ];
}

impl Default for Version {
    fn default() -> Self {
        Self::new()
    }
}

/// The cargo version used to create this database. The field is padded to 32
/// bytes with null bytes.
///
/// This is the value of the `CARGO_PKG_VERSION` environment variable set by
/// cargo at build time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Zeroable, Pod)]
#[repr(transparent)]
pub struct CargoVersion {
    bytes: [u8; 32],
}

// assert at compile time that the version fits in the allocated space
const _: () = assert!(CargoVersion::CARGO_PKG_VERSION_LEN <= 32);

impl CargoVersion {
    /// Value written to new database headers and reported via the
    /// `firewood_build_info` metric.
    pub const CARGO_PKG_VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const CARGO_PKG_VERSION_LEN: usize = Self::CARGO_PKG_VERSION.len();

    // craft in constant context to avoid runtime `memcpy` call for `new()`
    const INSTANCE: Self = {
        let mut bytes = [0u8; 32];
        const_copy(Self::CARGO_PKG_VERSION.as_bytes(), &mut bytes);
        Self { bytes }
    };

    /// The length of the version string, excluding the null padding.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.bytes.len())
    }

    /// Returns true when no version was recorded.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.bytes[0] == 0
    }

    /// The version string, with the null padding trimmed. Borrows unless the
    /// stored bytes are not valid UTF-8.
    #[must_use]
    pub fn as_str(&self) -> std::borrow::Cow<'_, str> {
        // will not allocate for properly sourced values
        #[expect(clippy::indexing_slicing, reason = "len() ensures we stay in bounds")]
        String::from_utf8_lossy(&self.bytes[..self.len()])
    }
}

/// Holds the build version string padded to 64 bytes with null bytes, captured
/// at build time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Zeroable, Pod)]
#[repr(transparent)]
pub struct GitDescribe {
    bytes: [u8; 64],
}

// assert at compile time that the output fits in the allocated space
const _: () = assert!(GitDescribe::GIT_DESCRIBE_LEN <= 64);

impl GitDescribe {
    /// The `git describe` output, or empty when built outside a git checkout.
    pub const GIT_DESCRIBE: &'static str = git_version::git_version!(fallback = "");
    const GIT_DESCRIBE_LEN: usize = Self::GIT_DESCRIBE.len();

    // craft in constant context to avoid runtime `memcpy` call for `new()`
    const INSTANCE: Self = {
        let mut bytes = [0u8; 64];
        const_copy(Self::GIT_DESCRIBE.as_bytes(), &mut bytes);
        Self { bytes }
    };

    /// The length of the describe string, excluding the null padding.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.bytes.len())
    }

    /// Returns true when no describe output was recorded, which is the case for
    /// builds made outside a git checkout.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.bytes[0] == 0
    }

    /// The describe string, with the null padding trimmed. Borrows unless the
    /// stored bytes are not valid UTF-8.
    #[must_use]
    pub fn as_str(&self) -> std::borrow::Cow<'_, str> {
        // will not allocate for properly sourced values
        #[expect(clippy::indexing_slicing, reason = "len() ensures we stay in bounds")]
        String::from_utf8_lossy(&self.bytes[..self.len()])
    }
}

/// Persisted metadata for a `NodeStore`.
/// The [`NodeStoreHeader`] is at the start of the `ReadableStorage`.
///
/// `root_hash`, `cargo_version` and `git_describe` were added between v0.0.18
/// and v0.1.0. If `version` is not equal to `firewood-v1`, this field may contain
/// "uninitialized" data and must be ignored. Uninitialized data in this context
/// means whatever the filesystem returns when reading from the sparse region of
/// the file where there previously was no data written. This does not mean
/// uninitialized memory with respect to memory safety, but does mean that the
/// data may be garbage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Zeroable, Pod)]
#[repr(C)]
pub struct NodeStoreHeader {
    /// Identifies the version of the data format written to this `NodeStore`.
    version: Version,
    /// always "1"; verifies endianness
    endian_test: u64,
    /// Total allocated storage size (high water mark). New nodes are allocated
    /// at this offset when the free list is empty, then this value is incremented.
    size: u64,
    /// Heads of the free lists for each area size class.
    ///
    /// Element `i` points to the first free area of size `AREA_SIZES[i]`. Each free area
    /// contains a pointer to the next free area of the same size, forming a linked list.
    ///
    /// When allocating a new node, the allocator first checks the appropriate free list.
    /// If empty, it falls back to bumping `size`. Free lists are populated at commit time
    /// during revision reaping, when deleted nodes from evicted revisions are reclaimed.
    free_lists: FreeLists,
    /// Disk address of the merkle trie root node, or `None` for an empty trie.
    ///
    /// This is updated at commit time to point to the new root after changes are persisted.
    /// The address is a direct file offset, not a hash-based reference.
    root_address: Option<LinearAddress>,
    /// The hash of the area sizes used in this database to prevent someone from changing the
    /// area sizes and trying to read old databases with the wrong area sizes.
    area_size_hash: [u8; 32],
    /// The node-hashing scheme this database was created with, as a
    /// [`NodeHashAlgorithm`] discriminant (`0` = MerkleDB, `1` = Ethereum).
    /// This is the per-database runtime selector honored at open time.
    node_hash_algorithm: u64,
    /// The merkle root hash of the entire database when it was last committed.
    ///
    /// The value is meaningful only if `root_address` is `Some`.
    root_hash: [u8; 32],
    /// The cargo version used to create this database.
    ///
    /// This is the value of the `CARGO_PKG_VERSION` environment variable set by
    /// cargo at build time. It is guaranteed to always be set if `version` is
    /// equal to `firewood-v1`.
    ///
    /// The field is padded to 32 bytes with null bytes.
    cargo_version: CargoVersion,
    /// The git hash of the local repository used to create this database. This
    /// may include a "-modified" suffix if there were uncommitted changes at
    /// the time of building.
    ///
    /// If available, this is the output of `git describe --always --dirty=-modified`
    /// at the time of build. Otherwise this will be an empty string.
    ///
    /// Note that this only applies when building from within the `firewood`
    /// repository. Users importing `firewood-storage` from `crates.io` will
    /// always get an empty string here.
    ///
    /// The field is padded to 64 bytes with null bytes.
    ///
    /// Example: `v0.0.18-31-ga6909f32f-modified`
    ///
    /// This field was added between v0.0.18 and v0.1.0. If `version` is not
    /// equal to `firewood-v1`, this field may contain uninitialized data and
    /// must be ignored.
    git_describe: GitDescribe,
    /// Added in `firewood-v1.2`, like every field after it. A database written
    /// before v1.2 may end where `flags` starts, so these fields are read only
    /// for v1.2 and are zero otherwise: no flags and no `last_seq`.
    flags: HeaderFlags,
    /// The sequence number of the newest root written with a root footer, or
    /// `None` before the first. Each footer takes the next number, so it only
    /// grows, also across roots written without one.
    last_seq: Option<NonZeroU64>,
}

bitfield! {
    /// Bit flags in a `firewood-v1.2` header.
    #[derive(Clone, Copy, PartialEq, Eq, Zeroable, Pod)]
    #[repr(transparent)]
    struct HeaderFlags(u64);
    impl Debug;
    /// Set when the root at `root_address` has a root footer.
    head_has_footer, set_head_has_footer: 0;
    /// Set when the database predates `firewood-v1-hfix`, so account storage
    /// roots must be recomputed at proof-generation time.
    legacy_storage_hash, set_legacy_storage_hash: 1;
}

// Compile-time assertion that SIZE is large enough for the header. Does not work
// within the impl block.
const _: () = assert!(size_of::<NodeStoreHeader>() <= NodeStoreHeader::SIZE as usize);

impl NodeStoreHeader {
    /// The first SIZE bytes of the `ReadableStorage` are reserved for the
    /// [`NodeStoreHeader`].
    /// We also want it aligned to a disk block
    pub const SIZE: u64 = 2048;

    /// Reads the [`NodeStoreHeader`] from the start of the given storage.
    ///
    /// # Errors
    ///
    /// Returns an error if unable to read the header from storage or if there's
    /// a node hash algorithm mismatch.
    pub fn read_from_storage<S: crate::linear::ReadableStorage>(
        storage: &S,
        expected_node_hash_algorithm: NodeHashAlgorithm,
    ) -> Result<Self, crate::FileIoError> {
        let this = Self::read_from(&mut storage.stream_from(0)?).map_err(|e| {
            storage.file_io_error(e, 0, Some("NodeStoreHeader::read_from_storage".to_owned()))
        })?;
        this.validate(expected_node_hash_algorithm, storage.size()?)
            .map_err(|e| {
                storage.file_io_error(e, 0, Some("NodeStoreHeader::validate".to_owned()))
            })?;

        Ok(this)
    }

    /// Reads only the node-hashing scheme persisted in the header, without
    /// validating it against any requested algorithm.
    ///
    /// This is the auto-detection primitive: it lets a caller learn an existing
    /// database's scheme so it can open with the matching one, instead of
    /// having to guess and hit a `validate_open` mismatch.
    ///
    /// # Errors
    ///
    /// Returns an error if the header cannot be read or the persisted
    /// discriminant is not a known [`NodeHashAlgorithm`].
    pub fn read_node_hash_algorithm_from_file(
        path: impl AsRef<Path>,
    ) -> Result<NodeHashAlgorithm, crate::FileIoError> {
        let path = path.as_ref();
        let context = "NodeStoreHeader::read_node_hash_algorithm_from_file";
        let mut file = File::open(path).map_err(|e| {
            crate::FileIoError::new(e, Some(path.to_path_buf()), 0, Some(context.to_owned()))
        })?;
        let header = Self::read_from(&mut file).map_err(|e| {
            crate::FileIoError::new(e, Some(path.to_path_buf()), 0, Some(context.to_owned()))
        })?;
        header.node_hash_algorithm().map_err(|e| {
            crate::FileIoError::new(
                e,
                Some(path.to_path_buf()),
                0,
                Some("node_hash_algorithm".to_owned()),
            )
        })
    }

    /// Length of a header before `firewood-v1.2`, which ends where `flags` starts.
    const PRE_V1_2_LEN: usize = std::mem::offset_of!(NodeStoreHeader, flags);

    /// Reads a header from the start of `reader`.
    ///
    /// A database written before `firewood-v1.2` may end where `flags` starts,
    /// so the v1.2 fields are read only for a v1.2 header and left zeroed
    /// otherwise.
    fn read_from(reader: &mut impl Read) -> std::io::Result<Self> {
        let mut this = bytemuck::zeroed::<Self>();
        // `PRE_V1_2_LEN` is a field offset, so the header is always at least
        // that long.
        let (pre_v1_2, _) = bytemuck::bytes_of_mut(&mut this)
            .split_first_chunk_mut::<{ NodeStoreHeader::PRE_V1_2_LEN }>()
            .ok_or_else(|| std::io::Error::other("header is shorter than its pre-v1.2 fields"))?;
        reader.read_exact(pre_v1_2)?;
        if this.version.is_v1_2() {
            reader.read_exact(bytemuck::bytes_of_mut(&mut this.flags))?;
            reader.read_exact(bytemuck::bytes_of_mut(&mut this.last_seq))?;
        }
        Ok(this)
    }

    /// Creates a new header with default values and no root address.
    #[must_use]
    pub fn new(node_hash_algorithm: NodeHashAlgorithm) -> Self {
        Self {
            // The store just contains the header at this point
            size: Self::SIZE,
            endian_test: 1,
            root_address: None,
            version: Version::new(),
            free_lists: FreeLists::default(),
            area_size_hash: AREA_SIZES_HASH,
            node_hash_algorithm: node_hash_algorithm as u64,
            root_hash: TrieHash::empty().into(),
            cargo_version: CargoVersion::INSTANCE,
            git_describe: GitDescribe::INSTANCE,
            flags: HeaderFlags(0),
            last_seq: None,
        }
    }

    /// Upgrades a header written before `firewood-v1.2` in place.
    ///
    /// `root_hash` is the hash of the root at `root_address`. Versions before
    /// v0.1.0 don't record it, so the caller computes it. The existing root has
    /// no footer, so the first root written after the upgrade starts a chain.
    ///
    /// Returns `true` if the header changed and must be written back.
    pub fn upgrade_to_v1_2(&mut self, root_hash: Option<TrieHash>) -> bool {
        if self.version.is_v1_2() {
            return false;
        }
        if !self.version.has_extended_header_fields() {
            self.cargo_version = bytemuck::zeroed();
            self.git_describe = bytemuck::zeroed();
        }
        self.flags = HeaderFlags(0);
        self.flags
            .set_legacy_storage_hash(self.version.must_recompute_storage_hash());
        self.last_seq = None;
        self.root_hash = root_hash.unwrap_or_else(TrieHash::empty).into();
        self.version = Version::new();
        true
    }

    /// The sequence number of the newest root written with a root footer.
    #[must_use]
    pub(crate) const fn last_seq(&self) -> Option<NonZeroU64> {
        self.last_seq
    }

    /// Whether the root at `root_address` has a root footer.
    #[must_use]
    pub(crate) fn head_has_footer(&self) -> bool {
        self.flags.head_has_footer()
    }

    /// Makes the header look as if a `firewood-v1-hfix` database wrote it.
    #[cfg(test)]
    pub(crate) const fn downgrade_to_v1(&mut self) {
        self.version = Version::from_static(b"firewood-v1-hfix");
        self.flags = HeaderFlags(0);
        self.last_seq = None;
    }

    /// Sets the head-has-footer flag without a `last_seq`, as only a corrupt
    /// header can.
    #[cfg(test)]
    pub(crate) fn set_head_has_footer_without_seq(&mut self) {
        self.flags.set_head_has_footer(true);
        self.last_seq = None;
    }

    /// Records that the root at `root_address` has a root footer with sequence
    /// number `seq`, which becomes `last_seq`, or with `None` that it has no
    /// footer, keeping `last_seq`.
    pub(crate) fn set_head_footer_seq(&mut self, seq: Option<NonZeroU64>) {
        self.flags.set_head_has_footer(seq.is_some());
        if seq.is_some() {
            self.last_seq = seq;
        }
    }

    /// Validates the header fields to ensure correctness and compatibility with
    /// the current build of firewood.
    ///
    /// Checks performed:
    ///
    /// - Magic number / version string is valid. The first 16 bytes must match
    ///   an expected magic number.
    /// - Endianness test matches expected value (1). If not, reading from the
    ///   database will produce incorrect results from mis-interpreted byte order.
    /// - Area size hash matches the expected hash for the current build. This
    ///   prevents corrupting the allocation structures by changing area sizes.
    /// - Node hash algorithm flag matches the expected algorithm.
    /// - The recorded high water mark is aligned to the minimum area size, is at
    ///   least [`Self::SIZE`], and extends past `storage_size`, the length of
    ///   the underlying storage, by less than one maximum-size area. The last
    ///   area is not padded on disk, so the mark can exceed the length.
    ///
    /// # Errors
    ///
    /// Returns an error if validation fails.
    pub fn validate(
        &self,
        expected_node_hash_algorithm: NodeHashAlgorithm,
        storage_size: u64,
    ) -> Result<(), Error> {
        trace!("Checking version...");
        self.version.validate()?;

        trace!("Checking endianness...");
        self.validate_endian_test()?;

        trace!("Checking area size hash...");
        self.validate_area_size_hash()?;

        trace!("Checking if node hash algorithm flag matches the expected algorithm...");
        self.validate_node_hash_algorithm(expected_node_hash_algorithm)?;

        trace!("Checking size...");
        self.validate_size(storage_size)?;

        if self.version.has_extended_header_fields() {
            debug!(
                "Database was created with firewood version {}",
                self.firewood_version_str()
                    .as_deref()
                    .unwrap_or("<unknown>"),
            );
        }

        Ok(())
    }

    /// Get the size of the nodestore
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Set the size of the nodestore
    pub const fn set_size(&mut self, size: u64) {
        self.size = size;
    }

    /// Get the free lists
    #[must_use]
    pub const fn free_lists(&self) -> &FreeLists {
        &self.free_lists
    }

    /// Get mutable access to the free lists
    pub const fn free_lists_mut(&mut self) -> &mut FreeLists {
        &mut self.free_lists
    }

    /// Get the root address
    #[must_use]
    pub const fn root_address(&self) -> Option<LinearAddress> {
        self.root_address
    }

    /// The node-hashing scheme this database was created with, decoded from the
    /// persisted header discriminant.
    ///
    /// # Errors
    ///
    /// Returns an error if the persisted discriminant is not a known
    /// [`NodeHashAlgorithm`] value.
    fn node_hash_algorithm(&self) -> Result<NodeHashAlgorithm, Error> {
        NodeHashAlgorithm::try_from(self.node_hash_algorithm).map_err(|err| {
            invalid_data(format!(
                "hash mode flag in database header is invalid: {err}"
            ))
        })
    }

    /// Get the root hash.
    ///
    /// This is None if the database was created before v0.1.0.
    #[must_use]
    pub(crate) fn root_hash(&self) -> Option<TrieHash> {
        if self.version.has_extended_header_fields() && self.root_address.is_some() {
            Some(TrieHash::from(self.root_hash))
        } else {
            None
        }
    }

    /// Update the root location, both address and hash.
    ///
    /// Note that this does not overwrite the version field, so it is possible
    /// the root hash will be ignored when set. It also records that the new
    /// root has no footer.
    pub fn set_root_location(&mut self, root_location: Option<RootNodeInfo>) {
        let (root_address, root_hash) = root_location.unzip();
        self.root_address = root_address;
        self.root_hash = root_hash.unwrap_or_else(TrieHash::empty).into();
        self.set_head_footer_seq(None);
    }

    /// Returns `true` if the database version requires recomputing account
    /// storage-root hashes at proof-generation time.
    #[must_use]
    pub fn must_recompute_storage_hash(&self) -> bool {
        if self.version.is_v1_2() {
            self.flags.legacy_storage_hash()
        } else {
            self.version.must_recompute_storage_hash()
        }
    }

    /// Get the offset of the `free_lists` field for use with `offset_of`!
    #[must_use]
    pub const fn free_lists_offset() -> u64 {
        std::mem::offset_of!(NodeStoreHeader, free_lists) as u64
    }

    /// Get the cargo version of `firewood-storage` used to create this database,
    /// if available.
    #[must_use]
    pub const fn cargo_version(&self) -> Option<&CargoVersion> {
        if self.version.has_extended_header_fields() {
            Some(&self.cargo_version)
        } else {
            None
        }
    }

    /// Get the git describe string of `firewood` used to create this database,
    #[must_use]
    pub const fn git_describe(&self) -> Option<&GitDescribe> {
        if self.version.has_extended_header_fields() {
            Some(&self.git_describe)
        } else {
            None
        }
    }

    /// Returns a version string identifying the version of `firewood-storage`
    /// used to create this database, if available.
    ///
    /// This field was added between v0.0.18 and v0.1.0 and may be absent in
    /// older databases.
    ///
    /// The returned string is either the `git describe` output (from the time
    /// of build) if available, otherwise the cargo package version of the
    /// `firewood-storage` crate.
    pub(crate) fn firewood_version_str(&self) -> Option<std::borrow::Cow<'_, str>> {
        self.git_describe()
            .map(GitDescribe::as_str)
            .or_else(|| self.cargo_version().map(CargoVersion::as_str))
    }

    fn validate_endian_test(&self) -> Result<(), Error> {
        if self.endian_test == 1 {
            Ok(())
        } else {
            Err(invalid_data(
                "Database cannot be opened due to difference in endianness",
            ))
        }
    }

    fn validate_area_size_hash(&self) -> Result<(), Error> {
        if self.area_size_hash == AREA_SIZES_HASH {
            Ok(())
        } else {
            Err(invalid_data(
                "Database cannot be opened due to difference in area size hash",
            ))
        }
    }

    fn validate_node_hash_algorithm(&self, expected: NodeHashAlgorithm) -> Result<(), Error> {
        NodeHashAlgorithm::try_from(self.node_hash_algorithm)
            .map_err(|err| {
                invalid_data(format!(
                    "hash mode flag in database header is invalid: {err}"
                ))
            })?
            .validate_open(expected)
    }

    fn validate_size(&self, storage_size: u64) -> Result<(), Error> {
        let size = self.size;
        if !size.is_multiple_of(LinearAddress::MIN_AREA_SIZE) {
            return Err(invalid_data(format!(
                "database size {size} in header is not aligned to {}",
                LinearAddress::MIN_AREA_SIZE
            )));
        }
        if size < Self::SIZE {
            return Err(invalid_data(format!(
                "database size {size} in header is smaller than the header ({})",
                Self::SIZE
            )));
        }
        // The last area holds at least one byte on disk and at most
        // `MAX_AREA_SIZE` bytes in total.
        if size.saturating_sub(storage_size) >= LinearAddress::MAX_AREA_SIZE {
            return Err(invalid_data(format!(
                "database size {size} in header exceeds the storage length {storage_size}"
            )));
        }
        Ok(())
    }
}

// memcpy but in const context. This bypasses the current limitation that
// `slice::copy_from_slice` cannot be used in const fns (or const{} blocks).
const fn const_copy(src: &[u8], dst: &mut [u8]) {
    #![expect(
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        reason = "const and sufficient bounds checks"
    )]

    let mut i = 0;
    while i < src.len() && i < dst.len() {
        dst[i] = src[i];
        i += 1;
    }
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use firewood_macros::hash_mode;
    use test_case::test_case;

    use super::*;
    use crate::EthHash;
    use crate::HashMode;
    use crate::MemStore;
    use crate::MerkleDbHash;

    #[test]
    fn test_version_new_is_valid() {
        Version::new()
            .validate()
            .expect("Version::new() should always be valid");
    }

    #[test_case(*b"invalid\0\0\0\0\0\0\0\0\0")]
    #[test_case(*b"avalanche 0.1.0\0")]
    #[test_case(*b"firewood 0.0.1\0\0")]
    fn test_invalid_version_strings(bytes: [u8; 16]) {
        assert!(Version { bytes }.validate().is_err());
    }

    #[hash_mode]
    #[test]
    fn test_header_new<H: HashMode>() {
        let header = NodeStoreHeader::new(H::ALGORITHM);

        // Check the header is correctly initialized.
        assert_eq!(header.version, Version::new());
        let empty_free_list = FreeLists::default();
        assert_eq!(*header.free_lists(), empty_free_list);
    }

    #[test_case(NodeHashAlgorithm::MerkleDB)]
    #[test_case(NodeHashAlgorithm::Ethereum)]
    fn reads_node_hash_algorithm_from_file(node_hash_algorithm: NodeHashAlgorithm) {
        let tmpdir = tempfile::tempdir().unwrap();
        let path = tmpdir.path().join("firewood.db");
        let header = NodeStoreHeader::new(node_hash_algorithm);
        std::fs::write(&path, bytemuck::bytes_of(&header)).unwrap();

        assert_eq!(
            NodeStoreHeader::read_node_hash_algorithm_from_file(path).unwrap(),
            node_hash_algorithm
        );
    }

    #[test]
    fn rejects_mismatched_node_hash_algorithm() {
        let header = NodeStoreHeader::new(NodeHashAlgorithm::MerkleDB);

        let error = header
            .validate(NodeHashAlgorithm::Ethereum, NodeStoreHeader::SIZE)
            .unwrap_err();

        assert_eq!(error.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn read_from_storage_rejects_mismatched_node_hash_algorithm() {
        let header = NodeStoreHeader::new(NodeHashAlgorithm::MerkleDB);
        let storage = MemStore::new(bytemuck::bytes_of(&header).to_vec());

        let error =
            NodeStoreHeader::read_from_storage(&storage, NodeHashAlgorithm::Ethereum).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn read_from_storage_rejects_corrupted_endian_test() {
        let mut header = NodeStoreHeader::new(NodeHashAlgorithm::MerkleDB);
        // Simulate a corrupted endianness marker.
        header.endian_test = 0;
        let storage = MemStore::new(bytemuck::bytes_of(&header).to_vec());

        let error =
            NodeStoreHeader::read_from_storage(&storage, NodeHashAlgorithm::MerkleDB).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn read_from_storage_rejects_corrupted_area_size_hash() {
        let mut header = NodeStoreHeader::new(NodeHashAlgorithm::MerkleDB);
        // Simulate a corrupted area-size hash.
        header.area_size_hash = [0; 32];
        let storage = MemStore::new(bytemuck::bytes_of(&header).to_vec());

        let error =
            NodeStoreHeader::read_from_storage(&storage, NodeHashAlgorithm::MerkleDB).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test_case(*b"firewood-v1-hfix", false; "current")]
    #[test_case(*b"firewood-v1\0\0\0\0\0", true; "previous")]
    #[test_case(*b"firewood 0.0.18\0", true; "legacy")]
    fn read_from_storage_version_requires_recomputation(bytes: [u8; 16], recompute: bool) {
        let mut header = NodeStoreHeader::new(NodeHashAlgorithm::MerkleDB);
        header.version = Version { bytes };
        let storage = MemStore::new(bytemuck::bytes_of(&header).to_vec());
        let header =
            NodeStoreHeader::read_from_storage(&storage, NodeHashAlgorithm::MerkleDB).unwrap();

        assert_eq!(header.must_recompute_storage_hash(), recompute);
    }

    /// A database written before `firewood-v1.2` without `truncate` ends where
    /// `flags` starts when it holds only a header.
    #[test]
    fn read_from_storage_accepts_an_unpadded_pre_v1_2_header() {
        let mut header = NodeStoreHeader::new(NodeHashAlgorithm::Ethereum);
        header.version = Version {
            bytes: *b"firewood-v1-hfix",
        };
        let unpadded = &bytemuck::bytes_of(&header)[..NodeStoreHeader::PRE_V1_2_LEN];
        let storage = MemStore::new(unpadded.to_vec());

        let read =
            NodeStoreHeader::read_from_storage(&storage, NodeHashAlgorithm::Ethereum).unwrap();
        assert_eq!(read.version, header.version);
        let error =
            NodeStoreHeader::read_from_storage(&storage, NodeHashAlgorithm::MerkleDB).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn read_from_storage_requires_v1_2_flags() {
        let header = NodeStoreHeader::new(NodeHashAlgorithm::MerkleDB);
        let unpadded = &bytemuck::bytes_of(&header)[..NodeStoreHeader::PRE_V1_2_LEN];
        let storage = MemStore::new(unpadded.to_vec());

        let error =
            NodeStoreHeader::read_from_storage(&storage, NodeHashAlgorithm::MerkleDB).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn read_from_storage_reads_the_head_footer_seq() {
        let mut header = NodeStoreHeader::new(NodeHashAlgorithm::MerkleDB);
        header.set_head_footer_seq(NonZeroU64::new(42));
        let storage = MemStore::new(bytemuck::bytes_of(&header).to_vec());

        let read =
            NodeStoreHeader::read_from_storage(&storage, NodeHashAlgorithm::MerkleDB).unwrap();
        assert!(read.flags.head_has_footer());
        assert_eq!(read.last_seq, NonZeroU64::new(42));
    }

    /// A head without a footer starts a new chain, which must keep numbering
    /// above every root already on disk.
    #[test]
    fn clearing_the_head_footer_keeps_the_last_seq() {
        let mut header = NodeStoreHeader::new(NodeHashAlgorithm::MerkleDB);
        header.set_head_footer_seq(NonZeroU64::new(42));
        header.set_root_location(None);

        assert!(!header.flags.head_has_footer());
        assert_eq!(header.last_seq, NonZeroU64::new(42));
    }

    #[test_case(*b"firewood-v1-hfix", false; "hfix")]
    #[test_case(*b"firewood-v1\0\0\0\0\0", true; "v1")]
    #[test_case(*b"firewood 0.0.18\0", true; "legacy")]
    fn upgrade_to_v1_2_keeps_storage_hash_behavior(bytes: [u8; 16], recompute: bool) {
        let mut header = NodeStoreHeader::new(NodeHashAlgorithm::MerkleDB);
        header.version = Version { bytes };
        // Before v1.2 these bytes were never written and may hold anything.
        header.flags = HeaderFlags(u64::MAX);
        header.root_address = LinearAddress::new(NodeStoreHeader::SIZE);
        let hash = TrieHash::from([7; 32]);

        assert!(header.upgrade_to_v1_2(Some(hash.clone())));
        assert_eq!(header.version, Version::new());
        assert_eq!(header.must_recompute_storage_hash(), recompute);
        assert!(!header.flags.head_has_footer());
        assert_eq!(header.last_seq, None);
        assert_eq!(header.root_hash(), Some(hash));
        assert!(!header.upgrade_to_v1_2(None));
    }

    #[test_case(*b"firewood-v1-hfix", true; "current")]
    #[test_case(*b"firewood-v1\0\0\0\0\0", true; "previous")]
    #[test_case(*b"firewood 0.0.18\0", false; "legacy")]
    fn read_from_storage_root_hash_depends_on_version_and_address(bytes: [u8; 16], extended: bool) {
        let mut header = NodeStoreHeader::new(NodeHashAlgorithm::MerkleDB);
        header.version = Version { bytes };
        let hash = TrieHash::from([42; 32]);
        header.set_root_location(Some((
            LinearAddress::new(NodeStoreHeader::SIZE).unwrap(),
            hash.clone(),
        )));
        let storage = MemStore::new(bytemuck::bytes_of(&header).to_vec());
        let mut header =
            NodeStoreHeader::read_from_storage(&storage, NodeHashAlgorithm::MerkleDB).unwrap();

        assert_eq!(header.root_hash(), extended.then_some(hash));
        header.set_root_location(None);
        assert_eq!(header.root_hash(), None);
    }

    fn header_with_size(size: u64) -> NodeStoreHeader {
        let mut header = NodeStoreHeader::new(NodeHashAlgorithm::MerkleDB);
        header.set_size(size);
        header
    }

    #[test_case(NodeStoreHeader::SIZE, NodeStoreHeader::SIZE; "header only")]
    #[test_case(NodeStoreHeader::SIZE + 4096, NodeStoreHeader::SIZE + 4096; "exact length")]
    #[test_case(NodeStoreHeader::SIZE + 16, NodeStoreHeader::SIZE + 4096; "trailing bytes past the high water mark")]
    #[test_case(NodeStoreHeader::SIZE + 16, NodeStoreHeader::SIZE + 14; "unpadded last area")]
    fn accepts_valid_size(size: u64, storage_size: u64) {
        header_with_size(size)
            .validate(NodeHashAlgorithm::MerkleDB, storage_size)
            .unwrap();
    }

    #[test_case(0, 4096; "zero")]
    #[test_case(NodeStoreHeader::SIZE - LinearAddress::MIN_AREA_SIZE, 4096; "smaller than the header")]
    #[test_case(NodeStoreHeader::SIZE + 1, 4096; "unaligned")]
    #[test_case(NodeStoreHeader::SIZE + LinearAddress::MAX_AREA_SIZE, NodeStoreHeader::SIZE; "past the end of storage")]
    #[test_case(u64::MAX - 7, 4096; "huge")]
    fn rejects_invalid_size(size: u64, storage_size: u64) {
        let error = header_with_size(size)
            .validate(NodeHashAlgorithm::MerkleDB, storage_size)
            .unwrap_err();

        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn read_from_storage_rejects_size_past_end_of_storage() {
        let header = header_with_size(NodeStoreHeader::SIZE + LinearAddress::MAX_AREA_SIZE);
        let storage = MemStore::new(bytemuck::bytes_of(&header).to_vec());

        let error =
            NodeStoreHeader::read_from_storage(&storage, NodeHashAlgorithm::MerkleDB).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }
}

// Copyright (C) 2023, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

// This synchronous file layer is a simple implementation of what we
// want to do for I/O. This uses a [Mutex] lock around a simple `File`
// object. Instead, we probably should use an IO system that can perform multiple
// read/write operations at once

#![expect(
    clippy::arithmetic_side_effects,
    reason = "Found 5 occurrences after enabling the lint."
)]
#![expect(
    clippy::indexing_slicing,
    reason = "Found 3 occurrences after enabling the lint."
)]
#![expect(
    clippy::missing_errors_doc,
    reason = "Found 1 occurrences after enabling the lint."
)]

use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::mem::DropGuard;
use std::num::NonZero;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

use firewood_metrics::GaugeExt;
use firewood_metrics::firewood_counter;
use firewood_metrics::firewood_gauge;
use firewood_metrics::firewood_histogram;
use lru::LruCache as EntryLruCache;
use lru_mem::LruCache as MemLruCache;
use parking_lot::Mutex;

use super::FileIoError;
use super::OffsetReader;
use super::ReadableStorage;
use super::WritableStorage;
use crate::CacheReadStrategy;
use crate::CachedNode;
use crate::LinearAddress;
use crate::MaybePersistedNode;
use crate::SharedNode;
use crate::linear::ReadableNodeMode;

/// A [`ReadableStorage`] and [`WritableStorage`] backed by a single on-disk file.
///
/// This is the persistent storage backend for a node store. It owns the open
/// file handle — which can be advisory-locked via [`Self::lock`] to stop another
/// process from opening the same database — along with two in-memory LRU caches
/// that sit in front of it: one for trie nodes and one for free-list links.
///
/// Reads and writes go through positioned (`pread`/`pwrite`) syscalls, so they
/// share no file cursor and take no per-handle lock; the caches absorb most
/// reads so that the hot path rarely touches disk. The only serialization
/// points are the two cache mutexes and, on the io-uring path, the ring's
/// internal lock.
#[derive(Debug)]
pub struct FileBacked {
    /// Path of the on-disk database file.
    filename: PathBuf,
    /// In-memory cache of trie nodes keyed by their on-disk [`LinearAddress`].
    ///
    /// This cache is *memory-bounded* (its capacity is a byte budget, not an
    /// entry count) and sits on the hot read path: every node lookup checks it
    /// before falling back to disk. Reads populate it according to
    /// [`Self::cache_read_strategy`]; writes always populate it.
    cache: Mutex<MemLruCache<LinearAddress, CachedNode>>,
    /// In-memory cache of free-list links, mapping a freed node's
    /// [`LinearAddress`] to the address of the next free node in that list
    /// ([`None`] marks the end of the list).
    ///
    /// This cache accelerates node allocation by avoiding a disk read to walk
    /// the free list. A lookup is destructive: a cache hit pops the entry, since
    /// allocating from the free list consumes it.
    ///
    /// The cache is entry-count bounded, with the bound derived from a memory
    /// budget (see [`FREE_LIST_CACHE_ENTRY_SIZE`]). Nothing is preallocated: the
    /// budget is an upper bound that is only reached once that many nodes have
    /// been freed.
    free_list_cache: Mutex<EntryLruCache<LinearAddress, Option<LinearAddress>>>,
    /// Policy controlling which reads get inserted into [`Self::cache`]
    /// (no reads, branch reads only, or all reads). Writes are always cached
    /// regardless of this setting.
    cache_read_strategy: CacheReadStrategy,
    /// `io_uring` proxy used to submit batched writes to the file
    /// (see [`WritableStorage::write_batch`]). The proxy owns only the
    /// `io_uring` instance, not the descriptor — `fd` is passed by `RawFd` into
    /// each `write_batch` call.
    ///
    /// Present only under `cfg(io_uring)`, that is on Linux with the `io-uring`
    /// feature enabled.
    ///
    /// Declared before `fd` so that it is dropped first (struct fields are
    /// dropped in declaration order).
    #[cfg(io_uring)]
    ring: super::io_uring::IoUringProxy,
    /// The open file handle backing this storage, wrapped so that the advisory
    /// lock taken by [`Self::lock`] is released when the handle is dropped.
    fd: UnlockOnDrop,
}

/// Approximate heap cost, in bytes, of a single entry in the free-list cache.
///
/// Each entry is a boxed LRU node holding the key, the value and the two list
/// links, plus a hash-map slot holding a pointer to the key and a pointer to
/// the node.
pub const FREE_LIST_CACHE_ENTRY_SIZE: usize =
    size_of::<LinearAddress>() + size_of::<Option<LinearAddress>>() + 4 * size_of::<usize>();

/// Convert a free-list cache memory budget in kibibytes into the entry count
/// that fits in it, rounded down but never below one entry.
pub(crate) fn freelist_entries_for_kb(memory_limit_kb: NonZero<usize>) -> NonZero<usize> {
    let entries = memory_limit_kb.get().saturating_mul(1024) / FREE_LIST_CACHE_ENTRY_SIZE;
    NonZero::new(entries).unwrap_or(NonZero::<usize>::MIN)
}

impl FileBacked {
    /// Acquire an advisory lock on the underlying file to prevent multiple processes
    /// from accessing it simultaneously
    pub fn lock(&self) -> Result<(), FileIoError> {
        self.fd.try_lock().map_err(|e| {
            let context =
                "unable to obtain advisory lock: database may be opened by another instance"
                    .to_owned();
            // Convert TryLockError to a generic IO error for our FileIoError
            let io_error = std::io::Error::new(std::io::ErrorKind::WouldBlock, e);
            self.file_io_error(io_error, 0, Some(context))
        })
    }

    /// Create or open a file at a given path
    pub fn new(
        path: PathBuf,
        node_cache_memory_limit: NonZero<usize>,
        freelist_memory_limit_kb: NonZero<usize>,
        truncate: bool,
        create: bool,
        cache_read_strategy: CacheReadStrategy,
    ) -> Result<Self, FileIoError> {
        Self::open(
            path,
            OpenOptions::new()
                .read(true)
                .write(true)
                .truncate(truncate)
                .create(create),
            node_cache_memory_limit,
            freelist_memory_limit_kb,
            cache_read_strategy,
        )
    }

    fn open(
        path: PathBuf,
        options: &OpenOptions,
        node_cache_memory_limit: NonZero<usize>,
        freelist_memory_limit_kb: NonZero<usize>,
        cache_read_strategy: CacheReadStrategy,
    ) -> Result<Self, FileIoError> {
        let fd = options.open(&path).map_err(|e| FileIoError {
            inner: e,
            filename: Some(path.clone()),
            offset: 0,
            context: Some("file open".to_owned()),
        })?;

        #[cfg(io_uring)]
        let ring = super::io_uring::IoUringProxy::new().map_err(|err| FileIoError {
            inner: err,
            filename: Some(path.clone()),
            offset: 0,
            context: Some("io_uring setup".to_owned()),
        })?;

        let cache = MemLruCache::new(node_cache_memory_limit.get());
        firewood_gauge!(CACHE_MEMORY_LIMIT).set_integer(cache.max_size());

        Ok(Self {
            cache: Mutex::new(cache),
            free_list_cache: Mutex::new(EntryLruCache::new(freelist_entries_for_kb(
                freelist_memory_limit_kb,
            ))),
            cache_read_strategy,
            filename: path,
            #[cfg(io_uring)]
            ring,
            fd: DropGuard::new(fd, unlock),
        })
    }

    /// Set the length of this file.
    pub fn set_len(&self, size: u64) -> Result<(), FileIoError> {
        self.fd
            .set_len(size)
            .map_err(|e| self.file_io_error(e, 0, Some("set_len".to_owned())))
    }

    /// Opens an existing file read-only to exercise write failure handling.
    ///
    /// # Errors
    ///
    /// Returns an error if opening the file or initializing the I/O backend fails.
    #[cfg(any(test, feature = "test_utils"))]
    pub fn with_read_only(path: PathBuf) -> Result<Self, FileIoError> {
        Self::open(
            path,
            OpenOptions::new().read(true),
            NonZero::<usize>::MIN,
            NonZero::<usize>::MIN,
            CacheReadStrategy::WritesOnly,
        )
    }
}

impl ReadableStorage for FileBacked {
    fn stream_from(&self, addr: u64) -> Result<impl OffsetReader, FileIoError> {
        firewood_counter!(READ_NODE, "from" => "file").increment(1);
        firewood_counter!(IO_READ_COUNT).increment(1);
        Ok(PredictiveReader::new(self, addr))
    }

    fn size(&self) -> Result<u64, FileIoError> {
        Ok(self
            .fd
            .metadata()
            .map_err(|e| self.file_io_error(e, 0, Some("size".to_owned())))?
            .len())
    }

    fn read_cached_node(&self, addr: LinearAddress, mode: ReadableNodeMode) -> Option<SharedNode> {
        // BLOCKING: mutex lock on the node LRU cache. This is in the hot read path; every
        // node lookup acquires this lock. Under concurrent readers the lock becomes a serialization
        // point — all trie traversals contend here. Impact scales with reader concurrency.
        let cached = self
            .cache
            .lock()
            .get(&addr)
            .map(|cached_node| cached_node.0.clone());
        firewood_counter!(CACHE_NODE, "mode" => mode.as_str(), "type" => if cached.is_some() { "hit" } else { "miss" }).increment(1);
        cached
    }

    fn take_cached_node(&self, addr: LinearAddress) -> Option<SharedNode> {
        let mut guard = self.cache.lock();
        guard.remove_entry(&addr).map(|(_, cached)| cached.0)
    }

    fn free_list_cache(&self, addr: LinearAddress) -> Option<Option<LinearAddress>> {
        // BLOCKING: mutex lock on the free-list LRU cache. Called during node allocation on
        // every proposal/commit. Contends with writes that also update the free-list cache.
        let (cached, len) = {
            let mut guard = self.free_list_cache.lock();
            (guard.pop(&addr), guard.len())
        };
        firewood_counter!(CACHE_FREELIST, "type" => if cached.is_some() { "hit" } else { "miss" })
            .increment(1);
        firewood_gauge!(FREELIST_CACHE_SIZE).set_integer(len);
        cached
    }

    fn cache_read_strategy(&self) -> &CacheReadStrategy {
        &self.cache_read_strategy
    }

    fn cache_node(&self, addr: LinearAddress, node: SharedNode) {
        let cache = match self.cache_read_strategy {
            CacheReadStrategy::All => true,
            CacheReadStrategy::BranchReads => !node.is_leaf(),
            CacheReadStrategy::WritesOnly => false,
        };
        if cache {
            // BLOCKING: cache mutex on the read path, for `CacheReadStrategy::All` and
            // branch reads under `CacheReadStrategy::BranchReads`.
            let used = {
                let mut guard = self.cache.lock();
                CachedNode(node).insert_into_cache(&mut guard, addr);
                guard.current_size()
            };
            CachedNode::record_cache_memory_used(used);
        }
    }

    fn filename(&self) -> Option<PathBuf> {
        Some(self.filename.clone())
    }
}

impl WritableStorage for FileBacked {
    fn write(&self, offset: u64, object: &[u8]) -> Result<usize, FileIoError> {
        // BLOCKING: `write_all_at` is a blocking pwrite(2) syscall. Duration depends on I/O
        // scheduler, storage device latency, and page-cache pressure. On a cold page cache or
        // slow device this can be tens of milliseconds. Called per-node on the non-io-uring path.
        self.fd
            .write_all_at(object, offset)
            .map(|()| {
                firewood_counter!(IO_WRITE_COUNT).increment(1);
                firewood_counter!(IO_BYTES_WRITTEN).increment(object.len() as u64);
                object.len()
            })
            .map_err(|e| self.file_io_error(e, offset, Some("write".to_owned())))
    }

    /// Overrides the serial [`WritableStorage::write_batch`] default with a
    /// single batched ring submission. Compiled in only under `cfg(io_uring)`;
    /// otherwise the trait default applies.
    #[cfg(io_uring)]
    fn write_batch<'a, I: IntoIterator<Item = (u64, &'a [u8])> + Clone>(
        &self,
        writes: I,
    ) -> Result<usize, FileIoError> {
        use std::os::fd::AsRawFd;
        self.ring
            .write_batch(self.fd.as_raw_fd(), writes)
            .map_err(|err| err.into_file_io_error(Some(self.filename.clone())))
    }

    fn write_cached_nodes(
        &self,
        nodes: impl IntoIterator<Item = MaybePersistedNode>,
    ) -> Result<(), FileIoError> {
        // BLOCKING: cache mutex held while inserting every node in the batch. This is the write
        // path after a persist; the lock is held for the entire batch iteration, blocking all
        // concurrent reads that need the cache. Larger batches mean longer hold times.
        let used = {
            let mut guard = self.cache.lock();
            for maybe_persisted_node in nodes {
                // Since we know the node is in Allocated state, we can get both address and shared node
                let (addr, shared_node) = maybe_persisted_node
                    .allocated_info()
                    .expect("node should be allocated");

                CachedNode(shared_node).insert_into_cache(&mut guard, addr);
                // The node can now be read from the general cache, so we can delete the local copy
                maybe_persisted_node.persist_at(addr);
            }
            guard.current_size()
        };
        CachedNode::record_cache_memory_used(used);
        Ok(())
    }

    fn invalidate_cached_nodes<'a>(&self, nodes: impl Iterator<Item = &'a MaybePersistedNode>) {
        // BLOCKING: cache mutex held while evicting all invalidated nodes. Same concern as
        // `write_cached_nodes` — blocks concurrent reads for the duration of the loop.
        let used = {
            let mut guard = self.cache.lock();
            for addr in nodes.filter_map(MaybePersistedNode::as_linear_address) {
                guard.remove(&addr);
            }
            guard.current_size()
        };
        CachedNode::record_cache_memory_used(used);
    }

    fn add_to_free_list_cache(&self, addr: LinearAddress, next: Option<LinearAddress>) {
        // BLOCKING: free-list cache mutex. Called once per freed node during reap; contends
        // with concurrent readers calling `free_list_cache()`.
        let len = {
            let mut guard = self.free_list_cache.lock();
            guard.put(addr, next);
            guard.len()
        };
        firewood_gauge!(FREELIST_CACHE_SIZE).set_integer(len);
    }
}

const PREDICTIVE_READ_BUFFER_SIZE: usize = 1024;

/// A reader that can predictively read from a file, avoiding reading past boundaries, but reading in 1k chunks
struct PredictiveReader<'a> {
    fd: &'a File,
    buffer: [u8; PREDICTIVE_READ_BUFFER_SIZE],
    offset: u64,
    len: usize,
    pos: usize,
    bytes_read: u64,
    started: std::time::Instant,
}

impl<'a> PredictiveReader<'a> {
    fn new(fb: &'a FileBacked, start: u64) -> Self {
        let fd = &fb.fd;

        Self {
            fd,
            buffer: [0u8; PREDICTIVE_READ_BUFFER_SIZE],
            offset: start,
            len: 0,
            pos: 0,
            bytes_read: 0,
            started: std::time::Instant::now(),
        }
    }
}

impl Drop for PredictiveReader<'_> {
    fn drop(&mut self) {
        firewood_histogram!(cheap: IO_READ_DURATION_SECONDS)
            .record(self.started.elapsed().as_secs_f64());
        firewood_counter!(IO_BYTES_READ).increment(self.bytes_read);
    }
}

impl Read for PredictiveReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, std::io::Error> {
        if self.len == self.pos {
            // BLOCKING: `read_at` is a blocking pread(2) syscall. Every cache miss on the read
            // path goes through here. On warm page cache this is sub-microsecond; on cold cache
            // or slow storage this can be many milliseconds. Called on any trie traversal that
            // encounters a node not in the in-memory cache.
            let read = self.fd.read_at(&mut self.buffer, self.offset)?;
            self.offset += read as u64;
            self.len = read;
            self.pos = 0;
        }
        let max_to_return = std::cmp::min(buf.len(), self.len - self.pos);
        #[expect(
            clippy::disallowed_methods,
            reason = "both slices are exactly max_to_return long"
        )]
        buf[..max_to_return].copy_from_slice(&self.buffer[self.pos..self.pos + max_to_return]);
        self.pos += max_to_return;
        self.bytes_read += max_to_return as u64;
        Ok(max_to_return)
    }
}

impl OffsetReader for PredictiveReader<'_> {
    fn offset(&self) -> u64 {
        self.offset - self.len as u64 + self.pos as u64
    }
}

/// A file handle that releases its advisory lock when dropped.
type UnlockOnDrop = DropGuard<File, fn(File)>;

fn unlock(file: File) {
    // ignore the error, we might not have ever called `lock`
    _ = file.unlock();
}

#[cfg(test)]
mod test {
    use std::io::Write;

    use nonzero_ext::nonzero;
    use tempfile::NamedTempFile;

    use super::*;

    #[test]
    fn freelist_entries_from_memory_limit() {
        // one entry per FREE_LIST_CACHE_ENTRY_SIZE bytes of budget
        assert_eq!(
            freelist_entries_for_kb(nonzero!(4096usize)).get(),
            4096 * 1024 / FREE_LIST_CACHE_ENTRY_SIZE
        );
        // the smallest budget still holds several entries
        assert_eq!(
            freelist_entries_for_kb(nonzero!(1usize)).get(),
            1024 / FREE_LIST_CACHE_ENTRY_SIZE
        );
        // and the entry count never overflows for absurd budgets
        assert_eq!(
            freelist_entries_for_kb(NonZero::<usize>::MAX).get(),
            usize::MAX / FREE_LIST_CACHE_ENTRY_SIZE
        );
    }

    /// The node cache records its memory limit when the file opens, and the memory in use
    /// after a cached read, a persisted batch, and an invalidation.
    #[test]
    fn cache_memory_gauges_follow_the_cache() {
        use crate::LeafNode;
        use crate::MaybePersistedNode;
        use crate::Node;
        use crate::Path;
        use crate::registry::CACHE_MEMORY_LIMIT;
        use crate::registry::CACHE_MEMORY_USED;

        const LIMIT: usize = 1 << 20;
        let untagged = [("db_tag", "untagged")];
        let bytes = |n: usize| f64::from(u32::try_from(n).expect("test sizes fit in u32"));
        let leaf = |value: u8| {
            SharedNode::new(Node::Leaf(LeafNode {
                partial_path: Path::new(),
                value: vec![value].into(),
            }))
        };
        let (read_addr, written_addr) = (
            LinearAddress::new(2048).unwrap(),
            LinearAddress::new(4096).unwrap(),
        );

        let recorder = crate::TestRecorder::default();
        recorder.with_local_recorder(|| {
            let file = NamedTempFile::new().unwrap();
            let fb = FileBacked::new(
                file.path().to_path_buf(),
                NonZero::new(LIMIT).unwrap(),
                nonzero!(10usize),
                false,
                true,
                CacheReadStrategy::All,
            )
            .unwrap();
            let used = || recorder.gauge_value(CACHE_MEMORY_USED, &untagged);
            assert_eq!(
                recorder.gauge_value(CACHE_MEMORY_LIMIT, &untagged),
                Some(bytes(LIMIT)),
                "the limit was not recorded at open"
            );

            fb.cache_node(read_addr, leaf(1));
            let one_node = fb.cache.lock().current_size();
            assert_eq!(
                used(),
                Some(bytes(one_node)),
                "a cached read was not recorded"
            );

            let written = MaybePersistedNode::from(leaf(2));
            written.allocate_at(written_addr);
            fb.write_cached_nodes([written.clone()]).unwrap();
            let two_nodes = fb.cache.lock().current_size();
            assert_eq!(
                used(),
                Some(bytes(two_nodes)),
                "a persisted batch was not recorded"
            );

            fb.invalidate_cached_nodes([MaybePersistedNode::from(read_addr), written].iter());
            assert_eq!(used(), Some(0.0), "an invalidation was not recorded");
        });
    }

    #[test]
    fn read_only_storage_rejects_writes() {
        // EBADF (bad file descriptor) means the descriptor is not open for writing here.
        const EBADF: i32 = 9;

        let file = NamedTempFile::new().unwrap();
        let storage = FileBacked::with_read_only(file.path().to_path_buf()).unwrap();
        let err = storage.write(0, b"data").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(EBADF));
    }

    #[test]
    fn basic_reader_test() {
        let mut tf = NamedTempFile::new().unwrap();
        let path = tf.path().to_path_buf();
        let output = tf.as_file_mut();
        write!(output, "hello world").unwrap();

        // whole thing at once, this is always less than 1K so it should
        // read the whole thing in
        let fb = FileBacked::new(
            path,
            nonzero!(10usize),
            nonzero!(10usize),
            false,
            true,
            CacheReadStrategy::WritesOnly,
        )
        .unwrap();

        let mut reader = fb.stream_from(0).unwrap();
        let mut buf: String = String::new();
        assert_eq!(reader.read_to_string(&mut buf).unwrap(), 11);
        assert_eq!(buf, "hello world".to_owned());
        assert_eq!(0, reader.read(&mut [0u8; 1]).unwrap());

        // byte at a time
        let mut reader = fb.stream_from(0).unwrap();
        for ch in b"hello world" {
            let mut buf = [0u8; 1];
            let read = reader.read(&mut buf).unwrap();
            assert_eq!(read, 1);
            assert_eq!(buf[0], *ch);
        }
        assert_eq!(0, reader.read(&mut [0u8; 1]).unwrap());

        // with offset
        let mut reader = fb.stream_from(6).unwrap();
        buf.clear();
        assert_eq!(reader.read_to_string(&mut buf).unwrap(), 5);
        assert_eq!(buf, "world".to_owned());
    }

    #[test]
    fn big_file() {
        let mut tf = NamedTempFile::new().unwrap();
        let path = tf.path().to_path_buf();
        let output = tf.as_file_mut();
        for _ in 0..1000 {
            write!(output, "hello world").unwrap();
        }

        let fb = FileBacked::new(
            path,
            nonzero!(10usize),
            nonzero!(10usize),
            false,
            true,
            CacheReadStrategy::WritesOnly,
        )
        .unwrap();

        let mut reader = fb.stream_from(0).unwrap();
        let mut buf: String = String::new();
        assert_eq!(reader.read_to_string(&mut buf).unwrap(), 11000);
        assert_eq!(buf.len(), 11000);
    }
}

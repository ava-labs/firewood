// Copyright (C) 2023, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! Deferred persistence for committed revisions.
//!
//! This module decouples commit operations from disk I/O by offloading persistence
//! to a background thread. Commits may wait for capacity before updating in-memory
//! state; disk writes happen asynchronously.
//!
//! [`PersistWorker`] is the main entry point. It spawns a background thread and provides
//! methods to send revisions for persistence, with built-in backpressure to limit
//! the number of unpersisted commits.
//!
//! # Permit model
//!
//! Backpressure is managed through a fixed pool of **permits**, sized by `max_persistence_gap`
//! (the maximum number of unpersisted commits allowed at any time).
//!
//! - **Commits consume permits.** Each call to [`PersistWorker::submit_revision`] stores the
//!   latest committed revision and consumes one permit. If no permits remain, the
//!   caller blocks until the background thread releases some.
//!
//! - **Persists release permits.** When the background thread writes a revision to disk,
//!   the permits associated with that revision and its predecessors are released,
//!   unblocking waiting committers. Commits submitted during the write retain their
//!   permits until a later persistence operation completes.
//!
//! - **A threshold triggers persistence.** The background thread wakes when the number
//!   of available permits drops to `persist_permits_threshold` (equal to `max_persistence_gap / 2`,
//!   rounded down). It then persists the most recent revision and releases the consumed
//!   permits in bulk. Only the latest revision is persisted because persisting a revision
//!   implicitly includes the effects of all prior revisions.
//!
//! For example, with `max_persistence_gap = 10` the pool starts with 10 permits and
//! `persist_permits_threshold = 5`. After 5 commits the available permits drop to 5,
//! triggering a persist that releases all 5 consumed permits back to the pool.
//!
//! See [`PersistWorker`] for a sequence diagram illustrating this flow.

use std::num::NonZeroU64;
use std::panic::resume_unwind;
use std::sync::Arc;
use std::sync::OnceLock;
use std::thread;
use std::thread::JoinHandle;

use firewood_metrics::GaugeExt;
use firewood_metrics::current_metrics_context;
use firewood_metrics::firewood_counter;
use firewood_metrics::firewood_gauge;
use firewood_metrics::firewood_histogram;
use firewood_metrics::set_metrics_context;
use firewood_storage::Committed;
use firewood_storage::FileBacked;
use firewood_storage::FileIoError;
use firewood_storage::HashMode;
use firewood_storage::HashedNodeReader;
use firewood_storage::LinearAddress;
use firewood_storage::NodeStore;
use firewood_storage::NodeStoreHeader;
use firewood_storage::RootStore;
use firewood_storage::TrieHash;
use firewood_storage::logger::error;
use parking_lot::Condvar;
use parking_lot::Mutex;
use parking_lot::MutexGuard;

use crate::manager::CommittedRevision;

/// Error type for persistence operations.
#[derive(Clone, Debug, thiserror::Error)]
pub enum PersistError {
    #[error("IO error during persistence: {0}")]
    FileIo(#[from] Arc<FileIoError>),
    #[error("RootStore error during persistence: {0}")]
    RootStore(#[source] Arc<dyn std::error::Error + Send + Sync>),
    #[error("Persist worker has shut down")]
    Shutdown,
}

/// Handle for managing the background persistence thread.
///
/// See [Background Persistence](https://ava-labs.github.io/firewood/concepts/background-persistence.html)
/// in the Firewood book for a sequence diagram of commits and persistence.
#[derive(Debug)]
pub(crate) struct PersistWorker<H> {
    /// The background thread responsible for persisting commits async.
    handle: Mutex<Option<JoinHandle<Result<(), PersistError>>>>,

    /// Shared state with background thread.
    shared: Arc<SharedState<H>>,
}

impl<H: HashMode> PersistWorker<H> {
    /// Creates a new `PersistWorker` and starts the background thread.
    ///
    /// Returns the worker for sending messages to the background thread.
    #[expect(clippy::large_types_passed_by_value)]
    pub(crate) fn new(
        max_persistence_gap: NonZeroU64,
        header: NodeStoreHeader,
        root_store: Option<Arc<RootStore<H>>>,
    ) -> Self {
        let persist_interval = NonZeroU64::new(max_persistence_gap.get().div_ceil(2))
            .expect("a nonzero div_ceil(2) is always positive");
        let persist_permits_threshold = max_persistence_gap
            .get()
            .wrapping_sub(persist_interval.get());

        let shared = Arc::new(SharedState {
            error: OnceLock::new(),
            root_store,
            header: Mutex::new(header),
            persist_on_shutdown: OnceLock::new(),
            channel: PersistChannel::new(max_persistence_gap, persist_permits_threshold),
        });

        let bg_shared = shared.clone();
        let metrics_context = current_metrics_context();
        let handle = thread::spawn(move || {
            let _guard = set_metrics_context(metrics_context);
            PersistLoop { shared: bg_shared }.run()
        });

        Self {
            handle: Mutex::new(Some(handle)),
            shared,
        }
    }

    /// Sends `committed` and the revisions it expired to the background
    /// thread. Blocks if the limit of unpersisted commits has been reached.
    ///
    /// ## Errors
    ///
    /// Returns an error if the background thread has shut down or if it
    /// exited due to an earlier failure.
    ///
    /// ## Panics
    ///
    /// Propagates any panic from the background thread.
    pub(crate) fn submit_revision(
        &self,
        committed: CommittedRevision<H>,
        reaps: Vec<NodeStore<Committed, FileBacked, H>>,
    ) -> Result<(), PersistError> {
        // BLOCKING: `push` will block the calling thread (i.e. the commit path) if all permits
        // are consumed — meaning the background persist thread has fallen behind. This is the
        // primary backpressure mechanism: excessive commit rates are slowed down here until the
        // persist loop catches up and releases permits via the `commit_not_full` condvar.
        if self.shared.channel.push(committed, reaps).is_err() {
            self.join_handle();
            self.check_error()?;
        }

        Ok(())
    }

    /// Gets a lock to the header of the database.
    pub(crate) fn locked_header(&self) -> MutexGuard<'_, NodeStoreHeader> {
        self.shared.header.lock()
    }

    /// Checks if the persist worker has errored.
    pub(crate) fn check_error(&self) -> Result<(), PersistError> {
        match self.shared.error.get() {
            Some(err) => Err(err.clone()),
            None => Ok(()),
        }
    }

    /// Closes the persist worker and persists `latest_committed_revision`.
    ///
    /// ## Errors
    ///
    /// Returns an error if the background thread exited due to an earlier
    /// failure.
    ///
    /// ## Panics
    ///
    /// Propagates any panic from the background thread.
    pub(crate) fn close(
        self,
        latest_committed_revision: CommittedRevision<H>,
    ) -> Result<(), PersistError> {
        self.shared
            .persist_on_shutdown
            .set(latest_committed_revision)
            .expect("should be empty");

        self.shared.channel.close();
        self.join_handle();
        self.check_error()
    }

    /// Joins the background thread if the handle is still available.
    ///
    /// This is a no-op if the handle was already taken (e.g., by a prior call
    /// to `close()`), which guarantees idempotency.
    ///
    /// ## Panics
    ///
    /// Propagates the panic if the background thread panicked.
    fn join_handle(&self) {
        // BLOCKING: `handle.lock()` acquires the JoinHandle mutex (fast). `handle.join()` then
        // blocks until the background thread exits — which can be an arbitrarily long wait if
        // the thread is mid-persist or mid-reap with slow disk I/O. This is only called from
        // `submit_revision()` on a channel shutdown or from `close()`, so normal operation is unaffected.
        if let Some(handle) = self.handle.lock().take()
            && let Err(payload) = handle.join()
        {
            // Only the first caller can join. Later callers still need to see the failure.
            self.shared.error.get_or_init(|| PersistError::Shutdown);
            resume_unwind(payload);
        }
    }

    /// Waits until all pending commits have been persisted.
    #[cfg(test)]
    pub(crate) fn wait_persisted(&self) {
        self.shared.wait_all_released();
    }
}

/// Abstraction for coordinating between the main thread and the background
/// persistence thread.
#[derive(Debug)]
struct PersistChannel<H> {
    state: Mutex<PersistChannelState<H>>,
    /// Condition variable to wake blocked committers when space is available.
    commit_not_full: Condvar,
    /// Condition variable to wake the persister when persistence is needed.
    persist_ready: Condvar,
}

impl<H> PersistChannel<H> {
    fn new(max_permits: NonZeroU64, persist_permits_threshold: u64) -> Self {
        // Emit once at construction since `max_permits` is constant.
        firewood_gauge!(MAX_PERMITS).set_integer(max_permits.get());

        Self {
            state: Mutex::new(PersistChannelState {
                permits_available: max_permits.get(),
                max_permits,
                persist_permits_threshold,
                shutdown: false,
                pending_reaps: Vec::new(),
                latest_committed: None,
            }),
            commit_not_full: Condvar::new(),
            persist_ready: Condvar::new(),
        }
    }

    /// Returns `true` if no permits have been consumed (i.e., no unpersisted
    /// commits are outstanding).
    fn empty(&self) -> bool {
        let state = self.state.lock();
        state.permits_available == state.max_permits.get()
    }

    /// Stores a committed revision with the revisions it expired and consumes
    /// one permit. Blocks if all permits have been consumed until the
    /// background thread releases them.
    ///
    /// ## Errors
    ///
    /// Returns an error if the channel has been shut down.
    fn push(
        &self,
        revision: CommittedRevision<H>,
        reaps: Vec<NodeStore<Committed, FileBacked, H>>,
    ) -> Result<(), PersistError> {
        let mut state = self.state.lock();
        state.emit_permits();

        // BLOCKING: condvar wait. The commit thread parks here when all permits are consumed
        // (i.e. `max_persistence_gap` commits have accumulated without a persist).
        // It wakes when the background persist loop calls `commit_not_full.notify_all()` after
        // releasing permits. Duration is bounded by how fast the background thread can write a
        // revision to disk. Under slow I/O this can stall commits for hundreds of milliseconds.
        while state.permits_available == 0 && !state.shutdown {
            firewood_counter!(COMMIT_BLOCKED).increment(1);
            self.commit_not_full.wait(&mut state);
        }

        if state.shutdown {
            return Err(PersistError::Shutdown);
        }

        state.latest_committed = Some(revision);
        state.pending_reaps.extend(reaps);
        state.permits_available = state.permits_available.wrapping_sub(1);

        // Wake the persister once we reach the threshold.
        if state.permits_available <= state.persist_permits_threshold {
            self.persist_ready.notify_one();
        }
        Ok(())
    }

    /// Blocks until there is work to do, then returns a [`PersistData`]
    /// containing the latest committed revision and the pending reaps.
    ///
    /// ## Errors
    ///
    /// Returns an error if the channel has been shut down.
    fn pop(&self) -> Result<PersistData<H>, PersistError> {
        let (permits_to_release, pending_reaps, latest_committed) = {
            let mut state = self.state.lock();
            loop {
                // Shutdown requested. Return error.
                if state.shutdown {
                    return Err(PersistError::Shutdown);
                }
                // Unblock to persist when permits available <= threshold
                if state.permits_available <= state.persist_permits_threshold
                    && state.latest_committed.is_some()
                {
                    break (
                        state
                            .max_permits
                            .get()
                            .wrapping_sub(state.permits_available),
                        std::mem::take(&mut state.pending_reaps),
                        state.latest_committed.take(),
                    );
                }
                // Pending reaps wait for the next persist; see `event_loop`.
                // BLOCKING: condvar wait. The background persist thread parks here when there is
                // no work to do (permits above threshold). It is woken by the
                // commit thread via `persist_ready.notify_one()`. While parked the thread
                // consumes no CPU, but wake latency from a sleeping SQPOLL thread (io-uring) or
                // OS scheduler jitter can add a few microseconds of lag to each persist cycle.
                self.persist_ready.wait(&mut state);
            }
        };

        Ok(PersistData {
            permits_to_release,
            pending_reaps,
            latest_committed,
        })
    }

    /// Return permits only after the checkpoint advances. On error, blocked
    /// committers must wait for shutdown so they observe the worker's failure.
    fn release_permits(&self, count: u64) {
        if count == 0 {
            return;
        }

        let mut state = self.state.lock();
        state.permits_available = state
            .permits_available
            .saturating_add(count)
            .min(state.max_permits.get());
        self.commit_not_full.notify_all();
    }

    /// Signals shutdown and wakes all waiting threads (both committers and
    /// the background persister).
    fn close(&self) {
        let mut state = self.state.lock();
        state.shutdown = true;
        self.persist_ready.notify_one();
        self.commit_not_full.notify_one();
    }

    #[cfg(test)]
    #[expect(clippy::arithmetic_side_effects)]
    fn wait_all_released(&self) {
        use std::time::Duration;

        use firewood_storage::logger::warn;

        const WARN_INTERVAL: Duration = Duration::from_mins(1);

        let mut state = self.state.lock();
        let mut elapsed_secs = 0;
        while state.permits_available < state.max_permits.get() {
            let result = self.commit_not_full.wait_for(&mut state, WARN_INTERVAL);
            if result.timed_out() && state.permits_available < state.max_permits.get() {
                elapsed_secs += WARN_INTERVAL.as_secs();
                warn!("all permits have not been released back after {elapsed_secs}s");
            }
        }
    }
}

#[derive(Debug)]
struct PersistChannelState<H> {
    /// Number of permits currently available for new commits.
    permits_available: u64,
    /// Maximum number of unpersisted commits allowed.
    max_permits: NonZeroU64,
    /// Persist when remaining permits are at or below this threshold.
    persist_permits_threshold: u64,
    /// Set to `true` when the channel has been closed.
    shutdown: bool,
    /// Nodestores awaiting reaping by the background thread.
    pending_reaps: Vec<NodeStore<Committed, FileBacked, H>>,
    /// The most recent committed revision, replaced on each push.
    latest_committed: Option<CommittedRevision<H>>,
}

impl<H> PersistChannelState<H> {
    /// Emits the current permit gauge.
    fn emit_permits(&self) {
        firewood_gauge!(PERMITS_AVAILABLE).set_integer(self.permits_available);
    }
}

/// Work taken from the channel for one persistence cycle.
struct PersistData<H> {
    /// Number of permits consumed by commits since the last persist cycle.
    /// Released back to the channel after a successful persistence cycle.
    permits_to_release: u64,
    /// Expired node stores whose deleted nodes should be returned to free lists.
    pending_reaps: Vec<NodeStore<Committed, FileBacked, H>>,
    /// The latest committed revision to persist.
    latest_committed: Option<CommittedRevision<H>>,
}

/// Shared state between `PersistWorker` and `PersistLoop`.
#[derive(Debug)]
struct SharedState<H> {
    /// Shared error state that can be checked without joining the thread.
    error: OnceLock<PersistError>,
    /// Persisted metadata for the database.
    /// Updated on persists or when revisions are reaped.
    header: Mutex<NodeStoreHeader>,
    /// Optional persistent store for historical root addresses.
    root_store: Option<Arc<RootStore<H>>>,
    /// Revision to persist on shutdown if there are outstanding unpersisted
    /// commits.
    persist_on_shutdown: OnceLock<CommittedRevision<H>>,
    /// Channel for coordinating persist and reap operations.
    channel: PersistChannel<H>,
}

/// The background persistence loop that runs in a separate thread.
struct PersistLoop<H> {
    /// Shared state for coordination with `PersistWorker`.
    shared: Arc<SharedState<H>>,
}

impl<H> Drop for PersistLoop<H> {
    /// Closes the persist channel so blocked committers are woken up and see the
    /// shutdown state rather than blocking indefinitely.
    fn drop(&mut self) {
        self.shared.channel.close();
    }
}

impl<H: HashMode> PersistLoop<H> {
    /// Runs the persistence loop until shutdown or error.
    ///
    /// If the event loop exits with an error, it is stored in shared state
    /// so the main thread can observe it without joining.
    fn run(self) -> Result<(), PersistError> {
        let result = self.event_loop();
        if let Err(ref err) = result {
            self.shared.error.set(err.clone()).expect("should be empty");
        }
        result
    }

    /// Processes pending work until shutdown or an error occurs.
    fn event_loop(&self) -> Result<(), PersistError> {
        while let Ok(persist_data) = self.shared.channel.pop() {
            let cycle_start = std::time::Instant::now();

            // Persist before reaping: once this revision's root footer marks
            // the pending reaps expired, recovery never walks into their
            // freed nodes.
            if let Some(revision) = persist_data.latest_committed {
                self.persist_revision(&revision)?;
            }

            for nodestore in persist_data.pending_reaps {
                self.reap(nodestore)?;
            }

            // Release the revision before waking committers that may need to reap it.
            self.shared
                .channel
                .release_permits(persist_data.permits_to_release);

            firewood_histogram!(cheap: PERSIST_CYCLE_DURATION_SECONDS)
                .record(cycle_start.elapsed().as_secs_f64());
        }

        // Persist the last unpersisted revision on shutdown
        if let Some(revision) = self.shared.persist_on_shutdown.get().cloned()
            && !self.shared.channel.empty()
        {
            let cycle_start = std::time::Instant::now();
            self.persist_revision(&revision)?;
            firewood_histogram!(cheap: PERSIST_CYCLE_DURATION_SECONDS)
                .record(cycle_start.elapsed().as_secs_f64());
        }

        // The last persist covers every pending reap.
        let pending_reaps = std::mem::take(&mut self.shared.channel.state.lock().pending_reaps);
        for nodestore in pending_reaps {
            self.reap(nodestore)?;
        }

        // Every cycle reaps after its header write, so the free lists on disk
        // are stale even when nothing was pending here.
        if let Some(revision) = self.shared.persist_on_shutdown.get() {
            self.shared
                .header
                .lock()
                .flush_to(revision.storage().as_ref())
                .map_err(|e| PersistError::FileIo(Arc::new(e)))?;
        }

        Ok(())
    }

    /// Persists the revision to disk and records its root in the `RootStore`.
    fn persist_revision(&self, revision: &CommittedRevision<H>) -> Result<(), PersistError> {
        self.persist_to_disk(revision)
            .and_then(|()| self.maybe_save_to_root_store(revision))?;
        firewood_counter!(COMMITS_TOTAL).increment(1);
        Ok(())
    }

    /// Persists the revision to disk.
    fn persist_to_disk(&self, revision: &CommittedRevision<H>) -> Result<(), PersistError> {
        // BLOCKING: mutex lock on the shared `NodeStoreHeader`. Held for the entire duration of
        // the disk flush (serializes all node writes + header write). Any concurrent caller of
        // `RevisionManager::check` will stall until this returns.
        // Under heavy I/O this can take tens to hundreds of milliseconds.
        let mut header = self.shared.header.lock();
        revision.persist(&mut header).map_err(|e| {
            error!("Failed to persist revision: {e}");
            PersistError::FileIo(Arc::new(e))
        })
    }

    /// Adds the nodes of this revision to the free lists.
    fn reap(&self, nodestore: NodeStore<Committed, FileBacked, H>) -> Result<(), PersistError> {
        // BLOCKING: same header mutex as `persist_to_disk`. Held while writing all freed-node
        // metadata back to the free-list in storage. Contends with any `persist_to_disk` that
        // might be running concurrently (they cannot — both run in the single background thread —
        // but the lock also blocks `RevisionManager::check`).
        nodestore
            .reap_deleted(&mut self.shared.header.lock())
            .map_err(|e| {
                error!("Failed to reap deleted nodes: {e}");
                PersistError::FileIo(Arc::new(e))
            })
    }

    /// Saves the revision's root address to `RootStore` if configured.
    fn maybe_save_to_root_store(
        &self,
        revision: &CommittedRevision<H>,
    ) -> Result<(), PersistError> {
        if let Some(ref store) = self.shared.root_store
            && let (Some(hash), Some(addr)) = (revision.root_hash(), revision.root_address())
        {
            save_to_root_store(store, &hash, &addr)?;
        }

        Ok(())
    }
}

#[crate::metrics(PERSIST_ROOT_STORE)]
fn save_to_root_store<H: HashMode>(
    store: &RootStore<H>,
    hash: &TrieHash,
    addr: &LinearAddress,
) -> Result<(), PersistError> {
    store.add_root(hash, addr).map_err(|e| {
        error!("Failed to persist revision address to RootStore: {e}");
        PersistError::RootStore(e.into())
    })
}

#[cfg(test)]
impl<H: HashMode> SharedState<H> {
    fn wait_all_released(&self) {
        self.channel.wait_all_released();
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::panic::AssertUnwindSafe;
    use std::panic::catch_unwind;

    use firewood_storage::CacheReadStrategy;
    use firewood_storage::DeletedNodeTracking;
    use firewood_storage::MerkleDbHash;

    use super::*;

    fn test_shared_state<H: HashMode>() -> Arc<SharedState<H>> {
        Arc::new(SharedState::<H> {
            error: OnceLock::new(),
            header: Mutex::new(NodeStoreHeader::new(H::ALGORITHM)),
            root_store: None,
            persist_on_shutdown: OnceLock::new(),
            channel: PersistChannel::new(NonZeroU64::MIN, 0),
        })
    }

    #[test]
    fn worker_panic_remains_observable_after_join() {
        #[derive(Debug)]
        struct TestPanic;

        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(
            FileBacked::new(
                dir.path().join("test.db"),
                NonZeroUsize::MIN,
                NonZeroUsize::MIN,
                false,
                true,
                CacheReadStrategy::WritesOnly,
            )
            .unwrap(),
        );
        let new_nodestore =
            || NodeStore::new_empty_committed(storage.clone(), DeletedNodeTracking::Enabled);
        let revision = Arc::new(new_nodestore());
        let shared = test_shared_state::<MerkleDbHash>();
        let persist_loop = PersistLoop {
            shared: shared.clone(),
        };

        let handle = thread::spawn(move || {
            // Capture the loop so its destructor closes the channel during unwinding.
            let _guard = persist_loop;
            std::panic::panic_any(TestPanic);
        });
        let worker = PersistWorker {
            handle: Mutex::new(Some(handle)),
            shared,
        };

        // With no work queued, pop waits for the panic to close the channel.
        // Joining here would consume the panic that submit_revision should propagate.
        assert!(matches!(
            worker.shared.channel.pop(),
            Err(PersistError::Shutdown)
        ));
        let panic = catch_unwind(AssertUnwindSafe(|| {
            worker.submit_revision(revision.clone(), Vec::new())
        }))
        .unwrap_err();
        assert!(panic.is::<TestPanic>());
        assert!(matches!(worker.check_error(), Err(PersistError::Shutdown)));

        // No additional work should be possible on the database.
        assert!(matches!(
            worker.submit_revision(revision.clone(), vec![new_nodestore()]),
            Err(PersistError::Shutdown)
        ));
        assert!(matches!(
            worker.close(revision),
            Err(PersistError::Shutdown)
        ));
    }

    #[test]
    fn failed_persist_keeps_permit_until_shutdown() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let storage = FileBacked::with_read_only(file.path().to_path_buf()).unwrap();
        let revision = Arc::new(NodeStore::new_empty_committed(
            Arc::new(storage),
            DeletedNodeTracking::Enabled,
        ));
        let shared = test_shared_state::<MerkleDbHash>();
        let worker = PersistLoop {
            shared: shared.clone(),
        };
        shared.channel.push(revision, Vec::new()).unwrap();
        let result = worker.event_loop();
        assert!(matches!(result, Err(PersistError::FileIo(_))));

        // The channel should still hold the permit even after the failed persist attempt.
        assert_eq!(shared.channel.state.lock().permits_available, 0);
    }
}

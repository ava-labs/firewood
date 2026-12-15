// Copyright (C) 2026, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

//! A crash-recovery workload for running Firewood under fault injection.
//!
//! The workload commits a deterministic, seed-derived sequence of random
//! batches. Batch `i` always contains the same operations, so the expected
//! database contents after any batch can be rebuilt in memory. Every batch
//! also writes a progress key holding its own index, which makes the
//! recovered revision name the batch it ends on.
//!
//! Firewood's main client is the EVM, so the database uses Ethereum hashing.
//! Under Ethereum hashing, Firewood treats a 32-byte key as an account whose
//! value is RLP `[nonce, balance, storageRoot, codeHash]`, and the keys below
//! it as that account's storage trie. It computes `storageRoot` from the
//! storage keys rather than trusting the stored value. Random keys would rarely
//! land at account depth, so the batches are shaped like EVM state instead:
//! accounts, each with up to [`SLOTS_PER_ACCOUNT`] storage slots. Storage never
//! exists without its account. Every write to an account's storage follows a
//! write of the account in the same batch, and an account is only ever deleted
//! together with its storage, as a self-destruct does.
//!
//! On every start the workload opens the database, runs Firewood's
//! consistency checker over it (see [`check_structure`]), reads the progress
//! key, and checks the recovered revision against
//!
//! - the in-memory model of batches `0..=k`, key by key,
//! - the root hash the commit log recorded for batch `k`, and
//! - the durability bound: no revision more than [`MAX_PERSISTENCE_GAP`]
//!   behind the last one whose commit returned may be lost.
//!
//! It then resumes at batch `k + 1`. Killing it at any point and starting it
//! again must therefore converge on a run that completes all batches.
//!
//! The commit log lives outside the database directory so storage faults can
//! be injected into the database alone. Each line is `<batch> <root hash>`,
//! appended after the batch's commit returns. A restart fills in a missing
//! final entry after verifying the recovered contents.
//!
//! Only database EIO is restartable ([`EXIT_ERROR`]). All other failures,
//! including loss of the commit log during a write, use [`EXIT_VIOLATION`].

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::num::NonZeroU64;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::Parser;
use firewood::api;
use firewood::api::DynDb;
use firewood::api::DynDbView;
use firewood::db::BatchOp;
use firewood::db::DbConfig;
use firewood::manager::RevisionManagerConfig;
use firewood_storage::CheckOpt;
use firewood_storage::CheckerError;
use firewood_storage::EMPTY_CODE_HASH;
use firewood_storage::EthHash;
use firewood_storage::HashMode;
use firewood_storage::RlpList;
use firewood_storage::SeededRng;
use firewood_storage::encode_account;
use firewood_storage::encode_bytes;
use firewood_storage::parse_be_uint;
use firewood_storage::replace_list_field;

/// Committed revisions allowed ahead of the persisted one, which is also the
/// number of acknowledged batches a crash may lose.
const MAX_PERSISTENCE_GAP: NonZeroU64 = NonZeroU64::MIN;

/// Print a progress line every this many batches.
const REPORT_EVERY: u64 = 1_000;

/// The account holding the index of the last batch applied, as its nonce.
/// Workload account keys never start with `0xff`, so no operation touches it.
const PROGRESS_KEY: [u8; 32] = [0xff; 32];

/// Accounts the workload draws from. With [`SLOTS_PER_ACCOUNT`], about 50,000
/// keys in all.
const ACCOUNTS: u64 = 3_125;

/// Largest number of operations in a batch, excluding the progress key.
const MAX_BATCH_OPS: usize = 200;

/// Percentage of account operations that delete the account with its storage.
const ACCOUNT_DELETE_PERCENT: u8 = 5;

/// Storage slots each account draws from. With random slot keys, an account's
/// storage trie ranges from a single leaf, which Firewood hashes as a
/// standalone root, to a branch with many children.
const SLOTS_PER_ACCOUNT: u64 = 16;

/// Index of `storageRoot` in an account's RLP list.
const STORAGE_ROOT_FIELD: usize = 2;

/// Exit code for a database EIO during fault injection.
const EXIT_ERROR: u8 = 2;
/// Exit code for a failed check or an unexpected error.
const EXIT_VIOLATION: u8 = 3;

type Model = BTreeMap<Box<[u8]>, Box<[u8]>>;
type Op = BatchOp<Box<[u8]>, Box<[u8]>>;

#[derive(Parser, Debug)]
#[command(about = "Commit random batches to Firewood and verify them after every restart")]
struct Args {
    /// Firewood database directory.
    #[arg(long)]
    db_dir: PathBuf,
    /// Commit log file. Keep it outside `--db-dir`.
    #[arg(long)]
    commit_log: PathBuf,
    /// Seed for the batch sequence. Changing it requires a fresh database.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Number of batches to commit before exiting successfully.
    #[arg(long, default_value_t = 20_000)]
    batches: u64,
}

/// Why a run stopped before committing every batch.
#[derive(Debug)]
enum Failure {
    /// An error a restart recovers from.
    Io(String),
    /// A failed check or an unexpected error.
    Violation(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Io(msg) => write!(f, "EIO {msg}"),
            Failure::Violation(msg) => write!(f, "VIOLATION: {msg}"),
        }
    }
}

// The IOChaos scenario injects Linux EIO (errno 5) only into the DB.
const EIO: i32 = 5;

fn is_eio(mut error: &(dyn std::error::Error + 'static)) -> bool {
    loop {
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            // area_index_and_size wraps a failed read in InvalidData.
            // io::Error::source skips the wrapped error itself.
            if let Some(inner) = io.get_ref() {
                error = inner;
                continue;
            }
            return io.raw_os_error() == Some(EIO);
        }
        let Some(source) = error.source() else {
            return false;
        };
        error = source;
    }
}

fn database_failure(error: &(dyn std::error::Error + 'static)) -> Failure {
    if is_eio(error) {
        Failure::Io(format!("firewood: {error}"))
    } else {
        Failure::Violation(format!("firewood: {error}"))
    }
}

impl From<api::Error> for Failure {
    fn from(err: api::Error) -> Self {
        database_failure(&err)
    }
}

impl From<firewood_storage::FileIoError> for Failure {
    fn from(err: firewood_storage::FileIoError) -> Self {
        database_failure(&err)
    }
}

fn log_failure(path: &Path, action: &str, err: &std::io::Error) -> Failure {
    Failure::Violation(format!(
        "failed to {action} commit log {}: {err}",
        path.display()
    ))
}

fn main() -> ExitCode {
    let args = Args::parse();
    match run(&args) {
        Ok(()) => {
            println!("COMPLETE batches={}", args.batches);
            ExitCode::SUCCESS
        }
        Err(failure) => {
            eprintln!("{failure} db={}", args.db_dir.display());
            ExitCode::from(match failure {
                Failure::Io(_) => EXIT_ERROR,
                Failure::Violation(_) => EXIT_VIOLATION,
            })
        }
    }
}

fn run(args: &Args) -> Result<(), Failure> {
    let log = CommitLog::load(&args.commit_log)?;
    let manager = RevisionManagerConfig::builder()
        .max_persistence_gap(MAX_PERSISTENCE_GAP)
        .build();
    let cfg = DbConfig::builder().manager(manager).build();

    let start = Instant::now();
    let db = firewood::open(&args.db_dir, EthHash::ALGORITHM, cfg)?;
    check_structure(db.as_ref())?;
    let (next, mut model) = recover(args, db.as_ref(), &log)?;
    println!(
        "RECOVERED next_batch={next} keys={} last_logged={:?} elapsed={:?}",
        model.len(),
        log.last(),
        start.elapsed()
    );

    let mut writer = open_commit_log(&args.commit_log)?;
    let mut append = |index: u64, root: &str| {
        writer
            .write_all(format!("{index} {root}\n").as_bytes())
            .map_err(|err| log_failure(&args.commit_log, "append to", &err))
    };
    // A second crash before the next append must not leave two unlogged batches.
    if let Some(index) = next.checked_sub(1)
        && !log.roots.contains_key(&index)
    {
        let root = non_empty_root(db.as_ref())
            .ok_or_else(|| Failure::Violation("recovered revision has no root".to_owned()))?;
        append(index, &root.to_string())?;
    }
    for index in next..args.batches {
        let batch = generate_batch(args, index);
        let proposal = db.propose(batch.clone().into_boxed_slice())?;
        // Under Ethereum hashing even an empty trie has a root hash.
        let root = proposal
            .root_hash()
            .ok_or_else(|| Failure::Violation("firewood: proposal has no root hash".to_owned()))?
            .to_string();
        log.verify(index, &root)?;
        proposal.commit()?;
        append(index, &root)?;
        apply(&mut model, &batch);
        if index.is_multiple_of(REPORT_EVERY) {
            println!("committed batch={index} keys={}", model.len());
        }
    }

    if !model.is_empty() {
        let root = non_empty_root(db.as_ref())
            .ok_or_else(|| Failure::Violation("committed revision has no root".to_owned()))?;
        verify_contents(db.revision(root)?.as_ref(), &model)?;
    }
    db.close()?;
    Ok(())
}

/// Returns the database's root hash, or `None` if the database is empty.
/// Under Ethereum hashing an empty database still reports a root hash, that of
/// the empty trie.
fn non_empty_root(db: &dyn DynDb) -> Option<api::HashKey> {
    db.root_hash()
        .filter(|root| Some(root) != EthHash::default_root_hash().as_ref())
}

/// Runs Firewood's consistency checker, with hash checking, over the database
/// as it was opened. Leaked areas are tolerated: every crash currently
/// orphans some space, a known bug. Only injected EIO is restartable.
///
/// Prints `CHECK leaked=<bool> high_watermark=<bytes>`, which `run.sh` reads.
fn check_structure(db: &dyn DynDb) -> Result<(), Failure> {
    let report = db.check(CheckOpt {
        hash_check: true,
        progress_bar: None,
    });
    println!(
        "CHECK leaked={} high_watermark={}",
        report
            .errors
            .iter()
            .any(|err| matches!(err, CheckerError::AreaLeaks(_))),
        report.db_stats.high_watermark
    );
    classify_check(&report.errors)
}

fn classify_check(errors: &[CheckerError]) -> Result<(), Failure> {
    let mut read_error = None;
    for err in errors {
        match err {
            // A failed read can also leave an entire subtree unvisited.
            CheckerError::AreaLeaks(_) => {}
            CheckerError::IO { error, .. } if is_eio(error) => {
                read_error = Some(err);
            }
            _ => return Err(Failure::Violation(format!("checker found {err}"))),
        }
    }
    match read_error {
        Some(err) => Err(Failure::Io(format!("checker: {err}"))),
        None => Ok(()),
    }
}

/// Checks the recovered revision and returns the next batch to commit with
/// the model of the recovered contents.
fn recover(args: &Args, db: &dyn DynDb, log: &CommitLog) -> Result<(u64, Model), Failure> {
    let gap = MAX_PERSISTENCE_GAP.get();
    let Some(root) = non_empty_root(db) else {
        if let Some(last) = log.last()
            && last >= gap
        {
            return Err(Failure::Violation(format!(
                "database is empty but batch {last} was committed"
            )));
        }
        return Ok((0, Model::new()));
    };

    let view = db.revision(root.clone())?;
    let recovered = match view.val(&PROGRESS_KEY)? {
        Some(value) => decode_progress(&value).ok_or_else(|| {
            Failure::Violation(format!("unreadable progress value {}", hex::encode(&value)))
        })?,
        None => {
            return Err(Failure::Violation(format!(
                "root {root} has no progress key"
            )));
        }
    };

    let next_unlogged = log.last().map_or(0, |last| last.saturating_add(1));
    if recovered > next_unlogged {
        return Err(Failure::Violation(format!(
            "recovered batch {recovered} but the first unlogged batch is {next_unlogged}"
        )));
    }
    if let Some(last) = log.last()
        && recovered.saturating_add(gap) < last
    {
        return Err(Failure::Violation(format!(
            "recovered batch {recovered} but batch {last} was committed \
             (max persistence gap {gap})"
        )));
    }
    log.verify(recovered, &root.to_string())?;

    let mut model = Model::new();
    for index in 0..=recovered {
        apply(&mut model, &generate_batch(args, index));
    }
    verify_contents(view.as_ref(), &model)?;
    Ok((recovered.saturating_add(1), model))
}

/// Compares every key/value pair in `view` with `model`.
fn verify_contents(view: &dyn DynDbView, model: &Model) -> Result<(), Failure> {
    let mut expected = model.iter().map(|(k, v)| (k.as_ref(), v.as_ref()));
    let mut count = 0usize;
    for item in view.iter()? {
        let (key, value) = item?;
        count = count.saturating_add(1);
        match expected.next() {
            Some((k, v)) if k == key.as_ref() && same_value(k, &value, v) => {}
            Some((k, v)) if k == key.as_ref() => {
                return Err(Failure::Violation(format!(
                    "key {} has value {}, expected {}",
                    hex::encode(&key),
                    hex::encode(&value),
                    hex::encode(v)
                )));
            }
            Some((k, _)) => {
                return Err(Failure::Violation(format!(
                    "found key {}, expected key {}",
                    hex::encode(&key),
                    hex::encode(k)
                )));
            }
            None => {
                return Err(Failure::Violation(format!(
                    "unexpected key {} after the last expected key",
                    hex::encode(&key)
                )));
            }
        }
    }
    if let Some((k, _)) = expected.next() {
        return Err(Failure::Violation(format!(
            "key {} is missing ({count} keys matched before it)",
            hex::encode(k)
        )));
    }
    Ok(())
}

/// Returns the operations of batch `index`. Depends only on `args` and
/// `index`, never on database state.
fn generate_batch(args: &Args, index: u64) -> Vec<Op> {
    let rng = SeededRng::new(mix(args.seed, index));
    let mut batch = Vec::new();
    push_ops(args.seed, &rng, &mut batch);
    batch.push(BatchOp::Put {
        key: PROGRESS_KEY.into(),
        value: progress_value(index),
    });
    batch
}

/// splitmix64 of `seed` combined with `n`.
const fn mix(seed: u64, n: u64) -> u64 {
    let mut z = seed ^ n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Appends between 1 and [`MAX_BATCH_OPS`] account and storage operations to
/// `batch`.
fn push_ops(seed: u64, rng: &SeededRng, batch: &mut Vec<Op>) {
    let target = batch
        .len()
        .saturating_add(rng.random_range(1..=MAX_BATCH_OPS));
    while batch.len() < target {
        let id = rng.random_range(0..ACCOUNTS);
        let account = account_key(seed, id);
        if rng.random_range(0..100u8) < ACCOUNT_DELETE_PERCENT {
            batch.push(BatchOp::DeleteRange { prefix: account });
            continue;
        }
        batch.push(BatchOp::Put {
            key: account.clone(),
            value: account_value(rng),
        });
        for _ in 0..rng.random_range(0..=4u8) {
            if batch.len() >= target {
                break;
            }
            let key = storage_key(seed, id, &account, rng.random_range(0..SLOTS_PER_ACCOUNT));
            let op = if rng.random_range(0..4u8) == 0 {
                BatchOp::Delete { key }
            } else {
                BatchOp::Put {
                    key,
                    value: storage_value(rng),
                }
            };
            batch.push(op);
        }
    }
}

/// Returns the value of [`PROGRESS_KEY`] after batch `index`.
fn progress_value(index: u64) -> Box<[u8]> {
    encode_account(index, 0, &[0; 32], &EMPTY_CODE_HASH)
}

/// Reads the batch index back from the value of [`PROGRESS_KEY`].
fn decode_progress(value: &[u8]) -> Option<u64> {
    let nonce = RlpList::parse(value).ok()?.nth_bytes(0).ok()?;
    parse_be_uint(nonce).ok().map(u64::from_be_bytes)
}

/// Whether the value read back for `key` matches the value written.
///
/// Firewood recomputes an account's `storageRoot` when it hashes the account
/// and again when it returns the account from an iterator, so the stored
/// placeholder is not what comes back. Every other field must match. The root
/// hash check covers the recomputed `storageRoot`.
fn same_value(key: &[u8], actual: &[u8], expected: &[u8]) -> bool {
    if key.len() != 32 {
        return actual == expected;
    }
    let without_root = |value| replace_list_field(value, STORAGE_ROOT_FIELD, &[0; 32]).ok();
    without_root(actual).is_some_and(|actual| Some(actual) == without_root(expected))
}

/// Returns the key of account number `id`: 32 seed-derived bytes whose first
/// byte is below `0xff`, like the Keccak-256 of an address.
fn account_key(seed: u64, id: u64) -> Box<[u8]> {
    let rng = SeededRng::new(mix(seed ^ 0x0061_6363_6f75_6e74, id));
    let mut key = [0u8; 32];
    rng.fill_bytes(&mut key);
    key[0] %= 0xff;
    key.into()
}

/// Returns the key of storage slot `slot` of account `id`: the account key
/// followed by 32 seed-derived bytes, like the Keccak-256 of a slot number.
fn storage_key(seed: u64, id: u64, account: &[u8], slot: u64) -> Box<[u8]> {
    let rng = SeededRng::new(mix(mix(seed ^ 0x736c_6f74, id), slot));
    let mut suffix = [0u8; 32];
    rng.fill_bytes(&mut suffix);
    [account, &suffix].concat().into()
}

/// Returns a random account. The `storageRoot` is a placeholder, zero or
/// random, since Firewood replaces it with the hash of the account's storage.
fn account_value(rng: &SeededRng) -> Box<[u8]> {
    let mut storage_root = [0u8; 32];
    if rng.random_range(0..2u8) == 0 {
        rng.fill_bytes(&mut storage_root);
    }
    let mut code_hash = EMPTY_CODE_HASH;
    if rng.random_range(0..2u8) == 0 {
        rng.fill_bytes(&mut code_hash);
    }
    encode_account(
        rng.random_range(0..1_000_000u64),
        rng.next_u64(),
        &storage_root,
        &code_hash,
    )
}

/// Returns a random storage value: an RLP string of 1 to 32 bytes, like a
/// storage word with its leading zeros trimmed.
fn storage_value(rng: &SeededRng) -> Box<[u8]> {
    let mut word = vec![0u8; rng.random_range(1..=32usize)];
    rng.fill_bytes(&mut word);
    encode_bytes(&word)
}

/// Applies `batch` in order, matching Firewood's batch semantics.
fn apply(model: &mut Model, batch: &[Op]) {
    for op in batch {
        match op {
            BatchOp::Put { key, value } => {
                model.insert(key.clone(), value.clone());
            }
            BatchOp::Delete { key } => {
                model.remove(key);
            }
            BatchOp::DeleteRange { prefix } => {
                let doomed: Vec<_> = model
                    .range::<[u8], _>((
                        std::ops::Bound::Included(prefix.as_ref()),
                        std::ops::Bound::Unbounded,
                    ))
                    .map(|(k, _)| k)
                    .take_while(|k| k.starts_with(prefix))
                    .cloned()
                    .collect();
                for key in doomed {
                    model.remove(&key);
                }
            }
            _ => unreachable!("generate_batch emits only Put, Delete, and DeleteRange"),
        }
    }
}

/// Root hashes of committed batches, read from the commit log.
#[derive(Debug, Default)]
struct CommitLog {
    roots: BTreeMap<u64, String>,
}

impl CommitLog {
    fn last(&self) -> Option<u64> {
        self.roots.keys().next_back().copied()
    }

    fn verify(&self, index: u64, root: &str) -> Result<(), Failure> {
        if let Some(expected) = self.roots.get(&index)
            && expected != root
        {
            return Err(Failure::Violation(format!(
                "batch {index} has root {root}, committed with root {expected}"
            )));
        }
        Ok(())
    }

    /// Reads the log. A malformed line is a write a crash cut short and is
    /// ignored. A batch logged twice with different roots means the
    /// sequence is not deterministic.
    fn load(path: &Path) -> Result<Self, Failure> {
        let mut log = Self::default();
        let file = match File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(log),
            Err(err) => return Err(log_failure(path, "open", &err)),
        };
        for line in BufReader::new(file).lines() {
            let line = line.map_err(|err| log_failure(path, "read", &err))?;
            let mut fields = line.split(' ');
            let (Some(Ok(index)), Some(root), None) = (
                fields.next().map(str::parse::<u64>),
                fields.next(),
                fields.next(),
            ) else {
                continue;
            };
            // A torn line can still split into two fields; its root is short.
            if root.len() != 64 || !root.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            log.verify(index, root)?;
            log.roots.insert(index, root.to_owned());
        }
        Ok(log)
    }
}

/// Opens the commit log for appending. The leading newline ends any line a
/// crash cut short; `CommitLog::load` skips the blank line it leaves otherwise.
fn open_commit_log(path: &Path) -> Result<File, Failure> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| log_failure(path, "open", &err))?;
    file.write_all(b"\n")
        .map_err(|err| log_failure(path, "append to", &err))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(dir: &Path, seed: u64) -> Args {
        Args {
            db_dir: dir.join("db"),
            commit_log: dir.join("commits.log"),
            seed,
            batches: 300,
        }
    }

    #[test]
    fn rerun_recovers_the_completed_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let args = args(dir.path(), 5);
        run(&args).expect("first run");
        run(&args).expect("second run verifies the first");
    }

    #[test]
    fn contents_from_another_seed_are_a_violation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut args = args(dir.path(), 5);
        args.batches = 1;
        run(&args).unwrap();
        std::fs::remove_file(&args.commit_log).unwrap();
        args.seed = 6;
        let err = run(&args).expect_err("seed 6 cannot match seed 5's data");
        assert!(
            matches!(&err, Failure::Violation(msg) if msg.contains("key")),
            "{err}"
        );
    }

    #[test]
    fn missing_log_cannot_explain_multiple_commits() {
        let dir = tempfile::tempdir().unwrap();
        let mut args = args(dir.path(), 5);
        args.batches = 2;
        run(&args).unwrap();
        std::fs::remove_file(&args.commit_log).unwrap();
        assert!(
            matches!(run(&args), Err(Failure::Violation(msg)) if msg.contains("first unlogged"))
        );
    }

    #[test]
    fn a_lost_acknowledged_commit_is_a_violation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let args = args(dir.path(), 5);
        run(&args).expect("first run");
        let root = "ab".repeat(32);
        let mut log = open_commit_log(&args.commit_log).expect("open");
        let later = args.batches.saturating_add(MAX_PERSISTENCE_GAP.get());
        log.write_all(format!("{later} {root}\n").as_bytes())
            .expect("append");
        let err = run(&args).expect_err("the logged batch is past the durability bound");
        assert!(
            matches!(&err, Failure::Violation(msg) if msg.contains("max persistence gap")),
            "{err}"
        );
    }

    #[test]
    fn a_root_that_differs_from_the_log_is_a_violation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let args = args(dir.path(), 5);
        run(&args).expect("first run");
        let log = std::fs::read_to_string(&args.commit_log).expect("read log");
        let last = args.batches.saturating_sub(1);
        let tampered: String = log
            .lines()
            .filter(|line| !line.starts_with(&format!("{last} ")))
            .map(|line| format!("{line}\n"))
            .chain([format!("{last} {}\n", "ab".repeat(32))])
            .collect();
        std::fs::write(&args.commit_log, tampered).expect("write log");
        let err = run(&args).expect_err("the logged root does not match");
        assert!(
            matches!(&err, Failure::Violation(msg) if msg.contains("committed with root")),
            "{err}"
        );
    }

    #[test]
    fn checker_reports_overwritten_nodes() {
        use std::io::Seek as _;
        use std::io::SeekFrom;
        use std::num::NonZeroUsize;

        use firewood_storage::CacheReadStrategy;
        use firewood_storage::FileBacked;
        use firewood_storage::NodeStoreHeader;

        let dir = tempfile::tempdir().expect("tempdir");
        let args = args(dir.path(), 5);
        run(&args).expect("first run");
        let path = dir.path().join("db").join("firewood.db");
        let root = {
            let storage = FileBacked::new(
                path.clone(),
                NonZeroUsize::MIN,
                NonZeroUsize::MIN,
                false,
                false,
                CacheReadStrategy::WritesOnly,
            )
            .expect("open storage");
            NodeStoreHeader::read_from_storage(&storage, EthHash::ALGORITHM)
                .expect("header")
                .root_address()
                .expect("non-empty database")
        };
        let mut file = OpenOptions::new().write(true).open(&path).expect("open");
        // Past the area-size prefix, inside the root node itself.
        file.seek(SeekFrom::Start(root.get().saturating_add(8)))
            .expect("seek");
        file.write_all(&[0x5a; 16]).expect("overwrite");
        drop(file);

        let err = run(&args).expect_err("corrupt database");
        assert!(
            matches!(&err, Failure::Violation(msg) if msg.contains("checker found")),
            "{err}"
        );
    }

    #[test]
    fn storage_never_outlives_its_account() {
        let dir = tempfile::tempdir().expect("tempdir");
        let args = args(dir.path(), 5);
        let mut model = Model::new();
        let mut deleted_accounts = 0usize;
        for index in 0..args.batches {
            let batch = generate_batch(&args, index);
            deleted_accounts = deleted_accounts.saturating_add(
                batch
                    .iter()
                    .filter(|op| matches!(op, BatchOp::DeleteRange { .. }))
                    .count(),
            );
            apply(&mut model, &batch);
            for key in model.keys().filter(|key| key.len() == 64) {
                let account = key.get(..32).expect("64-byte key");
                assert!(
                    model.contains_key(account),
                    "orphaned slot {}",
                    hex::encode(key)
                );
            }
        }
        assert!(deleted_accounts > 0, "no account was deleted");
        assert!(
            model.keys().any(|key| key.len() == 64),
            "no storage was written"
        );
    }

    #[test]
    fn values_match_apart_from_storage_root() {
        let key = account_key(1, 0);
        let value = account_value(&SeededRng::new(1));
        let mut other = value.to_vec();
        // The last 33 bytes are the code hash; the 33 before it, the storage root.
        let root_byte = other.len().saturating_sub(40);
        let code_byte = other.len().saturating_sub(1);
        if let Some(b) = other.get_mut(root_byte) {
            *b ^= 0xff;
        }
        assert!(same_value(&key, &other, &value), "storage root is ignored");
        if let Some(b) = other.get_mut(code_byte) {
            *b ^= 0xff;
        }
        assert!(!same_value(&key, &other, &value), "code hash is compared");
    }

    #[test]
    fn consecutive_unlogged_commits_are_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let mut args = args(dir.path(), 5);
        args.batches = 1;
        run(&args).unwrap();
        for batches in 2..=3 {
            args.batches = batches;
            run(&args).unwrap();
            // Simulate a kill after persistence but before the last append.
            let logged = std::fs::read_to_string(&args.commit_log).unwrap();
            let (retained, _) = logged.trim_end().rsplit_once('\n').unwrap();
            std::fs::write(&args.commit_log, retained).unwrap();
        }
        run(&args).unwrap();
        assert_eq!(CommitLog::load(&args.commit_log).unwrap().roots.len(), 3);
    }

    #[test]
    fn conflicting_recommit_fails_before_completion() {
        let dir = tempfile::tempdir().unwrap();
        let mut args = args(dir.path(), 5);
        args.batches = 1;
        std::fs::write(&args.commit_log, format!("0 {}\n", "ab".repeat(32))).unwrap();
        assert!(
            matches!(run(&args), Err(Failure::Violation(msg)) if msg.contains("committed with root"))
        );
    }

    #[test]
    fn wrapped_area_read_eio_is_restartable_but_an_invalid_index_is_not() {
        use std::io::Error;
        use std::io::ErrorKind;
        let failure = |err| Failure::from(firewood_storage::FileIoError::new(err, None, 0, None));
        let read = Error::new(ErrorKind::InvalidData, Error::from_raw_os_error(EIO));
        let invalid = Error::new(ErrorKind::InvalidData, "invalid area index");
        assert!(matches!(failure(read), Failure::Io(_)));
        assert!(matches!(failure(invalid), Failure::Violation(_)));
    }

    #[test]
    fn only_database_eio_is_restartable() {
        use firewood_storage::FileIoError;
        use firewood_storage::StoredAreaParent;
        use firewood_storage::TrieNodeParent;
        let io = || std::io::Error::from_raw_os_error(EIO);
        let file = || FileIoError::new(io(), None, 0, None);
        assert!(matches!(
            Failure::from(api::Error::FileIO(file())),
            Failure::Io(_)
        ));
        assert!(matches!(
            Failure::from(api::Error::AlreadyCommitted),
            Failure::Violation(_)
        ));
        assert!(matches!(
            log_failure(Path::new("log"), "read", &io()),
            Failure::Violation(_)
        ));
        let errors = [
            CheckerError::IO {
                error: file(),
                parent: StoredAreaParent::TrieNode(TrieNodeParent::Root),
            },
            CheckerError::UnpersistedRoot,
        ];
        assert!(matches!(classify_check(&errors[..1]), Err(Failure::Io(_))));
        assert!(matches!(
            classify_check(&errors),
            Err(Failure::Violation(_))
        ));
    }

    #[test]
    fn a_torn_log_line_is_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("commits.log");
        let full = "ab".repeat(32);
        std::fs::write(&path, format!("0 {full}\n1 {full}\n2 abc")).expect("write");
        let log = CommitLog::load(&path).expect("load");
        assert_eq!(log.last(), Some(1));
        let mut file = open_commit_log(&path).expect("open");
        file.write_all(format!("2 {full}\n").as_bytes())
            .expect("append");
        let log = CommitLog::load(&path).expect("reload");
        assert_eq!(log.roots.get(&2), Some(&full));
    }
}

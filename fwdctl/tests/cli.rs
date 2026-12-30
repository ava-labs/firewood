// Copyright (C) 2023, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

#![expect(
    clippy::unwrap_used,
    reason = "integration test binary; unwrap failures surface as test failures"
)]

use std::fmt::Write;
use std::fs;
use std::path::Path;

use firewood::api::DynDb;
use firewood::api::HashKey;
use firewood::api::MAX_KEY_BYTES;
use firewood::api::OwnedBatch;
use firewood::db::BatchOp;
use firewood::db::DbConfig;
use firewood::manager::RevisionManagerConfig;
use firewood_macros::hash_mode;
use firewood_storage::CacheReadStrategy;
use firewood_storage::Committed;
use firewood_storage::DeletedNodeTracking;
use firewood_storage::EthHash;
use firewood_storage::FileBacked;
use firewood_storage::HashMode;
use firewood_storage::LinearAddress;
use firewood_storage::MerkleDbHash;
use firewood_storage::NodeHashAlgorithm;
use firewood_storage::NodeStore;
use firewood_storage::NodeStoreHeader;
use firewood_storage::RootReader;
use nonzero_ext::nonzero;
use predicates::prelude::*;

const PRG: &str = "fwdctl";
const VERSION: &str = env!("CARGO_PKG_VERSION");

macro_rules! cargo_bin_cmd {
    () => {
        ::assert_cmd::cargo::cargo_bin_cmd!("fwdctl")
    };
}

fn with_tmpdir(test: impl FnOnce(&Path)) {
    let tmpdir = tempfile::tempdir().unwrap();
    test(tmpdir.path());
}

fn create_db(db_path: &Path, algorithm: NodeHashAlgorithm) {
    let hash_mode = match algorithm {
        NodeHashAlgorithm::Ethereum => "ethereum",
        NodeHashAlgorithm::MerkleDB => "merkle-db",
    };
    cargo_bin_cmd!()
        .arg("create")
        .arg("--db")
        .arg(db_path)
        .args(["--hash-mode", hash_mode])
        .assert()
        .success();
}

fn insert_key_value(db_path: &Path, key: &str, value: &str) {
    cargo_bin_cmd!()
        .arg("insert")
        .arg("--db")
        .arg(db_path)
        .args([key])
        .args([value])
        .assert()
        .success()
        .stdout(format!("0x{}\n", hex::encode(key)));
}

const ACCOUNT: &str = "00112233445566778899aabbccddeeff00112233";
const SLOT: &str = "0000000000000000000000000000000000000000000000000000000000000001";
const ACCOUNT_HASH: &str = "b7ff4d50bd18751616802a406c94b190f1a3fd4fc82b06db40943e0119c5e8bc";
const STORAGE_KEY: &str = "b7ff4d50bd18751616802a406c94b190f1a3fd4fc82b06db40943e0119c5e8bcb10e2d527612073b26eecdfd717e6a320cf44b4afac2b0732d9fcbe2b7fa0cf6";

#[hash_mode]
#[test]
fn fwdctl_hex_key_round_trip<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);

        cargo_bin_cmd!()
            .args(["insert", "--hex", "79656172", "2023"])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout("0x79656172\n");

        cargo_bin_cmd!()
            .args(["get", "year"])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout(predicate::str::contains("2023"));

        cargo_bin_cmd!()
            .args(["delete", "--hex", "79656172"])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout("key 0x79656172 deleted successfully\n");

        let result = cargo_bin_cmd!()
            .args(["get", "year"])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success();
        if H::ALGORITHM == NodeHashAlgorithm::Ethereum {
            result.stderr("Key '0x79656172' not found\n");
        } else {
            result.stdout("Database is empty\n");
        }
    });
}

#[test]
fn fwdctl_hex_key_rejects_malformed_input() {
    cargo_bin_cmd!()
        .args(["get", "--hex", "not-hex"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("key must be hexadecimal"));
}

#[test]
fn fwdctl_key_modes_conflict() {
    cargo_bin_cmd!()
        .args(["get", "--hex", "--account", ACCOUNT])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "the argument '--hex' cannot be used with '--account'",
        ));
}

#[test]
fn fwdctl_key_hashing_is_documented_in_help() {
    cargo_bin_cmd!()
        .args(["get", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--account"))
        .stdout(predicate::str::contains(
            "Hash KEY as a 20-byte hex Ethereum account address",
        ))
        .stdout(predicate::str::contains("--storage <SLOT>"))
        .stdout(predicate::str::contains(
            "Hash KEY as a 20-byte hex Ethereum account address and SLOT as a 32-byte hex storage key",
        ));
}

#[hash_mode]
#[test]
fn fwdctl_account_key_round_trip<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);

        cargo_bin_cmd!()
            .args(["insert", "--account", ACCOUNT, "account value"])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout(format!("0x{ACCOUNT_HASH}\n"));

        cargo_bin_cmd!()
            .args(["get", "--account", ACCOUNT])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout(predicate::str::contains("account value"));

        cargo_bin_cmd!()
            .args(["dump", "--hex"])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout(predicate::str::contains(ACCOUNT_HASH));
    });
}

#[hash_mode]
#[test]
fn fwdctl_storage_key_round_trip<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);

        cargo_bin_cmd!()
            .args(["insert", "--storage", SLOT, ACCOUNT, "storage value"])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout(format!("0x{STORAGE_KEY}\n"));

        cargo_bin_cmd!()
            .args(["get", "--storage", SLOT, ACCOUNT])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout(predicate::str::contains("storage value"));

        cargo_bin_cmd!()
            .args(["dump", "--hex"])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout(predicate::str::contains(STORAGE_KEY));

        cargo_bin_cmd!()
            .args(["delete", "--storage", SLOT, ACCOUNT])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout(format!("key 0x{STORAGE_KEY} deleted successfully\n"));

        let result = cargo_bin_cmd!()
            .args(["get", "--storage", SLOT, ACCOUNT])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success();
        if H::ALGORITHM == NodeHashAlgorithm::Ethereum {
            result.stderr(format!("Key '0x{STORAGE_KEY}' not found\n"));
        } else {
            result.stdout("Database is empty\n");
        }
    });
}

#[test]
fn fwdctl_account_rejects_malformed_hex() {
    cargo_bin_cmd!()
        .args([
            "get",
            "--account",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "account must be exactly 20 bytes of hexadecimal",
        ));
}

#[test]
fn fwdctl_storage_rejects_wrong_length() {
    cargo_bin_cmd!()
        .args(["get", "--storage", "abcd", ACCOUNT])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "storage key must be exactly 32 bytes (64 hex digits); got 2 bytes",
        ));
}

#[test]
fn fwdctl_prints_version() {
    let expected_version_output: String = format!("{PRG} {VERSION}");

    // version is defined and succeeds with the desired output
    cargo_bin_cmd!()
        .args(["-V"])
        .assert()
        .success()
        .stdout(predicate::str::contains(expected_version_output));
}

#[hash_mode]
#[test]
fn fwdctl_creates_database<H: HashMode>() {
    with_tmpdir(|db_path| create_db(db_path, H::ALGORITHM));
}

#[test]
fn fwdctl_create_requires_hash_mode() {
    with_tmpdir(|db_path| {
        cargo_bin_cmd!()
            .arg("create")
            .arg("--db")
            .arg(db_path)
            .assert()
            .failure()
            .stderr(predicate::str::contains("--node-hash-algorithm"));
    });
}

#[hash_mode]
#[test]
fn fwdctl_insert_successful<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);
        insert_key_value(db_path, "year", "2023");
    });
}

#[hash_mode]
#[test]
fn fwdctl_get_successful<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);
        insert_key_value(db_path, "year", "2023");

        cargo_bin_cmd!()
            .arg("get")
            .args(["year"])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout(predicate::str::contains("2023"));
    });
}

#[hash_mode]
#[test]
fn fwdctl_delete_successful<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);
        insert_key_value(db_path, "year", "2023");

        // Delete key -- prints raw data of deleted value
        cargo_bin_cmd!()
            .arg("delete")
            .args(["year"])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout("key 0x79656172 deleted successfully\n");
    });
}

#[hash_mode]
#[test]
fn fwdctl_root_hash<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);
        insert_key_value(db_path, "year", "2023");

        cargo_bin_cmd!()
            .arg("root")
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout(predicate::str::is_empty().not());
    });
}

#[hash_mode]
#[test]
fn fwdctl_dump<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);
        insert_key_value(db_path, "year", "2023");

        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(db_path)
            .assert()
            .success()
            .stdout(predicate::str::contains("2023"));
    });
}

#[hash_mode]
#[test]
fn test_slow_fwdctl_dump_with_start_stop_and_max<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);
        insert_key_value(db_path, "a", "1");
        insert_key_value(db_path, "b", "2");
        insert_key_value(db_path, "c", "3");

        // Test stop in the middle
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(db_path)
            .args(["--stop-key"])
            .arg("b")
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "Next key is c, resume with \"--start-key=c\"",
            ));

        // Test stop in the end
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(db_path)
            .args(["--stop-key"])
            .arg("c")
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "There is no next key. Data dump completed.",
            ));

        // Test start in the middle
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(db_path)
            .args(["--start-key"])
            .arg("b")
            .assert()
            .success()
            .stdout(predicate::str::starts_with("\'b"));

        // Test start and stop
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(db_path)
            .args(["--start-key"])
            .arg("b")
            .args(["--stop-key"])
            .arg("b")
            .assert()
            .success()
            .stdout(predicate::str::starts_with("\'b"))
            .stdout(predicate::str::contains(
                "Next key is c, resume with \"--start-key=c\"",
            ));

        // Test start and stop
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(db_path)
            .args(["--start-key"])
            .arg("b")
            .args(["--max-key-count"])
            .arg("1")
            .assert()
            .success()
            .stdout(predicate::str::starts_with("\'b"))
            .stdout(predicate::str::contains(
                "Next key is c, resume with \"--start-key=c\"",
            ));
    });
}

#[hash_mode]
#[test]
fn test_slow_fwdctl_dump_with_csv_and_json<H: HashMode>() {
    with_tmpdir(|tmp_dir| {
        let db_path = tmp_dir.join("db");
        create_db(&db_path, H::ALGORITHM);
        insert_key_value(&db_path, "a", "1");
        insert_key_value(&db_path, "b", "2");
        insert_key_value(&db_path, "c", "3");

        // Test output csv
        let csv_file = tmp_dir.join("dump.csv");
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(&db_path)
            .args(["--output-format"])
            .arg("csv")
            .args(["--output-file-name"])
            .arg(&csv_file)
            .assert()
            .success()
            .stdout(predicate::str::contains(format!(
                "Dumping to {}",
                csv_file.display()
            )));

        let contents = fs::read_to_string(&csv_file).expect("Should read dump.csv file");
        assert_eq!(contents, "a,1\nb,2\nc,3\n");

        // Test output json
        let json_file = tmp_dir.join("dump.json");
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(&db_path)
            .args(["--output-format"])
            .arg("json")
            .args(["--output-file-name"])
            .arg(&json_file)
            .assert()
            .success()
            .stdout(predicate::str::contains(format!(
                "Dumping to {}",
                json_file.display()
            )));

        let contents = fs::read_to_string(&json_file).expect("Should read dump.json file");
        assert_eq!(
            contents,
            "{\n  \"a\": \"1\",\n  \"b\": \"2\",\n  \"c\": \"3\"\n}\n"
        );
    });
}

#[hash_mode]
#[test]
fn fwdctl_dump_json_escapes_special_characters<H: HashMode>() {
    with_tmpdir(|tmp_dir| {
        let db_path = tmp_dir.join("db");
        create_db(&db_path, H::ALGORITHM);

        cargo_bin_cmd!()
            .arg("insert")
            .arg("--db")
            .arg(&db_path)
            .args(["say\"hi\\", "line\n\t\u{1}"])
            .assert()
            .success();

        let json_file = tmp_dir.join("dump.json");
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(&db_path)
            .args(["--output-format", "json"])
            .args(["--output-file-name"])
            .arg(&json_file)
            .assert()
            .success();

        let contents = fs::read_to_string(&json_file).expect("Should read dump.json file");
        assert_eq!(
            contents,
            "{\n  \"say\\\"hi\\\\\": \"line\\n\\t\\u0001\"\n}\n"
        );
    });
}

#[hash_mode]
#[test]
fn fwdctl_dump_with_file_name<H: HashMode>() {
    with_tmpdir(|tmp_dir| {
        let db_path = tmp_dir.join("db");
        create_db(&db_path, H::ALGORITHM);
        insert_key_value(&db_path, "a", "1");

        // `--output-file-name` is a base path; `dump` sets the extension from
        // `--output-format`, so one base yields both `test.csv` and `test.json`.
        let base = tmp_dir.join("test");
        let csv_file = base.with_extension("csv");
        let json_file = base.with_extension("json");

        // Test without output format
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(&db_path)
            .args(["--output-file-name"])
            .arg(&base)
            .assert()
            .failure()
            .stderr(predicate::str::contains("--output-format"));

        // Test output csv
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(&db_path)
            .args(["--output-format"])
            .arg("csv")
            .args(["--output-file-name"])
            .arg(&base)
            .assert()
            .success()
            .stdout(predicate::str::contains(format!(
                "Dumping to {}",
                csv_file.display()
            )));

        let contents = fs::read_to_string(&csv_file).expect("Should read test.csv file");
        assert_eq!(contents, "a,1\n");

        // Test output json
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(&db_path)
            .args(["--output-format"])
            .arg("json")
            .args(["--output-file-name"])
            .arg(&base)
            .assert()
            .success()
            .stdout(predicate::str::contains(format!(
                "Dumping to {}",
                json_file.display()
            )));

        let contents = fs::read_to_string(&json_file).expect("Should read test.json file");
        assert_eq!(contents, "{\n  \"a\": \"1\"\n}\n");
    });
}

#[hash_mode]
#[test]
fn test_slow_fwdctl_dump_with_hex<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);
        insert_key_value(db_path, "a", "1");
        insert_key_value(db_path, "b", "2");
        insert_key_value(db_path, "c", "3");

        // Test without output format
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(db_path)
            .args(["--start-key"])
            .arg("a")
            .args(["--start-key-hex"])
            .arg("61")
            .assert()
            .failure()
            .stderr(predicate::str::contains("--start-key"))
            .stderr(predicate::str::contains("--start-key-hex"));

        // Test start with hex value
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(db_path)
            .args(["--start-key-hex"])
            .arg("62")
            .assert()
            .success()
            .stdout(predicate::str::starts_with("\'b"));

        // Test stop with hex value
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(db_path)
            .args(["--stop-key-hex"])
            .arg("62")
            .assert()
            .success()
            .stdout(predicate::str::starts_with("\'a"))
            .stdout(predicate::str::contains("Next key is c"))
            .stdout(predicate::str::contains("--start-key=c"))
            .stdout(predicate::str::contains("--start-key-hex=63"));
    });
}

#[hash_mode]
#[test]
fn fwdctl_check_empty_db<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);

        // `check` must infer the mode from the existing database header.
        cargo_bin_cmd!()
            .arg("check")
            .arg("--db")
            .arg(db_path)
            .assert()
            .success();
    });
}

#[hash_mode]
#[test]
fn fwdctl_check_fix_requires_the_database_lock<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);

        let db_file = fs::File::open(db_path.join("firewood.db")).unwrap();
        db_file.try_lock().unwrap();

        cargo_bin_cmd!()
            .arg("check")
            .arg("--db")
            .arg(db_path)
            .assert()
            .success();

        cargo_bin_cmd!()
            .arg("check")
            .arg("--db")
            .arg(db_path)
            .arg("--fix")
            .assert()
            .failure()
            .stderr(predicate::str::contains("unable to obtain advisory lock"));
    });
}

fn open_db<H: HashMode>(db_path: &Path, root_store: bool) -> Box<dyn DynDb> {
    let manager = RevisionManagerConfig::builder().max_revisions(4).build();
    let config = DbConfig::builder()
        .manager(manager)
        .root_store(root_store)
        .build();
    firewood::open(db_path, H::ALGORITHM, config).unwrap()
}

/// The key and value of entry `i` after `commit`. Every commit rewrites the
/// same keys.
fn entry(commit: u64, i: u8) -> ([u8; 32], Vec<u8>) {
    let value = format!("value {commit} {i}").into_bytes();
    ([i.wrapping_mul(37); 32], value)
}

/// Returns the root hash of each commit. The nodes that the last few commits
/// replaced leak when the database closes.
fn overwrite_entries(db: &dyn DynDb, commits: std::ops::RangeInclusive<u64>) -> Vec<HashKey> {
    commits
        .map(|commit| {
            let batch: OwnedBatch = (0..64)
                .map(|i| {
                    let (key, value) = entry(commit, i);
                    BatchOp::Put {
                        key: key.into(),
                        value: value.into(),
                    }
                })
                .collect();
            db.propose(batch).unwrap().commit().unwrap();
            db.root_hash().unwrap()
        })
        .collect()
}

fn assert_entries(db: &dyn DynDb, root: HashKey, commit: u64) {
    let view = db.revision(root).unwrap();
    for i in 0..64 {
        let (key, value) = entry(commit, i);
        assert_eq!(*view.val(&key).unwrap().unwrap(), *value);
    }
}

fn check_fix(db_path: &Path) -> assert_cmd::assert::Assert {
    cargo_bin_cmd!()
        .args(["check", "--fix", "--db"])
        .arg(db_path)
        .assert()
        .success()
}

#[hash_mode]
#[test]
fn fwdctl_check_fix_reclaims_leaked_areas<H: HashMode>() {
    with_tmpdir(|db_path| {
        let mut sizes = Vec::new();
        for commits in [0..=19, 20..=39, 40..=59] {
            let last = *commits.end();
            let db = open_db::<H>(db_path, false);
            overwrite_entries(&*db, commits);
            let root = db.root_hash().unwrap();
            db.close().unwrap();

            check_fix(db_path)
                .stdout(predicate::str::contains("Fixed Errors (1)"))
                .stdout(predicate::str::contains("Unfixable Errors (0)"));
            check_fix(db_path).stdout(predicate::str::starts_with("Errors (0)"));
            sizes.push(fs::metadata(db_path.join("firewood.db")).unwrap().len());

            let db = open_db::<H>(db_path, false);
            assert_entries(&*db, root, last);
            db.close().unwrap();
        }
        // Each round fits in the areas that the round before it leaked.
        assert_eq!(sizes[1], sizes[0]);
        assert_eq!(sizes[2], sizes[0]);
    });
}

/// Returns the address of the root's first child.
fn first_child_address<H: HashMode>(db_path: &Path) -> LinearAddress {
    let storage = FileBacked::new(
        db_path.join("firewood.db"),
        nonzero!(1usize),
        nonzero!(1usize),
        false,
        false,
        CacheReadStrategy::WritesOnly,
    )
    .unwrap();
    let header = NodeStoreHeader::read_from_storage(&storage, H::ALGORITHM).unwrap();
    let nodestore: NodeStore<Committed, _, H> =
        NodeStore::open(&header, storage.into(), DeletedNodeTracking::Enabled).unwrap();
    let root = nodestore.root_node().unwrap();
    let addresses = root.as_branch().unwrap().children_addresses();
    let (_, address) = addresses.iter_present().next().unwrap();
    *address
}

/// A stale child pointer still reaches a readable node, so only its hash shows
/// that the nodes the pointer should reach are in use and not leaked.
#[hash_mode]
#[test]
fn fwdctl_check_fix_keeps_nodes_behind_a_stale_pointer<H: HashMode>() {
    with_tmpdir(|db_path| {
        let [old, new] = [0, 1].map(|commit| {
            let db = open_db::<H>(db_path, false);
            overwrite_entries(&*db, commit..=commit);
            db.close().unwrap();
            first_child_address::<H>(db_path).get().to_ne_bytes()
        });

        // Point the root back at the child it replaced.
        let file = db_path.join("firewood.db");
        let mut damaged = fs::read(&file).unwrap();
        let pointer = (0..damaged.len())
            .find(|&start| damaged[start..].starts_with(&new))
            .unwrap();
        *damaged[pointer..].first_chunk_mut().unwrap() = old;
        fs::write(&file, &damaged).unwrap();

        check_fix(db_path)
            .stdout(predicate::str::contains("Fixed Errors (0)"))
            .stdout(predicate::str::contains("Unfixable Errors (2)"));
        assert!(fs::read(&file).unwrap() == damaged);
    });
}

#[hash_mode]
#[test]
fn fwdctl_check_fix_keeps_archived_revisions<H: HashMode>() {
    with_tmpdir(|db_path| {
        let assert_leaks_kept = || {
            check_fix(db_path)
                .stdout(predicate::str::contains("Fixed Errors (0)"))
                .stdout(predicate::str::contains("Unfixable Errors (1)"));
        };

        let db = open_db::<H>(db_path, true);
        let roots = overwrite_entries(&*db, 0..=19);
        db.close().unwrap();
        assert_leaks_kept();

        // The revisions are also kept while the root store is out of reach.
        let root_store = db_path.join("root_store");
        let moved = db_path.join("moved");
        fs::rename(&root_store, &moved).unwrap();
        std::os::unix::fs::symlink("unmounted", &root_store).unwrap();
        assert_leaks_kept();
        fs::remove_file(&root_store).unwrap();
        fs::rename(&moved, &root_store).unwrap();

        let db = open_db::<H>(db_path, true);
        for (commit, root) in (0..).zip(roots) {
            assert_entries(&*db, root, commit);
        }
        db.close().unwrap();
    });
}

#[hash_mode]
#[test]
fn test_slow_fwdctl_check_db_with_data<H: HashMode>() {
    use rand::RngExt;
    use rand::distr::Alphanumeric;

    with_tmpdir(|db_path| {
        let rng = firewood_storage::SeededRng::from_env_or_random();
        let mut sample_iter = rng.sample_iter(Alphanumeric).map(char::from);

        create_db(db_path, H::ALGORITHM);

        // TODO(#2047): bulk loading data instead of inserting one by one
        for _ in 0..4 {
            let key = sample_iter.by_ref().take(64).collect::<String>();
            let value = sample_iter.by_ref().take(10).collect::<String>();
            insert_key_value(db_path, &key, &value);
        }

        // Exercise mode-specific hash recomputation after inferring the
        // mode from the existing database header.
        cargo_bin_cmd!()
            .arg("check")
            .arg("--db")
            .arg(db_path)
            .arg("--hash-check")
            .assert()
            .success();
    });
}

#[hash_mode]
#[test]
fn test_slow_fwdctl_import_csv<H: HashMode>() {
    with_tmpdir(|tmp_dir| {
        let db_path1 = tmp_dir.join("db1");
        create_db(&db_path1, H::ALGORITHM);
        insert_key_value(&db_path1, "a", "1");
        insert_key_value(&db_path1, "b", "2");
        insert_key_value(&db_path1, "c", "3");

        let dump_file = tmp_dir.join("dump.csv");

        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(&db_path1)
            .args(["--output-format", "csv"])
            .args(["--output-file-name"])
            .arg(&dump_file)
            .assert()
            .success();

        let db_path2 = tmp_dir.join("db2");
        create_db(&db_path2, H::ALGORITHM);
        cargo_bin_cmd!()
            .arg("import")
            .arg("--db")
            .arg(&db_path2)
            .args(["--input-format", "csv"])
            .args(["--input-file-name"])
            .arg(&dump_file)
            .assert()
            .success();

        let dump_file2 = tmp_dir.join("dump2.csv");
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(&db_path2)
            .args(["--output-format", "csv"])
            .args(["--output-file-name"])
            .arg(&dump_file2)
            .assert()
            .success();

        let contents1 = fs::read_to_string(&dump_file).expect("Should read dump file");
        let contents2 = fs::read_to_string(&dump_file2).expect("Should read dump file 2");
        assert_eq!(contents1, contents2);
    });
}

#[hash_mode]
#[test]
fn test_slow_fwdctl_import_csv_hex<H: HashMode>() {
    with_tmpdir(|tmp_dir| {
        let db_path1 = tmp_dir.join("db1");
        create_db(&db_path1, H::ALGORITHM);
        insert_key_value(&db_path1, "a", "1");
        insert_key_value(&db_path1, "b", "2");

        let dump_file = tmp_dir.join("dump.csv");

        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(&db_path1)
            .args(["--output-format", "csv"])
            .args(["--output-file-name"])
            .arg(&dump_file)
            .arg("--hex")
            .assert()
            .success();

        let db_path2 = tmp_dir.join("db2");
        create_db(&db_path2, H::ALGORITHM);
        cargo_bin_cmd!()
            .arg("import")
            .arg("--db")
            .arg(&db_path2)
            .args(["--input-format", "csv"])
            .args(["--input-file-name"])
            .arg(&dump_file)
            .arg("--hex")
            .assert()
            .success();

        let dump_file2 = tmp_dir.join("dump2.csv");
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(&db_path2)
            .args(["--output-format", "csv"])
            .args(["--output-file-name"])
            .arg(&dump_file2)
            .arg("--hex")
            .assert()
            .success();

        let contents1 = fs::read_to_string(&dump_file).expect("Should read dump file");
        let contents2 = fs::read_to_string(&dump_file2).expect("Should read dump file 2");
        assert_eq!(contents1, contents2);
    });
}

#[hash_mode]
#[test]
fn test_slow_fwdctl_import_csv_malformed<H: HashMode>() {
    with_tmpdir(|tmp_dir| {
        let db_path = tmp_dir.join("db");
        create_db(&db_path, H::ALGORITHM);

        let dump_file = tmp_dir.join("malformed.csv");
        // Row 1: good
        // Row 2: 1 column (skip)
        // Row 3: good
        // Row 4: 3 columns (skip because strict deserialize enforces exactly 2)
        // Row 5: invalid hex in key (skip)
        fs::write(&dump_file, "61,31\n62\n63,33\n64,34,35\nzz,36\n").unwrap();

        cargo_bin_cmd!()
            .arg("import")
            .arg("--db")
            .arg(&db_path)
            .args(["--input-file-name"])
            .arg(&dump_file)
            .arg("--hex")
            .assert()
            .success()
            .stdout(predicate::str::contains("Successfully imported 2 keys"));
    });
}

#[hash_mode]
#[test]
fn test_slow_fwdctl_import_large_random_database<H: HashMode>() {
    with_tmpdir(|tmp_dir| {
        // Generate a large random database dump
        let dump_file1 = tmp_dir.join("bulk1.csv");
        let mut csv_content = String::with_capacity(100_000 * 25);
        for i in 0..100_000 {
            // Using standard key/value pairs
            let _ = writeln!(csv_content, "key_{i:06},value_{i:06}");
        }
        fs::write(&dump_file1, csv_content).unwrap();

        // Import it into db1
        let db_path1 = tmp_dir.join("db1");
        create_db(&db_path1, H::ALGORITHM);
        cargo_bin_cmd!()
            .arg("import")
            .arg("--db")
            .arg(&db_path1)
            .args(["--input-file-name"])
            .arg(&dump_file1)
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "Successfully imported 100000 keys",
            ));

        // Export db1 to dump_file2
        let dump_file2 = tmp_dir.join("bulk2.csv");
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(&db_path1)
            .args(["--output-format", "csv"])
            .args(["--output-file-name"])
            .arg(&dump_file2)
            .assert()
            .success();

        // Import dump_file2 into db2
        let db_path2 = tmp_dir.join("db2");
        create_db(&db_path2, H::ALGORITHM);
        cargo_bin_cmd!()
            .arg("import")
            .arg("--db")
            .arg(&db_path2)
            .args(["--input-file-name"])
            .arg(&dump_file2)
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "Successfully imported 100000 keys",
            ));

        // Export db2 to dump_file3
        let dump_file3 = tmp_dir.join("bulk3.csv");
        cargo_bin_cmd!()
            .arg("dump")
            .arg("--db")
            .arg(&db_path2)
            .args(["--output-format", "csv"])
            .args(["--output-file-name"])
            .arg(&dump_file3)
            .assert()
            .success();

        // Compare the two exported databases to ensure exact match!
        let contents1 = fs::read_to_string(&dump_file2).expect("Should read dump file 2");
        let contents2 = fs::read_to_string(&dump_file3).expect("Should read dump file 3");
        assert_eq!(contents1, contents2, "The exported databases do not match!");
    });
}

/// `fwdctl` prints errors in their `Debug` form, so that is the text checked for
/// the rejected key.
#[hash_mode]
#[test]
fn fwdctl_insert_enforces_the_key_length_limit<H: HashMode>() {
    with_tmpdir(|db_path| {
        create_db(db_path, H::ALGORITHM);

        let hex_value_of_key_byte = "ab";
        let at_limit = hex_value_of_key_byte.repeat(MAX_KEY_BYTES);
        cargo_bin_cmd!()
            .args(["insert", "--hex", &at_limit, "v"])
            .arg("--db")
            .arg(db_path)
            .assert()
            .success();

        let one_over = hex_value_of_key_byte.repeat(MAX_KEY_BYTES + 1);
        cargo_bin_cmd!()
            .args(["insert", "--hex", &one_over, "v"])
            .arg("--db")
            .arg(db_path)
            .assert()
            .failure()
            .stderr(predicate::str::contains(format!(
                "KeyTooLong {{ len: {}, max: {} }}",
                MAX_KEY_BYTES + 1,
                MAX_KEY_BYTES
            )));
    });
}

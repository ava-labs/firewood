# Crash-Recovery Workload

Run the workload against a local database and restart it with the same
arguments to verify the recovered state.

```bash
cargo run --release -p firewood-chaos -- --db-dir db --commit-log commits.log --seed 42
```

The faults kill a process or fail a system call; the machine itself never goes
down. That matches Firewood's guarantee: Firewood does not fsync, so it promises
recovery from process crashes, not from power loss or kernel crashes.

## How it works

The workload commits a seeded sequence of batches to a database that uses
Ethereum hashing. Batches are shaped like EVM state: accounts with storage
slots under them, updated and deleted together. Every batch also writes a
progress key holding its own index, so a recovered revision names the batch it
ends on. After each commit returns, the workload appends the batch's root hash
to a commit log outside the database directory.

On every start, the recovered database must pass four checks:

1. Firewood's consistency checker finds nothing but leaked space.
2. Every key and value matches an in-memory replay of batches `0..=k`, where
   `k` is the recovered batch.
3. The recovered root and any replayed proposal root match the corresponding
   logged root when one exists.
4. No logged commit was lost beyond Firewood's durability bound
   (`max_persistence_gap`).

If a crash interrupted the append for batch `k`, the workload records its
verified root before starting batch `k + 1`. A crash can therefore leave at
most one unlogged batch. In the other direction, the log can lead the
recovered database by up to `max_persistence_gap` batches.

## Invariants

- **Batch generation depends only on the seed and the batch index.** Reading
  database state or any other randomness breaks checks 2 and 3.
- **Workload keys never start with `0xff`,** which keeps every operation away
  from the progress key.
- **Storage never exists without its account.** Every storage write follows a
  write of its account in the same batch, and an account is deleted only with
  its storage, as in real EVM state.

## Validating a change

- `cargo test -p firewood-chaos`

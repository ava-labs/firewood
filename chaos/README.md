# Crash-Recovery Testing with Chaos Mesh

This directory tests whether Firewood recovers a correct database after its
process dies unexpectedly. A workload commits random batches to Firewood in a
single pod of a [kind] cluster while [Chaos Mesh] kills it, runs it out of
memory, or injects I/O faults. Every time the workload restarts, it checks the
database it recovered before continuing.

The faults kill a process or fail a system call; the machine itself never goes
down. That matches Firewood's guarantee: Firewood does not fsync, so it promises
recovery from process crashes, not from power loss or kernel crashes.

## Layout

| Path | Contents |
| --- | --- |
| `run.sh` | Driver for local runs and CI; `./chaos/run.sh help` documents it |
| `mesh-values.json` | Helm values for the single-node cluster |
| `verdict.jq` | Matches terminations to successful injections |
| `test-setup.sh`, `test-verdict.sh` | Cluster-free regression tests for the driver |
| `src/main.rs` | The workload binary (`firewood-chaos` crate) |
| `entrypoint.sh` | Container entrypoint: restarts, event log, final result |
| `Dockerfile`, `kind.yaml`, `k8s/workload.yaml` | Image, cluster, and workload StatefulSet |
| `k8s/scenarios/*.yaml` | One file per scenario, containing one or more Chaos Mesh schedules |
| `../.github/workflows/chaos-mesh.yaml` | CI: every scenario daily, or chosen scenarios on demand |

## Usage

You need access to Docker with buildx, Bash 4+, `kind`, `kubectl`, `helm`,
`jq` 1.6+, and `envsubst`. From the repository root:

```bash
./chaos/run.sh up                    # kind cluster + Chaos Mesh, about 2 minutes
./chaos/run.sh build                 # build the image and load it into kind
./chaos/run.sh run container-kill    # or: ./chaos/run.sh all
./chaos/run.sh down
```

`./chaos/run.sh help` lists every command, the environment variables that tune
a run, and the files each run writes.

`up` checks the Kubernetes API and node readiness. It skips Helm changes when
the deployed chart version and values match, then waits for the controller
and daemon. The single-node cluster runs one controller and omits the
dashboard and DNS server.

On failure, CI runs `./chaos/run.sh diagnostics` even if cluster setup or
image loading failed. The scenario artifact includes runner disk usage,
Kubernetes state and kind logs under `infrastructure/` when available.

### Reproducing a failure

A failed scenario saves the database and commit log in `data.tar.gz`. To rerun
the recovery checks against that state without Kubernetes, unpack it into
`dir` and run:

```bash
cargo run --release -p firewood-chaos -- \
    --db-dir dir/db --commit-log dir/meta/commits.log --seed <seed> --batches 1
```

To repeat a whole run, rerun the scenario with the same `SEED`, locally or
through the workflow's manual dispatch; CI always uses the default `BATCHES`.
Crash timing is not deterministic, so a repeat replays the same operations but
not the same crash points.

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

The workload, `entrypoint.sh`, and `run.sh` share an exit-code contract:

| Workload exit | Meaning | Result |
| --- | --- | --- |
| `0` | every batch committed and verified | `COMPLETE`; the pod then idles |
| `2` | database `EIO` (allowed only in `io-fault`) | container restarts and recovers |
| `3` | failed check, commit-log error, or unexpected database error | `VIOLATION`; the pod then idles |
| `137` | SIGKILL, including the OOM killer | container restarts and recovers |
| anything else | for example a panic (`101`) | `VIOLATION`; the pod then idles |

Two Firewood behaviors are expected and tolerated:

- **Crashes leak space.** The checker reports space that a crash orphaned.
  Recovered data is still correct, so leaks pass check 1; each run reports the
  database's high watermark instead.
- **An I/O error stops persistence.** After a failed write, every later
  `propose` or `commit` returns an error, the workload exits with code `2`, and
  the next start recovers.

## Scenarios

| Scenario | Fault |
| --- | --- |
| `container-kill` | SIGKILL the container every 20s |
| `oom` | fill the container's memory for 20s of every 30s, until the kernel kills the workload |
| `io-fault` | `EIO` on 1% of database I/O for 10s of every 20s |
| `io-latency-kill` | 2ms latency on 25% of database I/O, plus SIGKILL every 45s |

A pass requires completion, a restart, and evidence of the requested fault.
The driver samples pod terminations and Chaos Mesh child resources every
five seconds into `evidence.jsonl`. `verdict.jq` matches successful injections
to terminations before the last workload start. It allows five seconds for a
container kill acknowledgement. The latency scenario also requires an active
latency injection at the kill. The OOM scenario requires `OOMKilled` during
memory stress. For `io-fault`, the workload must report a database `EIO`
during an injection and exit with code 2. Recorded violations and unexpected exits fail the run even if a later
incarnation completes.

### Adding a scenario

Add a Chaos Mesh `Schedule` to `k8s/scenarios/` and a matching check in
`verdict.jq` with cases in `test-verdict.sh`. Use seconds for durations.
`run.sh all` and CI pick up the scenario by name. Select the workload
with `labelSelectors: {app: firewood-workload}` in namespace `firewood-chaos`, and check each of the following, since Chaos
Mesh defaults can silently stop a scenario from injecting anything:

- **Use `concurrencyPolicy: Allow`.** A PodChaos without a `duration` stays
  active forever, and under `Forbid` it blocks every later run of the schedule.
- **Keep each fault's `duration` shorter than its schedule period**, so
  instances do not overlap.
- **Give each schedule in a scenario a different period.** Schedules with the
  same period fire together, so a latency fault would only ever hit a container
  that is being killed.
- **Keep I/O faults small, and aim them at the database.** 20ms of latency on
  half the database I/O stalls the workload completely. Set
  `volumePath: /data` and `path: /data/db/**`, so faults never touch the
  commit log the checks rely on.
- **Shield a memory stressor** with `oomScoreAdj: -1000`, or the OOM killer may
  kill the stressor instead of the workload.
- **Fire often enough to matter.** A scenario fails unless its fault forces a
  restart, and a default run lasts only a few minutes.

Then run it with `./chaos/run.sh run <name>`. A pass shows the fault forced a
restart; `starts` in the summary shows how many times.

## Invariants

- **One process on `/data` at a time.** Kubernetes does not guarantee that a
  previous incarnation's processes are gone when the next starts. Firewood and
  the workload's checker lock the database file, but other readers, such as the
  inspector pod in `run.sh` or a manual `fwdctl check`, do not. Anything that
  reads or writes `/data` must hold `/data/meta/lock`.
- **Batch generation depends only on the seed and the batch index.** Reading
  database state or any other randomness breaks checks 2 and 3.
- **Workload keys never start with `0xff`,** which keeps every operation away
  from the progress key.
- **Storage never exists without its account.** Every storage write follows a
  write of its account in the same batch, and an account is deleted only with
  its storage, as in real EVM state.

## Validating a change

- `cargo test -p firewood-chaos`
- `./chaos/test-setup.sh` and `./chaos/test-verdict.sh`
- `shellcheck chaos/*.sh` and `actionlint .github/workflows/chaos-mesh.yaml`
- `TIMEOUT_SECS=30 ./chaos/run.sh run container-kill` must fail and leave the
  diagnostic files, and `data.tar.gz` must pass the reproduce command above.
- `./chaos/run.sh all` must pass.

## References

- [Chaos Mesh documentation][chaos-mesh-docs]: `Schedule`, `PodChaos`,
  `StressChaos`, and `IOChaos`
- [kind documentation][kind]

[kind]: https://kind.sigs.k8s.io/
[Chaos Mesh]: https://chaos-mesh.org/
[chaos-mesh-docs]: https://chaos-mesh.org/docs/

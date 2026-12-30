# The `-shm` file: file calls, not a memory map

State: decided in [issue 322](https://github.com/faberline/rsqlite/issues/322).

## The question

A database in WAL mode has an index of the WAL in the file `<db>-shm`. The
reference program `sqlite3` maps this file in memory, and all programs that use
the database share that memory. A memory map needs `unsafe` code in Rust, and
this repo forbids `unsafe` code. Can `rsqlite` share the index without a map?

## The decision

`rsqlite` reads and writes the file with `pread` and `pwrite`
(`std::os::unix::fs::FileExt`). It never maps the file.

- The kernel keeps one copy of a file page in its cache. A shared map of
  another program shows the same copy. So a `pwrite` of `rsqlite` is visible in
  the map of `sqlite3`, and a write into the map is visible to a `pread`.
- The protocol of the index needs an order between some accesses.
  `std::sync::atomic::fence` gives it, and it is safe code.
- A read can come while another program writes. The protocol expects that: the
  header has two copies and a checksum, and a reader that sees a difference
  reads again.

So `unsafe_code = "forbid"` stays, and no dependency is necessary.

## The cost and the limits

- Each access is a system call. A search in the index reads a few blocks, so a
  page that comes from the WAL costs some more system calls than with a map.
- The operating system must have one cache for maps and file calls. macOS and
  Linux have it on a local file system. A network file system does not, and WAL
  mode does not work there in the reference program either.
- On platforms that are not unix, `rsqlite` does not share the index.

## The proof

The documents of the operating systems do not promise all of this, so it was
measured.

macOS, arm64:

- One process mapped a file and one used `pread` and `pwrite`, in both
  directions, 10 seconds each: 0 wrong blocks in 555,000 reads.
- `sqlite3` 3.54.1 made 30,000 commits, and a reader with `pread` read the
  `-shm` file at the same time: 200,405 headers with 0 wrong checksums, and
  4,208,505 page numbers equal to those in the WAL file.

Linux, in `ci`:

- The test `the_module_reads_the_index_while_sqlite3_commits` in
  `src/storage/tests_wal_shm.rs` does the second measurement in each run. It
  stops after 200 headers.

Both systems:

- `tests/it/wal_programs.rs` runs processes of `rsqlite` and of `sqlite3` on
  one database at the same moment: commits, reads, checkpoints, opens, closes
  and kills. A commit that is lost, a part of a transaction or a fault of
  `PRAGMA integrity_check` fails the test.

## The concurrent and recovery tests

- Six independent processes share a local WAL. Three use the rsqlite public
  API, and three use the pinned SQLite program. Each transaction changes two
  account balances, a transaction number, a per-writer marker, and its last
  30 log rows. Every reader checks the exact balances, markers and log rows
  against the transaction history. A second read in the same transaction
  must give the same state. A killed, unacknowledged commit can advance the
  transaction number by one. Every other operation must preserve the exact
  number. The end of the run reconciles every writer and checks both programs.
- The test counts the exit status from each actual SIGKILL. It also counts
  acknowledged commits, recovered commits, reads, checkpoint responses,
  responses with positive backfill counts, and clean closes on each side.
  A checkpoint response can include frames copied earlier. A separate test
  verifies that both sides cannot read a complete uncommitted transaction.
- A test kills SQLite during a commit or a TRUNCATE checkpoint. The commit
  starts after the write transaction has answered, and the test observes the
  WAL grow. The checkpoint starts with committed frames in the WAL, and the
  test observes the main file change. A commit is interrupted when recovery
  shows that it did not take effect. A TRUNCATE checkpoint is interrupted
  when frames are still in the WAL before recovery. The exit status proves
  SIGKILL; the test distinguishes an interrupted operation from a completed
  operation whose answer was not received.
- The storage test stops rsqlite at each recorded write in a chosen operation.
  It tests opening an existing or missing index, rebuilding a damaged index
  after opening, commit, PASSIVE and TRUNCATE checkpoint, leaving WAL mode,
  and close. Each test runs with whole-write failure and partial-write
  failure. The latter writes half the bytes when a write is larger than 8
  bytes. The test keeps open, operation and cleanup counts separate. It
  prevents a cleanup checkpoint from repairing the files before the reference
  program checks the rows. The test also checks the main file separately after
  complete checkpoints. These tests model write failures and process stops.
  Physical loss of power remains untested.

- With LLVM coverage active, each rsqlite child gets its own raw profile
  directory. A clean exit publishes its profiles to the collection directory
  under unique names. A SIGKILL can leave the raw profile incomplete. The
  coverage collector processes the parent and all clean child profiles and
  checks them normally.

## Longer runs

The developer run sets `RSQLITE_WAL_SECONDS=600`. The CI step uses 180
seconds in the existing Linux coverage job, with an eight-minute step limit.
Both runs print the platform and the counts for each program. The CPU model
is recorded separately when the test cannot read it.

### macOS, 2026-12-30

Apple M1 Max, arm64, with 10 logical CPUs available to the test. The run used
SQLite 3.54.1, the current main code at `184ed52`, and the test changes in
this issue. It passed in 600.88 seconds, with zero lost acknowledged commits,
zero mismatched snapshots, and successful integrity checks.

| Checked operation | rsqlite | SQLite |
| --- | ---: | ---: |
| Acknowledged commits | 28,136 | 24,177 |
| Recovered unacknowledged commits | 0 | 8 |
| Reads | 11,091 | 9,531 |
| Checkpoint responses | 11,762 | 9,926 |
| Positive-backfill responses | 5,035 | 4,371 |
| Clean closes | 1,413 | 1,230 |
| SIGKILLs | 3,110 | 2,613 |

In the non-instrumented short run, the SQLite interruption test observed
writes before all 30 commit kills and all 30 TRUNCATE checkpoint kills. All
60 had no acknowledgement, and all met the interruption checks above. The two programs
also passed all six step-by-step uncommitted-transaction cases. Each of the
16 operation and failure-mode combinations in the stepped storage test
passed. The successful controls had these target write counts, with open
and cleanup writes counted separately.

| Operation | Recorded target writes |
| --- | ---: |
| Open with an index | 14 |
| Open without an index | 16 |
| Rebuild after open | 12 |
| Commit | 6 |
| PASSIVE checkpoint | 21 |
| TRUNCATE checkpoint | 30 |
| Leave WAL mode | 23 |
| Close | 22 |

### Linux, 2026-12-30

Ubuntu 26.04.1, x86_64, Intel Xeon Platinum 8573C, with 4 logical CPUs
available to the test. [CI run 52703702778](https://github.com/chrischeng-c4/rsqlite/actions/runs/52703702778)
checked commit `d9bd0769878bc91dcc2b864e9fea1081e66e70f4` with SQLite 3.54.1.
The existing Linux coverage job ran
`cargo test --locked --test it wal_programs -- --nocapture` with `RSQLITE_WAL_SECONDS=180` and an eight-minute step limit.
All six tests passed in 180.17 seconds, with zero lost acknowledged commits,
zero mismatched snapshots, and successful integrity checks.

| Checked operation | rsqlite | SQLite |
| --- | ---: | ---: |
| Acknowledged commits | 28,500 | 27,856 |
| Recovered unacknowledged commits | 0 | 1 |
| Reads | 11,222 | 11,062 |
| Checkpoint responses | 12,257 | 11,666 |
| Positive-backfill responses | 5,679 | 5,819 |
| Clean closes | 1,336 | 1,491 |
| SIGKILLs | 3,230 | 2,985 |

The directed interruption test observed a write before every one of the 30
commit kills and 30 TRUNCATE checkpoint kills. It verified SIGKILL and the
absence of an acknowledgement for all 60. All 60 met the interruption
checks above.

All four CI jobs passed on this commit. The coverage check reported 31,882
of 31,904 lines covered (99.93%), the same measured percentage as the base.
All six coverage checks passed. The tests model process stops and recorded
write failures. Physical power-loss testing remains open.

//! Processes of rsqlite and the pinned SQLite program share one WAL.
//! Every reader checks an exact snapshot against the transactions that the
//! test sent. A kill can interrupt an operation before its acknowledgement.

use crate::reference::{self, TempDir, Val};
use rsqlite::{Database, Error};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MINE: usize = 3;
const USERS: usize = 6;
const ACCOUNTS: usize = 40;
const TOTAL: i64 = ACCOUNTS as i64 * 1000;
const STAMPS: usize = 60;
const KEEP: usize = 30;
const LIMIT: Duration = Duration::from_secs(120);
const USER: &str = "RSQLITE_TEST_WAL_USER";
const DONE: &str = "-- done --";

/// In a child process, run each input line with the public API.
#[test]
fn rsqlite_user() {
    let Ok(path) = std::env::var(USER) else {
        return;
    };
    let mut db = Database::open(Path::new(&path)).unwrap();
    for line in std::io::stdin().lines() {
        let line = line.unwrap();
        if let Some(text) = line.strip_prefix(".print ") {
            println!("\n{text}");
            continue;
        }
        let start = Instant::now();
        let mut wait = Duration::from_millis(1);
        let result = loop {
            match db.query(&line) {
                Err(Error::Busy(_)) if start.elapsed() < LIMIT => {
                    std::thread::sleep(wait);
                    wait = (wait * 2).min(Duration::from_millis(64));
                }
                result => break result,
            }
        };
        match result {
            Ok(result) => {
                for row in result.rows {
                    let values: Vec<String> = row.iter().map(rsqlite::display_value).collect();
                    println!("{}", values.join("|"));
                }
            }
            Err(error) => println!("Error: {line}: {error}"),
        }
    }
}

/// A SIGKILL can interrupt the LLVM runtime while it writes a profile. Give
/// each instrumented rsqlite child a private profile directory. Publish its
/// profiles only after a successful exit, when the runtime has closed them.
struct ChildCoverage {
    scratch: TempDir,
    destination: PathBuf,
}

impl ChildCoverage {
    fn prepare(command: &mut Command) -> Option<Self> {
        let original = std::env::var_os("LLVM_PROFILE_FILE")?;
        if original.is_empty() {
            return None;
        }
        let destination = Path::new(&original)
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let scratch = TempDir::new("wal-child-profile");
        command.env("LLVM_PROFILE_FILE", scratch.file("child-%p-%m.profraw"));
        Some(Self {
            scratch,
            destination,
        })
    }

    fn publish(&self) -> std::io::Result<()> {
        let mut profiles = 0;
        let prefix = self.scratch.path().file_name().unwrap().to_string_lossy();
        for entry in std::fs::read_dir(self.scratch.path())? {
            let entry = entry?;
            let source = entry.path();
            if source.extension().is_none_or(|suffix| suffix != "profraw") {
                continue;
            }
            let name = entry.file_name();
            if entry.metadata()?.len() == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "empty profile after clean exit",
                ));
            }
            let destination = self
                .destination
                .join(format!("rsqlite-wal-{prefix}-{}", name.to_string_lossy()));
            // A collision is a test failure. Never overwrite an existing profile.
            let mut output = File::options()
                .write(true)
                .create_new(true)
                .open(destination)?;
            std::io::copy(&mut File::open(source)?, &mut output)?;
            profiles += 1;
        }
        if profiles == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "missing profile after clean exit",
            ));
        }
        Ok(())
    }
}

struct Program {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<std::io::Result<String>>,
    reader: Option<JoinHandle<()>>,
    coverage: Option<ChildCoverage>,
}

struct Stopped {
    answer: Option<Vec<String>>,
    status: ExitStatus,
}

impl Stopped {
    fn was_killed(&self) -> bool {
        self.status.signal() == Some(nix::libc::SIGKILL)
    }
}

impl Program {
    fn open(user: usize, sqlite3: &Path, path: &Path) -> Program {
        let mut command = if user < MINE {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "wal_programs::rsqlite_user"])
                .args(["--nocapture", "--test-threads=1"])
                .env(USER, path);
            command
        } else {
            let mut command = Command::new(sqlite3);
            command.arg(path);
            command
        };
        let coverage = if user < MINE {
            ChildCoverage::prepare(&mut command)
        } else {
            None
        };
        let (reader, writer) = std::io::pipe().unwrap();
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(writer.try_clone().unwrap())
            .stderr(writer)
            .spawn()
            .unwrap();
        let (sender, output) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut program = Program {
            input: child.stdin.take(),
            child,
            output,
            reader: Some(reader),
            coverage,
        };
        if user >= MINE {
            assert!(program
                .run(&format!(".timeout {}", LIMIT.as_millis()))
                .is_empty());
        } else {
            program.run("");
        }
        program
    }

    fn send(&mut self, sql: &str) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{sql}\n.print {DONE}").unwrap();
        input.flush().unwrap();
    }

    /// Wait for an answer with one deadline for the whole response.
    fn answer(&mut self) -> Option<Vec<String>> {
        let end = Instant::now() + LIMIT;
        let mut lines = Vec::new();
        loop {
            let remaining = end
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| panic!("process {} did not answer", self.child.id()));
            match self.output.recv_timeout(remaining) {
                Ok(line) => {
                    let line = line.unwrap();
                    if line == DONE {
                        return Some(lines);
                    }
                    if !line.is_empty() {
                        lines.push(line);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return None,
                Err(RecvTimeoutError::Timeout) => {
                    panic!("process {} did not answer", self.child.id())
                }
            }
        }
    }

    fn run(&mut self, sql: &str) -> Vec<String> {
        self.send(sql);
        self.answer().expect("the process ended")
    }

    fn close_and_kill(mut self, wait: Duration) -> Stopped {
        self.input = None;
        self.kill(wait)
    }

    /// Only terminate this child. Inspect its actual wait status.
    fn kill(mut self, wait: Duration) -> Stopped {
        std::thread::sleep(wait);
        let status = self.terminate();
        self.finish_coverage(status)
            .expect("publish clean child profile");
        Stopped {
            answer: self.answer(),
            status,
        }
    }

    fn terminate(&mut self) -> ExitStatus {
        if let Some(status) = self.child.try_wait().unwrap() {
            return status;
        }
        self.child.kill().unwrap();
        self.child.wait().unwrap()
    }

    fn finish_coverage(&mut self, status: ExitStatus) -> std::io::Result<()> {
        if let Some(coverage) = self.coverage.take() {
            if status.success() {
                coverage.publish()?;
            }
        }
        Ok(())
    }

    fn close(mut self) {
        self.input = None;
        let end = Instant::now() + LIMIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                self.finish_coverage(status)
                    .expect("publish clean child profile");
                return;
            }
            assert!(
                Instant::now() < end,
                "process {} did not close",
                self.child.id()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        self.input = None;
        // A failed assertion must not leave a process with the database open.
        let status = match self.child.try_wait() {
            Ok(Some(status)) => Ok(status),
            _ => {
                let _ = self.child.kill();
                self.child.wait()
            }
        };
        if let Ok(status) = status {
            if let Err(error) = self.finish_coverage(status) {
                if std::thread::panicking() {
                    eprintln!("cannot publish clean child profile: {error}");
                } else {
                    panic!("cannot publish clean child profile: {error}");
                }
            }
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }

    fn moment(&mut self) -> Duration {
        let limit = [200, 1000, 5000][self.below(3)];
        Duration::from_micros(self.below(limit) as u64)
    }
}

/// One attempt has its own number, including attempts that roll back.
/// Every committed record carries the account deltas of that user's commits
/// up to this one. A reader can thus check the exact accounts at its snapshot.
struct Record {
    attempt: usize,
    from: usize,
    to: usize,
    amount: i64,
    marker: String,
    deltas: [i64; ACCOUNTS],
}

impl Record {
    fn row(&self, user: usize, n: usize) -> String {
        format!(
            "{user}|{n}|{}|{}|{}|{}|{}",
            self.attempt, self.from, self.to, self.amount, self.marker
        )
    }

    fn sql(&self, user: usize, n: usize, commit: bool) -> String {
        let end = if commit { "COMMIT;" } else { "ROLLBACK;" };
        let (from, to, amount, attempt, marker) =
            (self.from, self.to, self.amount, self.attempt, &self.marker);
        format!(
            "BEGIN;
             UPDATE account SET v = v - {amount} WHERE id = {from};
             UPDATE account SET v = v + {amount} WHERE id = {to};
             INSERT INTO log VALUES ({user}, {n}, {attempt}, {from}, {to}, {amount}, '{marker}');
             DELETE FROM log WHERE who = {user} AND n <= {n} - {KEEP};
             UPDATE last SET n = {n} WHERE who = {user};
             UPDATE stamp SET s = '{marker}' WHERE who = {user};
             {end}"
        )
    }
}

struct Pending {
    record: Record,
    commit: bool,
    /// It might have committed just before the kill, without an answer.
    uncertain: bool,
    /// Another reader has already seen this record.
    seen: bool,
}

#[derive(Default)]
struct History {
    committed: Vec<Record>,
    pending: Option<Pending>,
}

impl History {
    fn begin(&mut self, rng: &mut Rng, user: usize, attempt: usize, commit: bool) -> String {
        assert!(self.pending.is_none());
        let from = rng.below(ACCOUNTS);
        let to = rng.below(ACCOUNTS);
        let amount = rng.below(50) as i64;
        let marker = format!("{user}-{attempt}-{}", "s".repeat(1 + rng.below(400)));
        let mut deltas = self
            .committed
            .last()
            .map_or([0; ACCOUNTS], |record| record.deltas);
        deltas[from] -= amount;
        deltas[to] += amount;
        let record = Record {
            attempt,
            from,
            to,
            amount,
            marker,
            deltas,
        };
        let sql = record.sql(user, self.committed.len() + 1, commit);
        self.pending = Some(Pending {
            record,
            commit,
            uncertain: false,
            seen: false,
        });
        sql
    }

    fn finish(&mut self, answered: bool) {
        let pending = self.pending.as_mut().unwrap();
        if pending.commit && !answered {
            pending.uncertain = true;
            return;
        }
        let pending = self.pending.take().unwrap();
        if pending.commit {
            self.committed.push(pending.record);
        } else {
            assert!(!pending.seen, "a rolled-back transaction was visible");
        }
    }

    /// Only a killed, unacknowledged COMMIT can add one to the last number.
    fn reconcile(&mut self, n: usize) -> bool {
        let known = self.committed.len();
        let Some(pending) = self.pending.take() else {
            assert_eq!(n, known, "unexpected transaction number");
            return false;
        };
        assert!(pending.commit && pending.uncertain);
        if n == known + 1 {
            self.committed.push(pending.record);
            true
        } else {
            assert_eq!(n, known, "unexpected transaction after kill");
            assert!(!pending.seen, "a visible commit was lost");
            false
        }
    }

    fn record(&self, n: usize) -> &Record {
        if let Some(record) = self.committed.get(n - 1) {
            return record;
        }
        assert_eq!(n, self.committed.len() + 1, "unexpected transaction number");
        let pending = self.pending.as_ref().expect("no commit was in flight");
        assert!(pending.commit, "a rollback is visible");
        &pending.record
    }

    fn minimum(&self) -> usize {
        self.committed.len()
            + usize::from(self.pending.as_ref().is_some_and(|pending| pending.seen))
    }
}

#[derive(Default)]
struct Model {
    history: [History; USERS],
}

impl Model {
    fn minimum(&self) -> [usize; USERS] {
        self.history.each_ref().map(History::minimum)
    }

    /// Produce the exact rows for the snapshot the database reported.
    fn snapshot(&self, last: [usize; USERS], full: bool) -> Vec<String> {
        let mut balances = [1000_i64; ACCOUNTS];
        for (user, n) in last.into_iter().enumerate() {
            if n > 0 {
                for (balance, delta) in balances.iter_mut().zip(self.history[user].record(n).deltas)
                {
                    *balance += delta;
                }
            }
        }
        let accounts = || {
            balances
                .iter()
                .enumerate()
                .map(|(id, v)| format!("{id}|{v}"))
        };
        let sums = format!("{TOTAL}|{ACCOUNTS}");
        let mut rows = vec![sums.clone()];
        rows.extend(accounts());
        rows.extend(
            last.iter()
                .enumerate()
                .map(|(user, n)| format!("{user}|{n}")),
        );
        for id in 0..STAMPS {
            let user = id % USERS;
            let n = last[user];
            let marker = if n == 0 {
                "x"
            } else {
                &self.history[user].record(n).marker
            };
            rows.push(format!("{id}|{user}|{marker}"));
        }
        for (user, n) in last.into_iter().enumerate() {
            for seq in n.saturating_sub(KEEP).saturating_add(1)..=n {
                rows.push(self.history[user].record(seq).row(user, seq));
            }
        }
        rows.extend(accounts());
        rows.push(sums);
        if full {
            rows.push("ok".into());
        }
        rows
    }

    fn verify(&mut self, lines: &[String], minimum: [usize; USERS], full: bool, name: &str) {
        let last = last_numbers(&lines[1 + ACCOUNTS..1 + ACCOUNTS + USERS]);
        for (user, n) in last.into_iter().enumerate() {
            assert!(
                n >= minimum[user],
                "{name}: user {user} lost {}",
                minimum[user]
            );
        }
        let want = self.snapshot(last, full);
        assert_eq!(lines.len(), want.len(), "{name}: wrong number of rows");
        for (index, (actual, expected)) in lines.iter().zip(&want).enumerate() {
            assert_eq!(actual, expected, "{name}: row {index}");
        }
        for (user, n) in last.into_iter().enumerate() {
            let history = &mut self.history[user];
            if n > history.committed.len() {
                history.pending.as_mut().unwrap().seen = true;
            }
        }
    }
}

fn numbers(line: &str) -> Vec<i64> {
    line.split('|')
        .map(|text| text.parse().unwrap_or_else(|_| panic!("{line}")))
        .collect()
}

fn last_numbers(lines: &[String]) -> [usize; USERS] {
    assert_eq!(lines.len(), USERS);
    std::array::from_fn(|user| {
        let row = numbers(&lines[user]);
        assert_eq!(row.len(), 2);
        assert_eq!(row[0], user as i64);
        usize::try_from(row[1]).unwrap()
    })
}

#[derive(Default)]
struct Counts {
    commits: [AtomicU64; 2],
    recovered: [AtomicU64; 2],
    reads: [AtomicU64; 2],
    checkpoints: [AtomicU64; 2],
    positive_backfill: [AtomicU64; 2],
    closes: [AtomicU64; 2],
    kills: [AtomicU64; 2],
}

struct Shared {
    path: PathBuf,
    sqlite3: PathBuf,
    model: Mutex<Model>,
    counts: Counts,
    cancelled: AtomicBool,
}

impl Shared {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            sqlite3: reference::program(),
            model: Mutex::default(),
            counts: Counts::default(),
            cancelled: AtomicBool::new(false),
        }
    }

    fn count(counts: &[AtomicU64; 2], user: usize) {
        counts[usize::from(user >= MINE)].fetch_add(1, SeqCst);
    }

    fn reconcile(&self, user: usize, n: usize) {
        if self.model.lock().unwrap().history[user].reconcile(n) {
            Self::count(&self.counts.recovered, user);
        }
    }

    fn checkpoint(&self, user: usize, answer: &[String], name: &str) {
        assert_eq!(answer.len(), 1, "{name}: {answer:?}");
        let row = numbers(&answer[0]);
        assert!(
            matches!(row.as_slice(), [1, -1, -1])
                || matches!(row.as_slice(), [0 | 1, log, done] if *done >= 0 && done <= log),
            "{name}: {row:?}"
        );
        Self::count(&self.counts.checkpoints, user);
        if row[2] > 0 {
            Self::count(&self.counts.positive_backfill, user);
        }
    }

    fn read(&self, program: &mut Program, full: bool, name: &str) {
        let minimum = self.model.lock().unwrap().minimum();
        let check = if full {
            "PRAGMA integrity_check;\n"
        } else {
            ""
        };
        let lines = program.run(&format!(
            "BEGIN;
             SELECT sum(v), count(*) FROM account;
             SELECT id, v FROM account ORDER BY id;
             SELECT who, n FROM last ORDER BY who;
             SELECT id, who, s FROM stamp ORDER BY id;
             SELECT who, n, attempt, src, dst, amount, pad FROM log ORDER BY who, n;
             SELECT id, v FROM account ORDER BY id;
             SELECT sum(v), count(*) FROM account;
             {check}COMMIT;"
        ));
        self.model
            .lock()
            .unwrap()
            .verify(&lines, minimum, full, name);
    }

    fn finish(
        &self,
        user: usize,
        transaction: bool,
        commit: bool,
        answer: Option<Vec<String>>,
        name: &str,
    ) {
        if transaction {
            if let Some(answer) = &answer {
                assert!(answer.is_empty(), "{name}: {answer:?}");
                if commit {
                    Self::count(&self.counts.commits, user);
                }
            }
            self.model.lock().unwrap().history[user].finish(answer.is_some());
        } else if let Some(answer) = &answer {
            self.checkpoint(user, answer, name);
        }
    }

    fn user(&self, user: usize, seed: u64, end: Instant) {
        let mut rng = Rng(seed);
        let mut attempt = 0;
        while Instant::now() < end && !self.cancelled.load(SeqCst) {
            let mut program = Program::open(user, &self.sqlite3, &self.path);
            let seen = program.run(&format!("SELECT n FROM last WHERE who = {user};"));
            assert_eq!(seen.len(), 1);
            self.reconcile(user, seen[0].parse().unwrap());
            let steps = rng.below(25);
            for step in 0..=steps {
                if self.cancelled.load(SeqCst) {
                    break;
                }
                std::thread::sleep(rng.moment());
                let stops = step == steps && rng.below(3) > 0;
                let name = format!("user {user}, attempt {attempt}, seed {seed}");
                let (sql, transaction, commit) = match rng.below(10) {
                    action @ 0..=5 => {
                        attempt += 1;
                        let commit = action < 5;
                        let sql = self.model.lock().unwrap().history[user]
                            .begin(&mut rng, user, attempt, commit);
                        (sql, true, commit)
                    }
                    6 | 7 if !stops => {
                        self.read(&mut program, user >= MINE && step % 8 == 0, &name);
                        Self::count(&self.counts.reads, user);
                        if step == steps {
                            program.close();
                            Self::count(&self.counts.closes, user);
                            break;
                        }
                        continue;
                    }
                    _ => {
                        let modes = ["PASSIVE", "FULL", "RESTART", "TRUNCATE"];
                        (
                            format!("PRAGMA wal_checkpoint({});", modes[rng.below(4)]),
                            false,
                            false,
                        )
                    }
                };
                program.send(&sql);
                if stops {
                    let stopped = program.kill(rng.moment());
                    assert!(stopped.was_killed(), "{name}: {}", stopped.status);
                    Self::count(&self.counts.kills, user);
                    self.finish(user, transaction, commit, stopped.answer, &name);
                    break;
                }
                let answer = program.answer().unwrap_or_else(|| panic!("{name}: no end"));
                self.finish(user, transaction, commit, Some(answer), &name);
                if step == steps {
                    if rng.below(2) == 0 {
                        program.close();
                        Self::count(&self.counts.closes, user);
                    } else {
                        let stopped = program.close_and_kill(rng.moment());
                        if stopped.was_killed() {
                            Self::count(&self.counts.kills, user);
                        } else {
                            assert!(stopped.status.success(), "{}", stopped.status);
                            Self::count(&self.counts.closes, user);
                        }
                    }
                    break;
                }
            }
        }
    }
}

fn cpu() -> String {
    let info = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let name = info.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        matches!(key.trim(), "model name" | "Hardware").then(|| value.trim().to_string())
    });
    let sysctl = || {
        let out = Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let name = name
        .or_else(sysctl)
        .unwrap_or_else(|| "CPU model unavailable".into());
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    format!("{os} {arch}, {name}, {cpus} CPUs")
}

fn seed(path: &Path) {
    reference::exec(
        path,
        &format!(
            "PRAGMA page_size = 512;
             PRAGMA journal_mode = wal;
             CREATE TABLE account(id INTEGER PRIMARY KEY, v INT);
             CREATE TABLE last(who INTEGER PRIMARY KEY, n INT);
             CREATE TABLE log(who INT, n INT, attempt INT, src INT, dst INT, amount INT,
                              pad TEXT, UNIQUE (who, n));
             CREATE TABLE stamp(id INTEGER PRIMARY KEY, who INT, s TEXT);
             WITH RECURSIVE k(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM k WHERE i < 99)
             INSERT INTO account SELECT i, 1000 FROM k WHERE i < {ACCOUNTS};
             WITH RECURSIVE k(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM k WHERE i < 99)
             INSERT INTO last SELECT i, 0 FROM k WHERE i < {USERS};
             WITH RECURSIVE k(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM k WHERE i < 99)
             INSERT INTO stamp SELECT i, i % {USERS}, 'x' FROM k WHERE i < {STAMPS};"
        ),
    )
    .unwrap();
}

#[test]
fn a_balanced_but_wrong_transfer_is_rejected() {
    let dir = TempDir::new("wal-model-negative");
    let path = dir.file("a.db");
    seed(&path);
    let shared = Shared::new(path.clone());
    let mut program = Program::open(MINE, &shared.sqlite3, &path);
    shared.read(&mut program, true, "valid initial state");
    assert!(program.run(
        "UPDATE account SET v = v + 5 WHERE id = 0;\nUPDATE account SET v = v - 5 WHERE id = 1;",
    ).is_empty());
    let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        shared.read(&mut program, true, "wrong transfer");
    }));
    program.close();
    let failure = rejected.expect_err("wrong balances went undetected");
    let message = failure.downcast_ref::<String>().expect("assertion message");
    assert!(message.contains("wrong transfer: row 1"), "{message}");
}

#[test]
fn only_killed_unacknowledged_commits_can_change_the_last_number() {
    let mut rng = Rng(17);
    let mut history = History::default();
    history.begin(&mut rng, 0, 1, false);
    history.finish(false);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| history.reconcile(1))).is_err()
    );

    let mut history = History::default();
    history.begin(&mut rng, 0, 2, true);
    history.finish(false);
    assert!(history.reconcile(1));
    assert_eq!(history.committed.len(), 1);
    assert_eq!(history.committed[0].attempt, 2);

    history.begin(&mut rng, 0, 3, true);
    history.pending.as_mut().unwrap().seen = true;
    history.finish(false);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| history.reconcile(1))).is_err()
    );

    let mut history = History::default();
    history.begin(&mut rng, 0, 4, true);
    history.finish(false);
    assert!(!history.reconcile(0));
}

#[test]
fn processes_of_both_programs_lose_no_commit_and_see_no_part_of_one() {
    let seconds = std::env::var("RSQLITE_WAL_SECONDS").map_or(6, |text| text.parse().unwrap());
    let dir = TempDir::new("wal-programs");
    let path = dir.file("a.db");
    seed(&path);
    let shared = Shared::new(path.clone());
    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    std::thread::scope(|scope| {
        let users: Vec<_> = (0..USERS)
            .map(|user| {
                let shared = &shared;
                let seed = (user as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ seconds;
                scope.spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        shared.user(user, seed, end);
                    }));
                    if let Err(error) = result {
                        shared.cancelled.store(true, SeqCst);
                        std::panic::resume_unwind(error);
                    }
                })
            })
            .collect();
        while !users.iter().all(|user| user.is_finished()) {
            if Instant::now() >= end + 2 * LIMIT {
                shared.cancelled.store(true, SeqCst);
                panic!("a process does not end");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        for user in users {
            user.join().unwrap();
        }
    });

    // Resolve the last killed operation of every user, even if there was no
    // later restart of that user. All subsequent snapshots must match exactly.
    let mut program = Program::open(0, &shared.sqlite3, &path);
    let last = last_numbers(&program.run("SELECT who, n FROM last ORDER BY who;"));
    for (user, n) in last.into_iter().enumerate() {
        shared.reconcile(user, n);
    }
    shared.read(&mut program, false, "the end");
    program.close();
    assert!(!dir.file("a.db-wal").exists());
    let mut program = Program::open(MINE, &shared.sqlite3, &path);
    shared.read(&mut program, true, "the end, sqlite3");
    program.close();
    assert_eq!(
        reference::query(&path, "PRAGMA integrity_check;").unwrap(),
        [[Val::Text("ok".into())]]
    );

    let count = |counts: &[AtomicU64; 2]| counts.each_ref().map(|count| count.load(SeqCst));
    let c = &shared.counts;
    println!(
        "{}: {} s; [rsqlite, sqlite3]: acknowledged commits {:?}, recovered commits {:?}, \
         reads {:?}, checkpoints {:?}, positive-backfill responses {:?}, closes {:?}, SIGKILLs {:?}",
        cpu(), start.elapsed().as_secs(), count(&c.commits), count(&c.recovered), count(&c.reads),
        count(&c.checkpoints), count(&c.positive_backfill), count(&c.closes), count(&c.kills),
    );
    for (name, counts) in [
        ("commits", &c.commits),
        ("reads", &c.reads),
        ("positive-backfill responses", &c.positive_backfill),
        ("closes", &c.closes),
        ("kills", &c.kills),
    ] {
        assert!(
            count(counts).iter().all(|value| *value > 0),
            "{name}: {:?}",
            count(counts)
        );
    }
}

/// A complete but uncommitted change cannot be visible to another program.
/// Pause after every write has answered, before sending an end of transaction.
#[test]
fn neither_program_reads_the_uncommitted_rows_of_the_other() {
    const OLD: [&str; 3] = ["1|100|0", "2|100|0", "0"];
    const NEW: [&str; 3] = ["1|75|1", "2|125|1", "1"];
    let state = "SELECT id, v, tx FROM t ORDER BY id;\nSELECT count(*) FROM log;";
    for writer_id in [0, MINE] {
        let reader_id = if writer_id == 0 { MINE } else { 0 };
        for end in ["COMMIT", "ROLLBACK", "kill"] {
            let dir = TempDir::new("wal-uncommitted");
            let path = dir.file("a.db");
            reference::exec(
                &path,
                "PRAGMA journal_mode = wal;
                 CREATE TABLE t(id INTEGER PRIMARY KEY, v INT, tx INT);
                 CREATE TABLE log(tx INT PRIMARY KEY);
                 INSERT INTO t VALUES (1,100,0),(2,100,0);",
            )
            .unwrap();
            let sqlite3 = reference::program();
            let mut writer = Program::open(writer_id, &sqlite3, &path);
            let mut reader = Program::open(reader_id, &sqlite3, &path);
            assert_eq!(reader.run(state), OLD);
            assert!(writer.run(
                "BEGIN;\nUPDATE t SET v = 75, tx = 1 WHERE id = 1;\nUPDATE t SET v = 125, tx = 1 WHERE id = 2;\nINSERT INTO log VALUES (1);"
            ).is_empty());
            assert_eq!(writer.run(state), NEW);
            // The reader opens a new snapshot after all uncommitted writes.
            assert_eq!(reader.run(&format!("BEGIN;\n{state}")), OLD);
            if end == "kill" {
                let stopped = writer.kill(Duration::ZERO);
                assert!(stopped.was_killed());
            } else {
                assert!(writer.run(&format!("{end};")).is_empty());
                writer.close();
            }
            assert_eq!(reader.run(state), OLD);
            assert!(reader.run("COMMIT;").is_empty());
            let want = if end == "COMMIT" { NEW } else { OLD };
            assert_eq!(reader.run(state), want);
            reader.close();
            let rows = reference::query(&path, "PRAGMA integrity_check;").unwrap();
            assert_eq!(rows, [[Val::Text("ok".into())]]);
        }
    }
}

/// Look for an observed write, separately from the answer of the program.
fn observe(mut changed: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_millis(20);
    loop {
        if changed() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::yield_now();
    }
}

#[test]
fn rsqlite_has_all_commits_after_a_kill_of_sqlite3() {
    const ROWS: i64 = 4000;
    let dir = TempDir::new("wal-kills");
    let path = dir.file("a.db");
    let wal = dir.file("a.db-wal");
    reference::exec(
        &path,
        &format!(
            "PRAGMA page_size = 512;
             PRAGMA journal_mode = wal;
             CREATE TABLE t(id INTEGER PRIMARY KEY, n INT, pad TEXT);
             WITH RECURSIVE k(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM k WHERE i < {ROWS})
             INSERT INTO t SELECT i, 0, printf('%0200d', i) FROM k;"
        ),
    )
    .unwrap();
    let sqlite3 = reference::program();
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let mut known = 0;
    let mut active = [0; 2];
    let mut early_after_write = [0; 2];
    let mut interrupted = [0; 2];
    let mut completed_without_ack = [0; 2];
    for round in 0..60 {
        let checkpoint = round % 2 == 1;
        let kind = usize::from(checkpoint);
        let mut other = Program::open(MINE, &sqlite3, &path);
        assert_eq!(
            other.run("PRAGMA wal_autocheckpoint = 0;\nPRAGMA wal_checkpoint(TRUNCATE);"),
            ["0", "0|0|0"]
        );
        let update = format!(
            "PRAGMA cache_size = -100000;\nBEGIN IMMEDIATE;\nUPDATE t SET n = {};",
            known + 1
        );
        assert!(other.run(&update).is_empty());
        let size = || std::fs::metadata(&wal).unwrap().len();
        assert_eq!(size(), 0, "the transaction has not written the WAL yet");
        let observed = if checkpoint {
            assert!(other.run("COMMIT;").is_empty());
            known += 1;
            assert!(size() > 32, "checkpoint needs uncheckpointed frames");
            let main = File::open(&path).unwrap();
            let mut before = vec![0; 32_768];
            main.read_exact_at(&mut before, 0).unwrap();
            let mut now = before.clone();
            other.send("PRAGMA wal_checkpoint(TRUNCATE);");
            observe(|| {
                main.read_exact_at(&mut now, 0).unwrap();
                now != before
            })
        } else {
            other.send("COMMIT;");
            observe(|| size() > 32)
        };
        active[kind] += u32::from(observed);
        let stopped = other.kill(Duration::from_micros(rng.below(100) as u64));
        assert!(stopped.was_killed(), "round {round}: {}", stopped.status);
        let done = stopped.answer.is_some();
        // Check the file before opening it for recovery. TRUNCATE has not
        // completed when frames still remain in the WAL.
        let wal_after_kill = size();
        if let Some(answer) = stopped.answer {
            if checkpoint {
                assert_eq!(answer, ["0|0|0"]);
            } else {
                assert!(answer.is_empty(), "{answer:?}");
            }
        }
        early_after_write[kind] += u32::from(observed && !done);

        let mut db = Database::open(&path).unwrap();
        let sql = "SELECT min(n), max(n), count(*), count(DISTINCT pad) FROM t";
        let rows = db.query(sql).unwrap().rows;
        let row: Vec<String> = rows[0].iter().map(rsqlite::display_value).collect();
        let seen = numbers(&row.join("|"));
        let n = seen[0];
        assert_eq!(seen, [n, n, ROWS, ROWS], "round {round}");
        let least = known + i64::from(done && !checkpoint);
        let most = known + i64::from(!checkpoint);
        assert!((least..=most).contains(&n), "round {round}: {n}, {known}");
        if observed && !done {
            let was_interrupted = if checkpoint {
                wal_after_kill > 32
            } else {
                n == known
            };
            if was_interrupted {
                interrupted[kind] += 1;
            } else {
                completed_without_ack[kind] += 1;
            }
        }
        known = n;
        drop(db);
        let rows = reference::query(&path, "PRAGMA integrity_check; SELECT max(n) FROM t;");
        assert_eq!(
            rows.unwrap(),
            [vec![Val::Text("ok".into())], vec![Val::Int(n)]],
            "round {round}"
        );
    }
    println!(
        "sqlite3 SIGKILLs [commit, checkpoint]: [30, 30], observed writes {active:?}, \
         observed write before kill without acknowledgement {early_after_write:?}, \
         interrupted operations {interrupted:?}, completed without acknowledgement {completed_without_ack:?}"
    );
    assert!(active.iter().all(|count| *count > 0));
    assert!(early_after_write.iter().all(|count| *count > 0));
    assert!(
        interrupted.iter().all(|count| *count > 0),
        "{interrupted:?}"
    );
}

//! The file locks between connections and between programs: the errors of
//! a busy database, and files that stay correct.

use crate::reference::{self, Sqlite3, TempDir, Val};
use rsqlite::Database;

#[test]
fn a_commit_waits_for_the_readers() {
    let dir = TempDir::new("lock-commit-busy");
    let path = dir.file("a.db");
    let mut reader = Database::open(&path).unwrap();
    reader.query("CREATE TABLE t(a)").unwrap();
    let mut writer = Database::open(&path).unwrap();

    // The reader keeps SHARED until the end of its transaction.
    reader.query("BEGIN").unwrap();
    reader.query("SELECT * FROM t").unwrap();

    // A statement without BEGIN: the change goes away.
    let err = writer.query("INSERT INTO t VALUES (1)").unwrap_err();
    assert_eq!(err.to_string(), "database is locked");

    // A transaction of BEGIN stays, and COMMIT can run again.
    writer.query("BEGIN").unwrap();
    writer.query("INSERT INTO t VALUES (2)").unwrap();
    let err = writer.query("COMMIT").unwrap_err();
    assert_eq!(err.to_string(), "database is locked");
    reader.query("COMMIT").unwrap();
    writer.query("COMMIT").unwrap();

    let rows = reader.query("SELECT a FROM t").unwrap();
    assert_eq!(format!("{:?}", rows.rows), "[[Integer(2)]]");
}

#[cfg(unix)]
#[test]
fn a_busy_commit_stops_new_readers_of_the_same_process() {
    let dir = TempDir::new("lock-pending-same-process");
    let path = dir.file("a.db");
    let mut reader1 = Database::open(&path).unwrap();
    reader1.query("CREATE TABLE t(a)").unwrap();
    let mut reader2 = Database::open(&path).unwrap();
    let mut writer = Database::open(&path).unwrap();

    reader1.query("BEGIN").unwrap();
    reader1.query("SELECT * FROM t").unwrap();

    writer.query("BEGIN").unwrap();
    writer.query("INSERT INTO t VALUES (2)").unwrap();
    let err = writer.query("COMMIT").unwrap_err();
    assert_eq!(err.to_string(), "database is locked");

    // A new reader of the same process is stopped.
    let err = reader2.query("SELECT * FROM t").unwrap_err();
    assert_eq!(err.to_string(), "database is locked");

    // A second busy COMMIT keeps the pending lock.
    let err = writer.query("COMMIT").unwrap_err();
    assert_eq!(err.to_string(), "database is locked");
    let err = reader2.query("SELECT * FROM t").unwrap_err();
    assert_eq!(err.to_string(), "database is locked");

    // The first reader can finish, and then COMMIT succeeds.
    assert!(reader1.query("SELECT * FROM t").unwrap().rows.is_empty());
    reader1.query("COMMIT").unwrap();
    writer.query("COMMIT").unwrap();

    let rows = reader2.query("SELECT a FROM t").unwrap();
    assert_eq!(format!("{:?}", rows.rows), "[[Integer(2)]]");
}

#[cfg(unix)]
#[test]
fn a_rollback_after_a_busy_commit_lets_readers_of_the_same_process_start() {
    let dir = TempDir::new("lock-pending-same-rollback");
    let path = dir.file("a.db");
    let mut reader1 = Database::open(&path).unwrap();
    reader1.query("CREATE TABLE t(a)").unwrap();
    let mut reader2 = Database::open(&path).unwrap();
    let mut writer = Database::open(&path).unwrap();

    reader1.query("BEGIN").unwrap();
    reader1.query("SELECT * FROM t").unwrap();
    writer.query("BEGIN").unwrap();
    writer.query("INSERT INTO t VALUES (2)").unwrap();
    let err = writer.query("COMMIT").unwrap_err();
    assert_eq!(err.to_string(), "database is locked");
    let err = reader2.query("SELECT * FROM t").unwrap_err();
    assert_eq!(err.to_string(), "database is locked");

    writer.query("ROLLBACK").unwrap();
    assert!(reader2.query("SELECT * FROM t").unwrap().rows.is_empty());
    reader1.query("COMMIT").unwrap();
}

#[cfg(unix)]
#[test]
fn a_wal_database_that_sqlite3_has_open_is_read_and_written() {
    let dir = TempDir::new("lock-wal-shm");
    let db = dir.file("a.db");
    reference::exec(
        &db,
        "PRAGMA journal_mode = wal; CREATE TABLE t(a); INSERT INTO t VALUES (1);",
    )
    .unwrap();

    // sqlite3 reads: it has the WAL open until it closes.
    let mut other = Sqlite3::open(&db);
    assert_eq!(other.run("SELECT count(*) FROM t;"), "1\n");
    let mut mine = Database::open(&db).unwrap();
    let rows = mine.query("SELECT count(*) FROM t").unwrap().rows;
    assert_eq!(format!("{rows:?}"), "[[Integer(1)]]");
    mine.query("INSERT INTO t VALUES (2)").unwrap();
    assert_eq!(other.run("SELECT count(*) FROM t;"), "2\n");
    drop(other);

    // rsqlite has a transaction: sqlite3 opens the WAL and reads the state
    // before it, and it cannot write.
    mine.query("BEGIN").unwrap();
    mine.query("INSERT INTO t VALUES (3)").unwrap();
    let mut other = Sqlite3::open(&db);
    assert_eq!(other.run("SELECT count(*) FROM t;"), "2\n");
    let out = other.run("INSERT INTO t VALUES (4);");
    assert!(out.contains("database is locked"), "{out}");
    mine.query("COMMIT").unwrap();
    assert_eq!(other.run("SELECT count(*) FROM t;"), "3\n");
    assert_eq!(other.run("PRAGMA integrity_check;"), "ok\n");
    drop((other, mine));

    let rows = reference::query(&db, "SELECT a FROM t ORDER BY a").unwrap();
    let want = [1, 2, 3].map(|a| vec![Val::Int(a)]);
    assert_eq!(rows, want);
}

#[cfg(unix)]
#[test]
fn a_close_in_another_thread_does_not_drop_a_lock() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = TempDir::new("lock-close");
    let db = dir.file("a.db");
    reference::exec(&db, "CREATE TABLE t(a); INSERT INTO t VALUES (1);").unwrap();
    let mut other = Sqlite3::open(&db);
    let stop = AtomicBool::new(false);
    let free = std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    drop(Database::open(&db).unwrap());
                }
            });
        }
        let mut free = 0;
        for _ in 0..1500 {
            let mut mine = Database::open(&db).unwrap();
            mine.query("BEGIN; SELECT a FROM t").unwrap();
            // The SHARED lock of the transaction stops this.
            let out = other.run("BEGIN EXCLUSIVE; ROLLBACK;");
            free += u32::from(!out.contains("database is locked"));
        }
        stop.store(true, Ordering::Relaxed);
        free
    });
    assert_eq!(free, 0, "the lock was gone");
}

#[cfg(unix)]
const FD_CASE: &str = "RSQLITE_TEST_DESCRIPTOR_CASE";

#[cfg(unix)]
fn descriptor_directory() -> Option<&'static str> {
    if cfg!(target_os = "linux") {
        Some("/proc/self/fd")
    } else if cfg!(target_os = "macos") {
        Some("/dev/fd")
    } else {
        ["/proc/self/fd", "/dev/fd"]
            .into_iter()
            .find(|path| std::fs::read_dir(path).is_ok())
    }
}

#[cfg(unix)]
fn assert_writer_blocked(other: &mut Sqlite3, wal: bool) {
    let out = if wal {
        other.run("INSERT INTO t VALUES (99);")
    } else {
        other.run("BEGIN EXCLUSIVE; ROLLBACK;")
    };
    assert!(out.contains("database is locked"), "{out}");
}

/// The parent starts this test by itself, with a low descriptor limit, so
/// other tests running at the same time cannot affect the count.
#[cfg(unix)]
#[test]
fn descriptor_churn_child() {
    use rsqlite::Value;
    use std::os::unix::fs::PermissionsExt;
    let Ok(mode) = std::env::var(FD_CASE) else {
        return;
    };
    let wal = mode == "wal";
    let readonly = mode == "readonly";
    assert!(wal || readonly || mode == "delete");
    let journal_mode = if wal { "wal" } else { "delete" };
    let dir = TempDir::new("descriptor-churn");
    let path = dir.file("a.db");
    reference::exec(
        &path,
        &format!(
            "PRAGMA journal_mode = {journal_mode}; CREATE TABLE t(a); INSERT INTO t VALUES (1);"
        ),
    )
    .unwrap();
    if readonly {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
        {
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied),
            Ok(_) => println!(
                "mode 0444 still permits writes for this user; the unit test a_read_only_descriptor_is_reused_with_a_low_limit exercises actual read-only descriptors"
            ),
        }
    }
    let descriptor_directory = descriptor_directory();
    let live_descriptors = || -> std::io::Result<usize> {
        // The directory descriptor itself is counted in every measurement.
        match descriptor_directory {
            Some(path) => Ok(std::fs::read_dir(path)?.count()),
            None => Ok(0),
        }
    };
    let before = live_descriptors().unwrap();
    let mut other = if readonly {
        None
    } else {
        Some(Sqlite3::open(&path))
    };
    let mut held = Database::open(&path).unwrap();
    held.query("BEGIN").unwrap();
    if wal {
        held.query("INSERT INTO t VALUES (2)").unwrap();
    } else {
        held.query("SELECT a FROM t").unwrap();
    }
    if let Some(other) = &mut other {
        assert_writer_blocked(other, wal);
    }
    let holding = live_descriptors().unwrap();
    let mut peak = holding;
    let mut after_drop_peak = holding;
    for cycle in 1..=2000 {
        let mut again = Database::open(&path).unwrap_or_else(|error| {
            panic!("{mode}: open {cycle}, before {before}, peak {peak}: {error}")
        });
        let rows = again.query("SELECT a FROM t ORDER BY a").unwrap().rows;
        assert_eq!(rows, [[Value::Integer(1)]], "{mode}: read {cycle}");
        peak = peak.max(live_descriptors().unwrap_or_else(|error| {
            panic!("{mode}: count after open {cycle}, previous peak {peak}: {error}")
        }));
        drop(again);
        after_drop_peak = after_drop_peak.max(live_descriptors().unwrap_or_else(|error| {
            panic!("{mode}: count after close {cycle}, previous peak {peak}: {error}")
        }));
        if cycle % 500 == 0 {
            if let Some(other) = &mut other {
                assert_writer_blocked(other, wal);
            }
        }
    }
    if readonly {
        // The old handle still has its read-only descriptor and SHARED lock.
        // The new permission must let a later handle enter a write transaction.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut writer = Database::open(&path).unwrap();
        writer.query("BEGIN; INSERT INTO t VALUES (2)").unwrap();
        writer.query("ROLLBACK").unwrap();
        drop(writer);
        other = Some(Sqlite3::open(&path));
    }
    let mut other = other.unwrap();
    assert_writer_blocked(&mut other, wal);
    held.query("ROLLBACK").unwrap();
    drop(held);
    assert_eq!(other.run("INSERT INTO t VALUES (3);"), "");
    assert_eq!(other.run("SELECT a FROM t ORDER BY a;"), "1\n3\n");
    assert_eq!(other.run("PRAGMA integrity_check;"), "ok\n");
    drop(other);
    let after = live_descriptors().unwrap();
    if descriptor_directory.is_some() {
        println!(
            "{mode}: 2000 opens and closes; before {before}, holding {holding}, peak {peak}, after-drop peak {after_drop_peak}, final {after}"
        );
        assert!(peak <= 64, "{mode}: too many live descriptors, {peak}");
        assert!(
            after_drop_peak <= holding + 4,
            "{mode}: descriptors accumulate after close, {after_drop_peak}"
        );
        assert_eq!(
            after, before,
            "{mode}: descriptors remain after the last handle"
        );
    } else {
        println!("{mode}: 2000 opens and closes with the descriptor limit; descriptor counts unavailable on this system");
    }
}

#[cfg(unix)]
fn check_descriptor_churn(mode: &str) {
    let output = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "ulimit -n 256 || exit 1; exec \"$@\"",
            "descriptor-child",
        ])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "locks::descriptor_churn_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(FD_CASE, mode)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{mode}: {stdout}\n{stderr}");
    println!("{stdout}");
}

#[cfg(unix)]
#[test]
fn rollback_repeated_opens_keep_descriptors_bounded() {
    check_descriptor_churn("delete");
}

#[cfg(unix)]
#[test]
fn wal_repeated_opens_keep_descriptors_bounded() {
    check_descriptor_churn("wal");
}

#[cfg(unix)]
#[test]
fn read_only_repeated_opens_keep_descriptors_bounded() {
    check_descriptor_churn("readonly");
}

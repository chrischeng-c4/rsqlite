//! The file locks on unix: the lock levels of the handles of one process,
//! and the locks of another process. A child process holds the other
//! locks: the test binary runs [`lock_holder`] again, with the locks in an
//! environment variable. The child tells when it holds the locks, and it
//! keeps them until its standard input closes. No test waits for a time.

use super::file::{FileStorage, Storage};
use super::level::Level;
use super::lock::{Locked, ShmByte, PENDING_BYTE, RESERVED_BYTE, SHARED_FIRST, SHARED_SIZE};
use super::pager::Pager;
use crate::db::Database;
use crate::error::Error;
use crate::reference::TempDir;
use nix::fcntl::{fcntl, FcntlArg};
use nix::libc;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};

/// The environment variable that tells [`lock_holder`] which locks to hold:
/// the path, then `r` or `w` with the start and the length of each lock,
/// all separated by `|`.
const HOLDER: &str = "RSQLITE_TEST_LOCK_HOLDER";
/// The line that the child writes when it holds the locks.
const READY: &str = "lock-holder-ready";

/// In the child process: hold the locks of [`HOLDER`] until the standard
/// input closes. In a normal test run it does nothing.
#[test]
fn lock_holder() {
    let Ok(spec) = std::env::var(HOLDER) else {
        return;
    };
    let parts: Vec<&str> = spec.split('|').collect();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(parts[0])
        .unwrap();
    for lock in parts[1..].chunks(3) {
        let kind = if lock[0] == "w" {
            libc::F_WRLCK
        } else {
            libc::F_RDLCK
        };
        let start: i64 = lock[1].parse().unwrap();
        let len: i64 = lock[2].parse().unwrap();
        #[allow(clippy::unnecessary_cast)]
        let flock = libc::flock {
            l_type: kind as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
            l_start: start as libc::off_t,
            l_len: len as libc::off_t,
            l_pid: 0,
        };
        fcntl(&file, FcntlArg::F_SETLK(&flock)).unwrap();
    }
    println!("{READY}");
    let mut rest = String::new();
    std::io::stdin().read_to_string(&mut rest).unwrap();
}

/// A child process that holds locks on a file.
struct Holder {
    child: Child,
    out: BufReader<ChildStdout>,
}

impl Holder {
    /// Start a child that holds `locks`: (`'r'` or `'w'`, start, length).
    /// It returns when the child holds them.
    fn new(path: &Path, locks: &[(char, i64, i64)]) -> Holder {
        let mut spec = path.display().to_string();
        for (kind, start, len) in locks {
            spec.push_str(&format!("|{kind}|{start}|{len}"));
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage::tests_lock::lock_holder",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(HOLDER, spec)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let ready = out
            .by_ref()
            .lines()
            .map_while(|line| line.ok())
            .any(|line| line.ends_with(READY));
        assert!(ready, "the lock holder stopped before it held the locks");
        Holder { child, out }
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        // Read the rest of the output, so the child can write it and stop.
        let _ = self.out.read_to_end(&mut Vec::new());
        let status = self.child.wait().unwrap();
        assert!(status.success(), "the lock holder failed: {status}");
    }
}

/// A file with some bytes, opened for reading and writing.
fn open(path: &Path) -> File {
    if !path.exists() {
        std::fs::write(path, [0u8; 512]).unwrap();
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

fn is_busy(result: crate::error::Result<()>) -> bool {
    matches!(result, Err(Error::Busy(m)) if m == "database is locked")
}

#[test]
fn a_handle_goes_up_and_down_the_levels() {
    let dir = TempDir::new("lock-levels");
    let path = dir.file("a.db");
    let mut handle = Locked::join(open(&path)).unwrap();
    handle.lock(Level::Shared).unwrap();
    // A level that the handle has already is kept.
    handle.lock(Level::Shared).unwrap();
    handle.lock(Level::Reserved).unwrap();
    handle.lock(Level::Exclusive).unwrap();
    handle.lock(Level::Reserved).unwrap();
    handle.unlock(Level::Shared);
    handle.unlock(Level::Shared);
    handle.lock(Level::Exclusive).unwrap();
    handle.unlock(Level::None);
    handle.unlock(Level::None);
}

#[test]
fn the_handles_of_one_process_share_the_locks() {
    let dir = TempDir::new("lock-handles");
    let path = dir.file("a.db");
    let mut first = Locked::join(open(&path)).unwrap();
    let mut second = Locked::join(open(&path)).unwrap();

    // A writer with EXCLUSIVE stops a new reader.
    first.lock(Level::Exclusive).unwrap();
    assert!(is_busy(second.lock(Level::Shared)));
    first.unlock(Level::None);

    // Two readers: no reader can take EXCLUSIVE.
    first.lock(Level::Shared).unwrap();
    second.lock(Level::Shared).unwrap();
    assert!(is_busy(first.lock(Level::Exclusive)));
    // One writer at a time.
    first.lock(Level::Reserved).unwrap();
    assert!(is_busy(second.lock(Level::Reserved)));
    assert!(second.reserved_by_other().unwrap());
    assert!(!first.reserved_by_other().unwrap());
    // The close of the second handle keeps the locks of the first.
    drop(second);
    assert!(first.reserved_by_other().is_ok());
    first.lock(Level::Exclusive).unwrap();
    let holder = Locked::join(open(&path)).unwrap();
    assert!(holder.reserved_by_other().unwrap());
}

#[test]
fn a_file_open_for_reading_only_cannot_take_the_write_lock() {
    let dir = TempDir::new("lock-read-only");
    let path = dir.file("a.db");
    drop(open(&path));
    let mut handle = Locked::join(File::open(&path).unwrap()).unwrap();
    handle.lock(Level::Shared).unwrap();
    let err = handle.lock(Level::Reserved).unwrap_err();
    assert!(matches!(&err, Error::Io(_)), "{err:?}");
    assert!(
        err.to_string().contains("cannot lock the database file: "),
        "{err}"
    );
}

#[test]
fn a_writer_of_another_process_stops_a_new_reader() {
    let dir = TempDir::new("lock-other-writer");
    let path = dir.file("a.db");
    let mut handle = Locked::join(open(&path)).unwrap();

    // The other process waits for EXCLUSIVE: it has the pending byte.
    let holder = Holder::new(&path, &[('w', PENDING_BYTE, 1)]);
    assert!(is_busy(handle.lock(Level::Shared)));
    drop(holder);

    // The other process has EXCLUSIVE, but not the pending byte.
    let holder = Holder::new(&path, &[('w', SHARED_FIRST, SHARED_SIZE)]);
    assert!(is_busy(handle.lock(Level::Shared)));
    drop(holder);

    handle.lock(Level::Shared).unwrap();
}

#[test]
fn a_reader_of_another_process_stops_exclusive() {
    let dir = TempDir::new("lock-other-reader");
    let path = dir.file("a.db");
    let mut handle = Locked::join(open(&path)).unwrap();

    // The other process takes SHARED now: it has the pending byte for a
    // moment.
    let holder = Holder::new(&path, &[('r', PENDING_BYTE, 1)]);
    handle.lock(Level::Reserved).unwrap();
    assert!(is_busy(handle.lock(Level::Exclusive)));
    drop(holder);

    // The other process has SHARED. The writer keeps RESERVED.
    let holder = Holder::new(&path, &[('r', SHARED_FIRST, SHARED_SIZE)]);
    assert!(is_busy(handle.lock(Level::Exclusive)));
    assert!(!handle.reserved_by_other().unwrap());
    drop(holder);
    handle.lock(Level::Exclusive).unwrap();
}

#[test]
fn a_busy_lock_goes_back_to_the_level_before_the_call() {
    let dir = TempDir::new("lock-goes-back");
    let path = dir.file("a.db");
    let mut first = Locked::join(open(&path)).unwrap();
    let mut second = Locked::join(open(&path)).unwrap();

    // No lock before: the SHARED lock of the failed call does not stay.
    first.lock(Level::Reserved).unwrap();
    assert!(is_busy(second.lock(Level::Reserved)));
    first.lock(Level::Exclusive).unwrap();
    first.unlock(Level::Shared);
    assert!(is_busy(second.lock(Level::Exclusive)));
    first.lock(Level::Exclusive).unwrap();
    first.unlock(Level::Shared);

    // SHARED before: it stays.
    second.lock(Level::Shared).unwrap();
    assert!(is_busy(second.lock(Level::Exclusive)));
    assert!(is_busy(first.lock(Level::Exclusive)));
}

#[test]
fn the_write_lock_of_another_process_is_seen() {
    let dir = TempDir::new("lock-other-reserved");
    let path = dir.file("a.db");
    let mut handle = Locked::join(open(&path)).unwrap();
    assert!(!handle.reserved_by_other().unwrap());
    let holder = Holder::new(&path, &[('w', RESERVED_BYTE, 1)]);
    assert!(handle.reserved_by_other().unwrap());
    handle.lock(Level::Shared).unwrap();
    assert!(is_busy(handle.lock(Level::Reserved)));
    drop(holder);
    handle.lock(Level::Reserved).unwrap();
}

#[test]
fn a_pager_opens_while_another_handle_has_exclusive() {
    let dir = TempDir::new("lock-open-busy");
    let path = dir.file("a.db");
    Database::open(&path)
        .unwrap()
        .query("CREATE TABLE t(a)")
        .unwrap();
    let mut writer = FileStorage::open(&path).unwrap();
    writer.lock().unwrap();
    writer.lock_exclusive().unwrap();
    let mut pager = Pager::open(&path).unwrap();
    assert!(is_busy(pager.begin_read()));
    writer.unlock();
    pager.begin_read().unwrap();
    assert_eq!(pager.page_count(), 2);
    pager.end_read();
}

// The lock bytes of a `-shm` file.

/// The environment variable that tells [`lock_probe`] which locks to try:
/// the same text as [`HOLDER`].
const PROBE: &str = "RSQLITE_TEST_LOCK_PROBE";

/// In the child process: try to take the locks of [`PROBE`], and write
/// `probe-free` when all work, else `probe-busy`. In a normal test run it
/// does nothing.
#[test]
fn lock_probe() {
    let Ok(spec) = std::env::var(PROBE) else {
        return;
    };
    let parts: Vec<&str> = spec.split('|').collect();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(parts[0])
        .unwrap();
    let mut free = true;
    for lock in parts[1..].chunks(3) {
        let kind = if lock[0] == "w" {
            libc::F_WRLCK
        } else {
            libc::F_RDLCK
        };
        #[allow(clippy::unnecessary_cast)]
        let flock = libc::flock {
            l_type: kind as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
            l_start: lock[1].parse::<i64>().unwrap() as libc::off_t,
            l_len: lock[2].parse::<i64>().unwrap() as libc::off_t,
            l_pid: 0,
        };
        free &= fcntl(&file, FcntlArg::F_SETLK(&flock)).is_ok();
    }
    println!("{}", if free { "probe-free" } else { "probe-busy" });
}

/// True when another process can take a lock on the byte now: `'r'` for a
/// shared lock, `'w'` for an exclusive lock.
fn other_can_lock(path: &Path, kind: char, byte: ShmByte) -> bool {
    other_can_range(path, kind, byte.offset(), 1)
}

fn other_can_range(path: &Path, kind: char, start: i64, len: i64) -> bool {
    let spec = format!("{}|{kind}|{start}|{len}", path.display());
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "storage::tests_lock::lock_probe",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PROBE, spec)
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).contains("probe-free")
}

/// All nine lock bytes of a `-shm` file.
fn all_bytes() -> Vec<ShmByte> {
    let mut all = vec![ShmByte::WRITE, ShmByte::CHECKPOINT, ShmByte::RECOVER];
    all.extend(ShmByte::READ_MARKS);
    all.push(ShmByte::DMS);
    all
}

#[test]
fn the_lock_bytes_are_at_the_places_of_the_format() {
    let offsets: Vec<i64> = all_bytes().iter().map(|b| b.offset()).collect();
    assert_eq!(offsets, [120, 121, 122, 123, 124, 125, 126, 127, 128]);
}

#[test]
fn two_handles_of_one_process_see_the_locks_of_each_other() {
    let dir = TempDir::new("lock-shm-handles");
    let path = dir.file("a.db-shm");
    let mut first = Locked::join(open(&path)).unwrap();
    let mut second = Locked::join(open(&path)).unwrap();
    for byte in all_bytes() {
        // Shared locks go together, and each one stops an exclusive lock.
        first.shm_lock(byte, false).unwrap();
        first.shm_lock(byte, false).unwrap();
        second.shm_lock(byte, false).unwrap();
        assert!(is_busy(first.shm_lock(byte, true)));
        assert!(is_busy(second.shm_lock(byte, true)));
        // The lock of the first handle goes: the second can go up.
        first.shm_unlock(byte);
        second.shm_lock(byte, true).unwrap();
        second.shm_lock(byte, true).unwrap();
        // An exclusive lock stops all other locks.
        assert!(is_busy(first.shm_lock(byte, false)));
        assert!(is_busy(first.shm_lock(byte, true)));
        // It can go back to a shared lock: then the other handle can read.
        second.shm_lock(byte, false).unwrap();
        first.shm_lock(byte, false).unwrap();
        assert!(is_busy(second.shm_lock(byte, true)));
        first.shm_unlock(byte);
        second.shm_unlock(byte);
        first.shm_lock(byte, true).unwrap();
        first.shm_unlock(byte);
        // A handle with no lock on the byte can release it again.
        first.shm_unlock(byte);
    }
    // The other bytes are free while one byte is held.
    first.shm_lock(ShmByte::RECOVER, true).unwrap();
    second.shm_lock(ShmByte::WRITE, true).unwrap();
}

#[test]
fn the_process_lock_follows_the_first_and_the_last_holder() {
    let dir = TempDir::new("lock-shm-process");
    let path = dir.file("a.db-shm");
    let mut first = Locked::join(open(&path)).unwrap();
    let mut second = Locked::join(open(&path)).unwrap();
    let byte = ShmByte::READ_MARKS[2];
    assert!(other_can_lock(&path, 'w', byte));
    first.shm_lock(byte, false).unwrap();
    second.shm_lock(byte, false).unwrap();
    // Other processes can read, and not write.
    assert!(other_can_lock(&path, 'r', byte));
    assert!(!other_can_lock(&path, 'w', byte));
    // The lock stays while one handle holds it.
    first.shm_unlock(byte);
    assert!(!other_can_lock(&path, 'w', byte));
    second.shm_unlock(byte);
    assert!(other_can_lock(&path, 'w', byte));
    // An exclusive lock stops the other processes from reading.
    first.shm_lock(byte, true).unwrap();
    assert!(!other_can_lock(&path, 'r', byte));
    // From exclusive to shared: the others can read, and not write.
    first.shm_lock(byte, false).unwrap();
    assert!(other_can_lock(&path, 'r', byte));
    assert!(!other_can_lock(&path, 'w', byte));
    first.shm_unlock(byte);
    assert!(other_can_lock(&path, 'w', byte));
}

#[test]
fn the_close_of_one_handle_keeps_the_locks_of_the_others() {
    let dir = TempDir::new("lock-shm-close");
    let path = dir.file("a.db-shm");
    let mut first = Locked::join(open(&path)).unwrap();
    first.shm_lock(ShmByte::DMS, false).unwrap();
    first.shm_lock(ShmByte::WRITE, true).unwrap();
    // The second handle opens the file, takes a lock and goes: the close of
    // its file must not drop the locks of the process.
    let mut second = Locked::join(open(&path)).unwrap();
    second.shm_lock(ShmByte::RECOVER, false).unwrap();
    drop(second);
    assert!(!other_can_lock(&path, 'w', ShmByte::DMS));
    assert!(!other_can_lock(&path, 'r', ShmByte::WRITE));
    // The locks of the closed handle are free, and the others stay.
    assert!(other_can_lock(&path, 'w', ShmByte::RECOVER));
    // A handle that goes releases its own locks.
    drop(first);
    assert!(other_can_lock(&path, 'w', ShmByte::DMS));
    assert!(other_can_lock(&path, 'w', ShmByte::WRITE));
}

#[test]
fn a_lock_of_another_process_gives_busy_and_the_handle_keeps_what_it_had() {
    let dir = TempDir::new("lock-shm-other");
    let path = dir.file("a.db-shm");
    let mut handle = Locked::join(open(&path)).unwrap();
    for byte in all_bytes() {
        // The other process holds the byte shared: shared works, exclusive
        // does not, and the shared lock of the handle stays.
        let holder = Holder::new(&path, &[('r', byte.offset(), 1)]);
        handle.shm_lock(byte, false).unwrap();
        assert!(is_busy(handle.shm_lock(byte, true)));
        assert!(!other_can_lock(&path, 'w', byte));
        handle.shm_unlock(byte);
        assert!(is_busy(handle.shm_lock(byte, true)));
        drop(holder);
        // The other process holds the byte exclusive: nothing works.
        let holder = Holder::new(&path, &[('w', byte.offset(), 1)]);
        assert!(is_busy(handle.shm_lock(byte, false)));
        assert!(is_busy(handle.shm_lock(byte, true)));
        // The other bytes are free.
        for other in all_bytes().into_iter().filter(|other| *other != byte) {
            handle.shm_lock(other, true).unwrap();
            handle.shm_unlock(other);
        }
        drop(holder);
        handle.shm_lock(byte, true).unwrap();
        handle.shm_unlock(byte);
    }
}

#[test]
fn a_file_open_for_reading_only_cannot_take_an_exclusive_byte() {
    let dir = TempDir::new("lock-shm-read-only");
    let path = dir.file("a.db-shm");
    drop(open(&path));
    let mut handle = Locked::join(File::open(&path).unwrap()).unwrap();
    handle.shm_lock(ShmByte::DMS, false).unwrap();
    let err = handle.shm_lock(ShmByte::WRITE, true).unwrap_err();
    assert!(matches!(&err, Error::Io(_)), "{err:?}");
}

#[test]
fn a_read_only_first_handle_allows_a_later_writer() {
    let dir = TempDir::new("lock-read-first");
    let path = dir.file("a.db");
    drop(open(&path));
    let mut reader = Locked::join(File::open(&path).unwrap()).unwrap();
    assert!(reader.check_writable().is_err());
    reader.lock(Level::Shared).unwrap();
    let mut writer = Locked::join(open(&path)).unwrap();
    writer.check_writable().expect("the later file is writable");
    writer.lock(Level::Reserved).unwrap();
    assert!(reader.reserved_by_other().unwrap());
    assert!(is_busy(writer.lock(Level::Exclusive)));
    assert!(!other_can_range(&path, 'w', RESERVED_BYTE, 1));
    drop(writer);
    assert!(other_can_range(&path, 'w', RESERVED_BYTE, 1));
    assert!(!other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
    drop(reader);
    assert!(other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
}

#[test]
fn a_later_read_only_handle_cannot_write_through_the_first_handle() {
    let dir = TempDir::new("lock-write-first");
    let path = dir.file("a.db");
    let mut writer = Locked::join(open(&path)).unwrap();
    writer.lock(Level::Shared).unwrap();
    let mut reader = Locked::join(File::open(&path).unwrap()).unwrap();
    reader.lock(Level::Shared).unwrap();
    assert!(
        reader.check_writable().is_err(),
        "the read-only handle became writable"
    );
    assert!(reader.lock(Level::Reserved).is_err());
    drop(reader);
    assert!(!other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
    writer.lock(Level::Exclusive).unwrap();
    drop(writer);
    assert!(other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
}

#[test]
fn a_new_handle_checks_permissions_after_the_file_changes_mode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("lock-change-permissions");
    let path = dir.file("a.db");
    std::fs::write(&path, b"old").unwrap();
    let mut first = FileStorage::open(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    // This probe closes its descriptor before the first handle takes a lock.
    // It also gives the correct expected result on a machine running as root.
    let writable = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .is_ok();
    first.lock_shared().unwrap();
    let mut second = FileStorage::open(&path).unwrap();
    assert_eq!(second.check_writable().is_ok(), writable);
    assert!(first.check_writable().is_ok());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut third = FileStorage::open(&path).unwrap();
    assert!(third.check_writable().is_ok());
    assert_eq!(second.check_writable().is_ok(), writable);
    drop((second, third));
    assert!(!other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));

    // With no read permission, a cached open must fail like a fresh open.
    first.unlock();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable = File::open(&path).is_ok();
    first.lock_shared().unwrap();
    let new = FileStorage::open(&path);
    assert_eq!(new.is_ok(), readable);
    drop(new);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
    drop(first);
    assert!(other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
}

#[test]
fn aliases_share_the_lock_and_a_replacement_file_has_its_own_lock() {
    let dir = TempDir::new("lock-alias-replacement");
    let path = dir.file("a.db");
    let alias = dir.file("alias.db");
    std::fs::write(&path, b"old").unwrap();
    std::fs::hard_link(&path, &alias).unwrap();
    let mut first = FileStorage::open(&path).unwrap();
    first.lock_shared().unwrap();
    let mut same = FileStorage::open(&alias).unwrap();
    assert!(is_busy(same.lock_exclusive()));
    drop(same);
    assert!(!other_can_range(&alias, 'w', SHARED_FIRST, SHARED_SIZE));
    std::fs::rename(&path, dir.file("moved.db")).unwrap();
    std::fs::write(&path, b"new").unwrap();
    let mut replacement = FileStorage::open(&path).unwrap();
    replacement.lock_exclusive().unwrap();
    let mut bytes = [0; 3];
    replacement.read_at(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"new");
    first.read_at(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"old");
    assert!(!other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
    drop(replacement);
    assert!(other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
    assert!(!other_can_range(&alias, 'w', SHARED_FIRST, SHARED_SIZE));
    drop(first);
    assert!(other_can_range(&alias, 'w', SHARED_FIRST, SHARED_SIZE));
}

#[test]
fn repeated_shm_opens_keep_the_other_byte_locks() {
    use super::wal_shared::ShmAccess;
    use super::wal_shm::ShmFile;
    let dir = TempDir::new("lock-shm-repeat");
    let path = dir.file("a.db-shm");
    let mut first = ShmFile::open(&path).unwrap();
    let mark = ShmByte::READ_MARKS[1];
    first.lock(ShmByte::DMS, false).unwrap();
    first.lock(ShmByte::WRITE, true).unwrap();
    first.lock(mark, false).unwrap();
    for _ in 0..32 {
        let mut next = ShmFile::open(&path).unwrap();
        next.lock(ShmByte::DMS, false).unwrap();
        next.lock(mark, false).unwrap();
        assert!(is_busy(next.lock(ShmByte::WRITE, true)));
        drop(next);
    }
    assert!(!other_can_lock(&path, 'w', ShmByte::DMS));
    assert!(!other_can_lock(&path, 'w', ShmByte::WRITE));
    assert!(!other_can_lock(&path, 'w', mark));
    drop(first);
    assert!(other_can_lock(&path, 'w', ShmByte::DMS));
    assert!(other_can_lock(&path, 'w', ShmByte::WRITE));
    assert!(other_can_lock(&path, 'w', mark));
}

#[test]
fn duplicate_descriptors_wait_for_the_last_lock_and_then_close() {
    let dir = TempDir::new("lock-deferred-close");
    let path = dir.file("a.db");
    let mut first = Locked::join(open(&path)).unwrap();
    let idle = Locked::join(open(&path)).unwrap();
    assert_eq!(first.deferred_count(), 0);
    first.lock(Level::Shared).unwrap();
    // Force the rare path where an already open inode has another descriptor.
    let duplicate = Locked::join(open(&path)).unwrap();
    assert_eq!(first.deferred_count(), 1);
    drop(duplicate);
    assert_eq!(idle.deferred_count(), 1);
    assert!(!other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
    first.unlock(Level::None);
    // The idle handle stays alive. Closing the last handle is not necessary.
    assert_eq!(idle.deferred_count(), 0);
    assert!(other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));

    // The database lock level is NONE, but other processes are still blocked
    // by the DMS and WRITE byte locks. Neither duplicate may close yet.
    first.shm_lock(ShmByte::DMS, false).unwrap();
    first.shm_lock(ShmByte::WRITE, true).unwrap();
    drop(Locked::join(open(&path)).unwrap());
    drop(Locked::join(open(&path)).unwrap());
    assert_eq!(idle.deferred_count(), 2);
    assert!(!other_can_lock(&path, 'w', ShmByte::DMS));
    assert!(!other_can_lock(&path, 'w', ShmByte::WRITE));
    first.shm_unlock(ShmByte::DMS);
    assert_eq!(idle.deferred_count(), 2);
    assert!(other_can_lock(&path, 'w', ShmByte::DMS));
    assert!(!other_can_lock(&path, 'w', ShmByte::WRITE));
    first.shm_unlock(ShmByte::WRITE);
    assert_eq!(idle.deferred_count(), 0);
    assert!(other_can_lock(&path, 'w', ShmByte::WRITE));
}

#[cfg(not(any(target_os = "android", target_os = "redox")))]
#[test]
fn only_permission_errors_use_the_read_only_fallback() {
    use super::lock::access_result;
    use nix::errno::Errno;
    use std::io::ErrorKind;
    assert!(access_result(Ok(())).unwrap().is_ok());
    for error in [Errno::EACCES, Errno::EPERM] {
        assert_eq!(
            access_result(Err(error)).unwrap().unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
    }
    for error in [Errno::EROFS, Errno::ENOENT, Errno::ENOSYS, Errno::EINVAL] {
        assert!(access_result(Err(error)).is_none(), "{error}");
    }
}

/// Use a real read-only descriptor even on a system where the test user can
/// write a file with mode 0444. Keep the count under a low limit in a child.
#[test]
fn a_read_only_descriptor_is_reused_with_a_low_limit() {
    const CHILD: &str = "RSQLITE_TEST_EXPLICIT_READ_ONLY_CHURN";
    if std::env::var_os(CHILD).is_none() {
        let out = Command::new("/bin/sh")
            .args([
                "-c",
                "ulimit -n 256 || exit 1; exec \"$@\"",
                "explicit-read-only-child",
            ])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage::tests_lock::a_read_only_descriptor_is_reused_with_a_low_limit",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stdout}\n{stderr}");
        println!("{stdout}");
        return;
    }
    use crate::reference::{self, Sqlite3};
    use std::os::unix::fs::FileExt;
    let dir = TempDir::new("explicit-read-only-churn");
    let path = dir.file("a.db");
    reference::exec(&path, "CREATE TABLE t(a); INSERT INTO t VALUES (1);").unwrap();
    let mut reader = Locked::open(&path, false, false).unwrap();
    assert!(reader.check_writable().is_err());
    reader.lock(Level::Shared).unwrap();
    let mut sqlite = Sqlite3::open(&path);
    let blocked = |sqlite: &mut Sqlite3| {
        let out = sqlite.run("BEGIN EXCLUSIVE; ROLLBACK;");
        assert!(out.contains("database is locked"), "{out}");
    };
    blocked(&mut sqlite);
    for cycle in 1..=2000 {
        let mut next = Locked::open(&path, false, false).unwrap();
        assert!(next.check_writable().is_err());
        next.lock(Level::Shared).unwrap();
        let mut header = [0; 16];
        next.file().read_exact_at(&mut header, 0).unwrap();
        assert_eq!(&header, b"SQLite format 3\0");
        drop(next);
        if cycle % 500 == 0 {
            blocked(&mut sqlite);
        }
    }
    // A later read-write open gets a different access mode, and its close
    // keeps the old reader's process lock.
    let mut writer = Locked::open(&path, false, true).unwrap();
    writer.check_writable().unwrap();
    writer.lock(Level::Reserved).unwrap();
    drop(writer);
    blocked(&mut sqlite);
    drop(reader);
    assert_eq!(sqlite.run("INSERT INTO t VALUES (2);"), "");
    assert_eq!(sqlite.run("SELECT a FROM t ORDER BY a;"), "1\n2\n");
    assert_eq!(sqlite.run("PRAGMA integrity_check;"), "ok\n");
    println!(
        "2000 explicit read-only opens under a 256-FD limit; external locks and integrity verified"
    );
}

#[test]
fn an_unavailable_access_check_keeps_the_real_open_and_its_locks() {
    let dir = TempDir::new("lock-unavailable-access-check");
    let path = dir.file("a.db");
    let mut first = Locked::join(open(&path)).unwrap();
    first.lock(Level::Shared).unwrap();
    // A platform that has no effective access probe must use a real open.
    let second = Locked::open_with_access(&path, false, true, |_, _| None).unwrap();
    assert!(second.check_writable().is_ok());
    assert_eq!(first.deferred_count(), 1);
    drop(second);
    assert_eq!(first.deferred_count(), 1);
    assert!(!other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
    first.unlock(Level::None);
    assert_eq!(first.deferred_count(), 0);
    assert!(other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
}

#[test]
fn a_file_replaced_during_the_access_check_uses_its_new_inode() {
    use std::os::unix::fs::FileExt;
    let dir = TempDir::new("lock-replaced-during-access-check");
    let path = dir.file("a.db");
    let moved = path.with_extension("moved");
    std::fs::write(&path, b"old").unwrap();
    let mut old = Locked::open(&path, false, true).unwrap();
    old.lock(Level::Shared).unwrap();
    // The first path lookup found the old inode. Change the name between
    // this lookup and the second lookup, without using another lock handle.
    let mut replacement = Locked::open_with_access(&path, false, true, |path, _| {
        std::fs::rename(path, path.with_extension("moved")).unwrap();
        std::fs::write(path, b"new").unwrap();
        Some(Ok(()))
    })
    .unwrap();
    replacement.lock(Level::Exclusive).unwrap();
    let mut bytes = [0; 3];
    old.file().read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"old");
    replacement.file().read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"new");
    assert!(!other_can_range(&moved, 'w', SHARED_FIRST, SHARED_SIZE));
    assert!(!other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
    drop(replacement);
    assert!(other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
    assert!(!other_can_range(&moved, 'w', SHARED_FIRST, SHARED_SIZE));
    drop(old);
    assert!(other_can_range(&moved, 'w', SHARED_FIRST, SHARED_SIZE));
}

#[test]
fn a_busy_exclusive_from_reserved_keeps_pending_until_release() {
    let dir = TempDir::new("lock-pending-reserved");
    let path = dir.file("a.db");
    let mut writer = Locked::join(open(&path)).unwrap();
    let mut reader = Locked::join(open(&path)).unwrap();
    let mut newcomer = Locked::join(open(&path)).unwrap();

    // Another handle of the same process holds SHARED.
    reader.lock(Level::Shared).unwrap();
    writer.lock(Level::Reserved).unwrap();
    assert!(is_busy(writer.lock(Level::Exclusive)));
    assert!(!other_can_range(&path, 'r', PENDING_BYTE, 1));
    assert!(is_busy(newcomer.lock(Level::Shared)));
    assert!(newcomer.reserved_by_other().unwrap());
    assert!(!writer.reserved_by_other().unwrap());

    // A second busy try keeps PENDING and RESERVED.
    assert!(is_busy(writer.lock(Level::Exclusive)));
    assert!(!other_can_range(&path, 'r', PENDING_BYTE, 1));
    assert!(is_busy(newcomer.lock(Level::Shared)));
    writer.lock(Level::Reserved).unwrap();

    // Unlocking back to SHARED frees PENDING and RESERVED.
    writer.unlock(Level::Shared);
    assert!(other_can_range(&path, 'r', PENDING_BYTE, 1));
    newcomer.lock(Level::Shared).unwrap();
    newcomer.unlock(Level::None);

    // Dropping the writer after a busy EXCLUSIVE also frees PENDING and RESERVED.
    writer.lock(Level::Reserved).unwrap();
    assert!(is_busy(writer.lock(Level::Exclusive)));
    assert!(!other_can_range(&path, 'r', PENDING_BYTE, 1));
    assert!(is_busy(newcomer.lock(Level::Shared)));
    drop(writer);
    assert!(other_can_range(&path, 'r', PENDING_BYTE, 1));
    newcomer.lock(Level::Shared).unwrap();
    drop((reader, newcomer));
    assert!(other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
}

#[test]
fn a_busy_exclusive_from_reserved_with_other_process_reader_keeps_pending() {
    let dir = TempDir::new("lock-pending-process");
    let path = dir.file("a.db");
    let mut writer = Locked::join(open(&path)).unwrap();
    let mut newcomer = Locked::join(open(&path)).unwrap();

    let holder = Holder::new(&path, &[('r', SHARED_FIRST, SHARED_SIZE)]);
    writer.lock(Level::Reserved).unwrap();
    assert!(is_busy(writer.lock(Level::Exclusive)));
    assert!(!other_can_range(&path, 'r', PENDING_BYTE, 1));
    assert!(is_busy(newcomer.lock(Level::Shared)));

    // Retry while still busy keeps PENDING.
    assert!(is_busy(writer.lock(Level::Exclusive)));
    assert!(!other_can_range(&path, 'r', PENDING_BYTE, 1));

    // When the present reader ends, the next try succeeds.
    drop(holder);
    writer.lock(Level::Exclusive).unwrap();
    assert!(is_busy(newcomer.lock(Level::Shared)));
    writer.unlock(Level::None);
    assert!(other_can_range(&path, 'w', PENDING_BYTE, 1));
    newcomer.lock(Level::Shared).unwrap();
}

#[test]
fn a_busy_exclusive_from_none_or_shared_releases_pending() {
    let dir = TempDir::new("lock-pending-lower");
    let path = dir.file("a.db");
    let mut writer = Locked::join(open(&path)).unwrap();
    let mut reader = Locked::join(open(&path)).unwrap();
    let mut newcomer = Locked::join(open(&path)).unwrap();

    // From NONE, blocked by another process reader: nothing stays.
    let holder = Holder::new(&path, &[('r', SHARED_FIRST, SHARED_SIZE)]);
    assert!(is_busy(writer.lock(Level::Exclusive)));
    assert!(other_can_range(&path, 'w', PENDING_BYTE, 1));
    newcomer.lock(Level::Shared).unwrap();
    newcomer.unlock(Level::None);

    // From SHARED, blocked by another process reader: SHARED stays, PENDING does not.
    writer.lock(Level::Shared).unwrap();
    assert!(is_busy(writer.lock(Level::Exclusive)));
    assert!(other_can_range(&path, 'w', PENDING_BYTE, 1));
    drop(holder);
    assert!(!other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
    newcomer.lock(Level::Shared).unwrap();
    newcomer.unlock(Level::None);
    writer.unlock(Level::None);

    // From NONE, blocked by a handle of this process: nothing stays.
    reader.lock(Level::Shared).unwrap();
    assert!(is_busy(writer.lock(Level::Exclusive)));
    assert!(other_can_range(&path, 'w', PENDING_BYTE, 1));
    newcomer.lock(Level::Shared).unwrap();
    newcomer.unlock(Level::None);

    // From SHARED, blocked by a handle of this process: SHARED stays, PENDING does not.
    writer.lock(Level::Shared).unwrap();
    assert!(is_busy(writer.lock(Level::Exclusive)));
    assert!(other_can_range(&path, 'w', PENDING_BYTE, 1));
    newcomer.lock(Level::Shared).unwrap();
    drop((reader, newcomer, writer));
    assert!(other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
}

#[test]
fn a_competing_exclusive_lock_keeps_the_other_handles_write_lock() {
    let dir = TempDir::new("lock-competing-exclusive");
    let path = dir.file("a.db");
    let mut writer = Locked::join(open(&path)).unwrap();
    let mut other = Locked::join(open(&path)).unwrap();
    let mut newcomer = Locked::join(open(&path)).unwrap();

    // While writer holds RESERVED, other calling EXCLUSIVE from NONE fails
    // and does not keep a lock or release RESERVED.
    writer.lock(Level::Reserved).unwrap();
    assert!(is_busy(other.lock(Level::Exclusive)));
    assert!(other.reserved_by_other().unwrap());
    writer.lock(Level::Exclusive).unwrap();
    writer.unlock(Level::Shared);

    // While writer holds RESERVED, other calling EXCLUSIVE from SHARED fails
    // and keeps only its SHARED lock.
    other.lock(Level::Shared).unwrap();
    writer.lock(Level::Reserved).unwrap();
    assert!(is_busy(other.lock(Level::Exclusive)));
    assert!(other.reserved_by_other().unwrap());

    // After writer enters PENDING, other calling EXCLUSIVE from SHARED still
    // fails and keeps PENDING held.
    assert!(is_busy(writer.lock(Level::Exclusive)));
    assert!(!other_can_range(&path, 'r', PENDING_BYTE, 1));
    assert!(is_busy(other.lock(Level::Exclusive)));
    assert!(!other_can_range(&path, 'r', PENDING_BYTE, 1));
    assert!(is_busy(newcomer.lock(Level::Shared)));

    // Once other drops SHARED, writer finishes taking EXCLUSIVE.
    other.unlock(Level::None);
    writer.lock(Level::Exclusive).unwrap();
    drop((writer, other, newcomer));
    assert!(other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
}

#[test]
fn an_io_error_after_taking_pending_releases_pending() {
    let dir = TempDir::new("lock-pending-io-error");
    let path = dir.file("a.db");
    let mut writer = Locked::join(open(&path)).unwrap();
    let mut reader = Locked::join(open(&path)).unwrap();
    let mut newcomer = Locked::join(open(&path)).unwrap();

    let is_injected =
        |r: crate::error::Result<()>| matches!(&r, Err(Error::Io(m)) if m == "injected");

    // From RESERVED, an I/O error on the shared range releases PENDING and keeps RESERVED.
    writer.lock(Level::Reserved).unwrap();
    assert!(is_injected(writer.take_exclusive_with_shared_lock(
        |_| Err(Error::Io("injected".into()))
    )));
    assert!(other_can_range(&path, 'r', PENDING_BYTE, 1));
    assert!(!other_can_range(&path, 'w', RESERVED_BYTE, 1));
    newcomer.lock(Level::Shared).unwrap();
    newcomer.unlock(Level::None);

    // From PENDING (after a busy EXCLUSIVE), an I/O error releases PENDING and keeps RESERVED.
    reader.lock(Level::Shared).unwrap();
    assert!(is_busy(writer.lock(Level::Exclusive)));
    assert!(!other_can_range(&path, 'r', PENDING_BYTE, 1));
    reader.unlock(Level::None);
    assert!(is_injected(writer.take_exclusive_with_shared_lock(
        |_| Err(Error::Io("injected".into()))
    )));
    assert!(other_can_range(&path, 'r', PENDING_BYTE, 1));
    assert!(!other_can_range(&path, 'w', RESERVED_BYTE, 1));
    newcomer.lock(Level::Shared).unwrap();
    newcomer.unlock(Level::None);
    writer.unlock(Level::None);

    // From SHARED, an I/O error releases PENDING and keeps SHARED.
    writer.lock(Level::Shared).unwrap();
    assert!(is_injected(writer.take_exclusive_with_shared_lock(
        |_| Err(Error::Io("injected".into()))
    )));
    assert!(other_can_range(&path, 'w', PENDING_BYTE, 1));
    assert!(other_can_range(&path, 'w', RESERVED_BYTE, 1));
    assert!(!other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
    drop((writer, reader, newcomer));
    assert!(other_can_range(&path, 'w', SHARED_FIRST, SHARED_SIZE));
}

//! The file locks of SQLite on unix: POSIX advisory locks on some bytes of
//! the database file, with `fcntl`. The bytes are far after the end of a
//! normal database, and no program reads or writes them.
//!
//! A POSIX lock belongs to the process, not to one open file. Two handles of
//! one process do not see each other's locks, and the close of any handle of
//! a file drops all locks of the process on that file. So the process keeps
//! one table entry for each file (device and inode). All handles of the file
//! share the entry, its descriptors and its lock state.

use super::level::Level;
pub use super::level::ShmByte;
use crate::error::{Error, Result};
use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::libc;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The pending byte: a read lock on it while a SHARED lock is taken, a write
/// lock on it while a writer takes EXCLUSIVE.
pub const PENDING_BYTE: i64 = 0x4000_0000;
/// The reserved byte: a write lock on it from RESERVED up.
pub const RESERVED_BYTE: i64 = PENDING_BYTE + 1;
/// The first byte of the shared range: a read lock on it for SHARED, a write
/// lock on it for EXCLUSIVE.
pub const SHARED_FIRST: i64 = PENDING_BYTE + 2;
/// The number of bytes of the shared range.
pub const SHARED_SIZE: i64 = 510;

/// The holders of one lock byte of a `-shm` file in this process.
#[derive(Clone, Copy, Default)]
struct ByteState {
    /// The number of handles with a shared lock.
    shared: usize,
    /// One handle has the exclusive lock.
    exclusive: bool,
}

/// What a handle holds of one lock byte.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Held {
    #[default]
    No,
    Shared,
    Exclusive,
}

/// The state of one file in this process.
struct Entry {
    key: (u64, u64),
    /// One descriptor for each mode: read-only and read-write.
    files: [Option<Arc<File>>; 2],
    /// The strongest lock that a handle of the process holds.
    level: Level,
    /// The number of handles with SHARED or more.
    shared: usize,
    /// The number of handles that use the entry.
    users: usize,
    /// Unexpected duplicate descriptors whose close would drop process locks.
    /// Keep them until both the database and SHM byte locks are free.
    spare: Vec<File>,
    /// The holders of the lock bytes of a `-shm` file.
    bytes: [ByteState; ShmByte::COUNT],
}

impl Entry {
    fn has_locks(&self) -> bool {
        self.level != Level::None
            || self
                .bytes
                .iter()
                .any(|state| state.shared != 0 || state.exclusive)
    }

    /// Closing a duplicate is safe only while the table is locked and no
    /// database lock or SHM byte lock of this process is still held.
    fn release_spares(&mut self) {
        if !self.has_locks() {
            self.spare.clear();
        }
    }
}

static TABLE: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

fn table() -> MutexGuard<'static, Vec<Entry>> {
    TABLE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One handle of a database file, with its own lock level.
#[derive(Debug)]
pub struct Locked {
    key: (u64, u64),
    /// The open file of the table entry. `None` only at the end of the drop.
    file: Option<Arc<File>>,
    level: Level,
    /// What the handle holds of each lock byte of a `-shm` file.
    shm: [Held; ShmByte::COUNT],
}

/// The kinds of a byte-range lock.
#[derive(Clone, Copy)]
enum Kind {
    Read,
    Write,
    Free,
}

/// Set a lock on `len` bytes from `start`. `Ok(false)` tells that another
/// process holds a lock that conflicts.
fn set(file: &File, kind: Kind, start: i64, len: i64) -> Result<bool> {
    let lock = flock(kind, start, len);
    match fcntl(file, FcntlArg::F_SETLK(&lock)) {
        Ok(_) => Ok(true),
        Err(Errno::EAGAIN | Errno::EACCES) => Ok(false),
        Err(e) => Err(lock_error(e)),
    }
}

/// An error of the operating system for a lock call.
fn lock_error(e: Errno) -> Error {
    Error::Io(format!("cannot lock the database file: {e}"))
}

/// The `l_type` value of `kind`. The cast is needed where the constant is
/// not a `c_short`.
#[allow(clippy::unnecessary_cast)]
fn code(kind: Kind) -> libc::c_short {
    let code = match kind {
        Kind::Read => libc::F_RDLCK,
        Kind::Write => libc::F_WRLCK,
        Kind::Free => libc::F_UNLCK,
    };
    code as libc::c_short
}

/// A lock description for `fcntl`. The casts are needed where `off_t` or
/// `c_short` is not the type of the value.
#[allow(clippy::unnecessary_cast)]
fn flock(kind: Kind, start: i64, len: i64) -> libc::flock {
    libc::flock {
        l_type: code(kind),
        l_whence: libc::SEEK_SET as libc::c_short,
        l_start: start as libc::off_t,
        l_len: len as libc::off_t,
        l_pid: 0,
    }
}

fn busy() -> Error {
    Error::Busy("database is locked".to_string())
}

/// Check the effective access to a path when the platform supports it. Only
/// permission errors use the existing read-only fallback. Other errors take
/// the real open path, which preserves the operating system's open error.
#[cfg(not(any(target_os = "android", target_os = "redox")))]
fn checked_access(path: &Path, write: bool) -> Option<io::Result<()>> {
    use nix::fcntl::{AtFlags, AT_FDCWD};
    use nix::unistd::{faccessat, AccessFlags};
    let mode = if write {
        AccessFlags::R_OK | AccessFlags::W_OK
    } else {
        AccessFlags::R_OK
    };
    access_result(faccessat(AT_FDCWD, path, mode, AtFlags::AT_EACCESS))
}

#[cfg(not(any(target_os = "android", target_os = "redox")))]
pub(super) fn access_result(result: nix::Result<()>) -> Option<io::Result<()>> {
    match result {
        Ok(()) => Some(Ok(())),
        Err(error @ (Errno::EACCES | Errno::EPERM)) => {
            Some(Err(io::Error::from_raw_os_error(error as i32)))
        }
        Err(_) => None,
    }
}

#[cfg(any(target_os = "android", target_os = "redox"))]
fn checked_access(_: &Path, _: bool) -> Option<io::Result<()>> {
    None
}

type AccessCheck = fn(&Path, bool) -> Option<io::Result<()>>;

impl Locked {
    /// Open a database or SHM file. Look up its identity before opening an
    /// additional descriptor. Keep each access mode separate, because a
    /// read-only handle must never gain write access through the table.
    pub fn open(path: &Path, create: bool, write: bool) -> io::Result<Locked> {
        Self::open_with_access(path, create, write, checked_access)
    }

    /// Open with the platform's effective access check. Tests can give a
    /// check that is unavailable or that changes the file at the path.
    pub(super) fn open_with_access(
        path: &Path,
        create: bool,
        write: bool,
        check: AccessCheck,
    ) -> io::Result<Locked> {
        let mut table = table();
        if let Some(handle) = Self::reuse(&mut table, path, write, check)? {
            return Ok(handle);
        }
        let file = OpenOptions::new()
            .read(true)
            .write(write)
            .create(create && write)
            .open(path)?;
        Self::attach(&mut table, file, write)
    }

    /// A cached descriptor still requires permission to open the path now.
    /// Read the identity again after checking permissions so a path that was
    /// moved or replaced during the check takes the real open path.
    fn reuse(
        table: &mut [Entry],
        path: &Path,
        write: bool,
        check: AccessCheck,
    ) -> io::Result<Option<Locked>> {
        let Ok(meta) = std::fs::metadata(path) else {
            return Ok(None);
        };
        if !meta.is_file() {
            return Ok(None);
        }
        let key = (meta.dev(), meta.ino());
        let Some(entry) = table.iter_mut().find(|entry| entry.key == key) else {
            return Ok(None);
        };
        // Check even if the requested slot is empty. A denied write to an
        // inode with a cached read-only descriptor can then reuse that slot.
        if let Some(access) = check(path, write) {
            if std::fs::metadata(path).is_ok_and(|meta| (meta.dev(), meta.ino()) == key) {
                access?;
                if let Some(file) = &entry.files[usize::from(write)] {
                    let file = Arc::clone(file);
                    entry.users += 1;
                    return Ok(Some(Self::handle(key, file)));
                }
            }
        }
        Ok(None)
    }

    /// Add a file that was already open. The caller holds the table throughout
    /// the open, identification and release of any duplicate descriptor.
    fn attach(table: &mut Vec<Entry>, file: File, write: bool) -> io::Result<Locked> {
        let meta = file.metadata()?;
        let key = (meta.dev(), meta.ino());
        let slot = usize::from(write);
        let shared = if let Some(entry) = table.iter_mut().find(|entry| entry.key == key) {
            entry.users += 1;
            if let Some(known) = &entry.files[slot] {
                let shared = Arc::clone(known);
                // The path can change between stat and open. A duplicate
                // descriptor that we did not expect cannot close while any
                // lock of this process on the inode is held.
                if entry.has_locks() {
                    entry.spare.push(file);
                } else {
                    drop(file);
                }
                shared
            } else {
                let shared = Arc::new(file);
                entry.files[slot] = Some(Arc::clone(&shared));
                shared
            }
        } else {
            let file = Arc::new(file);
            let mut files = [None, None];
            files[slot] = Some(Arc::clone(&file));
            table.push(Entry {
                key,
                files,
                level: Level::None,
                shared: 0,
                users: 1,
                spare: Vec::new(),
                bytes: [ByteState::default(); ShmByte::COUNT],
            });
            file
        };
        Ok(Self::handle(key, shared))
    }

    fn handle(key: (u64, u64), file: Arc<File>) -> Locked {
        Locked {
            key,
            file: Some(file),
            level: Level::None,
            shm: [Held::No; ShmByte::COUNT],
        }
    }

    /// Test the handling of a file whose access mode was selected by the caller.
    #[cfg(test)]
    pub fn join(file: File) -> Result<Locked> {
        let mut table = table();
        // The lock tests pass a valid open descriptor.
        let flags = OFlag::from_bits_truncate(fcntl(&file, FcntlArg::F_GETFL).unwrap());
        let write = flags & OFlag::O_ACCMODE != OFlag::O_RDONLY;
        Ok(Self::attach(&mut table, file, write)?)
    }

    /// The descriptors that must stay open to keep the process locks.
    #[cfg(test)]
    pub(super) fn deferred_count(&self) -> usize {
        let mut table = table();
        entry(&mut table, self.key).spare.len()
    }

    /// The open file.
    pub fn file(&self) -> &File {
        self.file.as_ref().expect("a handle has its file")
    }

    /// An error when the file is open for reading only.
    pub fn check_writable(&self) -> Result<()> {
        let flags = fcntl(self.file(), FcntlArg::F_GETFL).map_err(lock_error)?;
        if OFlag::from_bits_truncate(flags) & OFlag::O_ACCMODE == OFlag::O_RDONLY {
            return Err(Error::Io("the database file is read-only".to_string()));
        }
        Ok(())
    }

    /// Take the lock `want` or a stronger one. When another user holds a
    /// lock, the result is [`Error::Busy`]. From `RESERVED`, a busy
    /// `EXCLUSIVE` call keeps `PENDING` when it acquired the pending byte,
    /// and stays at `RESERVED` when the pending byte itself was busy. From
    /// below `RESERVED`, or on an I/O error, the pending byte does not stay.
    pub fn lock(&mut self, want: Level) -> Result<()> {
        if self.level >= want {
            return Ok(());
        }
        let before = self.level;
        if before == Level::None {
            self.take_shared()?;
        }
        let result = match want {
            Level::Reserved => self.take_reserved(),
            Level::Exclusive => self.take_exclusive(),
            _ => Ok(()),
        };
        if result.is_err() && before < Level::Reserved {
            // A lock of this call does not stay when the handle had no
            // write lock. From RESERVED, PENDING stays.
            self.unlock(before);
        }
        result
    }

    fn take_shared(&mut self) -> Result<()> {
        let mut table = table();
        let entry = entry(&mut table, self.key);
        if entry.level >= Level::Pending {
            return Err(busy());
        }
        if entry.level == Level::None {
            // The read lock on the pending byte stops a SHARED lock while a
            // writer waits for EXCLUSIVE.
            if !set(self.file(), Kind::Read, PENDING_BYTE, 1)? {
                return Err(busy());
            }
            let got = set(self.file(), Kind::Read, SHARED_FIRST, SHARED_SIZE);
            let _ = set(self.file(), Kind::Free, PENDING_BYTE, 1);
            if !got? {
                return Err(busy());
            }
            entry.level = Level::Shared;
        }
        entry.shared += 1;
        self.level = Level::Shared;
        Ok(())
    }

    fn take_reserved(&mut self) -> Result<()> {
        let mut table = table();
        let entry = entry(&mut table, self.key);
        if entry.level > Level::Shared || !set(self.file(), Kind::Write, RESERVED_BYTE, 1)? {
            return Err(busy());
        }
        entry.level = Level::Reserved;
        self.level = Level::Reserved;
        Ok(())
    }

    /// From SHARED or RESERVED: the write lock on the pending byte, then on
    /// the shared range. When the pending byte was acquired and the shared
    /// range is busy, `PENDING` stays so no new reader starts. When the
    /// pending byte itself is busy, the lock stays as it was. [`Locked::lock`]
    /// drops locks acquired by the call when the handle started below
    /// RESERVED. On an I/O error during the shared-range lock, `PENDING` is
    /// released and the level goes back to `RESERVED` (or lower when started
    /// below `RESERVED`).
    fn take_exclusive(&mut self) -> Result<()> {
        self.take_exclusive_with(|file| set(file, Kind::Write, SHARED_FIRST, SHARED_SIZE))
    }

    #[cfg(test)]
    pub(super) fn take_exclusive_with_shared_lock(
        &mut self,
        lock_shared: fn(&File) -> Result<bool>,
    ) -> Result<()> {
        self.take_exclusive_with(lock_shared)
    }

    fn take_exclusive_with(&mut self, lock_shared: fn(&File) -> Result<bool>) -> Result<()> {
        let mut table = table();
        let entry = entry(&mut table, self.key);
        let prev = self.level;
        if self.level < Level::Pending {
            if self.level != entry.level {
                return Err(busy());
            }
            if !set(self.file(), Kind::Write, PENDING_BYTE, 1)? {
                return Err(busy());
            }
            entry.level = Level::Pending;
            self.level = Level::Pending;
        }
        if entry.shared > 1 {
            return Err(busy());
        }
        match lock_shared(self.file()) {
            Ok(true) => {
                entry.level = Level::Exclusive;
                self.level = Level::Exclusive;
                Ok(())
            }
            Ok(false) => Err(busy()),
            Err(err) => {
                // Only Busy keeps PENDING. Restore RESERVED (or the lower
                // level when started below RESERVED) after an I/O error.
                let restore = prev.min(Level::Reserved);
                let _ = set(self.file(), Kind::Free, PENDING_BYTE, 1);
                entry.level = restore;
                self.level = restore;
                Err(err)
            }
        }
    }

    /// Go down to the level `to`: SHARED keeps the read lock, NONE drops
    /// all locks of this handle.
    pub fn unlock(&mut self, to: Level) {
        if self.level <= to {
            return;
        }
        let mut table = table();
        let entry = entry(&mut table, self.key);
        if self.level > Level::Shared {
            if self.level == Level::Exclusive {
                let _ = set(self.file(), Kind::Read, SHARED_FIRST, SHARED_SIZE);
            }
            // The pending byte and the reserved byte.
            let _ = set(self.file(), Kind::Free, PENDING_BYTE, 2);
            entry.level = Level::Shared;
            self.level = Level::Shared;
        }
        if to == Level::None {
            entry.shared -= 1;
            if entry.shared == 0 {
                let _ = set(self.file(), Kind::Free, 0, 0);
                entry.level = Level::None;
            }
            self.level = Level::None;
        }
        entry.release_spares();
    }

    /// Take a lock on one byte of a `-shm` file, shared or exclusive. A lock
    /// that another handle or another process holds gives [`Error::Busy`],
    /// and the handle keeps what it had. The handle can go from shared to
    /// exclusive when no other handle holds the byte, and from exclusive to
    /// shared with no time between the two in which the byte is free.
    ///
    /// The process lock is set for the first shared holder, and for the
    /// exclusive holder. It is released with the last holder.
    pub fn shm_lock(&mut self, byte: ShmByte, exclusive: bool) -> Result<()> {
        let mut table = table();
        let entry = entry(&mut table, self.key);
        let state = &mut entry.bytes[byte.number()];
        let held = self.shm[byte.number()];
        if exclusive {
            if held == Held::Exclusive {
                return Ok(());
            }
            let others = state.shared - usize::from(held == Held::Shared);
            if others > 0 || state.exclusive {
                return Err(busy());
            }
            if !set(self.file(), Kind::Write, byte.offset(), 1)? {
                return Err(busy());
            }
            state.shared -= usize::from(held == Held::Shared);
            state.exclusive = true;
            self.shm[byte.number()] = Held::Exclusive;
        } else if held == Held::Exclusive {
            // No other process has a lock on the byte now, so this works.
            set(self.file(), Kind::Read, byte.offset(), 1)?;
            (state.exclusive, state.shared) = (false, 1);
            self.shm[byte.number()] = Held::Shared;
        } else if held == Held::No {
            if state.exclusive {
                return Err(busy());
            }
            if state.shared == 0 && !set(self.file(), Kind::Read, byte.offset(), 1)? {
                return Err(busy());
            }
            state.shared += 1;
            self.shm[byte.number()] = Held::Shared;
        }
        Ok(())
    }

    /// Release the lock of this handle on one byte of a `-shm` file. The
    /// process lock goes with the last holder.
    pub fn shm_unlock(&mut self, byte: ShmByte) {
        let mut table = table();
        let entry = entry(&mut table, self.key);
        self.release_shm(entry, byte);
    }

    /// Release what this handle holds of `byte`. The caller holds
    /// the table.
    fn release_shm(&mut self, entry: &mut Entry, byte: ShmByte) {
        let slot = byte.number();
        let state = &mut entry.bytes[slot];
        let last = match self.shm[slot] {
            Held::No => return,
            Held::Exclusive => {
                state.exclusive = false;
                true
            }
            Held::Shared => {
                state.shared -= 1;
                state.shared == 0
            }
        };
        self.shm[slot] = Held::No;
        if last {
            let _ = set(self.file(), Kind::Free, byte.offset(), 1);
        }
        entry.release_spares();
    }

    /// True when another handle or another process holds RESERVED or more.
    pub fn reserved_by_other(&self) -> Result<bool> {
        let mut table = table();
        let entry = entry(&mut table, self.key);
        if entry.level > Level::Shared && self.level <= Level::Shared {
            return Ok(true);
        }
        let mut lock = flock(Kind::Write, RESERVED_BYTE, 1);
        fcntl(self.file(), FcntlArg::F_GETLK(&mut lock)).map_err(lock_error)?;
        Ok(lock.l_type != code(Kind::Free))
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        self.unlock(Level::None);
        let mut table = table();
        let entry = entry(&mut table, self.key);
        let mut bytes = vec![ShmByte::WRITE, ShmByte::CHECKPOINT, ShmByte::RECOVER];
        bytes.extend(ShmByte::READ_MARKS);
        bytes.push(ShmByte::DMS);
        for byte in bytes {
            self.release_shm(entry, byte);
        }
        entry.users -= 1;
        if entry.users == 0 {
            table.retain(|e| e.key != self.key);
        }
        // The close of the file drops all locks of the process on it. It is
        // here, while this thread has the table: later, another thread can
        // have a new entry with locks for the same file.
        self.file = None;
    }
}

/// The entry of `key`. A [`Locked`] keeps its entry in the table.
fn entry(table: &mut [Entry], key: (u64, u64)) -> &mut Entry {
    table
        .iter_mut()
        .find(|e| e.key == key)
        .expect("a handle keeps its table entry")
}

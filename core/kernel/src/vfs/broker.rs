//! The inode store as the kernel sees it ([`Store`]): either a [`LocalStore`] in this process, or
//! one served by a host broker over a private AF_UNIX socket ([`Store::remote`], [`serve`]).
//!
//! The remote protocol speaks only guest inode numbers: no SQL and no host paths cross it. Each
//! request is one frame (an op tag, then its arguments) answered by one reply frame (0 and the
//! value, or 1 and an errno); object files ride along as attached descriptors. Calls are strictly
//! serialized: the client sends one request and waits for its reply.
//!
//! [`Store::transaction`] opens a scope on the host, which runs the scope's requests inside
//! [`LocalStore::transaction`] and commits before acknowledging its end; a failed or panicking
//! closure, or a lost connection, rolls the whole scope back. [`Store::readdir`] holds a host
//! snapshot the same way across its pages.
//!
//! # The store API over the protocol
//!
//! Every [`LocalStore`] method the kernel calls is forwarded as an op, answered on this side, or
//! refused. The worker is isolated: nothing here lets it name a host path or hold a directory
//! descriptor, and the host checks every attached descriptor against the objects it handed out.
//!
//! | Method | Remote handling | Why |
//! |---|---|---|
//! | `inode_transaction` | scope `TXN_INODE` | upstream's per-inode writer scope; rolled back on drop like `TXN` |
//! | `remove_checked` | `TXN_INODE` + `REMOVE_LOOKUP`, check here, `REMOVE_FOUND` | the check is kernel code; the host refuses either half outside a scope (EPROTO) and a victim the name no longer resolves to (ESTALE) |
//! | `flags`, `set_flags` | `FLAGS`, `SET_FLAGS` | inode flags live in the database |
//! | `set_flags_open` | `SET_FLAGS_OPEN` + descriptor | the host uses its own pin of an object it issued for that inode (EBADF otherwise) |
//! | `accessed` | `ACCESSED` + optional descriptor | relatime needs the database and the object's host stat; same pin check |
//! | `touch_ctime` | `TOUCH_CTIME` | database write |
//! | `tree_root`, `linked_dir`, `linked_name`, `is_ancestor` | `TREE_ROOT`, `LINKED_DIR` (inode only, host rereads the row), `LINKED_NAME`, `IS_ANCESTOR` | dentry walks over host state |
//! | `dentry_count` | `DENTRY_COUNT` | database count |
//! | `stat_open` (was `fill_from_object`) | `ROW` returns stat, held time and atime; this side `fstat`s its descriptor | upstream dropped `fill_from_object`; [`apply_open_stat`] does the same merge |
//! | `remove_privs(keep_setid, keep_sgid)` | `REMOVE_PRIVS` with both flags | upstream's `keep_sgid` decides with the group-exec bit on the host |
//! | `create_tmpfile` | `CREATE_TMPFILE` (default ACL entries inline), object attached | a new inode and object, issued and pinned like `CREATE_FILE` |
//! | `release_tmpfile`, `is_linkable_tmpfile`, `linkable_tmpfiles`, `pending_releases` | `RELEASE_TMPFILE`, `IS_LINKABLE_TMPFILE`, `LINKABLE_TMPFILES`, `PENDING_RELEASES` | O_TMPFILE state is the host store's; release also drops the host pin once unlinked |
//! | `has_pending_release`, `has_linkable_tmpfiles`, `has_sweep_work` | `SWEEP_STATE`, cached until an op that can change it | polled on every syscall exit; a round trip each time would double the traffic |
//! | `lookup`, `kind`, `readlink`, `parent`, `parent_and_name`, `flags`, `has_file_caps`, `held`, `attrs`, and `stat` except of regular files | their ops, replies cached until an op that can change them (`Remote::invalidate`) | a program start resolves the same paths dozens of times, and a package install does between creating files |
//! | `mkdir`, `create_file`, `symlink`, `mknod` | their ops; the reply also carries the attributes of the new inode and of its directory, which answer the queries above, and a directory made here answers for the names it lacks (`Remote::complete`) | an install asks some ten questions around every file it creates |
//! | `snapshot` | here: runs the closure | nothing else changes the store meanwhile |
//! | `create_ephemeral_dir`, `ephemeral_id` | `CREATE_EPHEMERAL_DIR`, `EPHEMERAL_ID` (cached) | tmpfs trees live in the host store's memory for this connection; they go when it drops |
//! | `is_ephemeral` | here: `ino >= EPHEMERAL_INO_BASE`; `IS_EPHEMERAL` only after a link into tmpfs | adoption keeps a store number, which only the host can tell apart |
//! | `object_modified` | batched, sent as `OBJECTS_MODIFIED` ahead of the next request in its frame | marks the host's object-stat cache stale; never needs a reply of its own |
//! | `cache_object_stat` | `CACHE_OBJECT_STAT` (inode only) | the host `fstat`s its own object; a descriptor from this side is not trusted for stats |
//! | `open_object_readonly` | `OPEN_OBJECT_READONLY`, object attached | issued and pinned like `OPEN_OBJECT` |
//! | `mapping_object` | `MAPPING_OBJECT`, object attached | the host takes upstream's shared flock on the description it sends; its own pin is a fresh description, so the lock lasts exactly as long as this side's mapping |
//! | (none: client bookkeeping) | `FORGET` | at end-of-syscall sweeps, past a threshold of pinned inodes, this side names those no description, mapping or executable still uses; the host drops their pins |
//! | `try_share` | `TRY_SHARE` | the exclusive probe of both objects runs and ends inside the host op |
//! | `make_private` | `MAKE_PRIVATE` | the host unshares, copies and finishes in one request (see `syscall::fs::make_private_checked`) |
//! | `unshare`, `finish_unshare`, `abandon_unshare`, `open_unshare` | refused (EOPNOTSUPP) | an [`Unshare`] job carries host objects not yet issued for any inode; remote callers use `MAKE_PRIVATE` |
//! | `open_provider_object`, `truncate_host_object` | refused (EOPNOTSUPP) | the Files app's provider path; it pins by host description and never runs in a workspace |
//! | `retire_document`, `has_retired_documents`, `document_generation` | refused (EOPNOTSUPP) | document IDs belong to the Files app's provider |
//! | `is_metadata_durable` | here: false | fsync always asks the host (`REMOTE_SYNC`) |
//! | `maybe_flush_pending_obj_stats` | here: nothing | the unlocked stat cache exists only in a local store |
//! | `dbt_cache_dir` (as [`Store::dbt_cache`]) | `TRANSLATIONS`, a socket attached | the cache is used off the kernel lock, so a host thread serves it apart from the store ([`translations`]) |
//! | `boot_activity` (tests) | here: zeros | counters of a local open |
//!
//! Locks: the database writer lock is held only inside a host scope, which a dropped connection
//! or `SCOPE_IDLE` rolls back. Host flocks are taken either within one op (`TRY_SHARE`) or on a
//! description that is handed to this side (`MAPPING_OBJECT`); the latter ends when this side
//! closes the description or dies. When the connection drops the host closes its pins.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use appine_hal::FsStats;

use super::broker_wire::{Channel, MAX_FRAME};
use super::store::{
    DirEntry, DirListing, EPHEMERAL_INO_BASE, FileTime, Ino, LocalStore, MappingObject, Meta, Stat,
    Unshare, apply_open_stat,
};
use super::translations;
use super::workspace_files::{self, Change as FileChange};
use crate::dbt_cache::CachePlace;
use crate::errno::Errno;

/// The longest the client waits for a reply (commits may flush files on the host).
/// shortcut: fixed deadline, a host op slower than this drops the connection; make it per-op if seen.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// Host file callers wait for the worker to poll; keep that wait distinct from guest RPCs.
const HOST_FILE_TIMEOUT: Duration = Duration::from_secs(3);

/// The longest the host keeps a scope (holding the database lock) open waiting for the next
/// request; past it the scope is rolled back and the connection dropped.
const SCOPE_IDLE: Duration = Duration::from_secs(30);

// Reply tag, vector length, and each entry's name length + inode + mode.
const DIR_PAGE: u32 = ((MAX_FRAME - 5) / (16 + super::NAME_MAX)) as u32;
// The host's ceiling on live pins, not a rate limit: a new pin over it returns EMFILE, while
// non-descriptor calls, including timestamps on already-issued objects, still work. A transfer
// leaves no host state, so only pins are bounded.
const OBJECT_PINS: usize = 1024;
// The client sweeps unused pins ([`Store::forget_unused`]) once it holds this many, and then
// only after this many more again, so a workload with many files truly open does not rescan the
// tasks on every syscall.
const FORGET_AT: usize = OBJECT_PINS * 3 / 4;
const FORGET_STEP: usize = OBJECT_PINS / 4;
// Bounds the worker's memory for remembered replies; they are all dropped when full.
const MAX_REPLIES: usize = 16 * 1024;

/// Request tags.
mod op {
    pub const TXN: u8 = 1;
    pub const SNAPSHOT: u8 = 2;
    pub const END: u8 = 3;
    // 10 was a lookup without the child's type.
    pub const STAT: u8 = 12;
    pub const ROW: u8 = 13;
    pub const HELD: u8 = 14;
    pub const HOST_WRITING: u8 = 15;
    pub const ATTRS: u8 = 16;
    pub const KIND: u8 = 17;
    pub const READLINK: u8 = 18;
    pub const PARENT: u8 = 19;
    pub const READDIR: u8 = 20;
    pub const FS_STATS: u8 = 21;
    pub const LOOKUP_KIND: u8 = 22;
    pub const PARENT_NAME: u8 = 23;
    pub const MKDIR: u8 = 30;
    pub const CREATE_FILE: u8 = 31;
    pub const CREATE_DETACHED_DIR: u8 = 32;
    pub const REMOVE_DETACHED_DIR: u8 = 33;
    pub const CREATE_ANONYMOUS: u8 = 34;
    pub const SYMLINK: u8 = 35;
    pub const MKNOD: u8 = 36;
    pub const LINK: u8 = 37;
    pub const SET_MODE: u8 = 38;
    pub const SET_OWNER: u8 = 39;
    pub const REMOVE_PRIVS: u8 = 40;
    pub const HAS_FILE_CAPS: u8 = 41;
    pub const SET_OWNER_MODE: u8 = 42;
    pub const UNLINK: u8 = 43;
    pub const RMDIR: u8 = 44;
    pub const RENAME: u8 = 45;
    pub const SET_XATTR: u8 = 46;
    pub const GET_XATTR: u8 = 47;
    pub const LIST_XATTR: u8 = 48;
    pub const REMOVE_XATTR: u8 = 49;
    pub const SET_TIMES: u8 = 50;
    pub const SET_TIMES_OPEN: u8 = 51;
    pub const TAKE_CHANGED_DIRS: u8 = 52;
    pub const COMMIT: u8 = 53;
    pub const SYNC: u8 = 54;
    pub const OPEN_OBJECT: u8 = 60;
    pub const OPEN_OBJECT_APPEND: u8 = 61;
    pub const TRUNCATE: u8 = 62;
    pub const SHARE: u8 = 63;
    pub const MAKE_PRIVATE: u8 = 64;
    pub const RELEASE: u8 = 65;
    pub const WORKSPACE_FILES: u8 = 66;
    pub const TXN_INODE: u8 = 4;
    pub const FLAGS: u8 = 70;
    pub const SET_FLAGS: u8 = 71;
    pub const SET_FLAGS_OPEN: u8 = 72;
    pub const TREE_ROOT: u8 = 73;
    pub const LINKED_DIR: u8 = 74;
    pub const LINKED_NAME: u8 = 75;
    pub const IS_ANCESTOR: u8 = 76;
    pub const TOUCH_CTIME: u8 = 77;
    pub const ACCESSED: u8 = 78;
    pub const REMOVE_LOOKUP: u8 = 79;
    pub const REMOVE_FOUND: u8 = 80;
    pub const CREATE_TMPFILE: u8 = 81;
    pub const RELEASE_TMPFILE: u8 = 82;
    pub const IS_LINKABLE_TMPFILE: u8 = 83;
    pub const SWEEP_STATE: u8 = 84;
    pub const PENDING_RELEASES: u8 = 85;
    pub const LINKABLE_TMPFILES: u8 = 86;
    pub const CREATE_EPHEMERAL_DIR: u8 = 87;
    pub const IS_EPHEMERAL: u8 = 88;
    pub const EPHEMERAL_ID: u8 = 89;
    pub const OBJECTS_MODIFIED: u8 = 90;
    pub const CACHE_OBJECT_STAT: u8 = 91;
    pub const DENTRY_COUNT: u8 = 92;
    pub const OPEN_OBJECT_READONLY: u8 = 93;
    pub const MAPPING_OBJECT: u8 = 94;
    pub const TRY_SHARE: u8 = 95;
    pub const CREATE_MEMFD: u8 = 96;
    pub const SET_TRACK_CHANGED_DIRS: u8 = 98;
    pub const FORGET: u8 = 99;
    pub const TRANSLATIONS: u8 = 100;

    /// Requests that may carry a descriptor: one the host handed out for the same inode.
    pub fn takes_file(tag: u8) -> bool {
        matches!(tag, SET_TIMES_OPEN | SET_FLAGS_OPEN | ACCESSED)
    }

    /// Requests that change nothing the client caches ([`super::Remote::sweep`]).
    pub fn reads(tag: u8) -> bool {
        matches!(
            tag,
            SNAPSHOT
                | LOOKUP_KIND
                | STAT
                | ROW
                | HELD
                | HOST_WRITING
                | ATTRS
                | KIND
                | READLINK
                | PARENT
                | PARENT_NAME
                | READDIR
                | FS_STATS
                | GET_XATTR
                | LIST_XATTR
                | HAS_FILE_CAPS
                | FLAGS
                | TREE_ROOT
                | LINKED_DIR
                | LINKED_NAME
                | IS_ANCESTOR
                | IS_LINKABLE_TMPFILE
                | SWEEP_STATE
                | PENDING_RELEASES
                | LINKABLE_TMPFILES
                | IS_EPHEMERAL
                | EPHEMERAL_ID
                | DENTRY_COUNT
                | WORKSPACE_FILES
                | TRANSLATIONS
        )
    }

    /// Requests whose successful reply the client remembers until [`super::Remote::invalidate`]
    /// drops it.
    pub fn remembered(tag: u8) -> bool {
        matches!(
            tag,
            LOOKUP_KIND
                | KIND
                | READLINK
                | PARENT
                | PARENT_NAME
                | FLAGS
                | HAS_FILE_CAPS
                | ATTRS
                | STAT
                | HELD
        )
    }

    /// Requests that make an inode and reply with its number first.
    pub fn creates(tag: u8) -> bool {
        matches!(
            tag,
            CREATE_FILE
                | MKDIR
                | SYMLINK
                | MKNOD
                | CREATE_ANONYMOUS
                | CREATE_MEMFD
                | CREATE_TMPFILE
                | CREATE_DETACHED_DIR
                | CREATE_EPHEMERAL_DIR
        )
    }
}

// ---- Codec ----

pub(super) trait Enc {
    fn enc(&self, w: &mut Vec<u8>);
}

pub(super) trait Dec: Sized {
    fn dec(r: &mut &[u8]) -> Result<Self, Errno>;
}

pub(super) fn take<'a>(r: &mut &'a [u8], n: usize) -> Result<&'a [u8], Errno> {
    if r.len() < n {
        return Err(Errno::EPROTO);
    }
    let (a, b) = r.split_at(n);
    *r = b;
    Ok(a)
}

macro_rules! int {
    ($($t:ty),*) => {$(
        impl Enc for $t {
            fn enc(&self, w: &mut Vec<u8>) {
                w.extend_from_slice(&self.to_le_bytes());
            }
        }
        impl Dec for $t {
            fn dec(r: &mut &[u8]) -> Result<Self, Errno> {
                Ok(<$t>::from_le_bytes(take(r, size_of::<$t>())?.try_into().unwrap()))
            }
        }
    )*};
}
int!(u8, u16, u32, u64, i32, i64);

impl Enc for bool {
    fn enc(&self, w: &mut Vec<u8>) {
        w.push(*self as u8);
    }
}
impl Dec for bool {
    fn dec(r: &mut &[u8]) -> Result<Self, Errno> {
        match u8::dec(r)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Errno::EPROTO),
        }
    }
}

impl Enc for () {
    fn enc(&self, _: &mut Vec<u8>) {}
}
impl Dec for () {
    fn dec(_: &mut &[u8]) -> Result<Self, Errno> {
        Ok(())
    }
}

impl<T: Enc + ?Sized> Enc for &T {
    fn enc(&self, w: &mut Vec<u8>) {
        (**self).enc(w);
    }
}

impl Enc for [u8] {
    fn enc(&self, w: &mut Vec<u8>) {
        (self.len() as u32).enc(w);
        w.extend_from_slice(self);
    }
}
impl Enc for Vec<u8> {
    fn enc(&self, w: &mut Vec<u8>) {
        self.as_slice().enc(w);
    }
}
impl Dec for Vec<u8> {
    fn dec(r: &mut &[u8]) -> Result<Self, Errno> {
        let n = u32::dec(r)? as usize;
        Ok(take(r, n)?.to_vec())
    }
}

impl<T: Enc> Enc for Option<T> {
    fn enc(&self, w: &mut Vec<u8>) {
        match self {
            None => w.push(0),
            Some(v) => {
                w.push(1);
                v.enc(w);
            }
        }
    }
}
impl<T: Dec> Dec for Option<T> {
    fn dec(r: &mut &[u8]) -> Result<Self, Errno> {
        Ok(if bool::dec(r)? {
            Some(T::dec(r)?)
        } else {
            None
        })
    }
}

/// Lists of non-byte elements (each element takes at least one byte, which bounds the length).
macro_rules! list {
    ($($t:ty),*) => {$(
        impl Enc for Vec<$t> {
            fn enc(&self, w: &mut Vec<u8>) {
                (self.len() as u32).enc(w);
                self.iter().for_each(|v| v.enc(w));
            }
        }
        impl Dec for Vec<$t> {
            fn dec(r: &mut &[u8]) -> Result<Self, Errno> {
                let n = u32::dec(r)? as usize;
                if n > r.len() {
                    return Err(Errno::EPROTO);
                }
                (0..n).map(|_| <$t>::dec(r)).collect()
            }
        }
    )*};
}
list!(u64, Vec<u8>, DirEntry, (u16, u16, u32));

macro_rules! tuple {
    ($($i:tt $t:ident),+) => {
        impl<$($t: Enc),+> Enc for ($($t,)+) {
            fn enc(&self, w: &mut Vec<u8>) {
                $(self.$i.enc(w);)+
            }
        }
        impl<$($t: Dec),+> Dec for ($($t,)+) {
            fn dec(r: &mut &[u8]) -> Result<Self, Errno> {
                Ok(($(<$t>::dec(r)?,)+))
            }
        }
    };
}
tuple!(0 A, 1 B);
tuple!(0 A, 1 B, 2 C);
tuple!(0 A, 1 B, 2 C, 3 D);
tuple!(0 A, 1 B, 2 C, 3 D, 4 E);
tuple!(0 A, 1 B, 2 C, 3 D, 4 E, 5 F);

macro_rules! record {
    ($t:ident { $($f:ident),* }) => {
        impl Enc for $t {
            fn enc(&self, w: &mut Vec<u8>) {
                $(self.$f.enc(w);)*
            }
        }
        impl Dec for $t {
            fn dec(r: &mut &[u8]) -> Result<Self, Errno> {
                Ok($t { $($f: Dec::dec(r)?),* })
            }
        }
    };
}
record!(Stat {
    ino,
    mode,
    flags,
    nlink,
    uid,
    gid,
    rdev,
    size,
    atime_ns,
    btime_ns,
    mtime_ns,
    ctime_ns,
    blocks,
    access_acl,
    default_acl
});
record!(DirEntry { name, ino, mode });
record!(FsStats {
    block_size,
    blocks,
    free,
    available,
    files,
    files_free
});

type Acl = Option<Arc<[super::acl::AclEntry]>>;
impl Enc for Acl {
    fn enc(&self, w: &mut Vec<u8>) {
        self.as_ref().map(|acl| acl.to_vec()).enc(w);
    }
}
impl Dec for Acl {
    fn dec(r: &mut &[u8]) -> Result<Self, Errno> {
        Ok(Option::<Vec<super::acl::AclEntry>>::dec(r)?.map(Arc::from))
    }
}

impl Enc for FileTime {
    fn enc(&self, w: &mut Vec<u8>) {
        match *self {
            FileTime::Now => w.push(0),
            FileTime::At(ns) => {
                w.push(1);
                ns.enc(w);
            }
        }
    }
}
impl Dec for FileTime {
    fn dec(r: &mut &[u8]) -> Result<Self, Errno> {
        Ok(if bool::dec(r)? {
            FileTime::At(i64::dec(r)?)
        } else {
            FileTime::Now
        })
    }
}

/// A reply frame: 0 and the value, or 1 and the errno.
pub(super) fn reply<T: Enc>(r: Result<T, Errno>) -> Vec<u8> {
    let mut w = Vec::new();
    match r {
        Ok(v) => {
            w.push(0);
            v.enc(&mut w);
        }
        Err(e) => {
            w.push(1);
            e.0.enc(&mut w);
        }
    }
    w
}

pub(super) fn io_errno(e: io::Error) -> Errno {
    e.raw_os_error().map_or(Errno::EIO, Errno)
}

/// Waits until `sock` has something to read (or is closed); None waits indefinitely.
fn wait_readable(sock: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut p = libc::pollfd {
        fd: sock.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let ms = deadline.map_or(-1, |d| {
            d.saturating_duration_since(Instant::now())
                .as_millis()
                .min(i32::MAX as u128) as i32
        });
        // SAFETY: p is a valid pollfd for the duration of the call
        match unsafe { libc::poll(&mut p, 1, ms) } {
            0 => return Err(ErrorKind::TimedOut.into()),
            n if n > 0 => return Ok(()),
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

/// The host identity (device, inode) of an object file.
fn object_id(f: &File) -> Result<(u64, u64), Errno> {
    let m = f.metadata().map_err(io_errno)?;
    Ok((m.dev(), m.ino()))
}

/// Forwards one request to the store thread at the other end of `sock`.
#[cfg(test)]
pub fn relay(
    sock: UnixStream,
    request: &[u8],
    file: Option<&File>,
) -> io::Result<(Vec<u8>, Option<File>)> {
    relay_within(sock, request, file, CALL_TIMEOUT)
}

/// One exchange over `sock` with a caller-chosen deadline for the reply's first byte.
fn relay_within(
    sock: UnixStream,
    request: &[u8],
    file: Option<&File>,
    timeout: Duration,
) -> io::Result<(Vec<u8>, Option<File>)> {
    let ch = Channel::new(sock.try_clone()?)?;
    ch.send(request, file)?;
    wait_readable(&sock, Some(timeout))?;
    ch.recv()
}

// ---- Client ----

type Exchange = dyn Fn(&[u8], Option<&File>) -> io::Result<(Vec<u8>, Option<File>)> + Send;

/// The kernel's side of a broker connection.
struct Remote {
    exchange: Box<Exchange>,
    /// The connection failed or went out of step: every further call fails with EIO.
    dead: Cell<bool>,
    /// Inside a host scope ([`Store::transaction`], [`Store::readdir`]).
    in_scope: Cell<bool>,
    /// Successful replies by request ([`op::remembered`], and [`op::ACCESSED`] under relatime):
    /// a round trip wakes another process. Valid because only this
    /// connection changes the store ([`Remote::invalidate`]), apart from host file saves, which
    /// [`Store::workspace_poll`] reports. No [`op::STAT`] of a regular file: guest writes and
    /// mappings change its size and times without a request.
    replies: RefCell<HashMap<Vec<u8>, Vec<u8>>>,
    /// Directories made here whose every entry `replies` holds: any other name is absent.
    complete: RefCell<HashSet<Ino>>,
    workspace: RefCell<WorkspaceGuest>,
    file_poll: Cell<bool>,
    /// Objects the guest changed since the last call: the host re-reads their stats
    /// ([`LocalStore::object_modified`]) before it answers anything else.
    modified: RefCell<HashSet<Ino>>,
    /// The host's (pending release, linkable O_TMPFILE) sweep state, until the next change.
    sweep: Cell<Option<(bool, bool)>>,
    /// The directory-tracking state the host last acknowledged.
    track_changed_dirs: Cell<Option<bool>>,
    /// A persistent inode may have been linked into tmpfs ([`LocalStore::is_ephemeral`]).
    may_adopt: Cell<bool>,
    ephemeral_id: Cell<Option<[u8; 16]>>,
    /// Unlinked ephemeral inodes whose last descriptor closed while still mapped on the guest.
    mapped_ephemeral: RefCell<HashSet<Ino>>,
    /// Inodes the host may hold a pin for, and the count at which to sweep them next.
    pinned: RefCell<HashSet<Ino>>,
    forget_at: Cell<usize>,
}

const MAX_FILE_SWEEP: usize = 8_192;

#[derive(Default)]
struct WorkspaceGuest {
    dirty: HashSet<Ino>,
    reset_revisions: bool,
    writes: HashMap<Ino, usize>,
    mappings: HashMap<(u64, u64), Ino>,
}

impl WorkspaceGuest {
    fn dirty(&mut self, ino: Ino) {
        if self.dirty.len() >= MAX_FILE_SWEEP {
            self.dirty.clear();
            self.reset_revisions = true;
        } else if !self.reset_revisions {
            self.dirty.insert(ino);
        }
    }
}

/// A host object write for which the guest may release the BKL.
pub(crate) struct WorkspaceWrite<'a>(&'a Remote, Ino);

impl Drop for WorkspaceWrite<'_> {
    fn drop(&mut self) {
        let mut guest = self.0.workspace.borrow_mut();
        if let Some(count) = guest.writes.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                guest.writes.remove(&self.1);
            }
        }
        guest.dirty(self.1);
    }
}

impl Remote {
    fn call<R: Dec>(
        &self,
        tag: u8,
        args: impl Enc,
        file: Option<&File>,
    ) -> Result<(R, Option<File>), Errno> {
        if self.dead.get() {
            return Err(Errno::EIO);
        }
        let mut w = vec![tag];
        args.enc(&mut w);
        if w.len() > MAX_FRAME {
            return Err(Errno::E2BIG);
        }
        // shortcut: a remembered relatime access skips relatime's once-a-day refresh until the
        // inode next changes; remember the time too if a guest depends on it.
        let remember = op::remembered(tag) || tag == op::ACCESSED && w.ends_with(&[1]);
        if remember && let Some(data) = self.replies.borrow().get(&w) {
            return R::dec(&mut &data[1..]).map(|v| (v, None));
        }
        let modified: Vec<Ino> = match tag {
            op::OBJECTS_MODIFIED => Vec::new(),
            _ => self.modified.borrow_mut().drain().collect(),
        };
        let mut frame = Vec::new();
        if !modified.is_empty() {
            // Ahead of the request in the same frame ([`Server::request`]) when it fits
            frame.push(op::OBJECTS_MODIFIED);
            modified.enc(&mut frame);
            if frame.len() + w.len() > MAX_FRAME {
                frame.clear();
                self.call::<()>(op::OBJECTS_MODIFIED, modified, None)?;
            } else {
                frame.extend_from_slice(&w);
            }
        }
        if self.invalidate(tag, &w[1..]).is_err() {
            self.forget_replies();
        }
        let got = (self.exchange)(if frame.is_empty() { &w } else { &frame }, file);
        let (data, fd) = match got {
            Ok(v) => v,
            // Refused before anything was sent: the connection is still in step
            Err(e) if e.kind() == ErrorKind::InvalidInput => return Err(Errno::E2BIG),
            Err(e) => {
                self.dead.set(true);
                return Err(io_errno(e));
            }
        };
        let mut r = &data[..];
        let res = match u8::dec(&mut r) {
            Ok(0) => R::dec(&mut r).map(Ok),
            Ok(1) => i32::dec(&mut r).map(|e| Err(Errno(e))),
            _ => Err(Errno::EPROTO),
        };
        match res {
            Ok(Ok(v)) if r.is_empty() => {
                if op::creates(tag)
                    && let Ok(ino) = Ino::dec(&mut &data[1..])
                {
                    // The number may have belonged to a deleted inode
                    self.forget_inode(ino);
                }
                let regular = tag == op::STAT
                    && Stat::dec(&mut &data[1..]).is_ok_and(|st| st.kind() == super::mode::S_IFREG);
                if remember && !regular {
                    self.remember(w, data);
                }
                Ok((v, fd))
            }
            Ok(Err(e)) if r.is_empty() => {
                // Rolled back, or a commit that failed
                if tag == op::END {
                    self.forget_replies();
                }
                Err(e)
            }
            _ => {
                self.dead.set(true);
                Err(Errno::EPROTO)
            }
        }
    }

    fn remember(&self, request: Vec<u8>, reply: Vec<u8>) {
        let mut replies = self.replies.borrow_mut();
        if replies.len() >= MAX_REPLIES {
            replies.clear();
            self.complete.borrow_mut().clear();
        }
        replies.insert(request, reply);
    }

    /// Remembers `value` as the host's reply to the request `tag` with `args`.
    fn remember_value(&self, tag: u8, args: impl Enc, value: impl Enc) {
        let mut request = vec![tag];
        args.enc(&mut request);
        self.remember(request, reply(Ok(value)));
    }

    fn forget_replies(&self) {
        self.sweep.set(None);
        self.replies.borrow_mut().clear();
        self.complete.borrow_mut().clear();
    }

    /// Drops what the request `tag` with `args` can change, before it is sent; everything for a
    /// request without a rule here, and (Err) for one that does not decode.
    fn invalidate(&self, tag: u8, args: &[u8]) -> Result<(), Errno> {
        let r = &mut &args[..];
        match tag {
            _ if op::reads(tag) => {}
            op::OPEN_OBJECT
            | op::OPEN_OBJECT_APPEND
            | op::OPEN_OBJECT_READONLY
            | op::MAPPING_OBJECT
            | op::OBJECTS_MODIFIED // Store::object_modified dropped them
            | op::FORGET
            | op::COMMIT
            | op::SYNC
            | op::SET_TRACK_CHANGED_DIRS
            | op::TAKE_CHANGED_DIRS
            | op::TXN
            | op::TXN_INODE
            | op::END // a rollback is answered with an error, which drops everything
            | op::REMOVE_LOOKUP => {}
            op::ACCESSED | op::CACHE_OBJECT_STAT => self.forget_stat(Ino::dec(r)?),
            op::SET_MODE
            | op::SET_OWNER
            | op::SET_OWNER_MODE
            | op::REMOVE_PRIVS
            | op::SET_XATTR
            | op::REMOVE_XATTR
            | op::SET_TIMES
            | op::SET_TIMES_OPEN
            | op::SET_FLAGS
            | op::SET_FLAGS_OPEN
            | op::TOUCH_CTIME
            | op::TRUNCATE => self.forget_inode(Ino::dec(r)?),
            op::CREATE_FILE | op::MKDIR | op::SYMLINK | op::MKNOD => {
                self.forget_name(Ino::dec(r)?, &Vec::dec(r)?);
            }
            op::CREATE_ANONYMOUS | op::CREATE_MEMFD | op::CREATE_TMPFILE => self.sweep.set(None),
            op::RELEASE | op::RELEASE_TMPFILE => {
                self.sweep.set(None);
                self.forget_inode(Ino::dec(r)?);
            }
            op::LINK => {
                self.sweep.set(None);
                self.forget_name(Ino::dec(r)?, &Vec::dec(r)?);
                self.forget_inode(Ino::dec(r)?);
            }
            op::REMOVE_FOUND => {
                let (dir, name, rmdir, ino): (Ino, Vec<u8>, bool, Ino) = Dec::dec(r)?;
                if rmdir {
                    self.forget_replies();
                } else {
                    self.sweep.set(None);
                    self.forget_name(dir, &name);
                    self.forget_inode(ino);
                }
            }
            op::RENAME => {
                let names: [(Ino, Vec<u8>); 2] = [Dec::dec(r)?, Dec::dec(r)?];
                // The inodes behind both names change too: known only if both were looked up
                let [Some(old), Some(new)] =
                    [0, 1].map(|i| self.remembered_child(names[i].0, &names[i].1))
                else {
                    self.forget_replies();
                    return Ok(());
                };
                self.sweep.set(None);
                names.iter().for_each(|(dir, name)| self.forget_name(*dir, name));
                [old, new].into_iter().flatten().for_each(|i| self.forget_inode(i));
            }
            _ => self.forget_replies(),
        }
        Ok(())
    }

    /// What a lookup of `name` in `dir` finds, when known here.
    fn remembered_child(&self, dir: Ino, name: &[u8]) -> Option<Option<Ino>> {
        let mut request = vec![op::LOOKUP_KIND];
        (dir, name).enc(&mut request);
        let replies = self.replies.borrow();
        let Some(data) = replies.get(&request) else {
            return self.complete.borrow().contains(&dir).then_some(None);
        };
        let child: Option<(Ino, Option<u32>)> = Dec::dec(&mut &data[1..]).ok()?;
        Some(child.map(|(ino, _)| ino))
    }

    /// An entry `name` of `dir` changes, and with it `dir`'s times, size and link count.
    fn forget_name(&self, dir: Ino, name: &[u8]) {
        let mut request = vec![op::LOOKUP_KIND];
        (dir, name).enc(&mut request);
        self.replies.borrow_mut().remove(&request);
        self.complete.borrow_mut().remove(&dir);
        self.forget_stat(dir);
    }

    /// `ino`'s times, size or link count change.
    fn forget_stat(&self, ino: Ino) {
        self.forget_tags(ino, &[op::STAT, op::ATTRS]);
        self.forget_accessed(ino);
    }

    /// `ino`'s times change: a read then updates its atime again.
    fn forget_accessed(&self, ino: Ino) {
        let mut accessed = vec![op::ACCESSED];
        (ino, true).enc(&mut accessed);
        self.replies.borrow_mut().remove(&accessed);
    }

    fn forget_inode(&self, ino: Ino) {
        self.forget_stat(ino);
        self.forget_tags(
            ino,
            &[
                op::KIND,
                op::READLINK,
                op::PARENT,
                op::PARENT_NAME,
                op::FLAGS,
                op::HAS_FILE_CAPS,
                op::HELD,
            ],
        );
    }

    fn forget_tags(&self, ino: Ino, tags: &[u8]) {
        let mut replies = self.replies.borrow_mut();
        let mut request = vec![0];
        ino.enc(&mut request);
        for &tag in tags {
            request[0] = tag;
            replies.remove(&request);
        }
    }

    /// Makes `name` in `parent` (request `tag` with `args`). The reply ([`made`]) also answers
    /// what the guest asks about a new inode and its directory next.
    fn create(
        &self,
        tag: u8,
        parent: Ino,
        name: &[u8],
        args: impl Enc,
    ) -> Result<(Ino, Option<File>), Errno> {
        let complete = self.complete.borrow().contains(&parent);
        let ((ino, st, dir), file): ((Ino, Stat, Stat), _) = self.call(tag, args, None)?;
        // Before the replies: running out of room for those clears both
        if complete {
            self.complete.borrow_mut().insert(parent);
        }
        if st.is_dir() {
            self.complete.borrow_mut().insert(ino);
        }
        let kind = st.kind();
        self.remember_value(op::LOOKUP_KIND, (parent, name), Some((ino, Some(kind))));
        self.remember_value(op::KIND, ino, kind);
        self.remember_value(op::ATTRS, ino, &st);
        self.remember_value(op::FLAGS, ino, st.flags);
        self.remember_value(op::HAS_FILE_CAPS, ino, false);
        if kind == super::mode::S_IFREG {
            self.remember_value(op::HELD, ino, false);
        } else {
            self.remember_value(op::STAT, ino, &st);
        }
        self.remember_value(op::ATTRS, parent, &dir);
        self.remember_value(op::STAT, parent, &dir);
        Ok((ino, file))
    }

    fn rpc<R: Dec>(&self, tag: u8, args: impl Enc) -> Result<R, Errno> {
        self.call(tag, args, None).map(|(v, _)| v)
    }

    /// A call whose reply carries an object file the host pinned for the returned inode.
    fn rpc_file(&self, tag: u8, args: impl Enc) -> Result<(Ino, File), Errno> {
        let (ino, fd) = self.call(tag, args, None)?;
        let file = fd.ok_or(Errno::EPROTO)?;
        self.pinned.borrow_mut().insert(ino);
        Ok((ino, file))
    }

    /// Runs `f` inside a host scope (`tag`); nested scopes join the enclosing one.
    fn scope<T>(
        &self,
        store: &Store,
        tag: u8,
        f: impl FnOnce(&Store) -> Result<T, Errno>,
    ) -> Result<T, Errno> {
        self.scope_with(store, tag, (), f)
    }

    /// [`Remote::scope`] whose opening request carries `args` (the inode of
    /// [`op::TXN_INODE`]).
    fn scope_with<T>(
        &self,
        store: &Store,
        tag: u8,
        args: impl Enc,
        f: impl FnOnce(&Store) -> Result<T, Errno>,
    ) -> Result<T, Errno> {
        if self.in_scope.get() {
            return f(store);
        }
        self.rpc::<()>(tag, args)?;
        self.in_scope.set(true);
        /// Ends the scope with a rollback when `f` panics.
        struct Abort<'a>(&'a Remote);
        impl Drop for Abort<'_> {
            fn drop(&mut self) {
                if self.0.in_scope.replace(false) {
                    let _ = self.0.rpc::<()>(op::END, false);
                }
            }
        }
        let guard = Abort(self);
        let r = f(store);
        self.in_scope.set(false);
        drop(guard);
        let end = self.rpc::<()>(op::END, r.is_ok());
        r.and_then(|v| end.map(|()| v))
    }
}

enum Inner {
    Local(LocalStore),
    Remote(Remote),
}

#[cfg(test)]
impl From<LocalStore> for Store {
    fn from(s: LocalStore) -> Store {
        Store(Inner::Local(s))
    }
}

/// An inode store: local, or served by the host broker. Not Sync, like [`LocalStore`].
pub struct Store(Inner);

macro_rules! route {
    ($self:ident, $s:ident => $local:expr, $r:ident => $remote:expr) => {
        match &$self.0 {
            Inner::Local($s) => $local,
            Inner::Remote($r) => $remote,
        }
    };
}

impl Store {
    /// [`LocalStore::create`].
    pub fn create(dir: &Path) -> Result<Store, Errno> {
        LocalStore::create(dir).map(|s| Store(Inner::Local(s)))
    }

    /// [`LocalStore::open`].
    pub fn open(dir: &Path, volatile: &[&[u8]]) -> Result<Store, Errno> {
        LocalStore::open(dir, volatile).map(|s| Store(Inner::Local(s)))
    }

    /// A store served by the host over `sock` ([`serve`] on the other end).
    pub fn remote(sock: UnixStream) -> Result<Store, Errno> {
        let ch = Channel::untimed(sock.try_clone().map_err(io_errno)?);
        Ok(Self::remote_with(move |request, file| {
            ch.send(request, file)?;
            wait_readable(&sock, Some(CALL_TIMEOUT))?;
            ch.recv()
        }))
    }

    /// A store backed by a serialized request/reply transport.
    pub fn remote_with(
        exchange: impl Fn(&[u8], Option<&File>) -> io::Result<(Vec<u8>, Option<File>)> + Send + 'static,
    ) -> Self {
        Store(Inner::Remote(Remote {
            exchange: Box::new(exchange),
            dead: Cell::new(false),
            in_scope: Cell::new(false),
            replies: RefCell::default(),
            complete: RefCell::default(),
            workspace: RefCell::default(),
            file_poll: Cell::new(true),
            modified: RefCell::default(),
            sweep: Cell::new(None),
            track_changed_dirs: Cell::new(None),
            may_adopt: Cell::new(false),
            ephemeral_id: Cell::new(None),
            mapped_ephemeral: RefCell::default(),
            pinned: RefCell::default(),
            forget_at: Cell::new(FORGET_AT),
        }))
    }

    /// [`LocalStore::guard_with_bkl`]; remote stores have no connection to guard.
    pub(crate) fn guard_with_bkl(&self, kernel: usize) {
        if let Inner::Local(s) = &self.0 {
            s.guard_with_bkl(kernel);
        }
    }

    pub(crate) fn workspace_write(&self, ino: Ino) -> Option<WorkspaceWrite<'_>> {
        let Inner::Remote(r) = &self.0 else {
            return None;
        };
        if !r.file_poll.get() {
            return None;
        }
        let mut guest = r.workspace.borrow_mut();
        *guest.writes.entry(ino).or_default() += 1;
        guest.dirty(ino);
        Some(WorkspaceWrite(r, ino))
    }

    pub(crate) fn workspace_mapped(&self, ino: Ino, device: u64, object: u64) {
        if let Inner::Remote(r) = &self.0
            && r.file_poll.get()
        {
            let mut guest = r.workspace.borrow_mut();
            guest.mappings.insert((device, object), ino);
            guest.dirty(ino);
        }
    }

    /// Runs the pending host command, if any, with guest syscalls serialized by the BKL.
    pub(crate) fn workspace_poll(
        &self,
        mut writable: impl FnMut(u64, u64) -> bool,
    ) -> Option<Result<(bool, Option<FileChange>), Errno>> {
        let Inner::Remote(r) = &self.0 else {
            return None;
        };
        if !r.file_poll.get() {
            return None;
        }
        if r.in_scope.get() {
            return Some(Ok((false, None)));
        }
        let mut guest = r.workspace.borrow_mut();
        let WorkspaceGuest {
            dirty,
            reset_revisions,
            writes,
            mappings,
        } = &mut *guest;
        let mut overflow = *reset_revisions;
        mappings.retain(|&(device, object), ino| {
            if writable(device, object) {
                return true;
            }
            if dirty.len() < MAX_FILE_SWEEP {
                dirty.insert(*ino);
            } else {
                overflow = true;
            }
            false
        });
        let busy_count = writes.len() + mappings.len();
        let busy = if busy_count > MAX_FILE_SWEEP {
            vec![0]
        } else {
            writes.keys().chain(mappings.values()).copied().collect()
        };
        let dirty = if overflow {
            Vec::new()
        } else {
            dirty.drain().collect()
        };
        let result = r.rpc(op::WORKSPACE_FILES, (overflow, dirty, busy));
        if result.is_err() {
            r.file_poll.set(false);
            *guest = WorkspaceGuest::default();
        } else {
            if !matches!(result, Ok((false, None))) {
                r.forget_replies();
            }
            guest.dirty.clear();
            guest.reset_revisions = false;
        }
        match result {
            Err(Errno::ENOSYS) => None, // Non-product/proof broker has no host file channel.
            result => Some(result),
        }
    }

    // ---- Reads ----

    /// [`LocalStore::snapshot`]; remotely nothing else changes the store while `f` runs.
    pub fn snapshot<T>(&self, f: impl FnOnce(&Store) -> Result<T, Errno>) -> Result<T, Errno> {
        route!(self, s => s.snapshot(|_| f(self)), _r => f(self))
    }

    pub fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Option<Ino>, Errno> {
        route!(self, s => s.lookup(parent, name), r => {
            if !r.dead.get()
                && r.complete.borrow().contains(&parent)
                && r.remembered_child(parent, name) == Some(None)
            {
                return Ok(None);
            }
            let child: Option<(Ino, Option<u32>)> = r.rpc(op::LOOKUP_KIND, (parent, name))?;
            if let Some((ino, Some(kind))) = child {
                r.remember_value(op::KIND, ino, kind);
            }
            Ok(child.map(|(ino, _)| ino))
        })
    }

    pub fn stat(&self, ino: Ino) -> Result<Stat, Errno> {
        route!(self, s => s.stat(ino), r => r.rpc(op::STAT, ino))
    }

    /// [`LocalStore::stat_open`]; remotely the size and times come from the local descriptor.
    pub fn stat_open(&self, ino: Ino, file: &File) -> Result<Stat, Errno> {
        route!(self, s => s.stat_open(ino, file), r => {
            let (mut st, held, atime): (Stat, Option<i64>, Option<i64>) = r.rpc(op::ROW, ino)?;
            let host = appine_hal::fstat(file.as_raw_fd()).map_err(Errno)?;
            apply_open_stat(&mut st, &host, held, atime);
            Ok(st)
        })
    }

    pub fn held(&self, ino: Ino) -> Result<bool, Errno> {
        route!(self, s => s.held(ino), r => r.rpc(op::HELD, ino))
    }

    /// [`LocalStore::host_opened`]: only for the host browsing a local store.
    pub fn host_opened(&self, ino: Ino, path: &[u8]) -> Result<(), Errno> {
        route!(self, s => s.host_opened(ino, path), _r => Err(Errno::EOPNOTSUPP))
    }

    /// [`LocalStore::host_closed`]: only for the host browsing a local store.
    pub fn host_closed(&self, path: &[u8]) {
        if let Inner::Local(s) = &self.0 {
            s.host_closed(path);
        }
    }

    pub fn host_writing(&self, ino: Ino) -> Result<bool, Errno> {
        route!(self, s => s.host_writing(ino), r => r.rpc(op::HOST_WRITING, ino))
    }

    pub fn attrs(&self, ino: Ino) -> Result<Stat, Errno> {
        route!(self, s => s.attrs(ino), r => r.rpc(op::ATTRS, ino))
    }

    pub(crate) fn with_stat<R>(&self, ino: Ino, f: impl Fn(&Stat) -> R) -> Result<R, Errno> {
        route!(self, s => s.with_stat(ino, f), r => {
            let st: Stat = r.rpc(op::ATTRS, ino)?;
            Ok(f(&st))
        })
    }

    pub fn kind(&self, ino: Ino) -> Result<u32, Errno> {
        route!(self, s => s.kind(ino), r => r.rpc(op::KIND, ino))
    }

    pub fn readlink(&self, ino: Ino) -> Result<Vec<u8>, Errno> {
        route!(self, s => s.readlink(ino), r => r.rpc(op::READLINK, ino))
    }

    pub fn parent(&self, dir: Ino) -> Result<Ino, Errno> {
        route!(self, s => s.parent(dir), r => r.rpc(op::PARENT, dir))
    }

    pub(super) fn parent_and_name(&self, dir: Ino) -> Result<(Ino, Option<Vec<u8>>), Errno> {
        route!(self, s => s.parent_and_name(dir), r => r.rpc(op::PARENT_NAME, dir))
    }

    pub fn readdir(&self, dir: Ino) -> Result<DirListing, Errno> {
        route!(self, s => s.readdir(dir), r => r.scope(self, op::SNAPSHOT, |_| {
            let mut list: Vec<DirEntry> = Vec::new();
            loop {
                let after = list.last().map(|entry| entry.name.as_slice());
                let page: Vec<DirEntry> = r.rpc(op::READDIR, (dir, after))?;
                let end = page.len() < DIR_PAGE as usize;
                list.extend(page);
                if end {
                    return Ok(list.into());
                }
            }
        }))
    }

    pub fn fs_stats(&self) -> Result<FsStats, Errno> {
        route!(self, s => s.fs_stats(), r => r.rpc(op::FS_STATS, ()))
    }

    // ---- Changes ----

    pub fn mkdir(
        &self,
        parent: Ino,
        name: &[u8],
        perm: u32,
        uid: u32,
        gid: u32,
    ) -> Result<Ino, Errno> {
        route!(self, s => s.mkdir(parent, name, perm, uid, gid),
            r => r.create(op::MKDIR, parent, name, (parent, name, perm, uid, gid)).map(|(ino, _)| ino))
    }

    pub fn create_file(
        &self,
        parent: Ino,
        name: &[u8],
        perm: u32,
        uid: u32,
        gid: u32,
    ) -> Result<(Ino, File), Errno> {
        route!(self, s => s.create_file(parent, name, perm, uid, gid), r => {
            let (ino, file) =
                r.create(op::CREATE_FILE, parent, name, (parent, name, perm, uid, gid))?;
            let file = file.ok_or(Errno::EPROTO)?;
            r.pinned.borrow_mut().insert(ino);
            Ok((ino, file))
        })
    }

    pub fn create_detached_dir(&self, perm: u32, uid: u32, gid: u32) -> Result<Ino, Errno> {
        route!(self, s => s.create_detached_dir(perm, uid, gid),
            r => r.rpc(op::CREATE_DETACHED_DIR, (perm, uid, gid)))
    }

    pub fn remove_detached_dir(&self, dir: Ino) -> Result<(), Errno> {
        route!(self, s => s.remove_detached_dir(dir), r => r.rpc(op::REMOVE_DETACHED_DIR, dir))
    }

    pub fn create_anonymous(&self, perm: u32, uid: u32, gid: u32) -> Result<(Ino, File), Errno> {
        route!(self, s => s.create_anonymous(perm, uid, gid),
            r => r.rpc_file(op::CREATE_ANONYMOUS, (perm, uid, gid)))
    }

    pub fn create_memfd(&self, perm: u32, uid: u32, gid: u32) -> Result<(Ino, File), Errno> {
        route!(self, s => s.create_memfd(perm, uid, gid),
            r => r.rpc_file(op::CREATE_MEMFD, (perm, uid, gid)))
    }

    pub fn symlink(
        &self,
        parent: Ino,
        name: &[u8],
        target: &[u8],
        uid: u32,
        gid: u32,
    ) -> Result<Ino, Errno> {
        route!(self, s => s.symlink(parent, name, target, uid, gid),
            r => r.create(op::SYMLINK, parent, name, (parent, name, target, uid, gid)).map(|(ino, _)| ino))
    }

    pub fn mknod(
        &self,
        parent: Ino,
        name: &[u8],
        mode: u32,
        rdev: u64,
        uid: u32,
        gid: u32,
    ) -> Result<Ino, Errno> {
        route!(self, s => s.mknod(parent, name, mode, rdev, uid, gid),
            r => r.create(op::MKNOD, parent, name, (parent, name, mode, rdev, uid, gid)).map(|(ino, _)| ino))
    }

    pub fn link(&self, parent: Ino, name: &[u8], ino: Ino) -> Result<(), Errno> {
        route!(self, s => s.link(parent, name, ino), r => {
            r.rpc::<()>(op::LINK, (parent, name, ino))?;
            // Linking a persistent O_TMPFILE into tmpfs adopts it there (adopt_tmpfile)
            if parent >= EPHEMERAL_INO_BASE && ino < EPHEMERAL_INO_BASE {
                r.may_adopt.set(true);
            }
            Ok(())
        })
    }

    pub fn set_mode(&self, ino: Ino, perm: u32) -> Result<(), Errno> {
        route!(self, s => s.set_mode(ino, perm), r => r.rpc(op::SET_MODE, (ino, perm)))
    }

    pub fn set_owner(
        &self,
        ino: Ino,
        uid: Option<u32>,
        gid: Option<u32>,
        keep_sgid: bool,
    ) -> Result<(), Errno> {
        route!(self, s => s.set_owner(ino, uid, gid, keep_sgid),
            r => r.rpc(op::SET_OWNER, (ino, uid, gid, keep_sgid)))
    }

    pub fn remove_privs(&self, ino: Ino, keep_setid: bool, keep_sgid: bool) -> Result<(), Errno> {
        route!(self, s => s.remove_privs(ino, keep_setid, keep_sgid),
            r => r.rpc(op::REMOVE_PRIVS, (ino, keep_setid, keep_sgid)))
    }

    pub fn has_file_caps(&self, ino: Ino) -> Result<bool, Errno> {
        route!(self, s => s.has_file_caps(ino), r => r.rpc(op::HAS_FILE_CAPS, ino))
    }

    pub fn set_owner_mode(&self, ino: Ino, perm: u32, uid: u32, gid: u32) -> Result<(), Errno> {
        route!(self, s => s.set_owner_mode(ino, perm, uid, gid),
            r => r.rpc(op::SET_OWNER_MODE, (ino, perm, uid, gid)))
    }

    pub fn unlink(&self, parent: Ino, name: &[u8]) -> Result<(), Errno> {
        route!(self, s => s.unlink(parent, name), r => r.rpc(op::UNLINK, (parent, name)))
    }

    pub fn rmdir(&self, parent: Ino, name: &[u8]) -> Result<(), Errno> {
        route!(self, s => s.rmdir(parent, name), r => r.rpc(op::RMDIR, (parent, name)))
    }

    pub fn rename(
        &self,
        old_dir: Ino,
        old_name: &[u8],
        new_dir: Ino,
        new_name: &[u8],
        noreplace: bool,
        exchange: bool,
    ) -> Result<(), Errno> {
        route!(self, s => s.rename(old_dir, old_name, new_dir, new_name, noreplace, exchange),
            r => r.rpc(op::RENAME, (old_dir, old_name, new_dir, new_name, noreplace, exchange)))
    }

    pub fn set_xattr(
        &self,
        ino: Ino,
        name: &[u8],
        value: &[u8],
        create: bool,
        replace: bool,
    ) -> Result<(), Errno> {
        route!(self, s => s.set_xattr(ino, name, value, create, replace),
            r => r.rpc(op::SET_XATTR, (ino, name, value, create, replace)))
    }

    pub fn get_xattr(&self, ino: Ino, name: &[u8]) -> Result<Vec<u8>, Errno> {
        route!(self, s => s.get_xattr(ino, name), r => r.rpc(op::GET_XATTR, (ino, name)))
    }

    pub fn list_xattr(&self, ino: Ino) -> Result<Vec<Vec<u8>>, Errno> {
        route!(self, s => s.list_xattr(ino), r => r.rpc(op::LIST_XATTR, ino))
    }

    pub fn remove_xattr(&self, ino: Ino, name: &[u8]) -> Result<(), Errno> {
        route!(self, s => s.remove_xattr(ino, name), r => r.rpc(op::REMOVE_XATTR, (ino, name)))
    }

    pub fn set_mtime(&self, ino: Ino, mtime_ns: i64) -> Result<(), Errno> {
        self.set_times(ino, None, Some(FileTime::At(mtime_ns)))
    }

    pub fn set_times(
        &self,
        ino: Ino,
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> Result<(), Errno> {
        route!(self, s => s.set_times(ino, atime, mtime),
            r => r.rpc(op::SET_TIMES, (ino, atime, mtime)))
    }

    /// [`LocalStore::set_times_open`]; remotely the descriptor goes to the host, which accepts
    /// only an object it handed out for `ino` (EBADF otherwise).
    pub fn set_times_open(
        &self,
        ino: Ino,
        file: &File,
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> Result<(), Errno> {
        route!(self, s => s.set_times_open(ino, file, atime, mtime),
            r => r.call::<()>(op::SET_TIMES_OPEN, (ino, atime, mtime), Some(file)).map(drop))
    }

    // ---- Transactions and commits ----

    /// [`LocalStore::transaction`]; remotely the host runs the scope's calls in one transaction
    /// and commits it before `transaction` returns.
    pub fn transaction<T>(&self, f: impl FnOnce(&Store) -> Result<T, Errno>) -> Result<T, Errno> {
        route!(self, s => s.transaction(|_| f(self)), r => r.scope(self, op::TXN, f))
    }

    /// [`LocalStore::take_changed_dirs`]; a failed remote query yields none.
    pub fn take_changed_dirs(&self) -> Vec<Ino> {
        route!(self, s => s.take_changed_dirs(),
            r => r
                .rpc(op::TAKE_CHANGED_DIRS, ())
                .map(|dirs| {
                    r.track_changed_dirs.set(Some(true));
                    dirs
                })
                .unwrap_or_default())
    }

    pub fn set_track_changed_dirs(&self, track: bool) {
        match &self.0 {
            Inner::Local(s) => s.set_track_changed_dirs(track),
            Inner::Remote(r) => {
                if r.track_changed_dirs.get() != Some(track)
                    && r.rpc::<()>(op::SET_TRACK_CHANGED_DIRS, track).is_ok()
                {
                    r.track_changed_dirs.set(Some(track));
                }
            }
        }
    }

    /// [`LocalStore::set_waker`]; the host commits remote changes itself.
    pub fn set_waker(&self, wake: Box<dyn Fn()>) {
        if let Inner::Local(s) = &self.0 {
            s.set_waker(wake);
        }
    }

    /// [`LocalStore::commit_due`]; never due remotely.
    pub fn commit_due(&self) -> Option<Instant> {
        route!(self, s => s.commit_due(), _r => None)
    }

    pub fn commit(&self) -> Result<(), Errno> {
        route!(self, s => s.commit(), r => r.rpc(op::COMMIT, ()))
    }

    /// The metadata cache, for reading without the BKL; None for a remote store (use
    /// [`Store::remote_sync`] for its durability).
    pub(crate) fn meta(&self) -> Option<&Arc<Meta>> {
        route!(self, s => Some(s.meta()), _r => None)
    }

    /// Makes committed metadata durable (`Meta::sync_metadata`), or with `all` the whole store
    /// (`Meta::sync_all`), on whichever side holds it.
    pub fn remote_sync(&self, all: bool) -> Result<(), Errno> {
        route!(self,
            s => if all { s.meta().sync_all() } else { s.meta().sync_metadata() },
            r => r.rpc(op::SYNC, all))
    }

    // ---- Objects ----

    pub fn open_object(&self, ino: Ino, write: bool) -> Result<File, Errno> {
        route!(self, s => s.open_object(ino, write),
            r => r.rpc_file(op::OPEN_OBJECT, (ino, write)).map(|(_, f)| f))
    }

    pub fn open_object_append(&self, ino: Ino, append: bool) -> Result<File, Errno> {
        route!(self, s => s.open_object_append(ino, append),
            r => r.rpc_file(op::OPEN_OBJECT_APPEND, (ino, append)).map(|(_, f)| f))
    }

    pub fn truncate(&self, ino: Ino, len: u64) -> Result<(), Errno> {
        route!(self, s => s.truncate(ino, len), r => r.rpc(op::TRUNCATE, (ino, len)))
    }

    pub fn share(&self, src: Ino, dst: Ino) -> Result<(), Errno> {
        route!(self, s => s.share(src, dst), r => r.rpc(op::SHARE, (src, dst)))
    }

    /// [`LocalStore::unshare`]: local only; remote stores use [`Store::make_private`].
    pub fn unshare(&self, ino: Ino, keep: Option<u64>) -> Result<Option<Unshare>, Errno> {
        route!(self, s => s.unshare(ino, keep), _r => Err(Errno::EOPNOTSUPP))
    }

    /// [`LocalStore::finish_unshare`]: local only (remote stores hand out no [`Unshare`]).
    pub fn finish_unshare(&self, job: Unshare) -> Result<(), Errno> {
        route!(self, s => s.finish_unshare(job), _r => Err(Errno::EOPNOTSUPP))
    }

    /// [`LocalStore::abandon_unshare`].
    pub fn abandon_unshare(&self, job: Unshare) {
        if let Inner::Local(s) = &self.0 {
            s.abandon_unshare(job);
        }
    }

    /// [`LocalStore::make_private`]; remotely the host copies the data itself.
    pub fn make_private(&self, ino: Ino, keep: Option<u64>) -> Result<(), Errno> {
        route!(self, s => s.make_private(ino, keep), r => r.rpc(op::MAKE_PRIVATE, (ino, keep)))
    }

    /// The local store underneath, for tests of its internals.
    #[cfg(test)]
    pub(crate) fn local(&self) -> &LocalStore {
        route!(self, s => s, _r => panic!("a remote store has no local state"))
    }

    /// Whether this store is served by the host broker.
    pub(crate) fn is_remote(&self) -> bool {
        matches!(self.0, Inner::Remote(_))
    }

    pub fn release(&self, ino: Ino) -> Result<(), Errno> {
        match &self.0 {
            Inner::Local(s) => s.release(ino),
            Inner::Remote(r) => {
                let result = r.rpc(op::RELEASE, ino);
                if result.is_ok() {
                    r.mapped_ephemeral.borrow_mut().remove(&ino);
                }
                result
            }
        }
    }

    pub(crate) fn defer_ephemeral_release(&self, ino: Ino) {
        match &self.0 {
            Inner::Local(s) => s.defer_ephemeral_release(ino),
            Inner::Remote(r) => {
                r.mapped_ephemeral.borrow_mut().insert(ino);
            }
        }
    }

    pub(crate) fn mapped_ephemeral_releases(&self) -> Vec<Ino> {
        match &self.0 {
            Inner::Local(s) => s.mapped_ephemeral_releases(),
            Inner::Remote(r) => r.mapped_ephemeral.borrow().iter().copied().collect(),
        }
    }

    // ---- Upstream 1.3 store API (see the table in the module documentation) ----

    /// [`LocalStore::open_short`]: host-side only.
    pub fn open_short(dir: &Path) -> Result<Store, Errno> {
        LocalStore::open_short(dir).map(|s| Store(Inner::Local(s)))
    }

    /// Where translations are kept: [`LocalStore::dbt_cache_dir`], or behind the host. None when
    /// the host has none to give, which costs only time.
    pub(crate) fn dbt_cache(&self) -> Option<CachePlace> {
        route!(self, s => Some(s.dbt_cache_dir().into()), r => {
            let (_, sock) = r.call::<()>(op::TRANSLATIONS, (), None).ok()?;
            Some(CachePlace::Broker(Arc::new(translations::Client::new(sock?))))
        })
    }

    pub(crate) fn is_ephemeral(&self, ino: Ino) -> bool {
        route!(self, s => s.is_ephemeral(ino), r => {
            ino >= EPHEMERAL_INO_BASE
                || r.may_adopt.get() && r.rpc(op::IS_EPHEMERAL, ino).unwrap_or(false)
        })
    }

    pub(super) fn ephemeral_id(&self) -> Result<[u8; 16], Errno> {
        route!(self, s => s.ephemeral_id(), r => {
            if let Some(id) = r.ephemeral_id.get() {
                return Ok(id);
            }
            let id: Vec<u8> = r.rpc(op::EPHEMERAL_ID, ())?;
            let id: [u8; 16] = id.try_into().map_err(|_| Errno::EPROTO)?;
            r.ephemeral_id.set(Some(id));
            Ok(id)
        })
    }

    /// [`LocalStore::boot_activity`]; zeros remotely (only tests read it).
    #[cfg(test)]
    pub(super) fn boot_activity(&self) -> (u64, u64, u64, bool) {
        route!(self, s => s.boot_activity(), _r => (0, 0, 0, false))
    }

    pub fn create_ephemeral_dir(&self, perm: u32, uid: u32, gid: u32) -> Result<Ino, Errno> {
        route!(self, s => s.create_ephemeral_dir(perm, uid, gid),
            r => r.rpc(op::CREATE_EPHEMERAL_DIR, (perm, uid, gid)))
    }

    pub(crate) fn flags(&self, ino: Ino) -> Result<u32, Errno> {
        route!(self, s => s.flags(ino), r => r.rpc(op::FLAGS, ino))
    }

    pub fn set_flags(&self, ino: Ino, flags: u32) -> Result<(), Errno> {
        route!(self, s => s.set_flags(ino, flags), r => r.rpc(op::SET_FLAGS, (ino, flags)))
    }

    /// [`LocalStore::set_flags_open`]; remotely the host accepts only an object it handed out
    /// for `ino` (EBADF otherwise).
    pub(crate) fn set_flags_open(
        &self,
        ino: Ino,
        flags: u32,
        file: Option<&File>,
    ) -> Result<(), Errno> {
        route!(self, s => s.set_flags_open(ino, flags, file),
            r => r.call::<()>(op::SET_FLAGS_OPEN, (ino, flags), file).map(drop))
    }

    pub fn tree_root(&self, ino: Ino) -> Result<Option<Ino>, Errno> {
        route!(self, s => s.tree_root(ino), r => r.rpc(op::TREE_ROOT, ino))
    }

    /// [`LocalStore::linked_dir`]; remotely the host reads `st`'s inode afresh.
    pub(super) fn linked_dir(&self, st: &Stat) -> Result<Option<Ino>, Errno> {
        route!(self, s => s.linked_dir(st), r => r.rpc(op::LINKED_DIR, st.ino))
    }

    pub(crate) fn linked_name(&self, ino: Ino) -> Result<Option<(Ino, Vec<u8>)>, Errno> {
        route!(self, s => s.linked_name(ino), r => r.rpc(op::LINKED_NAME, ino))
    }

    pub fn dentry_count(&self) -> Result<u64, Errno> {
        route!(self, s => s.dentry_count(), r => r.rpc(op::DENTRY_COUNT, ()))
    }

    /// [`LocalStore::xattr_inos`]: only the host's backup export needs the whole inode set,
    /// which can exceed a broker frame.
    pub fn xattr_inos(&self) -> Result<HashSet<Ino>, Errno> {
        route!(self, s => s.xattr_inos(), _r => Err(Errno::EOPNOTSUPP))
    }

    pub fn create_tmpfile(
        &self,
        perm: u32,
        uid: u32,
        gid: u32,
        linkable: bool,
        default_acl: Option<&[super::acl::AclEntry]>,
    ) -> Result<(Ino, File), Errno> {
        route!(self, s => s.create_tmpfile(perm, uid, gid, linkable, default_acl),
            r => r.rpc_file(op::CREATE_TMPFILE,
                (perm, uid, gid, linkable, default_acl.map(<[_]>::to_vec))))
    }

    /// [`LocalStore::remove_checked`]: remotely `check` runs here, between a lookup and a
    /// removal made inside one host inode transaction.
    pub(crate) fn remove_checked<T>(
        &self,
        parent: Ino,
        name: &[u8],
        rmdir: bool,
        check: impl FnOnce(Result<Option<Ino>, Errno>) -> Result<T, Errno>,
    ) -> Result<T, Errno> {
        route!(self, s => s.remove_checked(parent, name, rmdir, check), r => {
            r.scope_with(self, op::TXN_INODE, parent, |_| {
                let victim = r.rpc(op::REMOVE_LOOKUP, (parent, name));
                let result = check(victim)?;
                let ino = victim?.ok_or(Errno::ENOENT)?;
                r.rpc::<()>(op::REMOVE_FOUND, (parent, name, rmdir, ino))?;
                Ok(result)
            })
        })
    }

    pub(crate) fn is_ancestor(&self, ancestor: Ino, dir: Ino) -> Result<bool, Errno> {
        route!(self, s => s.is_ancestor(ancestor, dir),
            r => r.rpc(op::IS_ANCESTOR, (ancestor, dir)))
    }

    pub(crate) fn touch_ctime(&self, ino: Ino) -> Result<(), Errno> {
        route!(self, s => s.touch_ctime(ino), r => r.rpc(op::TOUCH_CTIME, ino))
    }

    /// [`LocalStore::accessed`]; a descriptor goes to the host as for [`Store::set_times_open`].
    pub(crate) fn accessed(
        &self,
        ino: Ino,
        file: Option<&File>,
        relatime: bool,
    ) -> Result<(), Errno> {
        route!(self, s => s.accessed(ino, file, relatime),
            r => r.call::<()>(op::ACCESSED, (ino, relatime), file).map(drop))
    }

    /// [`LocalStore::inode_transaction`]; remotely a host scope in `ino`'s layer.
    pub(super) fn inode_transaction<T>(
        &self,
        ino: Ino,
        f: impl FnOnce(&Store) -> Result<T, Errno>,
    ) -> Result<T, Errno> {
        route!(self, s => s.inode_transaction(ino, |_| f(self)),
            r => r.scope_with(self, op::TXN_INODE, ino, f))
    }

    /// [`LocalStore::is_metadata_durable`]; never remotely, so fsync always asks the host.
    pub(crate) fn is_metadata_durable(&self, ino: Ino, data_only: bool) -> bool {
        route!(self, s => s.is_metadata_durable(ino, data_only), _r => false)
    }

    /// [`LocalStore::object_modified`]; remotely sent ahead of the next call.
    pub(crate) fn object_modified(&self, ino: Ino) {
        match &self.0 {
            Inner::Local(s) => s.object_modified(ino),
            Inner::Remote(r) => {
                // Its size and times are in no remembered reply
                r.forget_accessed(ino);
                r.modified.borrow_mut().insert(ino);
            }
        }
    }

    /// [`LocalStore::cache_object_stat`]; the host reads the stats from its own descriptor.
    pub(crate) fn cache_object_stat(&self, ino: Ino, file: &File) -> Result<(), Errno> {
        route!(self, s => s.cache_object_stat(ino, file), r => r.rpc(op::CACHE_OBJECT_STAT, ino))
    }

    /// The unlocked stat cache exists only locally.
    pub(crate) fn maybe_flush_pending_obj_stats(&self) {
        if let Inner::Local(s) = &self.0 {
            s.maybe_flush_pending_obj_stats();
        }
    }

    pub(crate) fn open_object_readonly(&self, ino: Ino) -> Result<File, Errno> {
        route!(self, s => s.open_object_readonly(ino),
            r => r.rpc_file(op::OPEN_OBJECT_READONLY, ino).map(|(_, f)| f))
    }

    /// [`LocalStore::mapping_object`]: remotely the host takes the shared lock that pins the
    /// backing on the description it sends, so the pin lasts as long as this side's mapping.
    pub(crate) fn mapping_object(
        &self,
        ino: Ino,
        writable: bool,
    ) -> Result<Option<MappingObject>, Errno> {
        route!(self, s => s.mapping_object(ino, writable), r => {
            let (found, file): (Option<bool>, Option<File>) =
                r.call(op::MAPPING_OBJECT, (ino, writable), None)?;
            match (found, file) {
                (None, None) => Ok(None),
                (Some(reconcile), Some(file)) => {
                    r.pinned.borrow_mut().insert(ino);
                    Ok(Some(MappingObject { file, reconcile }))
                }
                _ => {
                    r.dead.set(true);
                    Err(Errno::EPROTO)
                }
            }
        })
    }

    /// [`LocalStore::open_provider_object`]: the Files app's provider, not in workspaces.
    pub(crate) fn open_provider_object(
        &self,
        ino: Ino,
        truncate: bool,
        append: bool,
    ) -> Result<(File, bool), Errno> {
        route!(self, s => s.open_provider_object(ino, truncate, append), _r => Err(Errno::EOPNOTSUPP))
    }

    /// [`LocalStore::truncate_host_object`]: the Files app's writer, not in workspaces.
    pub(crate) fn truncate_host_object(&self, file: &File) -> Result<(), Errno> {
        route!(self, s => s.truncate_host_object(file), _r => Err(Errno::EOPNOTSUPP))
    }

    /// [`LocalStore::try_share`]: the host probes the pins of both objects.
    pub(crate) fn try_share(&self, src: Ino, dst: Ino) -> Result<bool, Errno> {
        route!(self, s => s.try_share(src, dst), r => r.rpc(op::TRY_SHARE, (src, dst)))
    }

    /// [`LocalStore::open_unshare`]: local only (remote stores hand out no [`Unshare`]).
    pub(crate) fn open_unshare(&self, job: &Unshare, write: bool) -> Result<File, Errno> {
        route!(self, s => s.open_unshare(job, write), _r => Err(Errno::EOPNOTSUPP))
    }

    fn sweep_state(&self) -> (bool, bool) {
        route!(self, s => (s.has_pending_release(), s.has_linkable_tmpfiles()), r => {
            if let Some(state) = r.sweep.get() {
                return state;
            }
            // A failed query reports no work; the connection is dead and every call fails anyway
            let state = r.rpc(op::SWEEP_STATE, ()).unwrap_or((false, false));
            r.sweep.set(Some(state));
            state
        })
    }

    pub(crate) fn has_sweep_work(&self) -> bool {
        route!(self, s => s.has_sweep_work(), _r => {
            let (release, tmpfiles) = self.sweep_state();
            release || tmpfiles || self.forget_due()
        })
    }

    /// [`LocalStore::take_inode_sweep`]. A remote store has no edge to take: the host cannot see
    /// this side close a file, so every sweep looks at all candidates while there are any.
    pub(crate) fn take_inode_sweep(&self) -> bool {
        route!(self, s => s.take_inode_sweep(), _r => {
            let (release, tmpfiles) = self.sweep_state();
            release || tmpfiles
        })
    }

    pub(crate) fn mark_inode_sweep(&self) {
        route!(self, s => s.mark_inode_sweep(), _r => ())
    }

    /// Whether this side holds enough host pins to sweep them ([`Store::forget_unused`]).
    pub(crate) fn forget_due(&self) -> bool {
        route!(self, _s => false, r => r.pinned.borrow().len() >= r.forget_at.get())
    }

    pub(crate) fn pinned_inos(&self) -> Vec<Ino> {
        route!(self, _s => Vec::new(), r => r.pinned.borrow().iter().copied().collect())
    }

    /// Lets the host drop its pins for every inode `keep` rejects. `keep` must accept each inode
    /// whose host file the kernel still holds: a descriptor sent back for a forgotten inode gets
    /// EBADF, and the host only ever acts on objects it issued for the inode.
    pub(crate) fn forget_unused(&self, keep: impl Fn(Ino) -> bool) {
        let Inner::Remote(r) = &self.0 else { return };
        let unused: Vec<Ino> = r.pinned.borrow().iter().copied().filter(|&i| !keep(i)).collect();
        // One frame holds far more than OBJECT_PINS inodes; chunk only for a client that fell behind.
        for chunk in unused.chunks(4096) {
            if r.rpc::<()>(op::FORGET, chunk.to_vec()).is_err() {
                break;
            }
            let mut pinned = r.pinned.borrow_mut();
            chunk.iter().for_each(|i| { pinned.remove(i); });
        }
        // Below the host's cap, so a worker near it sweeps before a new pin gets EMFILE.
        r.forget_at.set((r.pinned.borrow().len() + FORGET_STEP).clamp(FORGET_AT, OBJECT_PINS - 1));
    }

    pub(crate) fn has_pending_release(&self) -> bool {
        self.sweep_state().0
    }

    /// Only asked about inodes a local store's sweep edge named; see [`Store::take_inode_sweep`].
    pub(crate) fn has_pending_release_ino(&self, ino: Ino) -> bool {
        route!(self, s => s.has_pending_release_ino(ino), _r => false)
    }

    pub(crate) fn pending_releases(&self) -> Vec<Ino> {
        route!(self, s => s.pending_releases(),
            r => r.rpc(op::PENDING_RELEASES, ()).unwrap_or_default())
    }

    pub(crate) fn is_linkable_tmpfile(&self, ino: Ino) -> bool {
        route!(self, s => s.is_linkable_tmpfile(ino),
            r => self.has_linkable_tmpfiles() && r.rpc(op::IS_LINKABLE_TMPFILE, ino).unwrap_or(false))
    }

    pub(crate) fn has_linkable_tmpfiles(&self) -> bool {
        self.sweep_state().1
    }

    pub(crate) fn linkable_tmpfiles(&self) -> Vec<Ino> {
        route!(self, s => s.linkable_tmpfiles(),
            r => r.rpc(op::LINKABLE_TMPFILES, ()).unwrap_or_default())
    }

    pub fn release_tmpfile(&self, ino: Ino) -> Result<(), Errno> {
        route!(self, s => s.release_tmpfile(ino), r => r.rpc(op::RELEASE_TMPFILE, ino))
    }

    /// Document provider IDs belong to the Files app, not to workspaces.
    pub(super) fn retire_document(&self, parent: Ino, name: &[u8]) -> Result<(), Errno> {
        route!(self, s => s.retire_document(parent, name), _r => Err(Errno::EOPNOTSUPP))
    }

    pub(super) fn has_retired_documents(&self) -> Result<bool, Errno> {
        route!(self, s => s.has_retired_documents(), _r => Err(Errno::EOPNOTSUPP))
    }

    pub(super) fn document_generation(&self, parent: Ino, name: &[u8]) -> Result<u64, Errno> {
        route!(self, s => s.document_generation(parent, name), _r => Err(Errno::EOPNOTSUPP))
    }
}

// ---- Host ----

/// Serves the store in `dir` to the kernel at the other end of `sock` until it hangs up.
pub fn serve(dir: &Path, sock: UnixStream) -> Result<(), Errno> {
    serve_with_limits(dir, sock, OBJECT_PINS)
}

/// Product workspace broker. The host channel is never available to the isolated worker. It
/// returns once the other end of `lifetime` closes, when the worker is gone: one that hung up or was
/// cut off may still write objects it holds.
pub fn serve_workspace(
    dir: &Path,
    sock: UnixStream,
    host: UnixStream,
    lifetime: UnixStream,
) -> Result<(), Errno> {
    let store = LocalStore::open_workspace(dir, super::BOOT_VOLATILE)?;
    let host_channel = Channel::new(host.try_clone().map_err(io_errno)?).map_err(io_errno)?;
    let result = serve_store(&store, sock, OBJECT_PINS, Some((host, host_channel)))
        .and_then(|()| wait_readable(&lifetime, None).map_err(io_errno));
    // The worker may die with writes or mapping transitions not yet reported.
    store.workspace_revisions().lock().unwrap().reset();
    result
}

/// An idle workspace borrows the same exclusive owner gate as a running broker.
pub fn idle_workspace_file(
    dir: &Path,
    request: &[u8],
    stage: Option<&File>,
) -> Result<Vec<u8>, Errno> {
    let store = LocalStore::open_workspace(dir, &[])?;
    Ok(workspace_files::execute(&store, request, stage, &[]).0)
}

/// A host file command is consumed only at the kernel's BKL-protected poll.
pub fn relay_workspace_file(
    sock: UnixStream,
    request: &[u8],
    stage: Option<&File>,
) -> io::Result<Vec<u8>> {
    let (response, fd) = relay_within(sock, request, stage, HOST_FILE_TIMEOUT)?;
    if fd.is_some() {
        return Err(protocol());
    }
    Ok(response)
}

fn serve_with_limits(dir: &Path, sock: UnixStream, pins: usize) -> Result<(), Errno> {
    let store = LocalStore::open(dir, super::BOOT_VOLATILE)?;
    serve_store(&store, sock, pins, None)
}

fn serve_store(
    store: &LocalStore, sock: UnixStream, pins: usize,
    host: Option<(UnixStream, Channel)>,
) -> Result<(), Errno> {
    let server = Server {
        ch: Channel::new(sock.try_clone().map_err(io_errno)?).map_err(io_errno)?,
        sock,
        issued: RefCell::new(HashMap::new()),
        pins,
        host: RefCell::new(host),
        translations: RefCell::new(None),
    };
    loop {
        // Idle between requests indefinitely; scopes and frames still time out
        let result = server
            .ch
            .wait_request()
            .and_then(|()| server.request(store))
            .and_then(|(data, file)| server.handle(store, &data, file, true));
        match result {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
                ) =>
            {
                return Ok(());
            }
            Err(e) => return Err(io_errno(e)),
        }
    }
}

struct Server {
    ch: Channel,
    sock: UnixStream,
    // A pin stops the host filesystem from recycling an issued identity for an unrelated file.
    issued: RefCell<HashMap<(Ino, (u64, u64)), File>>,
    pins: usize,
    host: RefCell<Option<(UnixStream, Channel)>>,
    translations: RefCell<Option<translations::Host>>,
}

#[cfg(all(target_os = "android", feature = "test-hooks"))]
pub(super) mod profile {
    use std::cell::Cell;
    use std::time::Instant;

    thread_local! {
        static TOTALS: Cell<Option<[u64; 4]>> = const { Cell::new(None) };
    }

    pub(super) fn take() -> [u8; 32] {
        let values = TOTALS.replace(Some([0; 4])).unwrap_or_default();
        let mut out = [0; 32];
        for (field, value) in out.chunks_exact_mut(8).zip(values) {
            field.copy_from_slice(&value.to_le_bytes());
        }
        out
    }

    pub(in crate::vfs) enum Metric {
        Commit = 0,
        Sync = 2,
    }

    impl Metric {
        pub(in crate::vfs) fn time(self) -> Timer {
            Timer(self as usize, TOTALS.get().is_some().then(Instant::now))
        }
    }

    pub(in crate::vfs) struct Timer(usize, Option<Instant>);

    impl Drop for Timer {
        fn drop(&mut self) {
            if let Some(started) = self.1
                && let Some(mut values) = TOTALS.get()
            {
                values[self.0] += 1;
                values[self.0 + 1] += started.elapsed().as_nanos() as u64;
                TOTALS.set(Some(values));
            }
        }
    }
}

fn protocol() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "broker protocol violation")
}

fn check_name(name: &[u8]) -> Result<(), Errno> {
    if name.is_empty() {
        Err(Errno::EINVAL)
    } else if name.len() > super::NAME_MAX {
        Err(Errno::ENAMETOOLONG)
    } else {
        Ok(())
    }
}

/// The reply to a create of `ino` in `parent`: the new inode, its attributes and its directory's
/// ([`Remote::create`]).
fn made(s: &LocalStore, parent: Ino, ino: Ino) -> Result<(Ino, Stat, Stat), Errno> {
    Ok((ino, s.attrs(ino)?, s.attrs(parent)?))
}

impl Server {
    /// The host's own copy of an object it handed out for `ino`, for a descriptor the client
    /// attached: EBADF for any other descriptor.
    fn pinned<'a>(
        &self,
        issued: &'a HashMap<(Ino, (u64, u64)), File>,
        ino: Ino,
        file: Option<&File>,
    ) -> Result<Option<&'a File>, Errno> {
        file.map(|f| issued.get(&(ino, object_id(f)?)).ok_or(Errno::EBADF))
            .transpose()
    }

    fn send(&self, data: Vec<u8>, file: Option<&File>) -> io::Result<()> {
        match self.ch.send(&data, file) {
            Err(e) if e.kind() == ErrorKind::InvalidInput => {
                self.ch.send(&reply::<()>(Err(Errno::E2BIG)), None)
            }
            r => r,
        }
    }

    /// The next request, once the objects it says changed ([`Remote::call`]) are marked.
    fn request(&self, s: &LocalStore) -> io::Result<(Vec<u8>, Option<File>)> {
        let (mut data, file) = self.ch.recv()?;
        if data.first() == Some(&op::OBJECTS_MODIFIED) {
            let mut r = &data[1..];
            let inos = Vec::<Ino>::dec(&mut r);
            let rest = data.len() - r.len();
            if let Ok(inos) = inos
                && rest < data.len()
            {
                inos.into_iter().for_each(|i| s.object_modified(i));
                data.drain(..rest);
            }
        }
        Ok((data, file))
    }

    /// Answers one request; `top` outside a scope, where every change is committed before the
    /// reply. Errors are transport failures.
    fn handle(&self, s: &LocalStore, data: &[u8], file: Option<File>, top: bool) -> io::Result<()> {
        // The debug runner uses an empty frame to sample and reset the host timers.
        #[cfg(all(target_os = "android", feature = "test-hooks"))]
        if data.is_empty() && file.is_none() {
            return self.send(profile::take().to_vec(), None);
        }
        let mut r = data;
        let tag = u8::dec(&mut r).map_err(|_| protocol())?;
        if file.is_some() && !op::takes_file(tag) || file.is_none() && tag == op::SET_TIMES_OPEN {
            return self.send(reply::<()>(Err(Errno::EBADF)), None);
        }
        if tag == op::TXN || tag == op::SNAPSHOT || tag == op::TXN_INODE {
            // The client joins nested scopes itself.
            let ino = if tag == op::TXN_INODE {
                Some(Ino::dec(&mut r).map_err(|_| protocol())?)
            } else {
                None
            };
            if !top || !r.is_empty() {
                return Err(protocol());
            }
            return self.scope(s, tag, ino);
        }
        if tag == op::WORKSPACE_FILES {
            if !top {
                return Err(protocol());
            }
            return self.send(reply(self.workspace_poll(s, r)), None);
        }
        // The lookup and the unlink of [`Store::remove_checked`] only make sense inside one
        // TXN_INODE scope; a separate commit between them would reopen the race it closes.
        if top && (tag == op::REMOVE_LOOKUP || tag == op::REMOVE_FOUND) {
            return self.send(reply::<()>(Err(Errno::EPROTO)), None);
        }
        let (mut out, mut fd) = self.dispatch(s, tag, r, file);
        if top && let Err(e) = s.commit() {
            (out, fd) = (reply::<()>(Err(e)), None);
        }
        self.send(out, fd.as_ref())
    }

    fn workspace_poll(
        &self,
        store: &LocalStore,
        mut body: &[u8],
    ) -> Result<(bool, Option<FileChange>), Errno> {
        let mut host = self.host.borrow_mut();
        let (socket, channel) = host.as_ref().ok_or(Errno::ENOSYS)?;
        let (reset, dirty, busy) = <(bool, Vec<u64>, Vec<u64>)>::dec(&mut body)?;
        if !body.is_empty() || dirty.len() > MAX_FILE_SWEEP || busy.len() > MAX_FILE_SWEEP {
            return Err(Errno::EPROTO);
        }
        {
            let mut revisions = store.workspace_revisions().lock().unwrap();
            if reset {
                revisions.reset();
            }
            for ino in dirty {
                revisions.inode_changed(ino);
            }
        }
        // At most one host frame is processed per poll; no unbounded queue can outrun inotify.
        match wait_readable(socket, Some(Duration::ZERO)) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::TimedOut => return Ok((false, None)),
            Err(_) => {
                *host = None;
                return Ok((true, None));
            }
        }
        let (request, stage) = match channel.recv() {
            Ok(frame) => frame,
            Err(_) => {
                *host = None;
                return Ok((true, None));
            }
        };
        let (response, change) = workspace_files::execute(store, &request, stage.as_ref(), &busy);
        if channel.send(&response, None).is_err() {
            *host = None;
            return Ok((true, change));
        }
        Ok((false, change))
    }

    /// A transaction or snapshot scope: acknowledges its start, serves its requests, and replies
    /// to its end with the commit's result.
    fn scope(&self, s: &LocalStore, tag: u8, ino: Option<Ino>) -> io::Result<()> {
        let mut entered = false;
        let mut lost = None;
        let body = |t: &LocalStore| -> Result<(), Errno> {
            entered = true;
            match self.scope_loop(t) {
                Ok(true) => Ok(()),
                Ok(false) => Err(Errno::ECANCELED),
                Err(e) => {
                    lost = Some(e);
                    Err(Errno::EIO)
                }
            }
        };
        let r = match (tag, ino) {
            (op::TXN_INODE, Some(ino)) => s.inode_transaction(ino, body),
            (op::TXN, _) => s.transaction(body),
            _ => s.snapshot(body),
        };
        // Rolled back already; nobody to tell
        if let Some(e) = lost {
            return Err(e);
        }
        let r = if entered {
            r.and_then(|()| s.commit())
        } else {
            r
        };
        self.send(reply(r), None)
    }

    /// Serves a scope's requests until its end: Ok(true) keeps its changes.
    fn scope_loop(&self, t: &LocalStore) -> io::Result<bool> {
        self.send(reply::<()>(Ok(())), None)?;
        loop {
            wait_readable(&self.sock, Some(SCOPE_IDLE))?;
            let (data, file) = self.request(t)?;
            let mut r = &data[..];
            if u8::dec(&mut r) == Ok(op::END) {
                let keep = bool::dec(&mut r).map_err(|_| protocol())?;
                return if file.is_none() && r.is_empty() {
                    Ok(keep)
                } else {
                    Err(protocol())
                };
            }
            self.handle(t, &data, file, false)?;
        }
    }

    fn issue(
        &self,
        s: &LocalStore,
        creates: bool,
        f: impl FnOnce(&LocalStore) -> Result<(Ino, File), Errno>,
    ) -> (Vec<u8>, Option<File>) {
        self.issue_with(s, creates, false, |s| {
            f(s).map(|(ino, file)| (ino, file, ino))
        })
    }

    /// [`Server::issue`] with the reply value `R` beside the descriptor. With `fresh`, the pin is
    /// a description of its own: a mapping's description carries a flock that must end with the
    /// other side's last reference to it, not with this connection.
    fn issue_with<R: Enc>(
        &self,
        s: &LocalStore,
        creates: bool,
        fresh: bool,
        f: impl FnOnce(&LocalStore) -> Result<(Ino, File, R), Errno>,
    ) -> (Vec<u8>, Option<File>) {
        let mut issued = self.issued.borrow_mut();
        if creates && issued.len() == self.pins {
            return (reply::<()>(Err(Errno::EMFILE)), None);
        }
        let open = |s: &LocalStore| {
            let (ino, file, value) = f(s)?;
            let key = (ino, object_id(&file)?);
            let pin = if issued.contains_key(&key) {
                None
            } else {
                if issued.len() == self.pins {
                    return Err(Errno::EMFILE);
                }
                Some(if fresh {
                    File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(io_errno)?
                } else {
                    file.try_clone().map_err(io_errno)?
                })
            };
            Ok((key, file, pin, value))
        };
        // A failed grant must not publish an otherwise successful create.
        let result = if creates {
            s.transaction(open)
        } else {
            open(s)
        };
        match result {
            Ok((key, file, pin, value)) => {
                if let Some(pin) = pin {
                    issued.insert(key, pin);
                }
                (reply(Ok(value)), Some(file))
            }
            Err(e) => (reply::<()>(Err(e)), None),
        }
    }

    fn dispatch(
        &self,
        s: &LocalStore,
        tag: u8,
        mut r: &[u8],
        file: Option<File>,
    ) -> (Vec<u8>, Option<File>) {
        let r = &mut r;
        let out = match tag {
            op::LOOKUP_KIND => reply(Dec::dec(r).and_then(|(p, n): (Ino, Vec<u8>)| {
                let child = s.lookup(p, &n)?;
                // A type read can fail independently of lookup; let a later KIND report the error.
                Ok(child.map(|ino| (ino, s.kind(ino).ok())))
            })),
            op::PARENT_NAME => reply(Dec::dec(r).and_then(|dir| s.parent_and_name(dir))),
            op::STAT => reply(Dec::dec(r).and_then(|i| s.stat(i))),
            op::ROW => reply(Dec::dec(r).and_then(|i| s.open_row(i))),
            op::HELD => reply(Dec::dec(r).and_then(|i| s.held(i))),
            op::HOST_WRITING => reply(Dec::dec(r).and_then(|i| s.host_writing(i))),
            op::ATTRS => reply(Dec::dec(r).and_then(|i| s.attrs(i))),
            op::KIND => reply(Dec::dec(r).and_then(|i| s.kind(i))),
            op::READLINK => reply(Dec::dec(r).and_then(|i| s.readlink(i))),
            op::PARENT => reply(Dec::dec(r).and_then(|i| s.parent(i))),
            op::READDIR => reply(Dec::dec(r).and_then(|(i, after): (Ino, Option<Vec<u8>>)| {
                if after
                    .as_ref()
                    .is_some_and(|name| name.len() > super::NAME_MAX)
                {
                    return Err(Errno::ENAMETOOLONG);
                }
                s.readdir_page(i, after.as_deref(), DIR_PAGE)
            })),
            op::FS_STATS => reply(s.fs_stats()),
            op::MKDIR => reply(Dec::dec(r).and_then(
                |(p, n, perm, u, g): (Ino, Vec<u8>, u32, u32, u32)| {
                    check_name(&n)?;
                    s.mkdir(p, &n, perm, u, g).and_then(|i| made(s, p, i))
                },
            )),
            op::CREATE_FILE => {
                return self.issue_with(s, true, false, |s| {
                    Dec::dec(r).and_then(|(p, n, perm, u, g): (Ino, Vec<u8>, u32, u32, u32)| {
                        check_name(&n)?;
                        let (ino, file) = s.create_file(p, &n, perm, u, g)?;
                        Ok((ino, file, made(s, p, ino)?))
                    })
                });
            }
            op::CREATE_DETACHED_DIR => {
                reply(Dec::dec(r).and_then(|(perm, u, g)| s.create_detached_dir(perm, u, g)))
            }
            op::REMOVE_DETACHED_DIR => reply(Dec::dec(r).and_then(|i| s.remove_detached_dir(i))),
            op::CREATE_ANONYMOUS => {
                return self.issue(s, true, |s| {
                    Dec::dec(r).and_then(|(perm, u, g)| s.create_anonymous(perm, u, g))
                });
            }
            op::CREATE_MEMFD => {
                return self.issue(s, true, |s| {
                    Dec::dec(r).and_then(|(perm, u, g)| s.create_memfd(perm, u, g))
                });
            }
            op::SYMLINK => reply(Dec::dec(r).and_then(
                |(p, n, t, u, g): (Ino, Vec<u8>, Vec<u8>, u32, u32)| {
                    check_name(&n)?;
                    s.symlink(p, &n, &t, u, g).and_then(|i| made(s, p, i))
                },
            )),
            op::MKNOD => reply(Dec::dec(r).and_then(
                |(p, n, m, d, u, g): (Ino, Vec<u8>, u32, u64, u32, u32)| {
                    check_name(&n)?;
                    s.mknod(p, &n, m, d, u, g).and_then(|i| made(s, p, i))
                },
            )),
            op::LINK => reply(Dec::dec(r).and_then(|(p, n, i): (Ino, Vec<u8>, Ino)| {
                check_name(&n)?;
                s.link(p, &n, i)
            })),
            op::SET_MODE => reply(Dec::dec(r).and_then(|(i, perm)| s.set_mode(i, perm))),
            op::SET_OWNER => reply(Dec::dec(r).and_then(|(i, u, g, k)| s.set_owner(i, u, g, k))),
            op::REMOVE_PRIVS => reply(Dec::dec(r).and_then(|(i, k, g)| s.remove_privs(i, k, g))),
            op::HAS_FILE_CAPS => reply(Dec::dec(r).and_then(|i| s.has_file_caps(i))),
            op::SET_OWNER_MODE => {
                reply(Dec::dec(r).and_then(|(i, perm, u, g)| s.set_owner_mode(i, perm, u, g)))
            }
            op::UNLINK => reply(Dec::dec(r).and_then(|(p, n): (Ino, Vec<u8>)| s.unlink(p, &n))),
            op::RMDIR => reply(Dec::dec(r).and_then(|(p, n): (Ino, Vec<u8>)| s.rmdir(p, &n))),
            op::RENAME => reply(Dec::dec(r).and_then(
                |(od, on, nd, nn, nr, ex): (Ino, Vec<u8>, Ino, Vec<u8>, bool, bool)| {
                    check_name(&nn)?;
                    s.rename(od, &on, nd, &nn, nr, ex)
                },
            )),
            op::SET_XATTR => reply(Dec::dec(r).and_then(
                |(i, n, v, c, rp): (Ino, Vec<u8>, Vec<u8>, bool, bool)| {
                    s.set_xattr(i, &n, &v, c, rp)
                },
            )),
            op::GET_XATTR => {
                reply(Dec::dec(r).and_then(|(i, n): (Ino, Vec<u8>)| s.get_xattr(i, &n)))
            }
            op::LIST_XATTR => reply(Dec::dec(r).and_then(|i| s.list_xattr(i))),
            op::REMOVE_XATTR => {
                reply(Dec::dec(r).and_then(|(i, n): (Ino, Vec<u8>)| s.remove_xattr(i, &n)))
            }
            op::SET_TIMES => reply(Dec::dec(r).and_then(|(i, a, m)| s.set_times(i, a, m))),
            op::SET_TIMES_OPEN => reply(Dec::dec(r).and_then(
                |(i, a, m): (Ino, Option<FileTime>, Option<FileTime>)| {
                    let f = file.as_ref().ok_or(Errno::EBADF)?;
                    let issued = self.issued.borrow();
                    let pin = issued.get(&(i, object_id(f)?)).ok_or(Errno::EBADF)?;
                    s.set_times_open(i, pin, a, m)
                },
            )),
            op::SET_FLAGS_OPEN => reply(Dec::dec(r).and_then(|(i, flags): (Ino, u32)| {
                let issued = self.issued.borrow();
                s.set_flags_open(i, flags, self.pinned(&issued, i, file.as_ref())?)
            })),
            op::ACCESSED => reply(Dec::dec(r).and_then(|(i, relatime): (Ino, bool)| {
                let issued = self.issued.borrow();
                s.accessed(i, self.pinned(&issued, i, file.as_ref())?, relatime)
            })),
            op::FLAGS => reply(Dec::dec(r).and_then(|i| s.flags(i))),
            op::SET_FLAGS => reply(Dec::dec(r).and_then(|(i, f)| s.set_flags(i, f))),
            op::TREE_ROOT => reply(Dec::dec(r).and_then(|i| s.tree_root(i))),
            op::LINKED_DIR => reply(Dec::dec(r).and_then(|i| s.linked_dir(&s.attrs(i)?))),
            op::LINKED_NAME => reply(Dec::dec(r).and_then(|i| s.linked_name(i))),
            op::IS_ANCESTOR => reply(Dec::dec(r).and_then(|(a, d)| s.is_ancestor(a, d))),
            op::TOUCH_CTIME => reply(Dec::dec(r).and_then(|i| s.touch_ctime(i))),
            op::REMOVE_LOOKUP => {
                reply(Dec::dec(r).and_then(|(p, n): (Ino, Vec<u8>)| s.remove_lookup(p, &n)))
            }
            op::REMOVE_FOUND => reply(Dec::dec(r).and_then(
                |(p, n, rmdir, i): (Ino, Vec<u8>, bool, Ino)| {
                    // The client names the victim; it must still be what the name resolves to.
                    if s.lookup(p, &n)? != Some(i) {
                        return Err(Errno::ESTALE);
                    }
                    s.remove_found(p, &n, rmdir, i)
                },
            )),
            op::CREATE_TMPFILE => {
                return self.issue(s, true, |s| {
                    Dec::dec(r).and_then(
                        |(perm, u, g, linkable, acl): (
                            u32,
                            u32,
                            u32,
                            bool,
                            Option<Vec<super::acl::AclEntry>>,
                        )| {
                            s.create_tmpfile(perm, u, g, linkable, acl.as_deref())
                        },
                    )
                });
            }
            op::RELEASE_TMPFILE => reply(Dec::dec(r).and_then(|i| {
                s.release_tmpfile(i)?;
                if s.attrs(i).is_err() || s.attrs(i)?.nlink == 0 {
                    self.issued.borrow_mut().retain(|&(ino, _), _| ino != i);
                }
                Ok(())
            })),
            op::IS_LINKABLE_TMPFILE => reply(Dec::dec(r).map(|i| s.is_linkable_tmpfile(i))),
            op::SWEEP_STATE => reply(Ok((s.has_pending_release(), s.has_linkable_tmpfiles()))),
            op::PENDING_RELEASES => reply(Ok(s.pending_releases())),
            op::LINKABLE_TMPFILES => reply(Ok(s.linkable_tmpfiles())),
            op::CREATE_EPHEMERAL_DIR => {
                reply(Dec::dec(r).and_then(|(perm, u, g)| s.create_ephemeral_dir(perm, u, g)))
            }
            op::IS_EPHEMERAL => reply(Dec::dec(r).map(|i| s.is_ephemeral(i))),
            op::EPHEMERAL_ID => reply(s.ephemeral_id().map(|id| id.to_vec())),
            op::OBJECTS_MODIFIED => reply(Dec::dec(r).and_then(|inos: Vec<Ino>| {
                inos.into_iter().for_each(|i| s.object_modified(i));
                Ok(())
            })),
            op::CACHE_OBJECT_STAT => {
                reply(Dec::dec(r).and_then(|i| s.cache_object_stat(i, &s.open_object_readonly(i)?)))
            }
            op::DENTRY_COUNT => reply(s.dentry_count()),
            op::SET_TRACK_CHANGED_DIRS => reply(Dec::dec(r).and_then(|track: bool| {
                s.set_track_changed_dirs(track);
                Ok(())
            })),
            op::TRANSLATIONS => {
                let mut serving = self.translations.borrow_mut();
                *serving = None; // The new thread takes the directory's lock
                match translations::Host::start(s.dbt_cache_dir()) {
                    Ok((host, sock)) => {
                        *serving = Some(host);
                        return (reply(Ok(())), Some(sock));
                    }
                    Err(e) => reply::<()>(Err(io_errno(e))),
                }
            }
            op::OPEN_OBJECT_READONLY => {
                return self.issue(s, false, |s| {
                    Dec::dec(r).and_then(|i| Ok((i, s.open_object_readonly(i)?)))
                });
            }
            op::MAPPING_OBJECT => {
                let found = Dec::dec(r).and_then(|(i, w)| Ok((i, s.mapping_object(i, w)?)));
                return match found {
                    Ok((i, Some(m))) => {
                        self.issue_with(s, false, true, |_| Ok((i, m.file, Some(m.reconcile))))
                    }
                    Ok((_, None)) => (reply::<Option<bool>>(Ok(None)), None),
                    Err(e) => (reply::<()>(Err(e)), None),
                };
            }
            op::TRY_SHARE => reply(Dec::dec(r).and_then(|(a, b)| s.try_share(a, b))),
            op::FORGET => reply(Dec::dec(r).map(|inos: Vec<Ino>| {
                let inos: HashSet<Ino> = inos.into_iter().collect();
                self.issued.borrow_mut().retain(|&(ino, _), _| !inos.contains(&ino));
            })),
            op::TAKE_CHANGED_DIRS => reply(Ok(s.take_changed_dirs())),
            op::COMMIT => reply(s.commit()),
            op::SYNC => reply(Dec::dec(r).and_then(|all| {
                if all {
                    s.meta().sync_all()
                } else {
                    s.meta().sync_metadata()
                }
            })),
            op::OPEN_OBJECT => {
                return self.issue(s, false, |s| {
                    Dec::dec(r).and_then(|(i, w)| Ok((i, s.open_object(i, w)?)))
                });
            }
            op::OPEN_OBJECT_APPEND => {
                return self.issue(s, false, |s| {
                    Dec::dec(r).and_then(|(i, a)| Ok((i, s.open_object_append(i, a)?)))
                });
            }
            op::TRUNCATE => reply(Dec::dec(r).and_then(|(i, len)| s.truncate(i, len))),
            op::SHARE => reply(Dec::dec(r).and_then(|(a, b)| s.share(a, b))),
            op::MAKE_PRIVATE => reply(Dec::dec(r).and_then(|(i, keep)| s.make_private(i, keep))),
            op::RELEASE => reply(Dec::dec(r).and_then(|i| {
                s.release(i)?;
                if s.attrs(i).map_or(true, |st| st.nlink == 0) {
                    self.issued.borrow_mut().retain(|&(ino, _), _| ino != i);
                }
                Ok(())
            })),
            _ => reply::<()>(Err(Errno::EPROTO)),
        };
        (out, None)
    }
}

#[cfg(test)]
mod tests {
    use super::super::mode;
    use super::super::store::ROOT;
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn remote_store_round_trip() {
        let dir = std::env::temp_dir().join(format!("appine-broker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        drop(LocalStore::create(&dir).unwrap());
        let (a, b) = UnixStream::pair().unwrap();
        let host = {
            let dir = dir.clone();
            std::thread::spawn(move || serve(&dir, b))
        };
        let requests = Arc::new(AtomicUsize::new(0));
        let st = Store::remote_with({
            let requests = Arc::clone(&requests);
            move |request, fd| {
                requests.fetch_add(1, Ordering::Relaxed);
                relay(a.try_clone()?, request, fd)
            }
        });
        assert!(st.meta().is_none());

        let d = st.mkdir(ROOT, b"d", 0o755, 1, 2).unwrap();
        assert_eq!(st.lookup(ROOT, b"d").unwrap(), Some(d));
        assert_eq!(st.attrs(d).unwrap().uid, 1);

        // Translations go to the host's directory over a socket that needs no store lock
        let Some(CachePlace::Broker(cache)) = st.dbt_cache() else {
            panic!("a brokered store keeps translations behind the host");
        };
        let image = c"0123456789abcdef0123456789abcdef.dbt";
        cache.publish(image, b"code").unwrap();
        let kept = dir.join("dbt-cache").join(image.to_str().unwrap());
        assert_eq!(std::fs::read(kept).unwrap(), b"code");

        // Names are asked for once, until something changes them
        let before = requests.load(Ordering::Relaxed);
        for _ in 0..2 {
            st.snapshot(|s| {
                assert_eq!(s.lookup(ROOT, b"d")?, Some(d));
                assert_eq!(s.kind(d)?, mode::S_IFDIR);
                assert_eq!(s.parent_and_name(d)?, (ROOT, Some(b"d".to_vec())));
                assert_eq!(s.lookup(ROOT, b"later")?, None);
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(requests.load(Ordering::Relaxed) - before, 2); // the parent, the absent name
        let later = st.symlink(ROOT, b"later", b"d", 0, 0).unwrap();
        assert_eq!(st.lookup(ROOT, b"later").unwrap(), Some(later));
        st.rename(ROOT, b"later", d, b"moved", false, false)
            .unwrap();
        assert_eq!(st.lookup(ROOT, b"later").unwrap(), None);
        assert_eq!(st.lookup(d, b"moved").unwrap(), Some(later));
        st.unlink(d, b"moved").unwrap();
        assert_eq!(st.lookup(d, b"moved").unwrap(), None);
        // A name seen inside a scope that is rolled back is not remembered
        let r: Result<(), Errno> = st.transaction(|t| {
            t.mkdir(ROOT, b"undone", 0o755, 0, 0)?;
            assert!(t.lookup(ROOT, b"undone")?.is_some());
            Err(Errno::EEXIST)
        });
        assert_eq!(r, Err(Errno::EEXIST));
        assert_eq!(st.lookup(ROOT, b"undone").unwrap(), None);
        let (f, mut file) = st.create_file(d, b"f", 0o644, 0, 0).unwrap();
        file.write_all(b"hi").unwrap();
        assert_eq!(st.stat_open(f, &file).unwrap().size, 2);
        assert_eq!(st.readdir(d).unwrap()[0].name, b"f");
        st.open_object_append(f, true)
            .unwrap()
            .write_all(b"!")
            .unwrap();
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut st.open_object(f, false).unwrap(), &mut contents).unwrap();
        assert_eq!(contents, b"hi!");

        // A failed transaction leaves nothing behind; a successful one is visible
        let r: Result<(), Errno> = st.transaction(|t| {
            t.mkdir(ROOT, b"gone", 0o755, 0, 0)?;
            Err(Errno::EEXIST)
        });
        assert_eq!(r, Err(Errno::EEXIST));
        assert_eq!(st.lookup(ROOT, b"gone").unwrap(), None);
        st.transaction(|t| t.snapshot(|t| t.mkdir(ROOT, b"kept", 0o755, 0, 0)))
            .unwrap();
        assert!(st.lookup(ROOT, b"kept").unwrap().is_some());

        // Times through a descriptor only for an object the host handed out for that inode
        let at = FileTime::At(1_000_000_000);
        st.set_times_open(f, &file, None, Some(at)).unwrap();
        assert_eq!(st.stat_open(f, &file).unwrap().mtime_ns, 1_000_000_000);
        let foreign = File::create(dir.join("foreign")).unwrap();
        assert_eq!(
            st.set_times_open(f, &foreign, None, Some(at)),
            Err(Errno::EBADF)
        );
        assert_eq!(
            st.set_times_open(d, &file, None, Some(at)),
            Err(Errno::EBADF)
        );

        st.remote_sync(false).unwrap();
        drop(st);
        host.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fresh store in a temporary directory served over a socketpair: the client, the host
    /// thread (ends when the client hangs up) and the directory.
    fn served(
        name: &str,
    ) -> (
        Store,
        std::thread::JoinHandle<Result<(), Errno>>,
        std::path::PathBuf,
    ) {
        let dir = std::env::temp_dir().join(format!("appine-broker-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        drop(LocalStore::create(&dir).unwrap());
        let (a, b) = UnixStream::pair().unwrap();
        let host = {
            let dir = dir.clone();
            std::thread::spawn(move || serve(&dir, b))
        };
        (Store::remote(a).unwrap(), host, dir)
    }

    fn remote(st: &Store) -> &Remote {
        match &st.0 {
            Inner::Remote(r) => r,
            Inner::Local(_) => unreachable!(),
        }
    }

    /// Random changes, each followed by every remembered query, answered as the host answers it.
    #[test]
    fn remembered_replies_match_the_host_after_every_change() {
        // With `keep`, what these questions taught the client stays remembered for later steps
        fn check(st: &Store, dirs: &[Ino], inos: &[Ino], names: &[&[u8]], keep: bool, step: &str) {
            // Attrs of a regular file promise no size or times
            let attrs = |i| {
                st.attrs(i).map(|s| {
                    let times = (s.kind() != mode::S_IFREG).then(|| s.clone());
                    (s.mode, s.uid, s.gid, s.nlink, s.flags, times)
                })
            };
            let ask = || {
                let mut out = Vec::new();
                for &d in dirs {
                    for name in names {
                        out.push(format!("{d}/{name:?} {:?}", st.lookup(d, name)));
                    }
                }
                for &i in inos {
                    out.push(format!(
                        "{i} {:?} {:?} {:?}",
                        st.stat(i),
                        attrs(i),
                        st.kind(i)
                    ));
                    out.push(format!(
                        "{i} {:?} {:?}",
                        st.readlink(i),
                        st.parent_and_name(i)
                    ));
                    out.push(format!("{i} {:?} {:?}", st.parent(i), st.flags(i)));
                    out.push(format!("{i} {:?} {:?}", st.has_file_caps(i), st.held(i)));
                }
                out.push(format!(
                    "{:?} {}",
                    st.has_pending_release(),
                    st.has_linkable_tmpfiles()
                ));
                out
            };
            let r = remote(st);
            let before = (r.replies.borrow().clone(), r.complete.borrow().clone());
            let remembered = ask();
            let after = (r.replies.take(), r.complete.take());
            let sweep = r.sweep.take();
            let fresh = ask();
            let (replies, complete) = if keep { after } else { before };
            *r.replies.borrow_mut() = replies;
            *r.complete.borrow_mut() = complete;
            r.sweep.set(sweep);
            for (a, b) in remembered.iter().zip(&fresh) {
                assert_eq!(a, b, "after {step}");
            }
        }
        let (st, host, dir) = served("coherence");
        let names: [&[u8]; 4] = [b"a", b"b", b"c", b"d"];
        for root in [ROOT, st.create_ephemeral_dir(0o755, 0, 0).unwrap()] {
            let sub = st.mkdir(root, b"sub", 0o755, 0, 0).unwrap();
            let mut dirs = [root, sub];
            let mut inos = vec![root, sub];
            let mut seed = 0x2545_f491_4f6c_dd1du64;
            let mut next = |n: usize| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 20) as usize % n
            };
            for n in 0..400 {
                let (d, e) = (dirs[next(2)], dirs[next(2)]);
                let (a, b) = (names[next(4)], names[next(4)]);
                let (i, j) = (inos[next(inos.len())], inos[next(inos.len())]);
                let op = next(20);
                let mut made = None;
                match op {
                    0 => made = st.create_file(d, a, 0o644, 0, 0).map(|(i, _)| i).ok(),
                    1 => {
                        made = st.mkdir(d, a, 0o755, 0, 0).ok();
                        dirs[1] = made.unwrap_or(dirs[1]);
                    }
                    2 => made = st.symlink(d, a, b"target", 0, 0).ok(),
                    3 => drop(st.link(d, a, i)),
                    4 | 5 => drop(st.remove_checked(d, a, op == 5, |found| found)),
                    6 | 7 => drop(st.rename(d, a, e, b, false, op == 7)),
                    8 if st.attrs(i).is_ok_and(|s| s.nlink == 0) => drop(st.release(i)),
                    9 => drop(st.set_mode(i, 0o600 + n as u32 % 0o100)),
                    10 => drop(st.set_owner(i, Some(n as u32), None, false)),
                    11 => {
                        let _ =
                            st.set_flags(i, n as u32 & super::super::store::inode_flags::NODUMP);
                    }
                    12 => drop(st.set_xattr(i, b"security.capability", b"x", false, false)),
                    13 => drop(st.remove_xattr(i, b"security.capability")),
                    14 => drop(st.set_mtime(i, n as i64)),
                    15 => drop(st.accessed(i, None, n % 2 == 0)),
                    16 => {
                        if let Ok(mut file) = st.open_object(i, true) {
                            file.write_all(b"data").unwrap();
                            st.object_modified(i);
                        }
                    }
                    17 => drop(st.try_share(i, j)),
                    18 => drop(st.make_private(i, None)),
                    _ => {
                        // Seen inside a scope that is rolled back
                        let r: Result<(), Errno> = st.transaction(|t| {
                            t.mkdir(d, a, 0o700, 0, 0)?;
                            t.lookup(d, a)?;
                            t.stat(d)?;
                            Err(Errno::EEXIST)
                        });
                        assert!(r.is_err());
                    }
                }
                if let Some(ino) = made
                    && !inos.contains(&ino)
                {
                    inos.push(ino);
                    if inos.len() > 24 {
                        inos.remove(2);
                    }
                }
                let step = format!("step {n}, op {op}");
                check(&st, &dirs, &inos, &names, n % 2 == 0, &step);
            }
        }
        drop(st);
        host.join().unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A created file costs its creation: what the guest asks around it is answered here.
    #[test]
    fn creating_a_file_answers_the_questions_around_it() {
        let dir = std::env::temp_dir().join(format!("appine-broker-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        drop(LocalStore::create(&dir).unwrap());
        let (a, b) = UnixStream::pair().unwrap();
        let host = {
            let dir = dir.clone();
            std::thread::spawn(move || serve(&dir, b))
        };
        let requests = Arc::new(AtomicUsize::new(0));
        let st = Store::remote_with({
            let requests = Arc::clone(&requests);
            move |request, fd| {
                requests.fetch_add(1, Ordering::Relaxed);
                relay(a.try_clone()?, request, fd)
            }
        });
        let d = st.mkdir(ROOT, b"d", 0o755, 0, 0).unwrap();
        requests.store(0, Ordering::Relaxed);
        for n in 0..50 {
            let name = format!("{n}");
            assert_eq!(st.lookup(ROOT, b"d").unwrap(), Some(d));
            assert_eq!(st.lookup(d, name.as_bytes()).unwrap(), None);
            assert!(st.attrs(d).unwrap().is_dir());
            let (f, mut file) = st.create_file(d, name.as_bytes(), 0o644, 0, 0).unwrap();
            assert_eq!(st.lookup(d, name.as_bytes()).unwrap(), Some(f));
            assert_eq!(st.flags(f).unwrap(), 0);
            assert!(!st.held(f).unwrap() && !st.has_file_caps(f).unwrap());
            file.write_all(b"data").unwrap();
            st.object_modified(f);
            assert_eq!(st.attrs(f).unwrap().mode & 0o777, 0o644);
            // The only other requests, which also carry the news of the writes
            assert_eq!(st.stat(f).unwrap().size, 4);
            file.write_all(b"more").unwrap();
            st.object_modified(f);
            assert_eq!(st.stat(f).unwrap().size, 8);
        }
        assert_eq!(requests.load(Ordering::Relaxed), 150);
        drop(st);
        host.join().unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn inode_attribute_and_tree_ops_round_trip() {
        use super::super::store::inode_flags;
        let (st, host, dir) = served("inode-ops");
        let d = st.mkdir(ROOT, b"d", 0o755, 0, 0).unwrap();
        let (f, file) = st.create_file(d, b"f", 0o644, 0, 0).unwrap();

        st.set_flags(f, inode_flags::NODUMP).unwrap();
        assert_eq!(st.flags(f).unwrap(), inode_flags::NODUMP);
        st.set_flags_open(f, inode_flags::NOATIME, Some(&file))
            .unwrap();
        assert_eq!(st.flags(f).unwrap(), inode_flags::NOATIME);
        let foreign = File::create(dir.join("foreign")).unwrap();
        assert_eq!(st.set_flags_open(f, 0, Some(&foreign)), Err(Errno::EBADF));
        assert_eq!(st.flags(f).unwrap(), inode_flags::NOATIME);
        assert_eq!(st.flags(9_999_999), Err(Errno::ENOENT));

        assert_eq!(st.tree_root(f).unwrap(), Some(ROOT));
        assert_eq!(st.linked_dir(&st.attrs(f).unwrap()).unwrap(), Some(d));
        assert_eq!(st.linked_name(f).unwrap(), Some((d, b"f".to_vec())));
        assert!(st.is_ancestor(ROOT, d).unwrap());
        assert!(!st.is_ancestor(d, ROOT).unwrap());
        assert!(st.dentry_count().unwrap() >= 2);

        let before = st.attrs(f).unwrap().ctime_ns;
        std::thread::sleep(Duration::from_millis(5));
        st.touch_ctime(f).unwrap();
        assert!(st.attrs(f).unwrap().ctime_ns > before);
        assert!(st.touch_ctime(9_999_999).is_err());

        st.accessed(f, Some(&file), false).unwrap();
        st.accessed(f, None, false).unwrap();
        assert_eq!(st.accessed(f, Some(&foreign), false), Err(Errno::EBADF));

        // The privilege bits a write strips, and the setgid bit it may keep
        st.set_mode(f, 0o6745).unwrap();
        st.remove_privs(f, false, true).unwrap();
        assert_eq!(st.attrs(f).unwrap().mode & 0o7777, 0o2745);
        st.remove_privs(f, false, false).unwrap();
        assert_eq!(st.attrs(f).unwrap().mode & 0o7777, 0o745);

        let ro = st.open_object_readonly(f).unwrap();
        st.cache_object_stat(f, &ro).unwrap();
        assert!(st.open_object_readonly(9_999_999).is_err());
        assert!(st.cache_object_stat(9_999_999, &ro).is_err());

        // Object writes reported from this side reach the host before the next request
        st.object_modified(f);
        assert!(!remote(&st).modified.borrow().is_empty());
        st.attrs(f).unwrap();
        assert!(remote(&st).modified.borrow().is_empty());

        drop((st, file, ro));
        host.join().unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn remove_checked_runs_the_check_between_host_lookup_and_removal() {
        let (st, host, dir) = served("remove-checked");
        let (f, _) = st.create_file(ROOT, b"f", 0o644, 0, 0).unwrap();
        let d = st.mkdir(ROOT, b"d", 0o755, 0, 0).unwrap();

        // A refusing check keeps the name
        let r: Result<(), Errno> = st.remove_checked(ROOT, b"f", false, |found| {
            assert_eq!(found, Ok(Some(f)));
            Err(Errno::EPERM)
        });
        assert_eq!(r, Err(Errno::EPERM));
        assert_eq!(st.lookup(ROOT, b"f").unwrap(), Some(f));

        assert_eq!(
            st.remove_checked(ROOT, b"f", false, |found| found).unwrap(),
            Some(f)
        );
        assert_eq!(st.lookup(ROOT, b"f").unwrap(), None);
        assert_eq!(
            st.remove_checked(ROOT, b"d", false, |_| Ok(())),
            Err(Errno::EISDIR)
        );
        assert_eq!(
            st.remove_checked(ROOT, b"gone", false, |_| Ok(())),
            Err(Errno::ENOENT)
        );
        st.remove_checked(ROOT, b"d", true, |_| Ok(())).unwrap();
        assert_eq!(st.lookup(ROOT, b"d").unwrap(), None);
        let _ = d;

        // The two halves exist only inside the client's inode scope, and the host removes only
        // the inode the name still resolves to
        let r = remote(&st);
        assert_eq!(
            r.rpc::<Option<Ino>>(op::REMOVE_LOOKUP, (ROOT, b"x".as_slice())),
            Err(Errno::EPROTO)
        );
        let (g, _) = st.create_file(ROOT, b"g", 0o644, 0, 0).unwrap();
        let (h, _) = st.create_file(ROOT, b"h", 0o644, 0, 0).unwrap();
        let wrong: Result<(), Errno> = st.inode_transaction(ROOT, |_| {
            r.rpc::<()>(op::REMOVE_FOUND, (ROOT, b"g".as_slice(), false, h))
        });
        assert_eq!(wrong, Err(Errno::ESTALE));
        assert_eq!(st.lookup(ROOT, b"g").unwrap(), Some(g));
        assert_eq!(st.attrs(h).unwrap().nlink, 1);

        drop(st);
        host.join().unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tmpfile_and_ephemeral_ops_round_trip() {
        let (st, host, dir) = served("tmpfile");
        assert!(!st.has_sweep_work());
        let (t, mut file) = st.create_tmpfile(0o600, 0, 0, true, None).unwrap();
        file.write_all(b"tmp").unwrap();
        assert!(st.is_linkable_tmpfile(t));
        assert!(st.has_linkable_tmpfiles());
        assert_eq!(st.linkable_tmpfiles(), vec![t]);
        assert!(st.has_sweep_work());
        st.release_tmpfile(t).unwrap();
        assert!(!st.is_linkable_tmpfile(t));
        assert!(!st.has_linkable_tmpfiles());
        assert!(st.pending_releases().is_empty() || st.has_pending_release());

        // user::rw-, user:1000:r--, group::r--, mask::r--, other::---
        let acl = [
            (0x01, 6, u32::MAX),
            (0x02, 4, 1000),
            (0x04, 4, u32::MAX),
            (0x10, 4, u32::MAX),
            (0x20, 0, u32::MAX),
        ];
        let (u, _) = st.create_tmpfile(0o640, 0, 0, false, Some(&acl)).unwrap();
        assert!(!st.is_linkable_tmpfile(u));
        assert!(st.attrs(u).unwrap().access_acl.is_some());

        let e = st.create_ephemeral_dir(0o1777, 0, 0).unwrap();
        assert!(e >= EPHEMERAL_INO_BASE);
        assert!(st.is_ephemeral(e));
        assert!(!st.is_ephemeral(ROOT));
        let (inside, _) = st.create_file(e, b"x", 0o644, 0, 0).unwrap();
        assert!(st.is_ephemeral(inside));
        assert_eq!(st.tree_root(inside).unwrap(), Some(e));
        // A linkable O_TMPFILE linked into tmpfs keeps its number: only the host knows it is
        // ephemeral now
        let (adopted, _keep) = st.create_tmpfile(0o600, 0, 0, true, None).unwrap();
        assert!(!st.is_ephemeral(adopted));
        st.link(e, b"adopted", adopted).unwrap();
        assert!(adopted < EPHEMERAL_INO_BASE && st.is_ephemeral(adopted));
        assert_eq!(st.link(e, b"adopted", adopted), Err(Errno::EEXIST));
        let id = st.ephemeral_id().unwrap();
        assert_eq!(st.ephemeral_id().unwrap(), id);
        assert_eq!(
            st.tree_root(EPHEMERAL_INO_BASE + 999_999),
            Err(Errno::ENOENT)
        );

        drop((st, file));
        host.join().unwrap().unwrap();
        // The host keeps a connection's tmpfs trees in memory: they go with it
        let local = LocalStore::open(&dir, &[]).unwrap();
        assert_eq!(local.tree_root(e), Err(Errno::ENOENT));
        drop(local);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mapping_pin_lives_with_the_workers_description() {
        let (st, host, dir) = served("mapping");
        let (a, mut fa) = st.create_file(ROOT, b"a", 0o644, 0, 0).unwrap();
        let (b, mut fb) = st.create_file(ROOT, b"b", 0o644, 0, 0).unwrap();
        fa.write_all(b"same").unwrap();
        fb.write_all(b"same").unwrap();
        assert!(st.mapping_object(9_999_999, false).is_err());

        // While this side maps b's object, the host may not make b share a's
        let map = st.mapping_object(b, true).unwrap().unwrap();
        assert!(!map.reconcile);
        assert!(!st.try_share(a, b).unwrap());
        drop(map);
        // The host's own pin of the object holds no lock
        assert!(st.try_share(a, b).unwrap());
        assert!(st.held(a).unwrap() && st.held(b).unwrap());
        assert_eq!(st.try_share(a, a), Err(Errno::EINVAL));

        // A held file is made private first (upstream's rule for writable shared mappings)
        assert_eq!(st.mapping_object(b, true).err(), Some(Errno::EAGAIN));
        st.make_private(b, None).unwrap();
        assert!(!st.held(b).unwrap());
        let map = st.mapping_object(b, true).unwrap().unwrap();
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut &map.file, &mut contents).unwrap();
        assert_eq!(contents, b"same");

        // A dropped connection: the host's pins go, the worker's mapping keeps its lock until
        // the worker closes it (or dies)
        drop((st, fa, fb));
        host.join().unwrap().unwrap();
        let local = LocalStore::open(&dir, &[]).unwrap();
        assert!(!local.try_share(a, b).unwrap());
        drop(map);
        assert!(local.try_share(a, b).unwrap());
        drop(local);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dropped_connection_rolls_back_an_inode_scope() {
        let (st, host, dir) = served("scope-drop");
        let r = remote(&st);
        r.rpc::<()>(op::TXN_INODE, ROOT).unwrap();
        r.in_scope.set(true);
        st.mkdir(ROOT, b"lost", 0o755, 0, 0).unwrap();
        // The worker dies inside the scope
        drop(st);
        let _ = host.join().unwrap();
        let local = LocalStore::open(&dir, &[]).unwrap();
        assert_eq!(local.lookup(ROOT, b"lost").unwrap(), None);
        drop(local);

        // A finished scope keeps its changes
        let (st, host, _) = served("scope-drop");
        st.inode_transaction(ROOT, |s| s.mkdir(ROOT, b"kept", 0o755, 0, 0))
            .unwrap();
        let r: Result<(), Errno> = st.inode_transaction(ROOT, |s| {
            s.mkdir(ROOT, b"undone", 0o755, 0, 0)?;
            Err(Errno::EEXIST)
        });
        assert_eq!(r, Err(Errno::EEXIST));
        drop(st);
        host.join().unwrap().unwrap();
        let local = LocalStore::open(&dir, &[]).unwrap();
        assert!(local.lookup(ROOT, b"kept").unwrap().is_some());
        assert_eq!(local.lookup(ROOT, b"undone").unwrap(), None);
        drop(local);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn host_file_reply_deadline_times_out_with_live_unresponsive_peer() {
        let (a, b) = UnixStream::pair().unwrap();
        let peer = Channel::new(b).unwrap();
        let err = relay_within(a, b"request", None, Duration::from_millis(5)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert_eq!(peer.recv().unwrap().0, b"request");
    }

    #[test]
    fn large_remote_directory_is_read_in_order_across_frame_boundaries() {
        let dir = std::env::temp_dir().join(format!("appine-broker-pages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let local = LocalStore::create(&dir).unwrap();
        let mut expected = Vec::new();
        local
            .transaction(|s| {
                for i in 0..DIR_PAGE * 2 {
                    let mut name = format!("{i:04}").into_bytes();
                    name.resize(super::super::NAME_MAX, 0xfe);
                    s.mkdir(ROOT, &name, 0o755, 0, 0)?;
                    expected.push(name);
                }
                Ok(())
            })
            .unwrap();
        local.commit().unwrap();
        drop(local);
        let (a, b) = UnixStream::pair().unwrap();
        let host = {
            let dir = dir.clone();
            std::thread::spawn(move || serve(&dir, b))
        };
        let first = expected[0].clone();
        let last = expected.last().unwrap().clone();
        let edit_dir = dir.clone();
        let edited = Cell::new(false);
        let st = Store::remote_with(move |request, file| {
            let reply = relay(a.try_clone()?, request, file)?;
            if request.first() == Some(&op::READDIR) && !edited.replace(true) {
                // Keep the broker's read transaction open across a committed independent write.
                let writer = LocalStore::open(&edit_dir, &[]).unwrap();
                writer
                    .transaction(|s| {
                        s.rename(ROOT, &first, ROOT, b"z", false, false)?;
                        s.rename(ROOT, &last, ROOT, b"!", false, false)
                    })
                    .unwrap();
                writer.commit().unwrap();
            }
            Ok(reply)
        });
        let names: Vec<_> = st
            .readdir(ROOT)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, expected); // Two full pages and a terminating empty page.
        assert!(st.lookup(ROOT, b"z").unwrap().is_some());
        assert!(st.lookup(ROOT, b"!").unwrap().is_some());
        drop(st);
        host.join().unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn object_budget_bounds_live_pins_not_transfers() {
        let dir = std::env::temp_dir().join(format!("appine-broker-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        drop(LocalStore::create(&dir).unwrap());
        let (a, b) = UnixStream::pair().unwrap();
        let host = {
            let dir = dir.clone();
            std::thread::spawn(move || serve_with_limits(&dir, b, 1))
        };
        let st = Store::remote(a).unwrap();
        let (first, old) = st.create_file(ROOT, b"first", 0o644, 0, 0).unwrap();
        assert_eq!(
            st.create_file(ROOT, b"second", 0o644, 0, 0).unwrap_err(),
            Errno::EMFILE
        );
        assert_eq!(st.lookup(ROOT, b"second").unwrap(), None);
        drop(st.open_object(first, false).unwrap());
        st.release(first).unwrap(); // A linked inode's grant is still in use.
        st.set_times_open(first, &old, None, Some(FileTime::At(1_000_000_000)))
            .unwrap();
        st.unlink(ROOT, b"first").unwrap();
        st.set_times_open(first, &old, None, Some(FileTime::At(1_000_000_000)))
            .unwrap();
        st.release(first).unwrap();
        assert_eq!(
            st.set_times_open(first, &old, None, None),
            Err(Errno::EBADF)
        );
        let (second, _) = st.create_file(ROOT, b"second", 0o644, 0, 0).unwrap();
        // Reissuing a pinned object takes no new pin and has no lifetime cap.
        for _ in 0..64 {
            drop(st.open_object(second, false).unwrap());
        }
        assert_eq!(st.lookup(ROOT, b"second").unwrap(), Some(second));
        drop(st);
        host.join().unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn forget_frees_pins_of_closed_linked_files_only() {
        let dir = std::env::temp_dir().join(format!("appine-broker-forget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        drop(LocalStore::create(&dir).unwrap());
        let (a, b) = UnixStream::pair().unwrap();
        let host = {
            let dir = dir.clone();
            std::thread::spawn(move || serve_with_limits(&dir, b, OBJECT_PINS))
        };
        let st = Store::remote(a).unwrap();
        // Many more linked files than pins, created and closed as an archive extraction does.
        let mut created = Vec::new();
        for n in 0..OBJECT_PINS * 3 {
            if st.forget_due() {
                st.forget_unused(|_| false);
            }
            created.push(st.create_file(ROOT, format!("f{n}").as_bytes(), 0o644, 0, 0).unwrap());
        }
        // A file still open keeps its pin: its descriptor is still accepted.
        let (open, old) = created.pop().unwrap();
        st.forget_unused(|i| i == open);
        st.set_times_open(open, &old, None, Some(FileTime::At(1_000_000_000))).unwrap();
        // A forgotten inode's old descriptor is refused; a fresh one is issued and accepted.
        let (closed, stale) = &created[0];
        assert_eq!(st.set_times_open(*closed, stale, None, None), Err(Errno::EBADF));
        let fresh = st.open_object(*closed, false).unwrap();
        st.set_times_open(*closed, &fresh, None, Some(FileTime::At(1_000_000_000))).unwrap();
        // Live pins are still bounded.
        st.forget_unused(|_| false);
        let held: HashSet<Ino> = (0..OBJECT_PINS)
            .map(|n| {
                st.create_file(ROOT, format!("h{n}").as_bytes(), 0o644, 0, 0)
                    .unwrap()
                    .0
            })
            .collect();
        st.forget_unused(|i| held.contains(&i));
        assert_eq!(st.create_file(ROOT, b"over", 0o644, 0, 0).unwrap_err(), Errno::EMFILE);
        drop(st);
        host.join().unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn release_of_memfd_returns_ok_and_drops_the_host_pin() {
        let dir = std::env::temp_dir().join(format!("appine-broker-memfd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        drop(LocalStore::create(&dir).unwrap());
        let (a, b) = UnixStream::pair().unwrap();
        let host = {
            let dir = dir.clone();
            std::thread::spawn(move || serve_with_limits(&dir, b, 1))
        };
        let st = Store::remote(a).unwrap();
        let (ino, _file) = st.create_memfd(0o600, 0, 0).unwrap();
        assert_eq!(st.release(ino), Ok(()));
        // The host's issued table is empty: the pin limit of 1 admits the next memfd.
        let (next, _file) = st.create_memfd(0o600, 0, 0).unwrap();
        assert_eq!(st.release(next), Ok(()));
        drop(st);
        host.join().unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn taking_changed_dirs_resyncs_the_tracking_cache() {
        let (st, host, dir) = served("track-changed");
        let d = st.mkdir(ROOT, b"d", 0o755, 0, 0).unwrap();
        st.set_track_changed_dirs(false);
        assert!(st.take_changed_dirs().is_empty());
        // TAKE turns the host's tracking back on; the next false must reach the host.
        st.set_track_changed_dirs(false);
        st.create_file(d, b"f", 0o644, 0, 0).unwrap();
        assert!(st.take_changed_dirs().is_empty());
        drop(st);
        host.join().unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

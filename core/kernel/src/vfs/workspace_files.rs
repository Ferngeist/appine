//! File commands only on the host side of the isolated workspace broker.
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Seek};
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use crate::errno::Errno;
use super::store::{Ino, LocalStore, ROOT, Stat, mode};
use super::broker::{Dec, Enc, io_errno, reply, take};

const PROJECT: &[u8] = b"workspace";
const PROJECT_UID: u32 = 65534;
const MAX_PATH: usize = 4096;
const MAX_PARTS: usize = 128;
const CHUNK: u32 = 64 * 1024;
const PAGE: u32 = 128;
const MAX_UPLOAD: u64 = 8 * 1024 * 1024;
const REVISION_BYTES: usize = 32;
const TRACKED: usize = 4096;

pub(super) type Change = (Ino, Vec<u8>, Option<Ino>, Ino);

// Revisions are valid only within this host lifetime. Bound the table of recently read paths;
// eviction rotates the epoch, making even a held upload fail closed rather than aliasing.
pub(super) struct Revisions {
    epoch: u64,
    names: HashMap<Ino, HashMap<Vec<u8>, u64>>,
    inodes: HashMap<Ino, u64>,
    entries: usize,
}

impl Revisions {
    fn new() -> Self {
        Self { epoch: serial(), names: HashMap::new(), inodes: HashMap::new(), entries: 0 }
    }

    pub(super) fn reset(&mut self) { *self = Self::new(); }

    pub(super) fn name_changed(&mut self, dir: Ino, name: &[u8]) {
        if let Some(generation) = self.names.get_mut(&dir).and_then(|d| d.get_mut(name)) {
            *generation = serial();
        }
    }

    pub(super) fn inode_changed(&mut self, ino: Ino) {
        if let Some(generation) = self.inodes.get_mut(&ino) {
            *generation = serial();
        }
    }

    fn name(&mut self, dir: Ino, name: &[u8]) -> u64 {
        *self.names.entry(dir).or_default().entry(name.to_vec()).or_insert_with(|| {
            self.entries += 1;
            serial()
        })
    }

    fn inode(&mut self, ino: Ino) -> u64 {
        *self.inodes.entry(ino).or_insert_with(|| {
            self.entries += 1;
            serial()
        })
    }
}

fn serial() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(super) fn revisions_for(dir: &Path) -> Arc<Mutex<Revisions>> {
    type Stores = HashMap<PathBuf, Arc<Mutex<Revisions>>>;
    static STORES: LazyLock<Mutex<Stores>> = LazyLock::new(Mutex::default);
    let mut stores = STORES.lock().unwrap();
    if stores.len() >= 64 && !stores.contains_key(dir)
        && let Some(key) = stores.iter().find(|(_, state)| Arc::strong_count(state) == 1).map(|(key, _)| key.clone())
    {
        stores.remove(&key);
    }
    stores.entry(dir.to_owned()).or_insert_with(|| Arc::new(Mutex::new(Revisions::new()))).clone()
}

pub(super) fn ensure_root(store: &LocalStore) -> Result<(), Errno> {
    match store.lookup(ROOT, PROJECT)? {
        Some(ino) if store.kind(ino)? == mode::S_IFDIR => return Ok(()),
        Some(_) => return Err(Errno::EACCES),
        None => store.mkdir(ROOT, PROJECT, 0o755, PROJECT_UID, PROJECT_UID)?,
    };
    store.commit()?;
    store.meta().sync_metadata()
}

fn component(name: &[u8]) -> bool {
    !name.is_empty() && name.len() <= super::NAME_MAX && name != b"." && name != b".."
        && !name.contains(&0) && !name.contains(&b'/')
}

fn resolve<'a>(store: &LocalStore, path: &'a [u8], directory: bool) -> Result<(Ino, &'a [u8], Vec<(Ino, &'a [u8])>), Errno> {
    if path.len() > MAX_PATH || (path.is_empty() && !directory) { return Err(Errno::EACCES); }
    let parts = path.split(|b| *b == b'/').filter(|_| !path.is_empty());
    let mut parts = std::iter::once(PROJECT).chain(parts).peekable();
    let mut dirs = Vec::new();
    let mut ino = ROOT;
    while let Some(name) = parts.next() {
        if !component(name) || dirs.len() > MAX_PARTS { return Err(Errno::EACCES); }
        if !directory && parts.peek().is_none() { return Ok((ino, name, dirs)); }
        dirs.push((ino, name));
        ino = store.lookup(ino, name)?.ok_or(Errno::EACCES)?;
        if store.kind(ino)? != mode::S_IFDIR { return Err(Errno::EACCES); }
    }
    Ok((ino, b"", dirs))
}

fn target<'a>(store: &LocalStore, path: &'a [u8], busy: &[Ino], scope: (u64, u64)) -> Result<(Ino, &'a [u8], Option<Stat>, [u8; REVISION_BYTES]), Errno> {
    let (parent, name, dirs) = resolve(store, path, false)?;
    let stat = store.lookup(parent, name)?.map(|ino| store.stat(ino)).transpose()?;
    if let Some(stat) = &stat {
        if stat.kind() != mode::S_IFREG { return Err(Errno::EACCES); }
        if busy.contains(&0) || busy.contains(&stat.ino) { return Err(Errno::EAGAIN); }
    }
    let mut revisions = store.workspace_revisions().lock().unwrap();
    if revisions.entries + dirs.len() + 2 > TRACKED { revisions.reset(); }
    let key = (
        scope,
        revisions.epoch,
        dirs.into_iter().chain([(parent, name)]).map(|(dir, name)| revisions.name(dir, name)).collect::<Vec<_>>(),
        stat.as_ref().map(|s| (s.ino, s.size, s.ctime_ns, s.mtime_ns, revisions.inode(s.ino))),
    );
    static HASHES: LazyLock<[RandomState; 4]> = LazyLock::new(|| std::array::from_fn(|_| RandomState::new()));
    let mut revision = [0; REVISION_BYTES];
    for (hash, out) in HASHES.iter().zip(revision.chunks_exact_mut(8)) {
        out.copy_from_slice(&hash.hash_one(&key).to_le_bytes());
    }
    Ok((parent, name, stat, revision))
}

pub(super) fn execute(store: &LocalStore, mut frame: &[u8], stage: Option<&File>, busy: &[Ino]) -> (Vec<u8>, Option<Change>) {
    let mut change = None;
    let result = (|| -> Result<Vec<u8>, Errno> {
        let op = u8::dec(&mut frame)?;
        let path = bytes(&mut frame, MAX_PATH)?;
        let scope = (u64::dec(&mut frame)?, u64::dec(&mut frame)?);
        let mut out = Vec::new();
        match op {
            1 if stage.is_none() => {
                let after = bytes(&mut frame, super::NAME_MAX)?;
                if !frame.is_empty() || (!after.is_empty() && !component(after)) { return Err(Errno::EINVAL); }
                let (dir, _, _) = resolve(store, path, true)?;
                let entries = store.readdir_page(dir, (!after.is_empty()).then_some(after), PAGE + 1)?;
                let count = entries.len().min(PAGE as usize);
                (count as u32).enc(&mut out);
                for entry in &entries[..count] {
                    entry.name.enc(&mut out);
                    let kind: u8 = match entry.mode & mode::S_IFMT {
                        mode::S_IFREG => 1,
                        mode::S_IFDIR => 2,
                        _ => 3,
                    };
                    kind.enc(&mut out);
                }
                if count < entries.len() { entries[count - 1].name.enc(&mut out); }
                else { 0u32.enc(&mut out); }
            }
            2 if stage.is_none() => {
                let offset = u64::dec(&mut frame)?;
                let count = u32::dec(&mut frame)?;
                let expected = bytes(&mut frame, REVISION_BYTES)?;
                if !frame.is_empty() || count > CHUNK || offset > i64::MAX as u64 ||
                    (!expected.is_empty() && expected.len() != REVISION_BYTES) { return Err(Errno::EINVAL); }
                let (_, _, stat, revision) = target(store, path, busy, scope)?;
                if (!expected.is_empty() && expected != revision) || (stat.is_none() && offset != 0) {
                    return Err(Errno::EAGAIN);
                }
                stat.is_some().enc(&mut out);
                stat.as_ref().map_or(0, |s| s.size).enc(&mut out);
                out.extend_from_slice(&revision);
                if let Some(stat) = stat {
                    let len = (count as u64).min(stat.size.saturating_sub(offset)) as usize;
                    let start = out.len();
                    out.resize(start + len, 0);
                    if len != 0 {
                        let n = store.open_object(stat.ino, false)?.read_at(&mut out[start..], offset).map_err(io_errno)?;
                        out.truncate(start + n);
                    }
                }
            }
            3 => {
                let stage = stage.ok_or(Errno::EINVAL)?;
                let expected = take(&mut frame, REVISION_BYTES)?;
                let size = u64::dec(&mut frame)?;
                if !frame.is_empty() || size > MAX_UPLOAD || stage.metadata().map_err(io_errno)?.len() != size {
                    return Err(Errno::EINVAL);
                }
                // Re-resolve, compare, and publish in one transaction, ordered with guest mutation.
                let event = store.transaction(|s| {
                    let (parent, name, old, revision) = target(s, path, busy, scope).map_err(|e| {
                        if e == Errno::EACCES { Errno::EAGAIN } else { e }
                    })?;
                    if expected != revision { return Err(Errno::EAGAIN); }
                    if old.is_some() { s.unlink(parent, name)?; }
                    // Do not propagate set-id bits or extended capabilities onto client-supplied bytes.
                    let (perm, uid, gid) = old.as_ref().map_or((0o644, PROJECT_UID, PROJECT_UID), |s| (s.mode & 0o777, s.uid, s.gid));
                    let (ino, object) = s.create_file(parent, name, perm, uid, gid)?;
                    let mut bytes = stage;
                    bytes.rewind().map_err(io_errno)?;
                    if io::copy(&mut bytes, &mut &object).map_err(io_errno)? != size {
                        return Err(Errno::EIO);
                    }
                    object.sync_all().map_err(io_errno)?;
                    s.workspace_objects_sync()?;
                    Ok((parent, name.to_vec(), old.map(|s| s.ino), ino))
                });
                let committed = store.commit();
                let event = event?;
                committed?;
                // Once published, report the change even if the durability barrier fails.
                change = Some(event);
                store.meta().sync_metadata()?;
            }
            _ => return Err(Errno::EINVAL),
        }
        Ok(out)
    })();
    let out = match result {
        Ok(out) => {
            let mut frame = Vec::with_capacity(out.len() + 1);
            frame.push(0);
            frame.extend(out);
            frame
        }
        Err(e) => reply::<()>(Err(e)),
    };
    (out, change)
}

fn bytes<'a>(r: &mut &'a [u8], max: usize) -> Result<&'a [u8], Errno> {
    let size = u32::dec(r)? as usize;
    if size > max { return Err(Errno::EINVAL); }
    take(r, size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::{Mm, flags};
    use crate::vfs::broker::{self, Store};
    use crate::vfs::broker_wire::Channel;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixStream;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("appine-files-{}-{}", std::process::id(), serial()));
            drop(LocalStore::create(&path).unwrap());
            Self(path)
        }

        fn stage(&self, data: &[u8]) -> File {
            let path = self.0.join("upload");
            std::fs::write(&path, data).unwrap();
            let file = File::open(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            file
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn request(op: u8, path: &[u8]) -> Vec<u8> {
        let mut request = vec![op];
        path.enc(&mut request);
        (1u64, 2u64).enc(&mut request);
        request
    }

    fn read(path: &[u8], revision: &[u8]) -> Vec<u8> {
        let mut request = request(2, path);
        (0u64, CHUNK, revision).enc(&mut request);
        request
    }

    fn compare(path: &[u8], revision: &[u8], bytes: u64) -> Vec<u8> {
        let mut request = request(3, path);
        request.extend(revision);
        bytes.enc(&mut request);
        request
    }

    fn revision(reply: &[u8]) -> &[u8] {
        assert_eq!(reply[0], 0);
        &reply[10..42]
    }

    fn list(path: &[u8], after: &[u8]) -> Vec<u8> {
        let mut request = request(1, path);
        after.enc(&mut request);
        request
    }

    fn page(reply: &[u8]) -> (Vec<(Vec<u8>, u8)>, Vec<u8>) {
        assert_eq!(reply[0], 0);
        let mut r = &reply[1..];
        let count = u32::dec(&mut r).unwrap();
        let mut entries = Vec::new();
        for _ in 0..count {
            let name = bytes(&mut r, super::super::NAME_MAX).unwrap().to_vec();
            entries.push((name, u8::dec(&mut r).unwrap()));
        }
        let next = bytes(&mut r, super::super::NAME_MAX).unwrap().to_vec();
        assert!(r.is_empty());
        (entries, next)
    }

    fn host(
        guest: &Store, host: &Channel, request: &[u8], stage: Option<&File>, mm: &Mm,
    ) -> (Vec<u8>, Option<Change>) {
        host.send(request, stage).unwrap();
        let (loss, change) = guest.workspace_poll(|dev, obj| mm.writably_maps(dev, obj)).unwrap().unwrap();
        assert!(!loss);
        let (reply, fd) = host.recv().unwrap();
        assert!(fd.is_none());
        (reply, change)
    }

    #[test]
    fn live_mapping_and_guest_writes_conflict_then_durable_replace_preserves_old_open_file() {
        let fixture = Fixture::new();
        let (guest, server) = UnixStream::pair().unwrap();
        let (client, host_socket) = UnixStream::pair().unwrap();
        let (worker_alive, lifetime) = UnixStream::pair().unwrap();
        let dir = fixture.0.clone();
        let runner =
            std::thread::spawn(move || broker::serve_workspace(&dir, server, host_socket, lifetime));
        let guest = Store::remote(guest).unwrap();
        let channel = Channel::new(client).unwrap();
        let project = guest.lookup(ROOT, PROJECT).unwrap().unwrap();
        let mut mm = Mm::new();
        let stage = fixture.stage(b"saved");
        let read_cmd = read(b"note", &[]);
        let absent = host(&guest, &channel, &read_cmd, None, &mm).0;
        assert_eq!(absent[1], 0);
        let first = compare(b"note", revision(&absent), 5);
        let (created, change) = host(&guest, &channel, &first, Some(&stage), &mm);
        assert_eq!(created, [0]);
        let old = guest.lookup(project, b"note").unwrap().unwrap();
        assert_eq!(change, Some((project, b"note".to_vec(), None, old)));
        let old_fd = guest.open_object(old, true).unwrap();

        let original = host(&guest, &channel, &read_cmd, None, &mm).0;
        {
            let _write = guest.workspace_write(old);
            old_fd.write_at(b"guest", 0).unwrap();
        }
        let stale = compare(b"note", revision(&original), 5);
        let conflict = reply::<()>(Err(Errno::EAGAIN));
        assert_eq!(host(&guest, &channel, &stale, Some(&stage), &mm), (conflict.clone(), None));

        let before_mapping = host(&guest, &channel, &read_cmd, None, &mm).0;
        let address = mm.mmap(0, appine_engine::PAGE_SIZE, appine_engine::prot::READ,
            flags::MAP_SHARED, Some((old_fd.as_raw_fd(), 0, true))).unwrap();
        let attrs = old_fd.metadata().unwrap();
        guest.workspace_mapped(old, attrs.dev(), attrs.ino());
        let before_mapping = compare(b"note", revision(&before_mapping), 5);
        assert_eq!(host(&guest, &channel, &before_mapping, Some(&stage), &mm), (conflict.clone(), None));
        mm.munmap(address, appine_engine::PAGE_SIZE).unwrap();
        assert_eq!(host(&guest, &channel, &before_mapping, Some(&stage), &mm), (conflict, None));

        let current = host(&guest, &channel, &read_cmd, None, &mm).0;
        assert_eq!(&current[42..], b"guest");
        let saved = compare(b"note", revision(&current), 5);
        let (result, change) = host(&guest, &channel, &saved, Some(&stage), &mm);
        assert_eq!(result, [0]);
        let new = guest.lookup(project, b"note").unwrap().unwrap();
        assert_eq!(change, Some((project, b"note".to_vec(), Some(old), new)));
        let mut old_bytes = [0; 5];
        old_fd.read_exact_at(&mut old_bytes, 0).unwrap();
        assert_eq!(&old_bytes, b"guest");
        drop(guest);
        // A worker that hung up may still write until it is gone: what was read before then is stale
        let while_dying = broker::idle_workspace_file(&fixture.0, &read_cmd, None).unwrap();
        drop(worker_alive);
        runner.join().unwrap().unwrap();
        let late = compare(b"note", revision(&while_dying), 5);
        let refused = broker::idle_workspace_file(&fixture.0, &late, Some(&stage)).unwrap();
        assert_eq!(refused, reply::<()>(Err(Errno::EAGAIN)));
        let read_after_reopen = broker::idle_workspace_file(&fixture.0, &read_cmd, None).unwrap();
        assert_eq!(&read_after_reopen[42..], b"saved");
    }

    #[test]
    fn path_denial_hides_symlink_targets_and_stale_absence_cannot_overwrite() {
        let fixture = Fixture::new();
        let store = LocalStore::open_workspace(&fixture.0, &[]).unwrap();
        let project = store.lookup(ROOT, PROJECT).unwrap().unwrap();
        store.symlink(project, b"escape", b"/root", PROJECT_UID, PROJECT_UID).unwrap();
        for path in [b"escape/note".as_slice(), b"missing/note", b"../root", b"escape", b"/root"] {
            assert_eq!(execute(&store, &read(path, &[]), None, &[]), (reply::<()>(Err(Errno::EACCES)), None));
        }
        let absent = execute(&store, &read(b"entry", &[]), None, &[]).0;
        store.create_file(project, b"entry", 0o644, PROJECT_UID, PROJECT_UID).unwrap();
        store.unlink(project, b"entry").unwrap();
        let stage = fixture.stage(b"new");
        assert_eq!(execute(&store, &compare(b"entry", revision(&absent), 3), Some(&stage), &[]),
            (reply::<()>(Err(Errno::EAGAIN)), None));
    }

    #[test]
    fn listing_pages_sorted_names_and_kinds() {
        let fixture = Fixture::new();
        let store = LocalStore::open_workspace(&fixture.0, &[]).unwrap();
        let project = store.lookup(ROOT, PROJECT).unwrap().unwrap();
        store.mkdir(project, b"a-dir", 0o755, PROJECT_UID, PROJECT_UID).unwrap();
        for i in 0..PAGE {
            store.create_file(project, format!("f{i:04}").as_bytes(), 0o644, PROJECT_UID, PROJECT_UID).unwrap();
        }
        store.symlink(project, b"z-link", b"f0000", PROJECT_UID, PROJECT_UID).unwrap();
        let (first, after) = page(&execute(&store, &list(b"", b""), None, &[]).0);
        assert_eq!(first.len(), PAGE as usize);
        assert_eq!(after, first.last().unwrap().0);
        let (rest, end) = page(&execute(&store, &list(b"", &after), None, &[]).0);
        assert_eq!(end, b"");
        let all: Vec<_> = first.into_iter().chain(rest).collect();
        assert_eq!(all.len(), PAGE as usize + 2);
        assert_eq!(all[0], (b"a-dir".to_vec(), 2));
        assert_eq!(all[1], (b"f0000".to_vec(), 1));
        assert_eq!(all.last().unwrap(), &(b"z-link".to_vec(), 3));
    }
}

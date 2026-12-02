//! Persistent Tier 1 templates in the host store, outside the guest namespace.
use appine_engine::{DbtCacheImage, DbtRegs, DbtSource, DbtSpace, Mmu};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const MIN_PERSIST_BLOCKS: usize = 512;
const MIN_PERSIST_HOST_BYTES: usize = 32 * 1024;
const MAX_IMAGE_BYTES: u64 = 32 << 20;
const MAX_CACHE_BYTES: u64 = 128 << 20;
const MAX_CACHE_FILES: usize = 256;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub(crate) struct DiskSource {
    pub dbt_source: DbtSource,
    ctime_ns: u64,
    mtime_ns: u64,
}

impl DiskSource {
    pub fn new(start: u64, len: u64, file: (u64, u64, u64), content: (u64, u64, u64)) -> Self {
        let (dev, ino, offset) = file;
        let (ctime_ns, mtime_ns, size) = content;
        Self {
            dbt_source: DbtSource {
                start,
                len,
                id: [dev, ino, offset, ctime_ns ^ mtime_ns.rotate_left(32), size],
            },
            ctime_ns,
            mtime_ns,
        }
    }

    pub fn group_source(&self) -> DbtSource {
        let mut source = self.dbt_source;
        source.id[3] = self.ctime_ns;
        source
    }

    fn name(&self, regs: DbtRegs) -> CString {
        let DbtSource {
            start,
            len,
            id: [dev, ino, offset, _, size],
        } = self.dbt_source;
        let mut hash = 0x6c62272e07bb014262b821756295c58du128;
        for value in [
            dev,
            ino,
            offset,
            start,
            len,
            self.ctime_ns,
            self.mtime_ns,
            size,
            regs as u64,
        ] {
            for byte in value.to_le_bytes() {
                hash = (hash ^ u128::from(byte)).wrapping_mul(0x1000000000000000000013b);
            }
        }
        CString::new(format!("{hash:032x}.dbt")).unwrap()
    }
}

#[derive(Default)]
struct Attempt {
    installed: usize,
    // A content mismatch can have a valid format and checksum. Never merge the rejected
    // generation back into its replacement. A concurrent writer may have repaired it.
    rejected: Option<u64>,
}

fn generation(image: &DbtCacheImage) -> u64 {
    let mut hash = DefaultHasher::new();
    image.as_bytes().hash(&mut hash);
    hash.finish()
}

type Sources = HashMap<DiskSource, Attempt>;
struct Pending {
    space: Arc<DbtSpace>,
    regs: DbtRegs,
    sources: Sources,
}

pub(crate) struct DbtDiskCache {
    dir: PathBuf,
    read_only: AtomicBool,
    tracked: Mutex<HashMap<usize, Sources>>,
    pending: Mutex<Vec<Pending>>,
    writer: Mutex<()>,
}

impl DbtDiskCache {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            read_only: false.into(),
            tracked: Mutex::default(),
            pending: Mutex::default(),
            writer: Mutex::default(),
        }
    }

    /// Remember eligible mappings even when the in-memory pool already supplied translations,
    /// pruning obsolete miss attempts that are no longer mapped (or retained by a code group).
    /// Only fresh attempts that need a disk read go back to the task.
    pub fn record_sources(
        &self,
        space: &Arc<DbtSpace>,
        live: &[DiskSource],
        group_sources: Option<&HashSet<DiskSource>>,
        prune: bool,
        load: bool,
    ) -> Vec<DiskSource> {
        let mut tracked = self.tracked.lock().unwrap();
        let attempts = tracked.entry(Arc::as_ptr(space) as usize).or_default();
        if prune && !attempts.is_empty() {
            let live_set: HashSet<DiskSource> = live.iter().copied().collect();
            attempts.retain(|src, attempt| {
                attempt.installed > 0
                    || attempt.rejected.is_some()
                    || live_set.contains(src)
                    || group_sources.is_some_and(|g| g.contains(src))
            });
        }
        live.iter()
            .copied()
            .filter(|src| {
                if let std::collections::hash_map::Entry::Vacant(entry) = attempts.entry(*src) {
                    entry.insert(Attempt::default());
                    load
                } else {
                    false
                }
            })
            .collect()
    }

    fn open_dir(&self) -> io::Result<File> {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.dir)?;
        let meta = dir.metadata()?;
        if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(dir)
    }

    pub fn read_for_load(
        &self,
        sources: &[DiskSource],
        regs: DbtRegs,
    ) -> Vec<(DiskSource, DbtCacheImage)> {
        debug_assert!(!crate::kernel::bkl_held());
        let Ok(dir) = self.open_dir() else {
            return Vec::new();
        };
        sources
            .iter()
            .filter_map(|src| {
                read_image(&dir, &src.name(regs))
                    .ok()
                    .map(|image| (*src, image))
            })
            .collect()
    }

    pub fn install_loaded(
        &self,
        space: &Arc<DbtSpace>,
        mmu: &Mmu,
        src: DiskSource,
        image: DbtCacheImage,
    ) {
        let key = Arc::as_ptr(space) as usize;
        let result = space.prewarm_source(mmu, &src.dbt_source, &image);
        if let Some(attempt) = self
            .tracked
            .lock()
            .unwrap()
            .get_mut(&key)
            .and_then(|s| s.get_mut(&src))
        {
            match result {
                Ok(n) => attempt.installed = n,
                Err(()) => attempt.rejected = Some(generation(&image)),
            }
        }
    }

    /// Last member of a space. Retain attempt metadata only for its final eligible mappings.
    pub fn enqueue_persist(
        &self,
        space: &Arc<DbtSpace>,
        regs: DbtRegs,
        final_sources: impl Iterator<Item = DiskSource>,
    ) -> bool {
        let key = Arc::as_ptr(space) as usize;
        let mut attempts = self
            .tracked
            .lock()
            .unwrap()
            .remove(&key)
            .unwrap_or_default();
        if self.read_only.load(Ordering::Relaxed) || space.block_count() < MIN_PERSIST_BLOCKS {
            return false;
        }
        let sources: Sources = final_sources
            .map(|src| (src, attempts.remove(&src).unwrap_or_default()))
            .collect();
        if sources.is_empty() {
            return false;
        }
        self.pending.lock().unwrap().push(Pending {
            space: space.clone(),
            regs,
            sources,
        });
        true
    }

    pub fn flush_pending(&self) {
        // Also waits for a drain already in progress on a guest thread during Machine::drop.
        let _writer = self.writer.lock().unwrap();
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        for job in pending {
            self.persist_space(job);
        }
    }

    fn persist_space(&self, job: Pending) {
        let total = job.space.block_count();
        let loaded: usize = job.sources.values().map(|a| a.installed).sum();
        for (src, attempt) in job.sources {
            let count = attempt.installed;
            if self.read_only.load(Ordering::Relaxed) {
                break;
            }
            if count > 0 && total < loaded + 256 {
                continue;
            }
            let name = src.name(job.regs);
            let threshold = if count > 0 {
                MIN_PERSIST_BLOCKS.max(count + 256)
            } else {
                MIN_PERSIST_BLOCKS
            };
            if count > 0 && job.space.source_block_count(&src.dbt_source) < threshold {
                continue;
            }
            let base = (count > 0)
                .then(|| self.open_dir().and_then(|dir| read_image(&dir, &name)).ok())
                .flatten()
                .filter(|img| attempt.rejected.is_none_or(|bad| generation(img) != bad));
            if let Some(image) = job.space.export_source(
                &src.dbt_source,
                base.as_ref(),
                threshold,
                MIN_PERSIST_HOST_BYTES,
            ) && let Err(err) =
                self.write(&name, &image, job.regs, &src, base.as_ref(), &attempt)
                && matches!(err.raw_os_error(), Some(libc::EROFS | libc::EACCES))
            {
                self.read_only.store(true, Ordering::Relaxed);
            }
        }
    }

    fn write(
        &self,
        name: &CStr,
        image: &DbtCacheImage,
        regs: DbtRegs,
        src: &DiskSource,
        base: Option<&DbtCacheImage>,
        attempt: &Attempt,
    ) -> io::Result<()> {
        match fs::DirBuilder::new().mode(0o700).create(&self.dir) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            result => result?,
        }
        // Use the same verified directory for the lock, publication and eviction.
        let dir = self.open_dir()?;
        let fd = dir.as_raw_fd();
        if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let latest = read_image(&dir, name).ok();
        let merged;
        let image = if let Some(latest) = &latest
            && base.map(DbtCacheImage::as_bytes) != Some(latest.as_bytes())
            && attempt.rejected.is_none_or(|bad| generation(latest) != bad)
        {
            // Merge the two validated images directly by PC so candidate-only entries are not
            // lost if the process-global template arena rolled over or trimmed in between.
            merged = latest.merge(image, &src.dbt_source, regs);
            merged.as_ref().unwrap_or(image)
        } else {
            image
        };
        if latest
            .as_ref()
            .is_some_and(|old| old.as_bytes() == image.as_bytes())
        {
            return Ok(());
        }
        // Reclaim abandoned temporary files from crashed writers before allocating space.
        clean_stale_temps(&dir);
        for attempt_idx in 0..2 {
            let created = loop {
                let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp =
                    CString::new(format!(".appine-dbt-{}-{n}.tmp", std::process::id())).unwrap();
                match appine_hal::open_at(
                    fd,
                    &tmp,
                    libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW,
                    0o600,
                )
                .map_err(io::Error::from_raw_os_error)
                {
                    Ok(file) => break Ok((tmp, file)),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => break Err(e),
                }
            };
            let (tmp, mut file) = match created {
                Ok(pair) => pair,
                Err(e) if attempt_idx == 0 && e.raw_os_error() == Some(libc::ENOSPC) => {
                    evict(&dir, name, 0, 0);
                    continue;
                }
                Err(e) => return Err(e),
            };
            match file.write_all(image.as_bytes()).and_then(|()| {
                if unsafe { libc::renameat(fd, tmp.as_ptr(), fd, name.as_ptr()) } < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            }) {
                Ok(()) => break,
                Err(e) => {
                    let _ = appine_hal::unlink_at(fd, &tmp);
                    if attempt_idx == 0 && e.raw_os_error() == Some(libc::ENOSPC) {
                        evict(&dir, name, 0, 0);
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        evict(&dir, name, MAX_CACHE_BYTES, MAX_CACHE_FILES);
        Ok(())
    }
}

fn clean_stale_temps(dir: &File) {
    let Ok(copy) = dir.try_clone() else { return };
    let entries = unsafe { libc::fdopendir(copy.as_raw_fd()) };
    if entries.is_null() {
        return;
    }
    let _ = copy.into_raw_fd();
    unsafe { libc::rewinddir(entries) };
    let fd = dir.as_raw_fd();
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    while let Some(entry) = unsafe { libc::readdir(entries).as_ref() } {
        let name = unsafe { CStr::from_ptr(entry.d_name.as_ptr()) };
        let raw = name.to_bytes();
        if !(raw.starts_with(b".appine-dbt-") && raw.ends_with(b".tmp")) {
            continue;
        }
        let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
        if unsafe { libc::fstatat(fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0
            && st.st_mode & libc::S_IFMT == libc::S_IFREG
            && st.st_mtime < now - 60
        {
            let _ = appine_hal::unlink_at(fd, name);
        }
    }
    unsafe { libc::closedir(entries) };
}

fn read_image(dir: &File, name: &CStr) -> io::Result<DbtCacheImage> {
    let file = appine_hal::open_at(
        dir.as_raw_fd(),
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .map_err(io::Error::from_raw_os_error)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.mode() & 0o022 != 0
        || meta.uid() != unsafe { libc::geteuid() }
        || !(128..=MAX_IMAGE_BYTES).contains(&meta.len())
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(meta.len() + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // SAFETY: cache files belong to the trusted host store, outside all guest mappings and
    // namespace operations. The engine checks the entire immutable snapshot before use.
    Ok(unsafe { DbtCacheImage::from_trusted_storage(bytes) })
}

fn evict(dir: &File, newest: &CStr, max_bytes: u64, max_files: usize) {
    let Ok(copy) = dir.try_clone() else { return };
    // fdopendir takes ownership only on success. readdir names live until the next call.
    let entries = unsafe { libc::fdopendir(copy.as_raw_fd()) };
    if entries.is_null() {
        return;
    }
    let _ = copy.into_raw_fd();
    unsafe { libc::rewinddir(entries) };
    let fd = dir.as_raw_fd();
    let mut files = Vec::new();
    let mut bytes = 0u64;
    let mut count = 0;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    while let Some(entry) = unsafe { libc::readdir(entries).as_ref() } {
        let name = unsafe { CStr::from_ptr(entry.d_name.as_ptr()) };
        let raw = name.to_bytes();
        let temp = raw.starts_with(b".appine-dbt-") && raw.ends_with(b".tmp");
        if !temp && !raw.ends_with(b".dbt") {
            continue;
        }
        let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
        if unsafe { libc::fstatat(fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } < 0
            || st.st_mode & libc::S_IFMT != libc::S_IFREG
        {
            continue;
        }
        if temp {
            if st.st_mtime < now - 60 {
                let _ = appine_hal::unlink_at(fd, name);
            }
        } else {
            count += 1;
            let size = st.st_size as u64;
            bytes = bytes.saturating_add(size);
            if name != newest {
                files.push(((st.st_mtime, st.st_mtime_nsec), name.to_owned(), size));
            }
        }
    }
    unsafe { libc::closedir(entries) };
    if bytes <= max_bytes && count <= max_files {
        return;
    }
    files.sort_unstable();
    for (_, path, size) in files {
        if count <= max_files * 3 / 4 && bytes <= max_bytes * 3 / 4 {
            break;
        }
        if appine_hal::unlink_at(fd, &path)
            .err()
            .is_none_or(|e| e == libc::ENOENT)
        {
            count -= 1;
            bytes -= size;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExitStatus, Machine, MachineOptions, Stdio, Store, Tier};
    use std::path::Path;
    use std::time::Duration;

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            loop {
                let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let path =
                    std::env::temp_dir().join(format!("appine-dbt-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create test directory: {e}"),
                }
            }
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn executable(blocks: u32, result: u32) -> Vec<u8> {
        let mut words = vec![0xd2800000]; // mov x0, #0
        for _ in 0..blocks {
            words.extend([0x91000400, 0x14000001]); // add x0, x0, #1; b next
        }
        words.extend([
            0xd1000000 | ((blocks - result) << 10),
            0xd2800ba8,
            0xd4000001,
        ]);
        let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        crate::loader::tests::tiny_elf(2, &bytes)
    }

    fn boot(path: &Path, expect: i32) -> u64 {
        let machine = Machine::start(&MachineOptions {
            tier: Tier::Dbt,
            rootfs: Some(path.into()),
            ..Default::default()
        })
        .unwrap();
        let pid = machine
            .spawn(b"/program", &[b"/program".to_vec()], &[], Stdio::Host)
            .unwrap();
        assert_eq!(machine.wait(pid), ExitStatus::Exited(expect));
        machine.dbt_stats().unwrap().blocks
    }

    // Pool trimming and exact cold-start counters require an isolated process with the host fault
    // guard enabled (as in release builds) so prewarming runs.
    fn isolated() -> bool {
        if std::env::var_os("APPINE_TEST_DISK_CACHE_CHILD").is_some() {
            return true;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("APPINE_TEST_DISK_CACHE_CHILD", "1")
            .env("APPINE_ON_BUG", "kill")
            .status()
            .unwrap();
        assert!(status.success());
        false
    }

    #[test]
    fn store_cache_survives_boot_recovers_and_tracks_replacement() {
        if !appine_engine::Dbt::is_supported() {
            return;
        }
        if !isolated() {
            return;
        }
        let dir = Temp::new();
        drop(Store::create(&dir.0).unwrap());
        let cache = dir.0.join("dbt-cache");
        crate::write_file(&dir.0, "/program", &executable(1, 0), 0o755, true, 0, 0).unwrap();
        boot(&dir.0, 0);
        assert!(!cache.exists());

        crate::write_file(&dir.0, "/program", &executable(900, 0), 0o755, true, 0, 0).unwrap();
        appine_engine::trim_dbt_pool();
        assert!(boot(&dir.0, 0) >= 900);
        let mut files = fs::read_dir(&cache).unwrap();
        let path = files.next().unwrap().unwrap().path();
        assert_eq!(path.extension().unwrap(), "dbt");
        assert!(files.next().is_none());
        let ino = fs::metadata(&path).unwrap().ino();
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 0), 0);
        assert_eq!(fs::metadata(&path).unwrap().ino(), ino);

        fs::write(&path, b"truncated").unwrap();
        appine_engine::trim_dbt_pool();
        assert!(boot(&dir.0, 0) >= 900);
        assert!(fs::metadata(&path).unwrap().len() > 32 * 1024);
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 0), 0);

        crate::write_file(&dir.0, "/program", &executable(900, 7), 0o755, true, 0, 0).unwrap();
        appine_engine::trim_dbt_pool();
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..3).map(|_| scope.spawn(|| boot(&dir.0, 7))).collect();
            let translated: u64 = workers.into_iter().map(|w| w.join().unwrap()).sum();
            assert!(translated >= 900);
        });
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 7), 0);
    }

    #[test]
    fn symlinked_cache_directory_refuses_reads_and_writes() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        drop(Store::create(&dir.0).unwrap());
        crate::write_file(&dir.0, "/program", &executable(900, 0), 0o755, true, 0, 0).unwrap();
        assert!(boot(&dir.0, 0) >= 900);
        let cache = dir.0.join("dbt-cache");
        let external = Temp::new();
        let target = external.0.join("target");
        fs::rename(&cache, &target).unwrap();
        std::os::unix::fs::symlink(&target, &cache).unwrap();
        let file = fs::read_dir(&target)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let unrelated = target.join("foo.tmp");
        File::create(&unrelated)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        appine_engine::trim_dbt_pool();
        assert!(boot(&dir.0, 0) >= 900);
        fs::remove_file(file).unwrap();
        appine_engine::trim_dbt_pool();
        assert!(boot(&dir.0, 0) >= 900);
        assert!(unrelated.exists());
        assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
    }

    const PC: u64 = 0x400000;
    const BLOCKS: u32 = 900;

    fn map_program(mm: &mut crate::mm::Mm, path: &Path) {
        use crate::mm::flags;
        let file = File::open(path).unwrap();
        mm.mmap(
            PC,
            file.metadata().unwrap().len(),
            appine_engine::prot::READ | appine_engine::prot::EXEC,
            flags::MAP_FIXED | flags::MAP_PRIVATE,
            Some((file.as_raw_fd(), 0, false)),
        )
        .unwrap();
        mm.sync_except(None);
    }

    fn run_blocks(mm: &crate::mm::Mm, cs: &crate::mm::CodeSpace, skip: u32, result: u64) {
        let mut cpu = unsafe { appine_engine::Cpu::new(mm.mmu()) };
        cpu.state_mut().pc = PC + 0x78 + 4 + 8 * u64::from(skip);
        cpu.state_mut().x[0] = u64::from(skip);
        let mut runner = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
        assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], result);
    }

    #[test]
    fn pooled_space_persists_newly_eligible_source() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let file = dir.0.join("program");
        fs::write(&file, executable(BLOCKS, 0)).unwrap();
        let groups = crate::mm::CodeGroups::default();
        let mut prior = 0;
        for skip in [800, 0] {
            let mut mm = crate::mm::Mm::new();
            mm.exe = Some(0xfeed1234);
            map_program(&mut mm, &file);
            let cs = mm.code_space(&groups, Some(&cache)).unwrap();
            assert_eq!(cs.space.block_count(), prior);
            if prior != 0 {
                assert!(mm.take_disk_loads().is_none());
                assert!(!cache.dir.exists());
            }
            run_blocks(&mm, &cs, skip, 0);
            prior = cs.space.block_count();
            if skip > 0 {
                assert!((1..MIN_PERSIST_BLOCKS).contains(&prior));
            } else {
                assert!(prior >= MIN_PERSIST_BLOCKS);
            }
        }
        assert_eq!(fs::read_dir(&cache.dir).unwrap().count(), 1);
        assert!(cache.tracked.lock().unwrap().is_empty());
    }

    #[test]
    fn replaced_mapping_rejects_pending_image_and_exports_only_its_current_source() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let groups = crate::mm::CodeGroups::default();
        let a = dir.0.join("a");
        let b = dir.0.join("b");
        fs::write(&a, executable(BLOCKS, 0)).unwrap();
        fs::write(&b, executable(BLOCKS, 7)).unwrap();
        {
            let mut mm = crate::mm::Mm::new();
            map_program(&mut mm, &a);
            let cs = mm.code_space(&groups, Some(&cache)).unwrap();
            run_blocks(&mm, &cs, 0, 0);
        }
        let mut mm = crate::mm::Mm::new();
        map_program(&mut mm, &a);
        let cs = mm.code_space(&groups, Some(&cache)).unwrap();
        let load = mm.take_disk_loads().unwrap();
        let hits = cache.read_for_load(&load.sources, load.regs);
        assert_eq!(hits.len(), 1);
        let old = hits[0].0;
        assert!(mm.accepts_disk_load(&load.space, old));
        let name = |src: DiskSource| cache.dir.join(src.name(load.regs).to_str().unwrap());
        fs::remove_file(name(old)).unwrap();
        map_program(&mut mm, &b);
        assert!(!mm.accepts_disk_load(&load.space, old));
        let new = mm.take_disk_loads().unwrap().sources[0];
        assert!(mm.accepts_disk_load(&load.space, new));
        run_blocks(&mm, &cs, 0, 7);
        drop(mm);
        assert!(name(new).is_file());
        assert!(!name(old).exists());
        assert!(cache.tracked.lock().unwrap().is_empty());
    }

    #[test]
    fn eviction_keeps_new_file_and_trims_to_low_water_mark() {
        let dir = Temp::new();
        for i in 0..9 {
            let path = dir.0.join(format!("{i}.dbt"));
            fs::write(&path, [0; 10]).unwrap();
            File::open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(i))
                .unwrap();
        }
        let tmp = dir.0.join(".appine-dbt-1-123.tmp");
        File::create(&tmp)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let unrelated = dir.0.join("foo.tmp");
        File::create(&unrelated)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let keep = dir.0.join("0.dbt");
        let dir_fd = File::open(&dir.0).unwrap();
        clean_stale_temps(&dir_fd);
        assert!(!tmp.exists());
        evict(&dir_fd, c"0.dbt", 80, 8);
        assert!(keep.exists());
        assert!(!dir.0.join("3.dbt").exists());
        assert!(dir.0.join("4.dbt").exists());
        assert!(unrelated.is_file());
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 7);
    }

    #[test]
    fn tmpfs_executable_writes_no_disk_cache() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        {
            let store = Store::create(&dir.0).unwrap();
            let _ = store.mkdir(crate::vfs::store::ROOT, b"dev", 0o755, 0, 0);
            let _ = store.mkdir(crate::vfs::store::ROOT, b"run", 0o755, 0, 0);
        }
        let vfs = crate::vfs::Vfs::open(&dir.0).unwrap();
        let root = crate::vfs::Node::ROOT;
        let cred = crate::cred::Cred::root();
        let offline = crate::pseudo::Offline::Boot;
        let run_node = vfs
            .resolve(&offline, &cred, &root, &root, b"/run", true)
            .unwrap();
        let run_ino = run_node.ino().unwrap();
        let (prog_ino, mut obj) = vfs
            .store()
            .create_file(run_ino, b"prog", 0o755, 0, 0)
            .unwrap();
        assert!(vfs.store().is_ephemeral(prog_ino));
        obj.write_all(&executable(BLOCKS, 0)).unwrap();
        drop(obj);
        let exe = vfs.executable(prog_ino).unwrap();
        let mut mm = crate::mm::Mm::new();
        let args = crate::loader::Args {
            argv: &[b"/run/prog".to_vec()],
            envp: &[],
            execfn: b"/run/prog",
            ids: [0; 4],
            secure: false,
            stack_limit: crate::loader::STACK_SIZE,
            arg_limit: crate::loader::arg_limit(crate::loader::STACK_SIZE),
        };
        let mut no_interp = |_: &[u8]| Err(crate::errno::Errno::ENOENT);
        let image = crate::loader::load(&mut mm, &exe, &args, &mut no_interp).unwrap();
        assert!(!image.doomed);
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let groups = crate::mm::CodeGroups::default();
        let cs = mm.code_space(&groups, Some(&cache)).unwrap();
        assert!(mm.take_disk_loads().is_none());
        let mut cpu = unsafe { appine_engine::Cpu::new(mm.mmu()) };
        cpu.state_mut().pc = image.entry;
        cpu.state_mut().sp = image.sp;
        let mut runner = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
        assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
        assert!(cs.space.block_count() >= MIN_PERSIST_BLOCKS);
        drop(runner);
        drop(cs);
        drop(mm);
        cache.flush_pending();
        assert!(!dir.0.join("dbt-cache").exists());
    }

    #[test]
    fn subpage_truncation_clears_disk_content_and_unmap_prunes_misses() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let groups = crate::mm::CodeGroups::default();
        let file = dir.0.join("prog");
        let bytes = executable(BLOCKS, 0);
        let orig_len = bytes.len() as u64;
        fs::write(&file, &bytes).unwrap();
        let meta = fs::metadata(&file).unwrap();
        let mut mm = crate::mm::Mm::new();
        map_program(&mut mm, &file);
        let cs = mm.code_space(&groups, Some(&cache)).unwrap();
        let load = mm.take_disk_loads().unwrap();
        assert_eq!(load.sources.len(), 1);
        let src = load.sources[0];
        assert!(mm.accepts_disk_load(&load.space, src));

        // Truncating by 1 byte inside the final page must invalidate disk_content immediately.
        mm.file_truncated(meta.dev(), meta.ino(), orig_len - 1);
        assert!(!mm.accepts_disk_load(&load.space, src));

        // Unmapping an executable with only a miss Attempt must prune tracked[space].
        let key = Arc::as_ptr(&cs.space) as usize;
        assert_eq!(cache.tracked.lock().unwrap()[&key].len(), 1);
        mm.munmap(PC, orig_len.next_multiple_of(appine_engine::PAGE_SIZE))
            .unwrap();
        mm.sync_except(None);
        assert!(cache.tracked.lock().unwrap()[&key].is_empty());
    }
}

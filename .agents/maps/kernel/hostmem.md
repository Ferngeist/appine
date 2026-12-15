# kernel/hostmem Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/hostmem.md` for the paired decision history (decisions from before the split are D2, D3, D12, D14, D15, D17, D30, D45, D47 and the host-backing parts of D4, D18, D20, D27, D33 and D38 in `.agents/decisions/kernel/mm.md`).
>
> Verified: 2026-12-12 (full source-verified refresh across mm.rs Host backing and mmap_gpu; 7 confirmed, 3 partial applied; 2 external residuals retained)
>
> Maintained: 2026-12-16 (targeted verification only since the full mapping; clarified engine/mmu ownership of Mmu alongside kernel/mmu)

## Responsibilities

`kernel/hostmem` manages the host virtual memory backing every guest VMA inside the single app host
process:

- `HostRegion` lifetime and ownership across anonymous, file, reserved (`PROT_NONE`), foreign
  (`[vvar]`), and coherent GPU mappings;
- kernel-wide read-only private file-mapping sharing (`FileMaps`) and file content-version trust
  (`content::disk_version`, `content::version`, `WRITABLY_SHARED`, and the fast-unlink handshake);
- host commit-accounting rules, 16 KiB host-page alignment for file mappings, and `SharedMemory`
  segments;
- process-wide anonymous range recycling (`recycled`), per-VMA small private-file fork view reuse
  (`ForkFileView`), and pre-mapped `fork` pools (`spare`, `Carved`);
- BKL-deferred host unmapping, anonymous recycling, fork-view return, soft page-table freeing, and
  DBT disk-cache flushing (`Unmapped`, `UNMAPPED`, `UNMAPPING`, `defer_unmaps`, `release_unmapped`,
  `return_fork_file_view`);
- host-page-aware write-populate, discard, hole-punch, and non-zero copy primitives
  (`populate_write_host`, `discard_whole_host_pages`, `discard_file_host`, `discard_host`,
  `remove_host`, `copy_nonzero_pages`).

Root: in `core/kernel/src/mm.rs`, the `Host backing` section (`RESERVED_HOST`, `ForkFileView`,
`HostRegion`, `SharedMemory`, `FileMaps`, `FileMap`, `content_version`, `try_enter_fast_unlink`,
`forget_writably_shared`, `content`/`WRITABLY_SHARED`, `Carved`, `spare`, `return_fork_file_view`,
`Unmapped`/`DeferState`/`DEFERRING`/`UNMAPPED`/`with_deferred`/`UNMAPPING`, `defer_unmaps`, `release_unmapped`, `recycled`,
`populate_write_host`, `discard_host`, `discard_file_host`, `discard_whole_host_pages`,
`remove_host`, `copy_nonzero_pages`) plus `Mm::mmap_gpu`'s host-mapping retention contract.

Outside the module: VMA management, memory syscalls, fault policy, and `[vvar]`/`Fill` semantics
(`kernel/mm`); `fork` and page-granular copy-on-write (`kernel/cow`); soft page tables and
shootdowns (`kernel/mmu`); resident-memory measures and the OOM killer (`kernel/oom`); BKL
acquisition/release (`kernel/process`); persistent DBT disk-cache writes (`kernel/dbt-cache`); SysV
IPC segment lifecycle (`kernel/ipc`); host `mmap`/`munmap`/`madvise` wrappers (`hal`); GPU renderer
mappings (`kernel/files`, `android/native`).

## Key types

- `HostRegion` — `Arc`-shared owner of one host virtual range (`base: NonNull<u8>`, `len: usize`):
  - `return_to: Option<Weak<ForkFileView>>` marks a small (`<= 64 KiB`) fork child's `MAP_PRIVATE`
    file view that returns to its parent VMA's idle slot on drop after discarding private pages.
  - `anonymous: Option<bool>` marks a private anonymous range (and whether it is commit-accounted)
    returned through `recycled::put` on drop.
  - `used_start` / `used_end` (`AtomicUsize`) track the monotonic byte-offset hull exposed to any
    VMA (`0..len` by default; empty `len..0` for oversized stack/heap reservations created via
    `new_anonymous_reserved` / `spare::anonymous_reserved`, widened by `HostRegion::note_used` in
    `install_vma` (reached via `insert_vma` and `mremap_dontunmap`), `place_moved_vma`,
    `extend_down`, `grow_heap`, and in-place `mremap` `grow_tail`).
  - `io_write_pins: AtomicU32` (`has_io_write_pins()`) counts in-flight unlocked regular-file reads
    writing into this region via `PinnedIo`; while nonzero, `Mm::fork` refuses to CoW-lend written
    private anonymous VMAs or share read-only private-file VMAs (while `Backing::Shared` still
    shares), and anonymous discard is skipped in `Mm::reclaim_droppable`, `Mm::release` /
    `Mm::release_cow` (via `discard_unlent_in`), and `Mm::rollback_materialize`.
  - `reserved: bool` marks a `PROT_NONE` placeholder with no host memory whose fake base is
    `RESERVED_HOST` (`0x00f0_0000_0000_0000`, bit 55 set, in the host kernel half).
  - `foreign: bool` marks unowned read-only host memory (the host's `[vvar]` pages); never unmapped
    or recycled.
  - `gpu: Option<Arc<dyn gpu::Mapping>>` retains a coherent Vulkan render-node buffer; never
    unmapped or recycled here, released when the trait object drops.
- `SharedMemory` — wraps `Arc<HostRegion>` for a SysV shm segment (page-rounded private anonymous
  host memory, always commit-accounted via `Mm::new_anonymous(len, true)`).
- `FileMaps` — kernel-wide LRU cache (`Arc<Mutex<Vec<FileMap>>>`, `MAX = 128`) of read-only private
  file mappings keyed by `[dev, ino, offset, len, ctime, size]` (or `[snapshot_dev, snapshot_ino,
  offset, len, 0, snapshot_size]` for verified bundled musl snapshots).
- `ForkFileView` — single-slot reusable `MAP_PRIVATE` file view (`offset`, `len`,
  `idle: Mutex<Option<Arc<HostRegion>>>`) attached in `Mm::fork` to a non-`dontfork`, non-shared
  (`!share`, i.e., writable or `io_pinned`) parent private-file VMA (`<= FORK_FILE_VIEW_MAX`,
  64 KiB, non-FUSE, non-tmpfs, non-snapshot) so sequential forks reuse one host mapping.
- `content` / `WRITABLY_SHARED` — process-wide `Mutex<Option<HashSet<(u64, u64)>>>` of linked host
  `(dev, ino)` pairs that have received a writable shared mapping, paired with `SeqCst` atomic
  counters `TRACKED` (registered entries plus in-progress registrations) and `FAST_UNLINKS` (active
  unpinned unlinks guarded by `FastUnlinkGuard`).
- `recycled` — process-wide reuse pool (`HashMap<(usize, bool), Vec<usize>>`) of zeroed private
  anonymous host ranges keyed by `(len, reserve)`, capped at `MAX_BYTES = 256 MiB`, `MAX_EACH = 32`
  per key, and `MAX_DISCARD = 2 MiB` (strict upper bound on host-page-aligned discard span).
- `spare` — pre-mapped `MAP_NORESERVE` host pieces for `kernel/cow`'s `fork`: `PER_LEN = 2` pieces
  per length for at most `LENS = 8` LRU lengths, gated by `NEED_REFILL: AtomicBool` so `Bkl::drop`
  skips `SPARES` when nothing needs replenishment, falling back to `recycled::take(..., false)` and
  then `appine_hal::map_anonymous(..., false)`.
- `Carved` — `BTreeMap<u64, (Arc<HostRegion>, NonNull<u8>)>` mapping small child VMA starts to
  pieces carved from one `spare` region at fork.
- `Unmapped` / `DEFERRING` / `UNMAPPED` / `UNMAPPING` — thread-local `DEFERRING: Cell<DeferState>`
  (`Off` | `Empty` | `Pending`) gating lazy creation (via `with_deferred`) of the thread-local
  `UNMAPPED` deferral batch (`regions`, `anonymous`, `file_views`, `mmus`, `disk_cache`,
  `audio_streams`) while the
  BKL is held, plus a global `AtomicUsize` byte count (`UNMAPPING`) of pending host memory releases
  (excluding `mmus`, `disk_cache`, and `audio_streams`).

## Public entry points

- **BKL hooks** (`kernel/process`): `defer_unmaps` on BKL acquire; `release_unmapped`, then
  `spare::refill` after BKL release.
- **Machine** (`kernel/process`, `android/service`): `FileMaps::clear` from `Machine::trim_memory`;
  `Mm::share_files(&k.file_maps)` on new address spaces (`kernel/boot`, `kernel/exec`).
- **SysV shm** (`kernel/ipc`): `SharedMemory::new`, `SharedMemory::len`.
- **File content trust & OOM** (`kernel/mm`, `kernel/mmu`, `kernel/store`, `kernel/oom`):
  `content_version`, `try_enter_fast_unlink`, `forget_writably_shared`, `UNMAPPING`.
- **Internal mm / cow / gpu primitives**: `HostRegion::{anonymous, file, reserved, note_used,
  has_io_write_pins}`, `FileMaps::{get, insert}`, `spare::{anonymous, anonymous_reserved}`,
  `recycled::{take, put}`, `populate_write_host`, `discard_whole_host_pages`, `discard_file_host`,
  `discard_host`, `remove_host`, `copy_nonzero_pages`, `Mm::mmap_gpu`.

## Data flow / lifecycle

### Host backing allocation and sharing

- All anonymous guest memory — private, `MAP_SHARED | MAP_ANONYMOUS`, and SysV shm — uses private
  anonymous host memory (`appine_hal::map_anonymous`); guest processes sharing it hold clones of the
  same `Arc<HostRegion>` inside the single host process.
- Backing selection in `Mm::map` and `Mm::mmap_gpu`:
  - private anonymous `PROT_NONE` (when not `MAP_GROWSDOWN`) -> `HostRegion::reserved()` (no host
    address space; backed on demand by `back_reserved` when made accessible or written by kernel);
  - other anonymous and SysV shm -> `recycled::take(len, reserve)`, else `appine_hal::map_anonymous`;
  - read-only private file (`prot & WRITE == 0`, non-FUSE, non-tmpfs) with a trusted content version
    (or verified bundled musl `memfd` snapshot) -> `FileMaps::get` hit (VMA marked `cow`), else an
    independent read-only host fd opened via `/proc/self/fd/{fd}` mapped with
    `appine_hal::map_file_read_only` and cached in `FileMaps` (so cached views outliving guest VMAs
    never pin a store object's host `flock`; falls back to uncached `appine_hal::map_file` if
    opening `/proc/self/fd/{fd}` fails);
  - other file mappings -> `appine_hal::map_file` (host `MAP_SHARED` for shared mappings so they
    stay coherent with host page-cache `read`/`write`; read-write `MAP_PRIVATE` for private
    mappings); FUSE files map their `Fill`'s memfd;
  - `Mm::mmap_gpu` -> validates page-rounded `len <= mapping.size()`, `check_mmap_prot`, and
    `PAGE_SIZE` alignment of `mapping.base()`, wraps `Arc<dyn gpu::Mapping>` (also implemented by
    `audio::SharedRing`) in a `Backing::Shared`
    `HostRegion` (`may_write: true`), and calls `deny_exec` (retaining the host mapping across fork,
    VMA splits, GEM/PCM close or `HW_FREE`, and TLB shootdown).
- On a 16 KiB-page host, `appine_hal::map_file*` rounds the host mapping down to a 16 KiB boundary
  and returns `m.base` (for `HostRegion`) and `m.ptr` (at the 4 KiB guest offset for `Vma::host`);
  `copy_private_file` recomputes `delta = offset % page_size()` when reusing a `ForkFileView`.
- Host commit accounting (`reserve`): anonymous mappings request host commit accounting only when
  writable (`prot & WRITE != 0`) and not `MAP_NORESERVE` (matching Linux's `shmem_acct_size` for
  shared anonymous too); SysV shm is always accounted. Main stacks, stack chunks, heap reservations,
  `MAP_DROPPABLE` VMAs, and fork's `spare`/carved regions are always host `MAP_NORESERVE`.

### Content version trust and fast-unlink handshake

- `content::disk_version` rejects unlinked host files (`st_nlink == 0`, including memfds and deleted
  objects) and `(dev, ino)` entries tracked in `WRITABLY_SHARED`, returning `(ctime_ns, mtime_ns,
  size)`. `content::outside_racy_window` (and thus `content_version`) additionally requires `ctime`
  to be at least 2 seconds (`RACY_NS`) old so coarse host clocks cannot mask a same-tick write.
- After inserting a `MAP_SHARED` file VMA opened on a writable fd (non-FUSE, `st_nlink > 0`, even
  when mapped `PROT_READ` only), `Mm::map` calls `content::writably_shared(fd, dev, ino)`: under
  `WRITABLY_SHARED`, it increments `TRACKED` (`SeqCst`), spins (up to 64 `spin_loop`s then
  `yield_now`) until `FAST_UNLINKS == 0`, re-checks `fstat(fd).st_nlink > 0`, and inserts
  `(dev, ino)` (keeping the `TRACKED` increment until `forget`).
- When `kernel/store`'s `remove_object` unlinks a host object, `try_enter_fast_unlink()` checks
  `TRACKED == 0`, increments `FAST_UNLINKS` (`SeqCst`), and re-checks `TRACKED == 0`: if it
  succeeds, `remove_object` unlinks without pinning an `O_PATH` fd or calling `fstat`; otherwise it
  pins an `O_PATH` fd across `unlink_at` and calls `forget_writably_shared(dev, ino)`, which
  removes `(dev, ino)` and decrements `TRACKED` (`SeqCst`).

### Host-page populate, discard, hole-punch, and copy

- `populate_write_host` faults each host page in `[ptr, ptr + len)` for write via a relaxed
  `AtomicU8::fetch_or(0)` without altering bytes or racing concurrent guest stores.
- `discard_whole_host_pages` passes the maximal host-page-aligned sub-range to `appine_hal::discard`
  (`MADV_DONTNEED`) and returns the discarded offset range (`0..0` on failure). `discard_file_host`
  yields the remaining head/tail pieces (or the whole range on failure); `discard_host` zeroes those
  remaining pieces in anonymous backing (used for `MADV_DONTNEED`, `Mm::release`,
  `Mm::release_cow`, `Mm::rollback_materialize`, and `Mm::reclaim_droppable`).
- `remove_host` calls `appine_hal::remove` (`MADV_REMOVE`) on whole host pages and zeroes partial
  edges (or the entire range if `MADV_REMOVE` fails).
- `copy_nonzero_pages` copies 4 KiB pages from `src` to `dst`, skipping pages marked untouched in
  `touched` and skipping all-zero pages checked word-wise via `align_to::<u64>()`.

### Deferred release and recycling

- Dropped `HostRegion`s stay alive in `Mm::graveyard` (`kernel/mm`) until `kernel/mmu` quiesces
  other guest threads. When a `HostRegion` finally drops, `reserved`, `foreign`, and `gpu` regions
  return immediately without unmapping or recycling.
- While the BKL is held (`defer_unmaps` sets `DEFERRING` from `Off` to `Empty` without touching
  `UNMAPPED`), `with_deferred` transitions `Empty -> Pending` and lazily initializes `UNMAPPED` on
  the first deferred item: `HostRegion::drop` pushes anonymous regions onto `UNMAPPED.anonymous`,
  upgrades `return_to` into `UNMAPPED.file_views`, or pushes file regions onto `UNMAPPED.regions`,
  adding `len` to `UNMAPPING` (`Relaxed`). Outside the BKL (`DeferState::Off`), drops run
  `recycled::put`, `return_fork_file_view` (falling back to `unmap`), or `appine_hal::unmap` inline.
  `Mm::drop` similarly defers `Mmu` teardown into `UNMAPPED.mmus` via `with_deferred` and
  `Mm::persist_after_unlock` records `UNMAPPED.disk_cache`.
- On BKL release, `release_unmapped()` swaps `DEFERRING` back to `Off` and returns immediately
  unless it was `Pending`. Otherwise it takes the thread-local `Unmapped` batch and executes in
  strict order:
  1. drops `mmus` (freeing page tables before unmapping host ranges);
  2. when `anonymous` is non-empty, returns each entry via `recycled::put` (aligning
     `[used_start, used_end)` to host pages, keeping it only when the aligned discard span is
     strictly `< MAX_DISCARD` (2 MiB), `bytes + len <= 256 MiB`, `list.len() < 32`, and either
     `host_discard_len == 0` or `appine_hal::discard` succeeds; otherwise `appine_hal::unmap`),
     then decrements `UNMAPPING` (`Release`) if `reused != 0`;
  3. runs `return_fork_file_view` on each `file_views` entry (retaining into `ForkFileView::idle`
     only when `idle.is_none()` and `appine_hal::discard` succeeds, else appending to `regions`),
     then decrements `UNMAPPING` (`Release`) for retained views;
  4. sorts `regions` by `base`, coalesces strictly contiguous runs into single `appine_hal::unmap`
     calls, and decrements `UNMAPPING` (`Release`);
  5. flushes `disk_cache` via `DbtDiskCache::flush_pending()` and closes any deferred
     `audio_streams` (queued by `defer_audio_close` when `AlsaPcmFile` drops under the BKL) last so
     host memory and `UNMAPPING` are released before any disk I/O, Binder IPC, or lock waits.
- Immediately after `release_unmapped()`, BKL release calls `spare::refill()`, which fast-exits
  when `!NEED_REFILL.load(Acquire)` and otherwise replenishes missing `MAP_NORESERVE` pieces for
  the `LENS` (8) most-recently-wanted fork sizes (clearing `NEED_REFILL` under `SPARES` once every
  wanted length is full). `spare::anonymous_with` sets `NEED_REFILL` under `SPARES`, collects
  evicted stale-length pieces without unmapping under `SPARES`, and defers their unmaps into
  `UNMAPPED.regions` + `UNMAPPING` via `with_deferred` (or unmaps immediately outside the BKL); it
  still falls back to host `mmap` on a double miss (`spare` + `recycled`).

## Dependencies (inbound / outbound)

### Inbound

- `kernel/mm`: allocates/drops `HostRegion`, queries/inserts `FileMaps`, checks `content_version`/
  `disk_version` and records `WRITABLY_SHARED`, calls `note_used`, `populate_write_host`,
  `discard_*`, `remove_host`, and `Mm::mmap_gpu`.
- `kernel/cow`: calls `spare::anonymous`/`anonymous_reserved`, `Mm::new_anonymous`, `discard_host`,
  `copy_nonzero_pages`; borrowed pages retain `Arc<HostRegion>`.
- `kernel/process`: BKL acquire/release hooks (`defer_unmaps`, `release_unmapped`, `spare::refill`).
- `kernel/oom`: inspects `HostRegion` flags/`has_io_write_pins()` and `UNMAPPING` (`Acquire`)
  before polling OOM kills; invokes `discard_host` and `discard_whole_host_pages`.
- `kernel/ipc`: `SharedMemory::new` / `len`.
- `kernel/process` / `kernel/boot` / `android/service`: `FileMaps::clear` in `Machine::trim_memory`
  (`kernel/process`); initial `Mm::share_files` (`kernel/boot`, `kernel/exec`).
- `kernel/mmu` / `engine/mmu`: `Mm::drop` defers `engine/mmu`'s `Mmu` into `Unmapped::mmus`; `persist_after_unlock` queues
  `Unmapped::disk_cache`.
- `kernel/store`: `remove_object` calls `try_enter_fast_unlink` and `forget_writably_shared`.

### Outbound

- `hal`: `map_anonymous`, `map_file`, `map_file_read_only`, `unmap`, `discard`, `remove`, `fstat`,
  `page_size`.
- `kernel/files`: `crate::gpu::Mapping` trait retained by `HostRegion::gpu`.
- `kernel/dbt-cache`: `DbtDiskCache::flush_pending` called at the end of `release_unmapped`.

## Invariants and gotchas

- `RESERVED_HOST` (`0x00f0_0000_0000_0000`, bit 55 set) is a sentinel for VMA offset arithmetic and
  must never be dereferenced; any access path must back or skip reserved VMAs first.
- `foreign` (`[vvar]`) and `gpu` regions must never be unmapped, recycled, or discarded on drop.
- Any path allocating an oversized reservation with an empty used hull (`new_anonymous_reserved` /
  `spare::anonymous_reserved`) or expanding into one in place must call `HostRegion::note_used`
  before exposing pages; otherwise `recycled::put` would skip discarding those pages and leak stale
  data to the next process.
- `recycled::put` enforces a strict `< 2 MiB` (`MAX_DISCARD`) host-aligned discard cap and unmaps at
  or above 2 MiB to avoid a Linux 6.18–7.x arm64 minor page-fault livelock when full-PMD
  `MADV_DONTNEED` reclaims empty PTE tables on reused stacks/heaps.
- In `content::writably_shared`, incrementing `TRACKED` and draining `FAST_UNLINKS == 0` (`SeqCst`)
  must remain strictly before `fstat(fd).st_nlink > 0`, or an unpinned unlink could race with host
  inode reuse.
- Every BKL-side release of host memory must flow through `HostRegion::drop` so `UNMAPPING` stays
  accurate for `kernel/oom`.
- Because all guest processes share one host process address space (39-bit / 512 GiB on 4 KiB-page
  Android GKI kernels), every backed guest mapping consumes host VA space; only `PROT_NONE`
  reservations and `[vvar]` avoid taking extra host VA.
- `FileMaps` keys verified bundled musl snapshots by their immutable memfd `(st_dev, st_ino)`,
  relying on the process-wide `OnceLock<Arc<BundledLibc>>` keeping the memfd open so its inode is
  never reused.

## Open questions

- None recorded.

## To verify

- Whether the host kernel commit-accounts the read-write `MAP_PRIVATE` host file mappings used for
  private file VMAs that miss `FileMaps`: depends on host kernel rules, not repository code.
- Real 16 KiB-page hardware coverage for `Mm::mmap_gpu` coherent renderer mappings and 16 KiB
  partial-page discard/re-read paths.

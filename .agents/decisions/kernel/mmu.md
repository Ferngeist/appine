# Soft-MMU (kernel/mmu) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/mmu"`
>
> Last distilled: 2026-12-16 (HEAD = 43a73da4)
>
> Soft-MMU decisions made before kernel/mmu was split from kernel/mm keep their `kernel/mm` tags and live in `.agents/decisions/kernel/mm.md`: D1, D13, D16, D39 and the page-table half of D4.

## Active

### D1: kernel/mmu is split out of kernel/mm
- **What**: kernel/mmu owns `mmu.c` and the `Mmu` wrapper, the software TLB in `cpu.c` and `internal.h`, and in `mm.rs` the Consistency and code section and the `Mm` methods that fill entries (`map_pages`, `fault_in`) and keep threads consistent (users, generations, code spaces, `sync`, `quiesce`, `shootdown`), and the engine map's references to the page table and code groups point here.
- **Why**: The page table, TLB and consistency machinery are a contract with the engine and the run loop whose changes rarely need the VMA syscalls' detail, and the mm map (69.6 KB) could not be read in one Read.
- **Tradeoffs**: Every VMA change records what kernel/mmu acts on, so changes to unmapping or permissions still read both maps.
- **Watch out**: A VMA change that skips recording for `sync` because the rule now lives in this map; the map keeps open the bug of entries dropped when a host allocation fails.
- **Source**: 44a21b7

### D2: Unwatched scalar hits use a fixed-width same-page copy

- **What**: Tier 0 computes the candidate host address alongside the shared tag check and uses a fixed-width copy for an unwatched scalar hit on one page.
- **Why**: Generic copies and slow-path stack setup cost time on ordinary hits.
- **Tradeoffs**: The outlined miss path can repeat the probe, and the probe expression also affects instruction-fetch code generation.
- **Watch out**: Use the candidate only after a hit and handle faults and watchpoints before register or memory writeback.
- **Source**: 16914003

### D3: Tier 1 retains the top byte in data TLB entries

- **What**: Cache the full guest page base in the tag and addend, walk the low 48 bits, and require both read and write permission for a cached write.
- **Why**: Tagged pointers otherwise missed repeatedly, and grouped or atomic operations can use a write entry to read.
- **Tradeoffs**: Aliases with different top bytes compete for a slot, and raw write-only mappings take the Tier 0 store path.
- **Watch out**: Check endpoints and watchpoints before access and use untagged addresses for exclusive monitors and instruction-cache invalidation.
- **Source**: 8bc0e63b

### D4: `CodeGroup` tracks admitted shared memops separately from per-process `Mm::memops`

- **What**: `CodeGroup::memops` tracks admitted shared memops restricted to `group.ranges`, merged during `Mm::sync` and `Mm::code_space`, and marks `memops_dirty` when a sole member leaves a closed group so its `DbtSpace` switches back to `Mm::memops`. Refresh shared translation sources on final membership drop so a departing address space cannot clear another member's registrations.
- **Why**: Pushing one member's `Mm::memops` onto a shared `DbtSpace` overwrote peers' registrations and could expose private mappings across members.
- **Tradeoffs**: Memops in private executable mappings of a `CodeGroup` member are not accelerated until that member leaves the group.
- **Watch out**: Like `CodeGroup::ranges`, `CodeGroup::memops` grows monotonically while shared; members remapping conflicting code at those addresses still leave the group via `check_code_group`.
- **Source**: 9b3b6860, 99b74cef

### D5: Memop entry points register only for executable mappings of the verified bundled libc snapshot

- **What**: `mm.rs` maps the shared in-process SHA-256-verified bundled libc snapshot and registers Tier 1 memop entry points only for executable mappings of that snapshot.
- **Why**: The executable mapping must execute the exact bytes that passed SHA-256 verification rather than a mutable original file.
- **Tradeoffs**: Maintains one shared in-process snapshot of the bundled libc (shared via `FileMaps` per kernel/mm D47).
- **Watch out**: Preserve translation invalidation whenever executable mappings change.
- **Source**: 6b59a1b4

### D6: Soft page tables support 2 MiB L2 superpages with atomic demotion and a 1024-entry `stlb`

- **What**: L2 entries encode 4 KiB-host-aligned 2 MiB superpages via `PTE_SUPER` (bit 3, with `>= 16`-byte aligned tables), `demote_l2` atomically publishes a populated 512-entry L3 table on partial mutation, `store_range` promotes empty/superpage/all-zero-L3 slots while retiring up to 256 empty L3 tables per `appine_mmu` until free, and a 1024-entry `stlb` plus `stlb_used[16]` sits at the tail of `struct appine_cpu`, flushed by `appine_cpu_tlb_flush` and bypassed when `nwatch != 0`. Count real table allocations, including demotion and root tables, and expose their byte total for memory accounting.
- **Why**: 4 KiB-only L3 leaves forced 512 walks per 2 MiB and capped fast-loop spans at 4 KiB across large contiguous model weights and scratch buffers.
- **Tradeoffs**: Adds 16 KiB of virtual `struct appine_cpu` tail per thread (zero RSS unless touched), retains up to 256 retired L3 tables (<= 1 MiB) per address space until teardown, and allocates one L3 table on partial-mutation demotion.
- **Watch out**: Any missed `stlb` flush on demotion/unmap/protect, unaligned table pointer colliding with `PTE_SUPER` or watchpoint entry entering `stlb` can leave stale translations or miss watchpoints.
- **Source**: 42d49fc0, e6e88b55

### D7: Read-only non-FUSE file faults fill 16 MiB soft page-table spans

- **What**: `Mm::fault_in` uses `FILE_FAULT_SPAN` (16 MiB, clipped to VMA and EOF) for read-only non-FUSE `PrivateFile` and `Shared` mappings while keeping `LEAF_SPAN` (2 MiB) for anonymous, writable and FUSE `Fill` mappings.
- **Why**: Filling only one 2 MiB `LEAF_SPAN` per fault serialized multi-threaded scans of 1–4 GiB read-only model mappings on the BKL when `MAP_POPULATE` or `MADV_WILLNEED` was absent, whereas aligned read-only spans now promote to L2 superpages without allocating L3 tables or touching host memory.
- **Tradeoffs**: Unaligned fixed read-only file mappings can allocate up to 8 L3 leaf tables (32 KiB) on first fault, and writable or FUSE file mappings keep 2 MiB demand granularity.
- **Watch out**: Relies on file mappings staying outside `Mm::touched_windows`; any future RSS or fork accounting that scans soft PTEs on read-only file mappings must account for 16 MiB fault and `MADV_WILLNEED` prefill spans.
- **Source**: d0945a96

### D8: Eager page-table fills preserve faults that still need admission

- **What**: Roll back failed fills for a new mapping, retain successful entries in existing VMAs and prefill unwritten anonymous pages read-only until the first admitted write.
- **Why**: Eagerly granting write access loses first-write state.
- **Tradeoffs**: Allocation failure can leave pages to fault in later.
- **Watch out**: Never upgrade a CoW page through the anonymous fast path.
- **Source**: 0e02d7cd, 71790fde, 9d0ad1b6

### D9: Shootdowns and membarriers cover every participating address space

- **What**: Fence quiescence, target global commands by registration, and complete revocation across affected mappings before host truncation or invalidation.
- **Why**: Host-side replay lacks a guest caller that can be excluded.
- **Tradeoffs**: Global commands must visit each live address space.
- **Watch out**: Capture shared-write baselines before granting writable translations.
- **Source**: 47231a42, 523ae8a9, f495f2cc, b421eac0

### D10: Private file-page detachment survives VMA splits

- **What**: Record the detached host page on its first write and share that record across split views.
- **Why**: Fork and remap need to recognize private data after a split.
- **Tradeoffs**: Detached-page bookkeeping follows the backing.
- **Watch out**: Do not infer private status from changed byte values.
- **Source**: 11816722

### D11: Page watches survive permission changes and expire on backing replacement

- **What**: Share weak watches per readable page, invalidate changed ranges on mapping moves, replacement or discard, and pre-demote only partially covered boundary superpages before unmap.
- **Why**: A live pipe reference needs backing identity independent of unrelated TLB generations.
- **Tradeoffs**: Demotion can allocate before an unmap commits.
- **Watch out**: A failed preparation preserves translations and watches.
- **Source**: 6eb822d7, bb31dbda, d7a28ce2, 33e95609

### D12: Allocation-free `unmap_noalloc` widens only partially covered L2 superpages

- **What**: `appine_mmu_unmap_noalloc` (also reused by `appine_mmu_unmap` after `appine_mmu_prepare_unmap`) and `Mmu::unmap_noalloc` clear partially covered L2 `PTE_SUPER` slots whole while clearing exact L3 entries elsewhere, returning the widened cleared range and expiring `PageWatch`es across it without allocating page tables.
- **Why**: Non-rollbackable unmap callers (`clip_file_mappings` and `invalidate_fill`) need an infallible fallback when superpage demotion hits `ENOMEM` without disturbing unrelated mappings sharing an L3 table in the same 2 MiB slot.
- **Tradeoffs**: Adds one C/Rust MMU entry point and slightly widens `PageWatch` expiration and demand re-faulting across a cleared 2 MiB superpage on demotion OOM.
- **Watch out**: Never use `unmap_noalloc` to widen over private anonymous VMAs that rely on `touched_windows` or PTE presence instead of demand re-faulting from file or FUSE backing.
- **Source**: e9761fd4

### D13: Guest entry pairs a single `SeqCst` fence with relaxed generation loads and Tier 1 `InGuest` code-generation polling

- **What**: Full guest entry writes `in_guest` relaxed, issues one `fence(SeqCst)`, loads `(tlb, code, space)` relaxed with `fence(Acquire)` on TLB change, and non-sleeping fast syscalls staying `InGuest` exit guest mode when `dbt.is_some()` and `generations.code` changed to preserve `space -> tlb -> code` ordering.
- **Why**: Issuing three separate `SeqCst` loads after a `SeqCst` store to `in_guest` added hot-path barrier overhead, while staying in guest mode across fast syscalls still needed sound synchronization with `Mm::sync`, `Mm::quiesce`, `Mm::shootdown`, and un-kicked code-only invalidations.
- **Tradeoffs**: Adds one relaxed `generations.code` load per non-sleeping fast syscall in Tier 1.
- **Watch out**: Relies on every `space_generation` and `tlb` generation bump kicking in-guest users and on Tier 0/Tier 1 entry checking `cpu->pending` before executing guest instructions.
- **Source**: da5ba1ef

### D14: `Mm::sync_except` shoots down only in-guest threads and `syscall::dispatch` gates sync on `Mm::needs_sync()`

- **What**: Share `shootdown_users()` (a `SeqCst` generation bump followed by kicking and waiting on only `in_guest` threads with brief `spin_loop` before `yield_now`) between `Mm::sync_except` and `Mm::shootdown`, keep `Mm::quiesce_except` kicking all users for fork and membarrier, and gate post-syscall `Mm::sync` in `syscall::dispatch` on `Mm::needs_sync()`.
- **Why**: Calling `Mm::quiesce_except` from `Mm::sync_except` spuriously sticky-kicked parked futex/epoll threads on `munmap`/`mprotect`, and `syscall::dispatch` unconditionally cloned `Arc<TaskSync>` and mutably borrowed `Mm` even when nothing was dirty.
- **Tradeoffs**: `sync_except` always bumps the generation when dirty or when the graveyard is non-empty so parked threads flush lazily on their next guest entry instead of being kicked.
- **Watch out**: Any future state cleared by `Mm::sync` must be reflected in `Mm::needs_sync()`, and fork and membarrier must continue calling `Mm::quiesce` rather than `shootdown_users`.
- **Source**: ff0a4e4c

### D15: Membarrier exposes the calling address space's registrations

- **What**: Advertise `MEMBARRIER_CMD_GET_REGISTRATIONS` (bit 9) in `QUERY` and return the calling `Mm`'s registration mask when queried.
- **Why**: Runtimes can inspect which barriers they have already registered.
- **Tradeoffs**: The query reuses the registration mask already stored on `Mm`.
- **Watch out**: Reject nonzero flags with `EINVAL` before dispatching the query.
- **Source**: 3dbd72b8

### D16: Persistent on-disk DBT template cache uses pinned store storage and stale-proof keys

- **What**: Store persistent Tier 1 templates in a pinned `O_DIRECTORY | O_NOFOLLOW` `<store_dir>/dbt-cache/` keyed by `(dev, ino, offset, start, len, ctime_ns, mtime_ns, size, regs)`, loading off-BKL with BKL `accepts_disk_load` revalidation, excluding tmpfs and FUSE-snapshot executables (`FileSource::Ephemeral`), invalidating `disk_content` on sub-page truncation, pruning miss attempts safely (`members <= 1`), merging winners via `DbtCacheImage::merge`, and retrying full-cache eviction on `ENOSPC` within the cache budget (raised in D19).
- **Why**: Cold startup needed reusable per-source translation caches without stale hits across file edits, transient filesystems, or concurrent races, while adding zero persistence cost for tiny binaries.
- **Tradeoffs**: Multi-member `CodeGroup`s defer pruning unmapped private miss attempts until member count drops to one or teardown, and binaries below 512 blocks or 32 KiB never persist.
- **Watch out**: Any executable mapping path that bypasses `FileSource::Ephemeral` or mutates a mapped file without clearing `disk_content` risks stale or transient cache files.
- **Source**: b661cf60

### D17: `enqueue_persist` exports DBT cache images in-memory without pinning `DbtSpace`

- **What**: Evaluate persistence thresholds in `enqueue_persist` and export eligible templates in-memory (`space.export_source(..., None, ...)`) into a bounded `PendingQueue` (32 images / 32 MiB) without cloning `Arc<DbtSpace>`, requiring at least 512 blocks and 32 KiB for standalone exports (`installed == 0`) while marking prewarmed deltas (`installed > 0`) `require_base = true` for `flock`-serialized merging in `flush_pending`.
- **Why**: Retaining `Arc<DbtSpace>` in the deferred persistence queue kept dying 128 MiB code caches out of the C `dbt_pool` past parent wakeup, inflating pool allocations in sequential shell loops.
- **Tradeoffs**: Eligible exports run in-memory during `Mm::drop` (skipping tiny and unchanged warm spaces via threshold gating, with the growth step scaled in D20), and prewarmed deltas are dropped if their on-disk base disappears or fails validation before flush.
- **Watch out**: Never retain `Arc<DbtSpace>` in deferred persistence, and monitor `PendingQueue` bounds if many large unique binaries exit together before `flush_pending` drains.
- **Source**: f0ee794a

### D18: Warm-pool DBT cache exports and loads are gated by `PendingQueue` known counts and `has_source_blocks`

- **What**: Track `(DiskSource, DbtRegs)` known block counts across `PendingQueue` (`items`, `writing`, and a bounded persisted LRU raised in D19, updated on confirmed loads or writes and cleared on rejection), fall back to `(1, 0)` with `require_base = true` when grown pooled spaces lack standalone arena templates, bypass known-count gating on `attempt.rejected.is_some()`, narrow `read_image` `EACCES` handling, and gate warm `exec_changed` loads on `!space.has_source_blocks`.
- **Why**: Reused pooled `DbtSpace` instances started with `installed == 0` after teardown cleared `tracked[space]`, triggering redundant BKL exports, multi-MiB `.dbt` merges, and late dynamic-linker disk reads on every warm run.
- **Tradeoffs**: Deleting a `.dbt` file externally can leave its remembered count in the persisted LRU until eviction, in exchange for zero exports and zero disk I/O on steady-state warm exits.
- **Watch out**: Maintain consistent `tracked -> pending` lock ordering and keep `require_base = true` on delta fallbacks.
- **Source**: 2405d40e

### D19: DBT disk cache raises budgets to 512 MiB / 1024 files and refreshes LRU `mtime` lazily off-BKL

- **What**: Raise `MAX_CACHE_BYTES` to 512 MiB, `MAX_CACHE_FILES` to 1024, and `MAX_PERSISTED_ENTRIES` to 1024, retain an open `O_RDONLY` descriptor in `LoadedImage` only when writable and `mtime` is at least 24 hours old, mark `loaded.installed` only on `Ok(n) if n > 0`, and invoke `finish_load` off-BKL to stamp `[UTIME_OMIT, UTIME_NOW]` (disabling future writes on `EROFS | EACCES` via `note_write_error`) before dropping image buffers.
- **Why**: Heavy multi-toolchain workloads quickly filled the 128 MiB cache, and unrefreshed `mtime` eviction behaved like FIFO, discarding frequently used binaries after occasional large builds.
- **Tradeoffs**: Permits up to 512 MiB per store (still bounded by `ENOSPC` eviction retry), approximates LRU at 24-hour granularity, and skips `mtime` refreshes for binaries served purely from the in-memory `DbtSpace` pool.
- **Watch out**: Keep `finish_load` strictly off-BKL (`debug_assert!(!bkl_held())`) and never mark rejected or zero-block loads as `installed` lest corrupt or empty files evade eviction.
- **Source**: dd20574e

### D20: Carved `.so` segments replace wider DBT cache spans and scale re-export growth proportionally

- **What**: Use `DiskSource::{same_file, strictly_covers}` in `CodeGroup::record_disk_sources` and `enqueue_persist` to replace wider same-file pre-carve spans once a narrower live segment appears (and ignore wider spans thereafter), scale re-export growth to `growth_step(known) = max(256, known / 4)`, and batch exit block counting through `DbtSpace::source_block_counts`.
- **Why**: Dynamic linkers map a full ELF span `PROT_EXEC` before carving writable segments, leaving duplicate pre-carve spans in `CodeGroup::disk_sources`, while a fixed 256-block step repeatedly re-exported huge libraries like `libjvm.so` on minor run variance.
- **Tradeoffs**: Large persisted libraries must accumulate 25% more blocks before merging newly executed cold code, and an in-place extension over an already-registered narrower same-file segment inside a group keeps the narrower entry.
- **Watch out**: Verify that multi-member `CodeGroup` workloads splitting one executable file into multiple non-overlapping executable segments continue persisting every final segment.
- **Source**: 3ee1d569

### D21: Multi-member `CodeGroup`s skip `DbtDiskCache` locking when live sources are already registered

- **What**: Return early from `Mm::record_disk_sources` without allocating `live` or locking `DbtDiskCache` whenever `self.code_group` has `members > 1` and every `DiskSource` from `self.disk_code_sources()` is already present in `group.disk_sources`.
- **Why**: Short-lived spawns joining an existing `CodeGroup` redundantly allocated `Vec<DiskSource>` and locked `DbtDiskCache::tracked` on every `code_space()` and `exec_changed` even when earlier members had already registered all live mappings.
- **Tradeoffs**: Single-member warm pooled spaces still run the standard `record_sources` path so zero-block sources remain tracked across later `exec_changed` loads.
- **Watch out**: Preserves correctness only while every `group.disk_sources` entry was already registered in `DbtDiskCache::tracked` by its inserting member and `members > 1` always keeps `prune = false`.
- **Source**: d5a7dd75

### D22: `kernel/mmu` narrows to soft-MMU and `mm.rs` hooks after splitting `kernel/dbt-cache`

- **What**: `kernel/mmu` narrows to `mmu.c`, the soft-TLB and `mm.rs` (`Consistency and code`, entry population, shootdowns/quiescing, in-memory code groups and outbound `mm.rs` hooks into `kernel/dbt-cache`), moving `core/kernel/src/dbt_cache.rs` to `kernel/dbt-cache` and reducing `kernel/mmu.md` to 32,755 B (71.1%) under its `2026-11-27` `Verified` baseline.
- **Why**: Adding persistent on-disk DBT template caching (`core/kernel/src/dbt_cache.rs`, 1,919 lines) pushed `kernel/mmu.md` to 81.4% of one read while `dbt_cache.rs` evolved mostly independently (25% co-change).
- **Tradeoffs**: `mm.rs` disk-source eligibility and `CodeGroup::record_disk_sources` hooks stay in `kernel/mmu` while persistence policy lives in `kernel/dbt-cache`, so changes crossing that seam read both maps.
- **Watch out**: Post-`2026-11-27` added-line drift on `kernel/mmu.md` is 29.2%, so large future edits to `Consistency and code` will require a full map refresh.
- **Source**: f89d75eb

### D23: `itlb` flushes sparsely and BKL page-table mutators batch release fences and destination L3 lookups

- **What**: Track occupied Tier 0 `itlb` slots with `itlb_used` for sparse flushing, use relaxed BKL leaf writes fronted by one `__ATOMIC_RELEASE` fence (with relaxed zero stores in `unmap_noalloc`) while keeping acquire/release on readers and table publication, and cache `(dst_leaf_base, target)` across 2 MiB spans in `appine_mmu_move`.
- **Why**: Unconditional 8 KiB `itlb` zeroing on every Tier 1 flush, per-page `LDAR`/`STLR` alternation in BKL-serialized leaf loops, and repeated destination L0–L2 walks in `appine_mmu_move` wasted hot-path CPU time.
- **Tradeoffs**: Mutator code in `mmu.c` must distinguish relaxed BKL leaf updates from release-ordered table-pointer publication and concurrent reader loads.
- **Watch out**: Publishing any newly allocated L2 or L3 table pointer must keep release semantics so lock-free Tier 0 and Tier 1 walkers never read uninitialized entries.
- **Source**: 0dbe5b03

### D24: `Mm::munmap` and `Mm::protect` skip shootdowns when no soft-MMU PTEs exist in the range

- **What**: Mark `dirty` and retain non-reserved `HostRegion`s in `graveyard` only when `Mm::munmap` or `Mm::protect` finds at least one present soft-MMU entry (`next_present`) across the affected range.
- **Why**: Avoiding `generation` bumps and `shootdown_users` kicks on ranges without present PTEs eliminates spurious shootdowns across heavily multithreaded workloads like Firefox.
- **Tradeoffs**: Leaves `HostRegion::drop` to handle off-BKL host `munmap` deferral directly whenever `graveyard` is skipped.
- **Watch out**: Any path that installs soft-MMU entries without maintaining the `next_present` absence invariant before `munmap` or `protect` would skip a required shootdown.
- **Source**: 3a3fe189

### D25: `CodeGroup` demotes bounded conflicting ranges in place and allows re-joinable multi-member leaves

- **What**: Add `CodeGroup::demoted` (disjoint from `ranges` and `claims`) and `admit_or_demote` gated on sharing at least half of member bytes and half of group bytes or matched ranges with cumulative demotions capped at 25% of bytes and 64 intervals (pruning `disk_sources` and `memops` on demotion), replace immediate sticky `unshareable` with `group_leaves < MAX_GROUP_LEAVES` (2), cap open groups per inode at `MAX_GROUPS_PER_KEY` (4), and defer `new_tag()` until admission succeeds.
- **Why**: Single late-`dlopen` `.so` overlaps evicted entire child processes from large shared `CodeGroup`s, and sticky `unshareable` on early `execve` layout divergence stopped processes like Firefox's `forkserver` from founding a shared group for their children.
- **Tradeoffs**: Demoted ranges fall back to per-member private tags without cross-member sharing or memops, and open groups cap at 4 per executable inode with at most 2 multi-member leaves per address space.
- **Watch out**: Workloads with many incompatible layouts for one inode fall back to private spaces past `MAX_GROUPS_PER_KEY`, and VMA mutations must preserve strict disjointness among `ranges`, `claims`, and `demoted`.
- **Source**: 38578d5c

### D26: Anonymous JIT W^X flips update `CodeGroup::claims` incrementally without full sync scans

- **What**: Replace `Mm::exec_changed` with `ExecChanges` (`full` plus incremental `private` range deltas) so `Mm::sync_except` applies private executable additions and removals directly via `CodeGroup::apply_private_changes` and skips `check_code_group` and `record_disk_sources` whenever `!full` and no added range overlaps `group.ranges`.
- **Why**: Frequent anonymous JIT W^X `mprotect` flips previously triggered full multi-thousand-VMA `exec_split`, vDSO verification reads, `admit_strict`, and `DbtDiskCache` re-hashing even though no file-backed executable mapping changed.
- **Tradeoffs**: Adds interval coalescing and splitting in `CodeGroup` plus a reusable `Vec<PrivateExecChange>` on `Mm` to cut post-loader `Mm::sync_except` overhead on JIT workloads while keeping `claims` exact.
- **Watch out**: Any future trusted `exec_source`, persistent `DiskSource`, or memop-eligible mapping outside `Backing::PrivateFile` or `vdso_range()` must be excluded from `ExecChanges::is_private_vma`, and `Mm::needs_sync()` must cover every state cleared by `Mm::sync`.
- **Source**: 0c910c0f

### D27: Tier 1 immutable disk sources require trusted `v.content` with no RWX `PrivateFile` overlap

- **What**: Publish only `Mm::immutable_disk_source` entries (requiring both `Mm::disk_source` and trusted `v.content` outside the 2 s racy `ctime` window, with no `Vma::is_rwx_private_file` overlap) via `DbtSpace::set_immutable_sources` in `record_disk_sources` and `CodeGroup::admit_or_demote`, and call `exec_changes.mark_full()` in `clip_file_mappings` on any truncation of a trusted executable VMA.
- **Why**: Eliding per-block guest-word `memcmp` on mapped `.dbt` hits requires a sound kernel guarantee that the mapped executable bytes still match immutable on-disk content.
- **Tradeoffs**: Recently modified files inside the 2 s racy window and processes with RWX private-file overlaps fall back to per-block `memcmp`, and `members > 1` `record_disk_sources` scans VMAs for `is_rwx_private_file` before taking its fast return.
- **Watch out**: Any VMA mutation that alters a trusted private-file mapping's bytes without clearing `v.content` and re-running `record_disk_sources` or `admit_or_demote` would leave a stale `immutable_sources` entry.
- **Source**: 1195f1fd

### D28: Immutable ELF `.rodata` mappings publish per-`CodeGroup` and prefill via 2 MiB superpages

- **What**: Track `Mm::ro_changed` (included in `needs_sync()`) and `CodeGroup::{ro_ranges, ro_demoted}` to reconcile and publish up to `DbtSpace::RO_SOURCES` (512) immutable read-only `PrivateFile` mappings whose inode also holds an `EXEC` VMA via `sync_ro_sources`, while `prefill_ro_sources` eagerly fills `> EAGER_MAX` `.rodata` spans with read-only 2 MiB `fill_shared` superpages up to `v.eager_len()`.
- **Why**: Tier 1 `.rodata` constant folding needs verified immutable read-only sources kept consistent across VMA mutations and multi-process `CodeGroup` conflicts, and demand-only paging past `EAGER_MAX` (1 MiB) missed nearly all `.rodata` loads during cold translation.
- **Tradeoffs**: Adds a few hundred bytes of L2 superpage PTE metadata per large `.rodata` segment and an extra BKL reconciliation pass when read-only ELF VMAs mutate.
- **Watch out**: Every VMA mutation changing backing, permissions, or `written` state on a `PrivateFile` VMA or overlapping `CodeGroup::ro_ranges` must set `ro_changed = true`, and `prefill_ro_sources` must stay bounded by `v.eager_len()` to preserve `SIGBUS` past EOF.
- **Source**: 80b4f0bd

## Superseded

- ~~128 MiB / 256-file DBT disk cache budget (D16 in part, b661cf60)~~ → replaced by **D19** in dd20574e (2026-12-03)
- ~~512-entry persisted LRU cap for warm-pool DBT cache tracking (D18 in part, 2405d40e)~~ → replaced by **D19** in dd20574e (2026-12-03)
- ~~Placing `core/kernel/src/dbt_cache.rs` under `kernel/mmu` (D16 in part, b661cf60)~~ → replaced by **D22** and `kernel/dbt-cache` **D1** in f89d75eb (2026-12-04)

# kernel/mmu Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/mmu.md` for the paired decision history (decisions from before the `kernel/mm` split are D1, D13, D16, D39 and the page-table half of D4 in `.agents/decisions/kernel/mm.md`; this snapshot still holds pre-split `kernel/dbt-cache` decisions D16–D21).
>
> Verified: 2026-11-27 (full mapping: 4 research concerns, 14 adversarial claims checked — 13 confirmed, 1 partial patched, 0 refuted, 0 confirmed bugs; 1 external Linux 6.1 arm64 residual under To verify)
>
> Maintained: 2026-12-14 (targeted verification only since the full mapping; latest change: CodeGroup bounded range demotion via unshare, re-joinable multi-member leaves, and DbtSpace::SOURCES raised to 256)

## Responsibilities

`kernel/mmu` is the soft-MMU under `kernel/mm`'s address spaces: translating guest virtual addresses to host pointers and keeping every thread of an address space consistent with page-table and executable-code changes. It does not emulate ARM hardware translation (no TTBR, architectural descriptors, TLBI/ASID, exception levels, or guest physical address layer):

- the software radix page table (`appine_mmu` / `Mmu`), 2 MiB L2 superpages, atomic demotion, and page watches;
- eager and demand page-table population;
- the per-thread software TLB (`tlb`, `stlb`, `itlb`) and Tier 0 lookup/refill;
- multi-thread consistency (shootdowns, quiescing, generation counters consumed by the run loop and `membarrier`);
- the code-change log (`CodeLog`), memop publication, code groups (`CodeGroup` / `CodeGroups`) sharing Tier 1 translations across processes, and `mm.rs` hooks into `kernel/dbt-cache`.

Root:

- `core/engine/src/c/mmu.c`, the MMU section of `core/engine/include/appine/engine.h`, the `Page table` section (`Mmu`, `PageWatch`, `MapError`) of `core/engine/src/lib.rs`, and `core/engine/tests/mmu.rs`.
- `core/engine/src/c/cpu.c`, `core/engine/src/c/internal.h`, and the Tier 0 scalar fast path in `core/engine/src/c/interp.c` (software TLB lifecycle, flush, lookup, and refill).
- In `core/kernel/src/mm.rs`: the `Consistency and code` section plus `Mm`'s page-table population and thread/code-space consistency methods listed under `Public entry points`.

Outside the module: VMAs, memory syscalls, and fault/EOF policy (`kernel/mm`); `fork` and copy-on-write (`kernel/cow`); host backing and deferred unmapping (`kernel/hostmem`); per-store persistent DBT template cache (`kernel/dbt-cache`); run loop and syscall dispatch (`kernel/process`); Tier 1 translation, inline TLB/STLB fast paths, and code cache (`engine/dbt`).

## Key types

### Page table and watches

- `struct appine_mmu` / `Mmu` — 4-level radix tree (`MMU_LEVELS = 4`, `MMU_LEVEL_BITS = 9`, 512 eight-byte entries = 4 KiB/table) covering 48-bit guest addresses (`APPINE_VA_BITS = 48`). Intermediate pointers are >= 16-byte aligned (`calloc` with `posix_memalign(16)` fallback), keeping bits 3..0 zero. L2 slots span `LEAF_SPAN = MMU_SUPER_SIZE = 2 MiB` and hold 0, an L3 pointer, or a superpage leaf (`4 KiB-aligned host_2m_base | prot | PTE_SUPER`, bit 3; `PTE_PROT_MASK = 0x7`); L3 leaves hold `4 KiB-aligned host_page | prot` (0 = absent; nonzero host + prot 0 = present, inaccessible). `tables` monotonically counts allocated 4 KiB tables (including up to `MAX_RETIRED_L3 = 256` retired empty L3 tables kept until `appine_mmu_free`). `!Send` and `!Sync`: primary mutators take `&mut`, while `*_shared` mutators, queries, and watch methods take `&self` under the BKL.
- `PageWatch` / `WatchedPages` — weak-token (`Weak<()>` / `BTreeMap<u64, Arc<()>>` in `RefCell`) page-identity tracker on `Mmu` used by `kernel/pipe` for `vmsplice`. Watches on one page share a token; new registrations sweep dead weak tokens when `pages.len() >= next_sweep` (doubling with a floor of 16).
- `MapError` — `InvalidArgument` (unaligned `gva`/`host`/`len`, outside 48-bit VA, invalid prot bits, or overlapping `move_entries` ranges) or `OutOfMemory`.

### Software TLB

- `struct appine_tlb_entry` — 32-byte `{ tag_read, addend_read, tag_write, addend_write }` storing inverted page numbers (`~vpn` or `~svpn`) and `addend = host_base - guest_base`. `TLB_INVALID = 0`, so zeroed anonymous `mmap` pages start empty with zero RSS.
- `struct appine_itlb_entry` — 16-byte `{ tag, addend }` instruction-fetch TLB slot, Tier 0 only.
- `struct appine_cpu` TLB fields — `tlb[4096]` (128 KiB, direct-mapped 4 KiB) with `tlb_used[64]`; `itlb[512]` (8 KiB) with `itlb_used[8]` (in existing alignment padding before `stlb`); `stlb[1024]` (32 KiB, `_Alignas(4096)` at struct tail, direct-mapped 2 MiB covering 2 GiB) with `stlb_used[16]`. `nwatch` sits before `tlb` for 1-instruction Tier 1 checks.

### Consistency and code

- `TaskSync` — cache-line aligned (`#[repr(align(64))]`) per-thread handle shared without the BKL: `in_guest: AtomicBool`, sticky `kicker: Kicker`, and `entry: KernelEntry`.
- `Generations` — `Arc`-cloned `tlb`, `code`, and `space` (`AtomicU64`) plus `log: Arc<Mutex<CodeLog>>`, read by the run loop without the BKL.
- `CodeLog` — `VecDeque<(u64, u64, u64)>` of `(generation, start, len)` invalidations retaining the last `GENERATIONS = 4096` code generations; binary-searched on `since(seen, now)`.
- `CodeSpace` — `{ space: Arc<DbtSpace>, tag: u16, seen: Mutex<u64> }` binding an `Mm` to its Tier 1 space (`tag == 0` outside a `CodeGroup`) and recording the last applied code generation.
- `CodeGroup` / `CodeGroups` — `Rc`/`RefCell` BKL-only group sharing one `DbtSpace` per executable inode (`key`), tracking `members`, shared `ranges` (<= `MAX_RANGES = 256`, including `VDSO_ID = [u64::MAX; 5]`, strictly disjoint from `demoted` and `claims`), merged `demoted` intervals (<= `MAX_DEMOTED = 64`), `disk_sources` (`HashSet<DiskSource>`), private `claims` `(tag, start, end)`, admitted `memops`, `closed`, and `shared`. `CodeGroups` (`RefCell<Vec<Weak<CodeGroup>>>` on `Kernel`) is pruned when a group is founded (capped at `MAX_GROUPS_PER_KEY = 4` open groups per key).
- `DiskLoads` — `{ space, regs, cache, sources }` handoff bundle returned by `Mm::take_disk_loads` to `kernel/process` for off-BKL reads via `kernel/dbt-cache`.
- `Mm` consistency state — pending sync flags/buffers (`dirty`, `graveyard`, `code_ranges`, `exec_changed`, `memops`, `memops_dirty`), thread/space handles (`users`, `code_space`, `code_group`, `code_tag`, `unshareable`, `group_leaves`, `disk_cache`, `pending_disk_loads`, `membarrier`), and per-VMA `present_run` / `probe_writes` / `pages` (`FilePages`) / `disk_content`.

## Public entry points

### Page table and population

- `Mmu`: `new`, `map`, `prepare_unmap`, `unmap`, `unmap_noalloc`, `protect`, `move_entries`, `fill_shared`, `map_shared`, `protect_shared`, `next_present`, `translate`, `table_bytes`, `table_pages`, `watch_readable_page`, `invalidate_page_watches`.
- `Mm`: `mmu`, `fault_in`, `try_fault_in`, `translate`, `prefill_file_ptes`, plus internal helpers `map_pages`, `prefill_pages`, `fault_range`, `prepare_anon_write`, `finish_write_probe`, `fill_anon_non_cow`, `ensure_anon_present`, `unmap_or_clear_superpages`.

### Software TLB and Tier 0

- `Cpu`: `tlb_flush`, `translate`, `kicker`, `reset`; `CpuState::set_hw_debug`.
- C internals: `appine_tlb_fill`, `appine_tlb_fill_from_pte`, `appine_cpu_tlb_flush`, `appine_mmu_lookup_super`, `appine_mmu_lookup_pte`, `tlb_probe`, `tlb_lookup`, `mem_read`, `mem_write`.

### Consistency, shootdowns, and code groups

- Threads and run loop: `Mm::add_user`, `Mm::remove_user`, `Mm::generations`, `Mm::code_space`, `Mm::take_disk_loads`, `Mm::accepts_disk_load`, `Mm::invalidate_code`, `Mm::shared_with_others`.
- Synchronization: `Mm::needs_sync`, `Mm::sync`, `Mm::sync_except`, `Mm::quiesce`, `Mm::quiesce_except`, `Mm::shootdown`, `Mm::shootdown_users`, `Mm::record_disk_sources`, `Mm::persist_after_unlock`, `Mm::check_code_group`, `Mm::prune_memops`, `Mm::sync_memops`, and `membarrier` (`syscall/misc.rs`).

## Data flow / lifecycle

### Page-table operations, superpages, and watches

- `store_range` (`map`/`fill`) promotes 2 MiB-aligned full leaf spans to L2 `PTE_SUPER` when the L2 slot is empty, already a superpage (on `map`), or an all-zero L3 table (`l3_is_empty`) retired into `mmu->retired` by `retire_l3` (falling back to filling the L3 table if the 256-table cap is hit or `realloc` fails). With `only_empty` (`fill`), an existing `PTE_SUPER` skips without demoting even on partial spans.
- Partial edits to an L2 superpage call `demote_l2`, allocating and populating a 512-entry L3 table and publishing via release store so concurrent walkers see either the superpage or the full L3 table. `prepare_unmap` demotes only partially covered boundary superpages; `unmap` runs `prepare_unmap` then `unmap_noalloc`, preserving all translations and watches on `OutOfMemory`.
- `unmap_noalloc` never allocates or returns `OutOfMemory`: partially or fully covered L2 `PTE_SUPER` slots are cleared whole (widening the returned range to 2 MiB boundaries), while L3 tables clear strictly over `[gva, gva + len)`. `unmap_or_clear_superpages` tries `unmap` and falls back to `unmap_noalloc` on demotion OOM for non-rollbackable revocations (`clip_file_mappings`/`file_truncated`, `invalidate_fill`, `punch_tmpfs`).
- `protect` / `protect_shared` updates full 2 MiB superpages in place (including prot 0, keeping `PTE_SUPER` and host base), demotes partial superpages, and skips absent slots. `move_entries` rejects overlaps (`InvalidArgument`), fast-paths 2 MiB-aligned full superpages to empty or superpage L2 destination slots (else demoting and moving 4 KiB entries via `ensure_l3`, caching `(dst_leaf_base, target)` across consecutive destination pages in the same 2 MiB span and resetting on superpage moves), and may leave partial moves on `OutOfMemory` (reversed by `mm.rs` into the already-allocated source tables). `next_present` skips absent subtrees whole and counts prot-0 entries (including prot-0 superpages); `translate` requires nonzero permissions matching all `required_prot` bits.
- `watch_readable_page` requires `translate(addr, prot::READ)`. `unmap` expires watches over `[gva, gva + len)` on `Ok`; `unmap_noalloc` expires its returned widened range on `Ok`; `map`, `map_shared`, and `move_entries` expire requested ranges (both `from` and `to` on move) on any non-`InvalidArgument` result, including `OutOfMemory`. `fill_shared`, `prepare_unmap`, and `protect`/`protect_shared` preserve watches. `invalidate_page_watches` explicitly expires watches on in-place discard while PTEs remain (`discard_range` when not zapping, `discard_unlent_in`, `Mm::release` for private files). Consumers re-check read permissions before reading.

### Populating page-table entries

- `fill_eager` builds entries via `fill_shared` when `mmu_prot(prot) != 0` and either `len <= EAGER_MAX` (1 MiB) or the mapping is executable and non-private-anonymous (`file && prot & EXEC != 0`: files, shared anonymous, SysV shm). `Vma::eager_len()` is 0 for tmpfs (per-page quota) and `file_len` otherwise; `PROT_NONE` gets none. `map_pages` (new VMAs, growth) unmaps `[start, start + len)` on failure; `prefill_pages` (existing VMAs: `mprotect` leaving `PROT_NONE`, `place_moved_vma`, `unshare`) is best-effort and keeps existing entries on failure.
- `Vma::prefill_prot()` strips `PROT_WRITE` for software-tracked files (`v.pages.is_some()`: tmpfs or private files without readable `/proc/self/pagemap`) and unwritten private anonymous pieces with `!probe_writes`. Small (`<= EAGER_MAX`) writable non-`MAP_GROWSDOWN` anonymous VMAs on readable-pagemap hosts inheriting `has_anon_vma` or lacking mergeable neighbours set `probe_writes = true` and start writable eagerly; `finish_write_probe` write-protects, calls `shootdown()`, and re-samples pagemap before `mprotect`, `discard_range`, or VMA merge.
- `fault_in` (`try_fault_in` -> `fault_range(addr, need, demand)`) returns `false` if unmapped, at/past `contents_len().min(v.len)`, or `mmu_prot(v.prot)` lacks `need` (`WRITE` implies `READ`; `EXEC`-only does not, so data/kernel reads fault while instruction fetch works):
  - `v.pages` (tmpfs on any access; software-tracked private files on write): `FilePages::admit` (tmpfs charges `demand` up to the 2 MiB `LEAF_SPAN` boundary and extends over already-charged pages, or 1 page if private; ordinary private files break host CoW via atomic `fetch_or(0)` and record the host-page-aligned offset in shared `FilePages::copied` across splits), then `fill_shared` and (on writes to existing/multi-page ranges) `protect_shared`.
  - Anonymous CoW (`borrowed` / `lent`): absent read installs one 4 KiB read-only entry (`cow_map_shared`); writes or present pages return `false` to break CoW.
  - Anonymous non-CoW writes: returns `false` if present, `!probe_writes`, and writable; else `prepare_anon_write` sets `written = true`, clears `probe_writes`, propagates `has_anon_vma` across the logical VMA, and upgrades existing PTEs via `protect_shared` (no TLB flush), retrying single-page `protect_shared` on demotion failure.
  - Absent non-CoW pages: spans `FILE_FAULT_SPAN` (16 MiB = 8 leaf spans) for read-only non-FUSE files (`file_id.is_some() && fill.is_none() && prot & WRITE == 0`), or `LEAF_SPAN` (2 MiB) otherwise, clipped to `[s, end)`. Anonymous calls `fill_anon_non_cow` (skipping CoW, updating `present_run`); non-FUSE files call `fill_shared` with `prefill_prot()`; FUSE `Fill` returns `false` if unread, else fills read `fill.runs` (tracking shared-write baselines first via `fill.track`).
- `mprotect` to `PROT_NONE` keeps prot-0 entries (retaining host contents); leaving `PROT_NONE` installs CoW entries under old permissions, rewrites kept entries (keeping write stripped on unwritten anonymous pieces and `v.pages`), and best-effort `prefill_pages` the rest. For `v.pages`, `mprotect` pre-demotes boundaries via `prepare_unmap` before `protect` so demotion OOM leaves permissions intact.
- `MADV_WILLNEED` calls `prefill_file_ptes` for read-only (`READ && !WRITE`), non-tmpfs, non-FUSE, non-foreign, non-GPU files up to `FILE_PREFILL_MAX` (4 GiB/call) via `fill_shared` without touching host pages. `MADV_POPULATE_READ`/`MADV_POPULATE_WRITE` (`populate_step`) faults tmpfs and write-tracked files per page via `try_fault_in`, populates host pages, and installs soft PTEs (preserving CoW on read via `fill_anon_non_cow`, settling CoW on write). Kernel uaccess (`for_each_page`, `pin_io`) fast-paths single-page `mmu.translate` hits, passes multi-page `demand` (<= `LEAF_SPAN`) to `fault_range` for `Fill`/`pages`, and on anonymous writes runs `prepare_anon_write` + `ensure_anon_present` (2 MiB `LEAF_SPAN` windows via `fill_anon_non_cow`, guarded by `v.present_run`).

### Software TLB and Tier 0 refill

- `appine_cpu_new` allocates `APPINE_CPU_ALLOC_SIZE` via anonymous `mmap` (with a private jump-cache tail on Tier 1 hosts; zero RSS for untouched TLB/STLB pages) and recycles up to `SPARE_CPUS = 8` structs in a mutex-protected pool. `appine_cpu_tlb_flush` clears only indices marked in `tlb_used`/`stlb_used`/`itlb_used` and zeroes all three bitmaps. `appine_cpu_init` zeroes state before `tlb`, zeroes `v`, clears `nbrk`/`nwatch`/`dit`, binds `mmu`, and flushes. `CpuState::set_hw_debug` flushes only when `nwatch` or active `watch[..nwatch]` change.
- `tlb_probe` computes `*host = va + addend` alongside `tag == ~vpn`; only a hit makes `*host` valid. In `interp.c`, `ldst_access` fast-paths unwatched single-page scalar loads/stores using `tlb_probe` and fixed-width copies without a stack frame; misses, cross-page accesses, and watched runs call `noinline` `ldst_slow` -> `mem_read`/`mem_write` (<= 16 bytes), which strip TBI0 (`untag`), translate both pages before copying on cross-page accesses (reporting `va + first` on a second-page fault), and check `watch_hit` after translation and before copying (faults beat watchpoints). `appine_cpu_run_unguarded` caches the last fetched instruction page's `addend` across sequential instructions, clearing it on kick/re-entry.
- `appine_tlb_fill` walks via `appine_mmu_lookup_super`, returns `NULL` if absent or `!(prot & need)`, and delegates to `appine_tlb_fill_from_pte` (also called directly by `engine/dbt`'s `exec_memop` with a validated PTE). `APPINE_ACCESS_EXEC` fills only `itlb` and marks `itlb_used`. Data accesses fill `tlb[idx]` and mark `tlb_used`: read half valid iff `PROT_READ` and no `APPINE_WATCH_LOAD` on that page; write half valid iff `PROT_READ | PROT_WRITE` (raw write-only stays uncached so Tier 1 grouped/atomic/exclusive paths cannot read through a write entry) and zero watchpoints on that page. When `is_super && !cpu->nwatch`, it also populates `stlb[sidx]` and `stlb_used` under the same rule.
- Tier 1's inline refill probes `stlb` before walking the radix tree with address-dependency-ordered loads, fills `stlb` on L2 `PTE_SUPER`, batch-prefills up to 8 sequential 4 KiB slots in one `tlb_used` word, and uses `stlb` in strip-mined fast loops and 2 MiB STLB memop fast paths. Tier 1 defers to Tier 0 when `nwatch != 0` and keeps the guest pointer's top byte in `tlb`/`stlb` tags and addends (so Tier 0's untagged `tlb_probe` misses and refills).

### Multi-thread consistency: shootdowns, quiescing, and generations

- Under the BKL, mutators record `dirty` (unmap or permission downgrades with at least one present soft-MMU PTE in the affected range, mremap moves, fork lending, `unshare`, truncation, FUSE invalidation, tmpfs hole punch, leaving a code group, failed eager `install_vma`, non-pagemap `discard_range` zaps), `graveyard` (unmapped non-reserved `HostRegion`s held until shootdown when PTEs were present), `code_ranges` (executable unmaps, moves, growths, re-protects including failed rollbacks, discards, truncations, FUSE/tmpfs revocations, `ic ivau`, `write_force`), `exec_changed` (executable inserts, unmaps, re-protects, growths, moves, rollbacks, `write_kernel`), and `memops_dirty`. `Mm::needs_sync()` returns true iff any of these five is pending.
- `Mm::sync` / `Mm::sync_except` runs at:
  - `syscall::dispatch`: post-syscall gated on `needs_sync()` (skipped on `exit`, `exit_group`, `rt_sigreturn`, ptrace/seccomp-skipped `NO_SYSCALL`, ptrace entry kill, seccomp `Exit`; no-BKL fast syscalls never mutate `Mm`), and unconditionally before `exec_done` on successful `execve`/`execveat` to drain image-building state.
  - `task::handle` (`invalidate_code`): on `Exit::InvalidateCode` (`ic ivau`) and any exit leaving `cpu.state().ivau_page != 0` (invalidating both pages when distinct).
  - `Mm::write_force` (`PTRACE_POKETEXT`, `/proc/<pid>/mem`).
  - Cross-`Mm` file/FUSE/host changes: `syscall::fs::change_file_maps`, `vfs::fuse::for_each_mm`, `syscall::fuse::sweep` (before flushing `unmapped_fills`), and `machine::truncate_host_object` (`sync_except(None)` when the Files app truncates a mapped object with no current guest thread).
- `Mm::sync_except(current)` runs in order:
  1. Captures `exec_changed` and runs `check_code_group()` (may set `memops_dirty`, or drop `code_space`, bump `space_generation` (`SeqCst`), and set `dirty = true`).
  2. Takes `code_ranges`; if `!memops.is_empty() && (!code.is_empty() || exec_changed)`, runs `prune_memops(&code)`.
  3. Calls `sync_memops()`, and on `exec_changed` calls `record_disk_sources(true)` (`kernel/dbt-cache`).
  4. Takes `dirty`; returns early if `!dirty && code.is_empty() && graveyard.is_empty()`.
  5. If `!code.is_empty()`, locks `code_log`, appends `(code_generation + 1, &code)`, and stores `code_generation` (`SeqCst`).
  6. If `!dirty && graveyard.is_empty()`, returns without kicking (other threads see code-only invalidations on next guest entry or via `membarrier(PRIVATE_EXPEDITED_SYNC_CORE)`).
  7. Increments `generation` (`SeqCst`), calls `shootdown_users(current)`, and clears `graveyard`.
- `shootdown_users(current)` first kicks only other users with `in_guest.load(SeqCst) == true` (sparing parked futex/epoll/BKL threads; they flush lazily on next guest entry), then polls each other user while `in_guest` is true, spinning `spin_loop()` up to `SHOOTDOWN_SPINS = 64` before `yield_now()` and kicking on `spins == 0` and `spins >= 64` so late entrants are caught. `Mm::shootdown()` (no-op when `users.is_empty()`) bumps `generation` (`SeqCst`) and calls `shootdown_users(None)` for immediate PTE re-pointing or rollback (CoW `materialize_range`, rollback, `give_back`, `finish_write_probe`, failed `install_vma`/`move_entries`/growth rollbacks); it does not hold threads out of guest mode afterward.
- `Mm::quiesce` (`quiesce_except`) does not bump `generation`; it sticky-kicks every other user regardless of `in_guest` and yields until all have `!in_guest.load(SeqCst)`, holding them out of guest code on the BKL until release (required by `fork` and `membarrier`). `membarrier` checks `flags == 0` (`EINVAL`), advertises 8 commands on `QUERY`, returns the mm's mask for `GET_REGISTRATIONS`, requires matching registration for private commands (`EPERM`), and brackets `quiesce` with `fence(SeqCst)` (`GLOBAL` visits each unique live `Mm` once; `GLOBAL_EXPEDITED` visits only registered `Mm`s even if the caller is unregistered).
- In the run loop (`task.rs`), full guest entry (`!in_guest`) writes `in_guest = true` (`Relaxed`), issues `fence(SeqCst)`, and loads `(tlb, code, space)` (`Relaxed`), pairing with the mutator's `SeqCst` bump-then-read under fence-atomic coherence:
  1. `space` changed: clears `in_guest` (`Release`), drops old `Dbt` (if attached), takes BKL for `code_space` and re-attaches, updates `seen.2`, and `continue`s to re-run the full header.
  2. `tlb` changed: issues `fence(Acquire)` and calls `cpu.tlb_flush()`.
  3. `code` changed (with Tier 1 attached): locks `space.seen`; if `*done < now.1`, calls `CodeLog::since(*done, now.1)` and runs `d.invalidate(cpu, start, len)` per range or `d.flush()` on `None`, then sets `*done = now.1`.
  4. Stores `seen = now`.
  Non-sleeping fast syscalls (`FastOutcome::InGuest`) stay in guest mode, relying on engine-entry `cpu->pending` kicks for TLB/space changes while polling `dbt.is_some() && generations.code.load(Relaxed) != seen.1` to clear `in_guest` (`Release`) and run the full `space -> tlb -> code` header. Sleeping/yielding fast syscalls (`FastOutcome::LeftGuest`) clear `in_guest` themselves.
- `Mm::remove_user` unregisters a thread's `TaskSync` under the BKL before its `Cpu` is destroyed; when `users` becomes empty and `exe_open.take()` was `Some`, it also clears `interp_open` on all VMAs under the BKL.

### Code-change log, memops, and code groups

- `CodeLog` keeps up to `GENERATIONS = 4096` code generations (`push` evicts entries with `e.0 + 4096 <= generation`). `since(seen, now)` returns `None` when empty or `front().0 > seen + 1` (triggering full `Dbt::flush`); otherwise it binary-searches with `partition_point(|e| e.0 <= seen)` and returns `(start, len)` pairs up to `now`.
- `exec_split` / `exec_source` partitions executable VMAs into trusted shared sources — an unmodified vDSO (`self.vdso != 0 && start == self.vdso && backing == Anonymous`, verified byte-for-byte against `crate::vdso::image()` via `self.read`, sentinel `VDSO_ID = [u64::MAX; 5]`) and never-written `PrivateFile` executable VMAs with `file_id` and `content` (`[dev, ino, offset, ctime, size]`) — and contiguous merged `private` `(start, end)` intervals (JIT output, written code).
- On first Tier 1 use (and after `execve` or leaving a group), `code_space` tries `join_group` for `Mm::exe` unless `unshareable`:
  - `join_group` scans open (`!closed`) matching-key groups and calls `group.admit_new(&layout, &private)`.
  - `admit_strict` (backing `admit_new` and `admit`) succeeds iff (1) `private` overlaps no registered `group.ranges` and (2) every overlapping registered range is `same_file` (same `dev, ino, ctime, size` and `start.wrapping_sub(offset)`). Uncovered `layout` mappings overlapping `demoted`—or overlapping another member's `claims` or exceeding `MAX_RANGES (256)` when the member shares the group's core (`>= 50%` of group bytes or matched range count)—become private claims for this member's tag (subtracting `ranges` to keep `claims` disjoint); otherwise `admit_new` allocates a tag via `space.new_tag()` only after checks pass (closing the group if exhausted), appends new ranges, replaces this tag's `claims`, and calls `space.share(&ranges)` if `ranges` grew. `join_group` then increments `members` and on the first transition to multi-member (`!group.shared.replace(true)`) calls `space.retire_outside(&ranges)` once to drop pooled blocks outside the registered layout.
  - Otherwise `code_space` creates `DbtSpace::new(exe.unwrap_or(0), dbt_regs)`, calls `space.trust(&self.code_sources())` (file-backed only, capped at `DbtSpace::SOURCES = 256`), and tries to found a group. `found_group` returns early for a missing executable key, an unshareable address space, `>= MAX_GROUPS_PER_KEY (4)` open groups for that key, or a cache-enabled executable mapping with `disk_content` but no trusted `content`. Otherwise it publishes the layout with a fresh tag. Range or tag exhaustion marks the address space unshareable.
  - `CodeSpace::seen` initializes to `code_generation.load(SeqCst)`, and `code_space` sets `memops_dirty = true` and calls `sync_memops()`.
- On `exec_changed` during `sync_except`, `check_code_group` runs `group.admit_or_demote(self.code_tag, &layout, &private)`:
  - Fast-paths `admit`; if `layout` or `private` conflicts with registered `ranges` while the member still shares the group's core (`kept_member_bytes > 0`, `>= 50%` of member bytes, `>= 50%` of group bytes or matched range count, `next_demoted.len() <= MAX_DEMOTED (64)`, and cumulative demoted bytes `<= 25%` of total group bytes), it calls `space.unshare(&final_ranges)` atomically: on `OutOfMemory` it rejects without mutating group state; on `Ok` or `FlushPending` it updates `ranges`, `demoted`, and `claims`, prunes `group.disk_sources` (`covers`) and `group.memops` (calling `space.set_memops` if shrunk), and on `FlushPending` sets `self.dirty = true` so `sync_except` shoots down threads to hit `flush_world`.
  - On `Rejected`, it drops the member's `claims` and clears `code_group` and `code_tag`. A sole member (`members == 1`) sets `unshareable = true`, closes the group, keeps `code_space`, calls `space.retire_outside(&group.consistent(&layout))`, and sets `memops_dirty = true`. Otherwise it increments `group_leaves` (latching `unshareable = true` once `>= MAX_GROUP_LEAVES (2)`), decrements `members`, clears `code_space` and pending disk loads, bumps `space_generation` (`SeqCst`), and sets `dirty = true` so threads re-attach (joining or founding another group if still shareable).
- `Mm::memops` tracks discovered entry PCs (up to `APPINE_DBT_MEMOPS = 32`) in executable mappings of the verified bundled libc snapshot. `prune_memops` drops entries inside invalidated `code_ranges` or no longer in an unmodified (`!written`), read-only (`!WRITE`), non-`Shared`, executable VMA. In a `CodeGroup`, `sync_memops` merges only PCs inside `group.ranges` into `group.memops` (pruned on range demotion) and calls `group.space.set_memops` on growth (private-mapping memops are withheld while grouped); outside a group, it publishes `self.memops` directly.
- A forked child starts outside any group (`group_leaves = 0`, `unshareable = false`) with its parent's `exe` and may join an open group on first `code_space`. On `Mm::drop`, a grouped member decrements `group.members` and drops its `claims`; when `remaining == 0`, it calls `group.space.set_sources(&group.file_sources())` (excluding `VDSO_ID`, capped at `DbtSpace::SOURCES = 256`) and `persist_after_unlock(&group.space, group.disk_sources...)`. An ungrouped `CodeSpace` calls `set_sources(&self.code_sources())` and `persist_after_unlock(&cs.space, self.disk_code_sources())`. `persist_after_unlock` invokes `DbtDiskCache::enqueue_persist` (`kernel/dbt-cache`) and, when an image is queued, records the cache on lazy `UNMAPPED` via `with_deferred` (flushed off-BKL by `release_unmapped`) or flushes directly.
- `mm.rs` hooks into `kernel/dbt-cache`: `Mm::disk_source` qualifies unmodified, non-writable, executable `PrivateFile` VMAs with `file_id` and `disk_content` (set in `Mm::map` via `content::disk_version`, omitted for ephemeral/tmpfs/FUSE/`MAP_SHARED`, cleared by `Vma::invalidate_file_version` on truncation or mapped-file growth). `code_space` calls `record_disk_sources(space.block_count() == 0)` and `sync_except` calls `record_disk_sources(true)` on `exec_changed`; grouped callers filter live sources to `group.covers(&src.group_source())`, `CodeGroup::record_disk_sources` replaces wider pre-carve spans via `DiskSource::strictly_covers`, and `members > 1` skips allocating/locking `DbtDiskCache` when all covered live sources are in `group.disk_sources` (`prune = true` for ungrouped and `members <= 1`). Loads drain via `take_disk_loads` (`DiskLoads`) and revalidate via `accepts_disk_load` (also requiring `group.covers` when grouped); see `kernel/dbt-cache`.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/mm`: VMA mutations recording `dirty`, `graveyard`, `code_ranges`, `exec_changed`, `memops_dirty`; entry fill (`map_pages`, `prefill_pages`, `fault_in`, `try_fault_in`, `prefill_file_ptes`, `ensure_anon_present`); `unmap_or_clear_superpages`; `Mm::write_force`; `Mm::drop`.
- `kernel/cow`: `shootdown`, `fill_shared`, `map_shared`, `protect_shared`, `fill_anon_non_cow`.
- `kernel/hostmem`: deferred `Mmu` destruction (`Unmapped::mmus`).
- `kernel/oom`: `Mmu::table_bytes` / `table_pages`, `next_present`, `invalidate_page_watches` in `Mm::release`.
- `kernel/process`: run loop (`TaskSync::in_guest`, `Generations`, `Cpu::tlb_flush`, `CodeLog::since`, `CodeSpace`, `DiskLoads`, `take_disk_loads`, `accepts_disk_load`, `ic ivau` / `ivau_page`), `syscall::dispatch` (`needs_sync`, `sync`), `membarrier` (`quiesce`), `fork` (`quiesce`), thread start/exit (`add_user`, `remove_user`), no-BKL fast path (`Cpu::translate`).
- `kernel/dbt-cache`: forwards `&Mmu` through `DbtDiskCache::install_loaded` to `DbtSpace::prewarm_source` (and tests construct `Mm`/`CodeGroups`).
- `kernel/vfs` / `kernel/fileio` / `kernel/fuse` / `kernel/boot`: cross-`Mm` `sync` / `sync_except(None)` on file truncation, hole punch, FUSE invalidation/writeback, and host-side truncation (`machine::truncate_host_object`).
- `kernel/pipe`: `Mmu::watch_readable_page` and `PageWatch::is_current` for `vmsplice`.
- `kernel/vdso`: `Mmu::map` on its standalone probe table.

### Outbound

- `engine`: `Cpu`, `CpuState`, `Kicker`, `appine_cpu_tlb_flush`, `appine_cpu_kick`, `appine_cpu_init`.
- `engine/dbt`: `DbtSpace` / `Dbt` (`new`, `block_count`, `trust`, `new_tag`, `share`, `unshare`, `retire_outside`, `set_sources`, `set_memops`, `attach`, `invalidate`, `flush`); Tier 1 also depends on radix geometry, `PTE_SUPER` (bit 3) and `PTE_PROT_MASK` bit positions, `appine_tlb_entry` layout, `tlb`/`stlb` offsets and bitmaps (`tlb_used`, `stlb_used`), and `nwatch`.
- `kernel/dbt-cache`: `DbtDiskCache` (`record_sources`, `enqueue_persist`, `flush_pending`), `DiskSource` (`new`, `group_source`, `strictly_covers`).
- `kernel/vdso`: `vdso::image()` for byte-for-byte vDSO verification in `exec_source`.
- `hal`: `appine_hal::page_size()`, `pagemap_readable()` (`probe_writes` and `FilePages` tracking).

## Invariants and gotchas

- Only the kernel layer mutates page tables, serialized by the BKL, while other threads walk them concurrently (Tier 0 acquire loads; Tier 1 address-dependency-ordered loads). Tables start zeroed, intermediate pointers are >= 16-byte aligned (never colliding with `PTE_SUPER` or `PTE_PROT_MASK`), BKL mutators use relaxed entry loads (`l2_slot_alloc`, `ensure_l3`, `l3_is_empty`, range loops), publish new intermediate tables and L2 superpages with release stores (`demote_l2` fills all 512 L3 entries before publishing), issue one `__ATOMIC_RELEASE` fence before relaxed L3 leaf-write loops (`store_range`, `protect`, `move_entries`), use relaxed zero stores in `unmap_noalloc` and `move_entries` source clearing, and never free allocated or retired L3 tables before `appine_mmu_free` (deferred until BKL release).
- Unmaps, permission downgrades, and entry re-pointing require a TLB shootdown (`sync` or `shootdown`) before old host memory is freed or reused. Adding permissions or filling absent entries never requires a flush (a stale invalid half only misses).
- Only `quiesce` (unconditional sticky kicks to every user) holds other threads out of guest code until the BKL is released. `shootdown` and `sync_except` bump `generation` (`SeqCst`) and kick only `in_guest` threads; a thread entering guest mode afterward flushes its TLB and may run concurrently while the BKL is still held, so every intermediate page-table state must stay valid. Any future state cleared by `Mm::sync` must be reflected in `Mm::needs_sync()`.
- `quiesce` and `shootdown_users` wait while holding the BKL, so every user observed `in_guest` must be kicked (including threads entering guest mode after the initial pass, e.g., a thread spinning on a BKL waiter as in LTP `shmctl05`). Kicking is safe only because `remove_user` runs under the BKL before `Cpu` is destroyed.
- Never use `unmap_noalloc` to widen over private anonymous VMAs: clearing an enclosing 2 MiB superpage whole breaks `touched_windows` and non-pagemap swap attribution, which rely on PTE presence.
- Watched pages must never enter `stlb` (`!cpu->nwatch`), and `tlb` write halves require both `PROT_READ` and `PROT_WRITE` with zero watchpoints on that page. Any missed `stlb` flush on demotion/unmap/protect or stale watchpoint entry can cause silent corruption or missed SIGTRAPs.
- Page-table memory (`table_bytes`) grows monotonically until `Mmu` destruction; `MAX_RETIRED_L3 = 256` caps retired empty L3 tables at 1 MiB per address space.
- `CodeGroup` and `CodeGroups` use `Rc`/`RefCell` and are valid only under the BKL; `TaskSync`, `Generations`, `CodeLog`, and `CodeSpace` are thread-shared. `CodeGroup::ranges` stays strictly disjoint from `CodeGroup::demoted` and `CodeGroup::claims`; demoting a range must publish `space.unshare(&final_ranges)` before updating group state and prune `disk_sources`/`memops`.
- `kernel/dbt-cache` relies on `mm.rs` to omit `Vma::disk_content` for ephemeral/tmpfs/FUSE/unlinked/writably-shared mappings, clear it via `invalidate_file_version` on file truncation (even sub-page) or mapped-file growth, register every `CodeGroup::disk_sources` entry in `DbtDiskCache` before the `members > 1` fast path skips locking, and call `persist_after_unlock` on last-member/ungrouped `Mm::drop` so `DbtDiskCache::tracked` never leaks `Arc::as_ptr` keys.

## Open questions

- None.

## To verify

- Linux 6.1 arm64 semantics for `PROT_EXEC`-only mappings (execute-only with Enhanced PAN vs exec implying read): needs the Linux 6.1 source to confirm whether Appine's execute-only behavior matches.

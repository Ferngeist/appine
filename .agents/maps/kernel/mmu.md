# kernel/mmu Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/mmu.md` for the paired decision history (pre-split decisions for `engine/mmu` and `kernel/dbt-cache` remain here; decisions from before the `kernel/mm` split are D1, D13, D16, D39 and the page-table half of D4 in `.agents/decisions/kernel/mm.md`).
>
> Verified: 2026-12-16 (full mapping after splitting `engine/mmu`: 15 claims verified independently — 14 confirmed, 0 partial, 0 refuted, 1 external_unverifiable residual)
>
> Maintained: 2026-12-21 (targeted verification only since the full mapping; latest change: indexed CodeGroup ranges with prefix-max binary search and disk_sources generation skip, added Vma::ro_prefilled, deduplicated exec_inodes/sorted ro_ranges in sync_ro_sources, and replaced heap vDSO read buffer with a stack buffer)

## Responsibilities

`kernel/mmu` is the kernel-side page-table population, thread-consistency, and Tier 1 code-group coordinator inside `core/kernel`:

- eager and demand soft-MMU entry population (`map_pages`, `prefill_pages`, `fault_in`, `try_fault_in`, `fault_range`, `prefill_file_ptes`, `ensure_anon_present`), anonymous write-probe and CoW entry invariants (`prepare_anon_write`, `finish_write_probe`, `fill_anon_non_cow`), and non-rollbackable superpage fallbacks (`unmap_or_clear_superpages`);
- multi-thread consistency via lock-free `TaskSync` / `Generations`, `Mm::sync` / `sync_except`, `shootdown` / `shootdown_users`, `quiesce` / `quiesce_except`, `CodeLog`, and `membarrier`;
- cross-process Tier 1 code-group sharing/demotion and immutable `.rodata` coordination (`CodeGroup`, `CodeGroups`, `ExecChanges`, `sync_ro_sources`, `prefill_ro_sources`, `prune_memops`, `sync_memops`) and `kernel/dbt-cache` loading/persistence hooks (`record_disk_sources`, `take_disk_loads`, `accepts_disk_load`, `persist_after_unlock`).

Root: in `core/kernel/src/mm.rs`, the `Consistency and code` section plus `Mm`'s page-table population and thread/code-space consistency methods; `TaskSync`, `Generations` run-loop checks, and `load_disk` in `core/kernel/src/task.rs`; `syscall::dispatch` sync hooks in `core/kernel/src/syscall/mod.rs`; `membarrier` in `core/kernel/src/syscall/misc.rs`.

Outside the module: 4-level radix page table, `PageWatch`, and software TLB (`engine/mmu`); VMAs, memory syscalls, and fault/EOF policy (`kernel/mm`); `fork` and CoW (`kernel/cow`); host backing and deferred unmapping (`kernel/hostmem`); persistent DBT cache coordinator (`kernel/dbt-cache`); run loop and syscall dispatch (`kernel/process`); Tier 1 translator and cache (`engine/dbt`, `engine/dbt-cache`).

## Key types

- `Mm` consistency & code fields — `mmu: ManuallyDrop<Mmu>`, pending sync flags/buffers (`dirty`, `graveyard`, `code_ranges`, `exec_changes: ExecChanges`, `memops`, `memops_dirty`, `ro_changed`, `deferred_relro_spans`, `relro_prewarm`), `generation` / `code_generation` / `space_generation`, `code_log: Arc<Mutex<CodeLog>>`, `users: Vec<Arc<TaskSync>>`, `membarrier`, `code_space`, `code_group`, `code_tag`, `unshareable`, `group_leaves`, `disk_cache`, `pending_disk_loads`, and per-VMA `present_run` / `probe_writes` / `pages` (`FilePages`) / `disk_content` / `relro_hash` (`Cell<Option<u64>>`, cloned across `Mm::fork` and cleared on mutations/splits) / `ro_prefilled` (`Cell<bool>`, cleared on invalidation/mutation/split and initialized `false` on new/forked VMAs).
- `TaskSync` (`#[repr(align(64))]`) — per-thread handle shared without the BKL: `in_guest: AtomicBool`, sticky `kicker: Kicker`, and `entry: KernelEntry`.
- `Generations` — `Arc`-cloned `tlb`, `code`, and `space` (`AtomicU64`) plus `log: Arc<Mutex<CodeLog>>`, read by the run loop without the BKL.
- `CodeLog` — `VecDeque<(u64, u64, u64)>` retaining `(generation, start, len)` invalidations for the last `GENERATIONS = 4096` code generations (`since(seen, now)` binary-searches with `partition_point`).
- `CodeSpace` — `{ space: Arc<DbtSpace>, tag: u16, private_only: bool, seen: Mutex<u64> }` binding an `Mm` to its Tier 1 space (`tag == 0` outside a `CodeGroup`; `private_only == true` attaches via `Dbt::attach_private` while `deferred_relro_spans` are still writable) and recording the last applied code generation.
- `DiskLoads` — `{ space, regs, cache, sources }` handoff bundle returned by `Mm::take_disk_loads` to `kernel/process` for off-BKL reads via `kernel/dbt-cache`.
- `ExecChanges` / `PrivateExecChange` — tracks `full: bool` (file/vDSO exec transitions, growths, moves, OOM rollbacks) vs. incremental `private` `Added`/`Removed` intervals for grouped non-vDSO anonymous/shared exec transitions.
- `CodeGroup` / `CodeGroups` — `Rc`/`RefCell` BKL-only group (`CodeGroups` on `Kernel`, `MAX_GROUPS_PER_KEY = 4`) sharing one `DbtSpace` per executable inode (`key`), tracking `members`, sorted `ranges` (`<= 256`, incl. `VDSO_ID`) with parallel prefix-max `ranges_max_end` for O(log R) overlap/coverage lookup, merged sorted `demoted` intervals (`<= 64`), sorted `ro_ranges` / `ro_demoted`, `disk_sources` (`HashSet<DiskSource>`) with `disk_sources_gen` and `imm_published: Cell<Option<u64>>`, private `claims`, admitted `memops`, `closed`, and `shared`; `MAX_GROUP_LEAVES = 2`.

## Public entry points

- Page-table population: `Mm::{fault_in, try_fault_in, translate, prefill_file_ptes}`, internal helpers `Mm::{map_pages, prefill_pages, fault_range, prepare_anon_write, finish_write_probe, fill_anon_non_cow, ensure_anon_present}` and `unmap_or_clear_superpages`.
- Consistency & threads: `Mm::{add_user, remove_user, generations, code_space, take_disk_loads, accepts_disk_load, invalidate_code, shared_with_others, needs_sync, sync, sync_except, quiesce, quiesce_except, shootdown, shootdown_users, record_disk_sources, persist_after_unlock, live_disk_persist_snapshot, check_code_group, prune_memops, sync_memops, sync_ro_sources, prefill_ro_sources}` and `membarrier` (`syscall/misc.rs`).

## Data flow / lifecycle

### Populating page-table entries

- `fill_eager` builds entries via `fill_shared` when `mmu_prot(prot) != 0` and either `len <= EAGER_MAX` (1 MiB) or the mapping is executable and non-private-anonymous (`file && prot & EXEC != 0`). `Vma::eager_len()` is `0` for tmpfs and `file_len` otherwise. `map_pages` (new VMAs, growth) unmaps `[start, start + len)` on failure; `prefill_pages` (existing VMAs: `mprotect` leaving `PROT_NONE`, `place_moved_vma`, `unshare`) keeps existing entries on failure.
- `Vma::prefill_prot()` strips `PROT_WRITE` for `v.pages.is_some()` (tmpfs or private files without readable `/proc/self/pagemap`) and unwritten anonymous pieces with `!probe_writes`. Small (`<= EAGER_MAX`) writable non-`MAP_GROWSDOWN` anonymous VMAs on readable-pagemap hosts inheriting `has_anon_vma` or lacking mergeable neighbors set `probe_writes = true` and start writable eagerly; `finish_write_probe` write-protects, calls `shootdown()`, and re-samples pagemap before `mprotect`, `grow_heap`, `discard_with_pagemap`, `reclaim_droppable`, `prepare_remap`, or VMA merge.
- `fault_in` (`try_fault_in` -> `fault_range(addr, need, demand)`) returns `false` if unmapped, at/past `contents_len().min(v.len)`, or `mmu_prot(v.prot)` lacks `need` (`EXEC`-only allows `Access::Exec` and faults `READ`/`WRITE`):
  - `v.pages` (tmpfs on any access; software-tracked private files on write): `FilePages::admit` (tmpfs charges `demand` up to 2 MiB `LEAF_SPAN` boundary; private files break host CoW via atomic `fetch_or(0)` and insert into shared `copied`), then `fill_shared` and `protect_shared` on writes to existing/multi-page ranges.
  - Anonymous CoW (`borrowed_at` / `contains_lent`): absent read installs one 4 KiB read-only entry (`cow_map_shared`); writes or present pages return `false` to break CoW.
  - Anonymous non-CoW writes: returns `false` if present, `!probe_writes`, and writable; else `prepare_anon_write` sets `written = true`, clears `probe_writes`, attaches `anon_vma`, and upgrades PTEs via `protect_shared` (retrying single-page on demotion OOM).
  - Absent non-CoW pages: spans `FILE_FAULT_SPAN` (16 MiB = 8 `LEAF_SPAN`s) for read-only non-FUSE files (`file_id.is_some() && fill.is_none() && prot & WRITE == 0`), or `LEAF_SPAN` (2 MiB) otherwise, clipped to `[s, end)`. Anonymous calls `fill_anon_non_cow` (updating `present_run`); non-FUSE files call `fill_shared` with `prefill_prot()`; FUSE `Fill` returns `false` if unread, else fills `fill.runs` (tracking shared-write baselines first via `fill.track`).
- `MADV_WILLNEED` calls `prefill_file_ptes` for read-only non-tmpfs/non-FUSE/non-foreign/non-GPU files up to `FILE_PREFILL_MAX` (4 GiB) via `fill_shared` without touching host pages. Kernel uaccess (`for_each_page`, `pin_io`) fast-paths `mmu.translate`, passes multi-page `demand <= LEAF_SPAN` to `fault_range`, and runs `prepare_anon_write` + `ensure_anon_present` (2 MiB windows via `fill_anon_non_cow`, guarded by `v.present_run`) on anonymous writes.
- `unmap_or_clear_superpages` tries `mmu_unmap` and falls back to `mmu.unmap_noalloc` on `OutOfMemory` for non-rollbackable revocations (`reclaim_droppable`, `punch_tmpfs`, `invalidate_fill`, `clip_file_mappings`).

### Multi-thread consistency: shootdowns, quiescing, and generations

- Under the BKL, mutators record `dirty` (unmap/downgrade with >= 1 present PTE, moves, CoW lending, `unshare`, truncation, FUSE/tmpfs revocations, `check_code_group`/`sync_ro_sources` `FlushPending`, failed `install_vma`, non-pagemap `discard_range` zaps), `graveyard` (unmapped non-reserved `HostRegion`s held until shootdown), `code_ranges`, `exec_changes` (`full` vs grouped `private`), `memops_dirty`, and `ro_changed`. `Mm::needs_sync()` returns true iff any of the six is pending.
- `Mm::sync` / `Mm::sync_except` runs at: `syscall::dispatch` (post-syscall gated on `needs_sync()`, skipped on `exit`/`exit_group`/`rt_sigreturn`/skipped syscalls; unconditional before `exec_done`), `task::handle` (`invalidate_code` on `Exit::InvalidateCode` or `ivau_page != 0`), `Mm::write_force`, and cross-`Mm` file/FUSE/host changes (`change_file_maps`, `vfs::fuse::for_each_mm`, `syscall::fuse::sweep`, `machine::truncate_host_object`).
- `Mm::sync_except(current)` runs in order:
  1. `exec_changes.take_needs_full(code_group, code_tag)` (applying non-overlapping `private` deltas to `CodeGroup::claims` in place when `!full`, returning `full_exec_check` on `full` or overlap); if `full_exec_check`, calls `check_code_group()`.
  2. Drains `code_ranges`; if `!memops.is_empty() && (!code.is_empty() || full_exec_check)`, calls `prune_memops(&code)`.
  3. Calls `sync_memops()`, and on `full_exec_check` sets `ro_changed = true` and calls `record_disk_sources(true)`.
  4. Calls `sync_ro_sources()`.
  5. Takes `dirty`; returns early if `!dirty && code.is_empty() && graveyard.is_empty()`.
  6. If `!code.is_empty()`, locks `code_log`, appends `(code_generation + 1, &code)`, and stores `code_generation` (`SeqCst`).
  7. If `!dirty && graveyard.is_empty()`, returns without kicking.
  8. Increments `generation` (`SeqCst`), calls `shootdown_users(current)`, and clears `graveyard`.
- `shootdown_users(current)` kicks only other users with `in_guest.load(SeqCst) == true`, then spins up to `SHOOTDOWN_SPINS = 64` before `yield_now()` (kicking at `spins == 0` and `>= 64`). `Mm::shootdown()` bumps `generation` (`SeqCst`) and calls `shootdown_users(None)` without holding threads out afterward.
- `Mm::quiesce` (`quiesce_except`) sticky-kicks every other user unconditionally and yields until all have `!in_guest.load(SeqCst)`, holding them on the BKL until release (`fork`, `membarrier`). `membarrier` checks `flags == 0`, advertises 8 commands on `QUERY`, enforces registration (`EPERM`) for private commands, and brackets `quiesce` with `fence(SeqCst)` (`GLOBAL` visits each live `Mm` once; `GLOBAL_EXPEDITED` visits registered `Mm`s even if caller is unregistered).
- In `task::run`, full guest entry (`!in_guest`) stores `in_guest = true` (`Relaxed`), issues `fence(SeqCst)`, and loads `(tlb, code, space)` (`Relaxed`): (1) `space` changed -> clears `in_guest` (`Release`), re-attaches `Dbt` via BKL `code_space` + off-BKL `load_disk`, retries header; (2) `tlb` changed -> `fence(Acquire)` + `cpu.tlb_flush()`; (3) `code` changed (with `dbt`) -> `CodeLog::since` -> `d.invalidate` / `d.flush()`; (4) updates `seen`. `FastOutcome::InGuest` stays in guest mode while polling `dbt.is_some() && generations.code.load(Relaxed) != seen.1` to drop `in_guest` (`Release`) and run the header.
- `Mm::remove_user` unregisters `TaskSync` under BKL before `Cpu` drop and clears `interp_open` across VMAs when `users` becomes empty and `exe_open` was taken.

### Code-change log, memops, `.rodata` and code groups

- `CodeLog` holds `4096` code generations (`since` returns `None` when empty or `front().0 > seen + 1` -> `Dbt::flush`, else binary-searches `(start, len)` ranges).
- `exec_split` / `exec_source` partitions exec VMAs into trusted shared sources (byte-verified vDSO `VDSO_ID` using a stack `[0u8; 8192]` read buffer and `!written` `PrivateFile` VMAs) and merged `private` intervals.
- On Tier 1 attach (or `space_generation` change), `code_space` tries `join_group` (`admit_strict`: O(log R) `partition_point` + `ranges_max_end` checks that `private` is disjoint from `ranges` and overlapping `ranges` are `same_file`, `CodeGroup::ranges_cover_indexed` tolerates contiguous split adjacent VMAs, uncovered `layout` becomes `claims` if overlapping `demoted`/`claims` or `>= 256` while `shares_group_core`, else expands `ranges`, rebuilds `ranges_max_end`, and calls `space.share`, calling `space.retire_outside` on first multi-member join); when a `CodeGroup`'s `ro_ranges` or warm-pool `space.relro_spans()` contains a `GNU_RELRO` range overlapping a writable `PrivateFile` VMA in `self`, `join_group`/`code_space` attaches immediately in `private_only = true` mode (recording `deferred_relro_spans`) so `ld-musl` relocation neither allocates an extra 256 MiB cache nor retires shared `RELRO_FOLDED` blocks; else creates `DbtSpace::new(exe.unwrap_or(0), dbt_regs)`, calls `space.trust`, and tries `found_group` (skipped if no `exe`, `unshareable`, `>= 4` open groups, or cache-enabled untrusted `disk_content.is_some() && content.is_none()`). Initializes `CodeSpace::seen`, `sync_memops()`, `sync_ro_sources()`, and `record_disk_sources`.
- On `full_exec_check`, `check_code_group` runs `admit_or_demote`: if `shares_group_core` (`kept_member_bytes > 0`, `>= 50%` member & group core, `<= 64` demoted intervals, `<= 25%` demoted bytes), atomically calls `space.unshare(&final_ranges)` (rejecting without mutating on `OutOfMemory`, else updating sorted `ranges`/`ranges_max_end`/`demoted`/`claims` and pruning `disk_sources`/`memops`, bumping `disk_sources_gen` on removal and setting `dirty` on `FlushPending`); on `Rejected`, sole member closes group (`unshareable = true`, `retire_outside`, `memops_dirty`), while multi-member increments `group_leaves` (`unshareable` at `>= 2`), bumps `space_generation`, and sets `dirty`. When `mremap_dontunmap` moves a single unmodified immutable executable `PrivateFile` VMA, `Refill::unchanged_exec` records `(file_id, content, disk_content)` so an identical refill in `apply_refill_flags` drops the redundant `(r.start, r.len)` entry from `code_ranges` and avoids tainting `ro_immutable` or flushing the shared `CodeGroup`.
- `sync_ro_sources` first checks `deferred_relro_spans` and, once none remain overlapped by writable `PrivateFile` VMAs (re-checking `group.ro_ranges` for any newly published RELRO spans), promotes `private_only` spaces via `space.retire_tag(cs.tag)` + `space_generation` bump (`dirty = true`). It then computes `exec_inodes` once (`Mm::exec_inodes()` + `Mm::ro_sources_with_exec`), filtering immutable read-only `PrivateFile` VMAs (`is_immutable_ro`) and content-hashed `GNU_RELRO` VMAs (`is_relro_ro`: read-only `PrivateFile` with `written`, `content.is_some()`, `disk_content.is_some()`, and length in `[RELRO_MIN_BYTES (256 KiB prod / 4 KiB test), RELRO_MAX_BYTES (32 MiB)]`, hashed via cached 4-lane XXH64 `Vma::relro_hash` and tagged with `DbtSpace::RO_RELRO_FLAG`) matching `exec_inodes` (`<= 512`), coalesces adjacent contiguous immutable `.rodata` VMAs (never merging RELRO), uses O(log R)/O(log D)/O(log E) `partition_point` + `exec_inodes.binary_search` in `sync_group_ro_sources()` (checking contiguous multi-VMA coverage before permanently demoting conflicting overlaps in sorted multi-member `CodeGroup::ro_ranges`/`ro_demoted`), eagerly superpage-prefills `> EAGER_MAX` `.rodata` and `is_relro_ro` VMAs via `prefill_ro_sources` (skipping VMAs with `ro_prefilled == true`), publishes `space.set_ro_sources` (skipping when `members <= 1` and `group.ro_ranges` is unchanged), sets `dirty = true` on `FlushPending`/`OutOfMemory`, and invokes `DbtDiskCache::prewarm_relro_sources` for `(dev, ino)` pairs queued in `relro_prewarm` by `mprotect(PROT_READ)`.
- `Mm::memops` / `prune_memops` / `sync_memops` track `<= 32` bundled-libc entry PCs; grouped callers publish only PCs inside `group.ranges`.
- `record_disk_sources` / `take_disk_loads` / `accepts_disk_load` / `persist_after_unlock` / `live_disk_persist_snapshot` drive `kernel/dbt-cache` (`disk_code_sources()` and `immutable_disk_sources()` coalesce adjacent contiguous same-file VMAs via `CoalesceDiskSources<I>`, and `accepts_disk_load` checks contiguous multi-VMA coverage via `disk_source_covers`; `record_disk_sources` computes `has_rwx_file` once, bypasses the `vmas.range(...)`-bounded `has_writable_exec_file_overlap` check when `!has_rwx_file`, skips `CodeGroup::record_disk_sources_covered` `strictly_covers`/`retain` scans via `registered.contains(&src)`, skips `space.set_immutable_sources` when `members > 1 && !has_rwx_file && group.imm_published == Some(disk_sources_gen)`, and fast-returns without locking `DbtDiskCache` when `!has_rwx_file` and all covered live sources are in `group.disk_sources`; `live_disk_persist_snapshot` returns a `Weak<DbtSpace>` plus group or ungrouped `DiskSource`s for quiescent/pre-trim live persistence; `Mm::drop` on last member or ungrouped `code_space` calls `space.set_sources` and `persist_after_unlock`).

## Dependencies (inbound / outbound)

### Inbound

- `kernel/mm`: VMA mutations recording `dirty`, `graveyard`, `code_ranges`, `exec_changes`, `memops_dirty`, `ro_changed`; entry fill; `unmap_or_clear_superpages`; `write_force`; `Mm::drop`.
- `kernel/cow`: `shootdown`, `fill_anon_non_cow`.
- `kernel/process`: `CodeGroups` on `Kernel`, `TaskSync` / `Generations` / `code_space` / `take_disk_loads` / `accepts_disk_load` / `invalidate_code` / `add_user` / `remove_user` / `shared_with_others`, `needs_sync`/`sync` in `syscall/mod.rs`, `quiesce` in `fork`/`membarrier`, `sync_except(None)` in `machine::truncate_host_object`.
- `kernel/futex`, `kernel/oom`, `kernel/vfs`, `kernel/fileio`, `kernel/fuse`, `kernel/pipe`, `kernel/dbt-cache`: `fault_in`, `translate`, `sync` / `sync_except(None)`, `code_space`, `take_disk_loads`.

### Outbound

- `engine/mmu`: `Mmu` (`fill_shared`, `map_shared`, `protect`, `protect_shared`, `prepare_unmap`, `unmap`, `unmap_noalloc`, `move_entries`, `next_present`, `translate`, `invalidate_page_watches`), `Cpu::tlb_flush`, `Cpu::translate`.
- `engine`: `Cpu`, `CpuState`, `Kicker`, `appine_engine::prot`.
- `engine/dbt`: `DbtSpace` (`RO_RELRO_FLAG`, `new`, `block_count`, `trust`, `new_tag`, `retire_tag`, `retire_outside`, `relro_spans`, `share`, `unshare`, `set_sources`, `set_immutable_sources`, `set_ro_sources`, `set_memops`), `Dbt` (`attach`, `attach_private`, `run`, `invalidate`, `flush`, `stats`), `UnshareResult`.
- `kernel/dbt-cache`: `DbtDiskCache::{record_sources, read_for_load, install_loaded, finish_load, prewarm_relro_sources, enqueue_persist, flush_pending}`, `DiskSource`.
- `kernel/vdso`: `vdso::image()` for byte-for-byte vDSO verification in `exec_source`.
- `kernel/cow` & `kernel/hostmem`: `cow_map_shared`, `HostRegion`, `with_deferred`/`Unmapped::disk_cache`.
- `hal`: `page_size()`, `pagemap_readable()`, `ram_and_swap()`.

## Invariants and gotchas

- `Mm::sync_except` / `shootdown` increment `generation` (`SeqCst`) before reading `in_guest` (`SeqCst`), pairing with `task::run`'s `in_guest` store + `fence(SeqCst)` + relaxed generation loads; unmaps/downgrades must shoot down before freeing/reusing host memory.
- Only `quiesce` holds threads out of guest code until BKL release; `shootdown` and `sync_except` let threads re-enter guest mode after flushing TLBs, so every intermediate page-table state must stay valid. Any new state cleared by `Mm::sync` must be reflected in `Mm::needs_sync()`.
- `FastOutcome::InGuest` skips the full header, so `task::run` must poll `generations.code` when `dbt.is_some()` and drop `in_guest` on change; `remove_user` runs under the BKL before `Cpu` destruction so `kicker.kick()` is safe.
- Never use `unmap_noalloc` (`unmap_or_clear_superpages`) on private anonymous VMAs: clearing a 2 MiB superpage whole breaks `touched_windows` and swap attribution.
- `CodeGroup` and `CodeGroups` use `Rc`/`RefCell` (BKL-only). `CodeGroup::ranges` stays strictly disjoint from `demoted` and `claims`; `admit_or_demote` must publish `space.unshare(&final_ranges)` before updating group state or pruning `disk_sources`/`memops`.
- `kernel/dbt-cache` relies on `mm.rs` to omit `Vma::disk_content` for ephemeral/tmpfs/FUSE/unlinked/writably-shared mappings, clear it on truncation/growth, record `CodeGroup::disk_sources` before the `members > 1` fast path skips locking, and call `persist_after_unlock` on last-member/ungrouped `Mm::drop`.

## Open questions

None.

## To verify

- Linux 6.1 arm64 semantics for `PROT_EXEC`-only mappings (execute-only with Enhanced PAN vs. exec implying read): needs the Linux 6.1 source to confirm whether Appine's execute-only behavior matches.

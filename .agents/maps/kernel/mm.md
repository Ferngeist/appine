# kernel/mm Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/mm.md` for the paired decision history.
>
> Verified: 2026-12-02 (full refresh; 17 claims independently verified across layout/vvar, Linux 6.12 syscalls/seals/MDWE/droppable/anon-names, faults/FUSE/pin_io, queries/dumps and 4 confirmed bugs; 8 confirmed, 9 partial patched, 0 refuted)
>
> Maintained: 2026-12-19 (targeted verification only since the full mapping; latest change: added canonical 2 MiB-aligned Build-ID shared-library VA window in Mm::map and find_canonical_free)

## Responsibilities

Guest address spaces, VMAs, memory syscalls, fault policy, kernel copies and maps/dump views.
Roots are `core/kernel/src/mm.rs`, `syscall/mem.rs` except `process_mrelease`, `uaccess.rs` and
the page-fault branch of `task.rs`, with stack helpers in `kernel.rs`. In `mm.rs`, `kernel/mmu`
owns PTE population/consistency/code (backed by `engine/mmu`'s `Mmu` page tables), `kernel/cow`
fork/loans and `kernel/hostmem` host backing and GPU retention. `kernel/oom` owns residency,
pagemap and release. Its pressure walk invokes
`Mm::reclaim_droppable`, also for sealed VMAs, skipping write-pinned backing.

## Key types

### Address space and VMA pieces

| Owner | State |
| --- | --- |
| `Mm` | `mmu`, `vmas` keyed by guest start, `graveyard` retaining removed regions through synchronization, `brk_start`, `brk`, `mmap_top`, `start_stack`, `stack_low`. |
| Loader/policy | `exe`, `exe_open`, `code`, `data`, `args`, `env`, `auxv`, `vdso`, `vdso_svc`, `dbt_regs`, `memops`, `memops_dirty`. `mdwe`, `memory_merge`, `lock_future`, `lock_onfault`, `membarrier`. |
| Shared state | Fresh futex `id`, `shared_maps`, family `cow`/`loans`, weak self `me`, cached views `files`, descriptor cache `private_files`. `fills` records FUSE history, `unmapped_fills` pending writeback. |
| MMU consistency | `users`, `dirty`, `code_ranges`, `generation`, `code_generation`, `space_generation`, `code_log`, `exec_changes`, `code_space`, `code_group`, `code_tag`, `unshareable`. |
| `Vma` | `len`, `prot`, ceilings `may_write`/`may_exec`, `region: Arc<HostRegion>`, `host`, `file_len`. `Backing` is private `Anonymous`, `PrivateFile` or `Shared` (file, anon, SysV, GPU, vvar). |
| Identity | Host `file_id` (dev, ino, offset), guest `ino`, path `name`, `anon_name`, version `content`, retained `file` (fd, offset), mount pin `mnt`, `interp_open`, SysV `shm` (key, attach base). |
| Page state | `pages` tracks tmpfs admission/private copies, `fill` the FUSE source, `cow` a view to unshare before W, `fork_view` a reusable clean child file view, `snapshot` verified musl. |
| Write history | `written` records local history (conservative for private files), `probe_writes` watches first stores, `has_anon_vma` tracks logical ancestry, `anon` fork identity, `anon_pgoff` page offset, `present_run` one contiguous present anon PTE interval including no-access. |

### Logical VMA identity

VMAs split without physically merging. For adjacent pieces `same_vma` requires equal
`has_anon_vma` and `can_merge`. Compare backing, prot, may-bits, `locked`, `growsdown`, `dontdump`,
`wipeonfork`, `dontfork`, `noreserve`, `sealed`, `droppable`, sticky `accounted`, `anon`, `name`
and `anon_name`. Files need matching host dev/inode, contiguous offsets and equal guest inode.
Fill pieces must use the same open and page cache. File-less shared needs one region, equal shm
tuple and contiguous host bytes. Other file-less pieces need continuous `anon_pgoff` (initially
`start / PAGE_SIZE`). This identity governs fork grouping, remap, grows-down protection and
maps. Display additionally requires equal rendered labels. Remnants have stricter pin checks.

## Public entry points

- Memory syscalls call `map`/`mmap_fill`/`mmap_gpu`, `brk_limited`, `mseal`, `munmap`, `protect`,
  `mremap_limited`/`mremap_dontunmap`, `remap_file_pages` and the advice/lock/sync/residency walks.
  `Mm::{brk,mprotect,mremap}` are test-only wrappers.
- File, mount, IPC and futex callers use `maps_file`, `maps_ino`, `mapped_inos`, `mapped_mounts`,
  `writably_maps`, `attach_shm`, `detach_shm`, `shm_attachments`, `futex_key` and `shared_maps`.

## Data flow / lifecycle

### Exec and placement

Exec builds a fresh mm with kernel-wide `FileMaps` outside the BKL, then installs it via
`into_shared` as an `Rc<RefCell<Mm>>`. Guest pages are 4 KiB. `STACK_TOP = 1 << 47` bounds the
default stack/mmap window. Fixed mmap/remap/shmat, brk and in-place growth use `1 << VA_BITS`
(48-bit limit). PIE starts at `0x5555_5555_0000` or its higher requested base.

`set_layout` subtracts the stack limit plus 256 guard pages (saturating, clamped to
[1 GiB + 8 MiB, `STACK_TOP / 6 * 5`]) from `STACK_TOP` and rounds down. Secure exec caps the
limit at 8 MiB. Unlimited stays top-down. `map_stack` maps initial data plus up to 128 KiB within
the rounded limit, never less than the data. Its RW grows-down piece tops a no-reserve host
region of `max(mapped length, min(rounded limit, 8 MiB))`.

Hints round down, nonzero page hints rise to `mmap_min()`. `range_fits` checks overflow, upper
bound, vacancy and guard below the next grows-down VMA. `hint_fits` uses `mmap_top`.
For unhinted (`addr == 0`) non-fixed `MAP_PRIVATE` mappings at offset 0 of readable regular files
with `disk_content` (non-FUSE, non-tmpfs, non-ephemeral) matching `loader::canonical_library_key`
(including `-z separate-code` `.so`s whose initial `mmap` is `PROT_READ`-only), `mapping_address`
first tries `find_canonical_free`: a deterministic 2 MiB-aligned slot inside
`[0x6000_0000_0000, 0x7e00_0000_0000)` (`30 TiB`, 47-bit-safe) computed from the fixed window and
verified against `mmap_min()` and `range_fits(..., mmap_top)`, probing up to 16 non-overlapping
slots on collision before falling back to `find_free`.
`find_free` scans downward, leaving 256 guard pages below grows-down pieces. Requests ≥2 MiB
try 2 MiB alignment, then page alignment. In every gap the aligned start must be at or above
`mmap_min()`, which rounds `vm.mmap_min_addr` (default 32768) up to a page and enforces a one-page minimum.

### vDSO and vvar

The loader uses `map_anonymous` and `write_kernel` for RX private anon `[vdso]`. For host images,
`map_vvar` maps foreign RO shared backing below at host displacement. Reads past `data`
fault as at EOF. `[vvar]` shares across fork, appears private in maps, has zero RSS/payload and
denies forced writes. `mprotect` allows `PROT_NONE` and `PROT_READ`. W or X gives `EACCES`,
growth `EFAULT`, duplication `EINVAL`.

The built image sets `vdso_svc`. In an offset time namespace `vdso_syscalls` patches host clock
entries with svc stubs, invalidates code and sets the bit. Fork copies it. A zero `vdso` means
no vDSO is recorded. Only the piece at the recorded base restores image bytes on discard or
qualifies for the vDSO code-sharing identity when its bytes match the original image.

### mmap admission and installation

1. Dispatch narrows prot and flags to 32 bits. Ignore growth modifiers, accept R/W/X,
   reject other prot bits (including BTI/MTE) with `EINVAL`. Check offset alignment before type.
   `MAP_SHARED_VALIDATE` rejects unknown flags (`EOPNOTSUPP`), then becomes shared. Unknown types
   and shared anon grows-down give `EINVAL`. `MAP_DROPPABLE` needs anon and rejects LOCKED,
   GROWSDOWN and HUGETLB.
2. Nonempty anonymous fixed requests below raw `vm.mmap_min_addr` require `CAP_SYS_RAWIO`
   (`EPERM`). File requests check fd (`EBADF`), zero length (`EINVAL`), floor, then permissions.
   `READ_IMPLIES_EXEC` adds X to R except on noexec mounts or with W under MDWE. Exec clears it.
3. Regular files need readable fds, shared W needs writable fds (`EACCES`). Noexec rejects
   explicit X (`EPERM`) and clears future X for regular/FUSE maps. Follow overlay copy-up.
   `FS_APPEND_FL` denies shared maps via writable opens, even RO (`EACCES`). `FS_IMMUTABLE_FL`,
   `F_SEAL_WRITE` and `F_SEAL_FUTURE_WRITE` deny shared W (`EPERM`). RO opens, inode protection
   and seals also limit future shared W.
4. On `EAGAIN` privatize store backing and retry `mapping_object`, reconciling opens if requested.
   Tmpfs supplies `TmpfsMapping`, FUSE an open-specific `Fill`. Direct-I/O shared FUSE gives
   `ENODEV`. Snapshots reject shared W. Readable zero fds map anon. Shared RO zero loses W
   permanently. Only private anon (including private zero) records grows-down. Render fds need
   shared, non-exec, non-grows-down. `AlsaPcm` fds return `ENXIO` at ALSA status/control offsets
   (`0x80000000`/`0x81000000`) to select `SYNC_PTR`, and map their `SharedRing` at offset 0 via
   `Mm::mmap_gpu` (shared, non-exec, non-grows-down, writable open required for `PROT_WRITE`).
   `HostOwned` fds map regular host files (e.g. host keymap memfds, rejecting non-regulars with `ENODEV` and requiring readable/writable open flags matching `PROT_WRITE` on shared maps).
   Path fds give `EBADF`, unsupported kinds `ENODEV`.
5. For positive lengths that round without overflow, check MDWE (W+X gives `EACCES`) then memlock.
   At zero allowance explicit `MAP_LOCKED` gives `EPERM`. Above allowance it or `MCL_FUTURE`
   gives `EAGAIN`. `CAP_IPC_LOCK` lifts the limit. `map` rejects zero/overflow length (`EINVAL`).
   Fixed starts need alignment, ends must fit task size. On overlap `MAP_FIXED_NOREPLACE` gives
   `EEXIST` even on seals. `MAP_FIXED` unmaps first, so failed insertion can leave a hole.
6. Droppable forces private anon, unlocked, noreserve, uncharged, wipe-on-fork and dontdump,
   bypassing future-lock admission. Otherwise new VMAs inherit `lock_future`. Private writable
   mappings take charge unless noreserve. Private anon `PROT_NONE` can reserve without backing.
   `insert_vma` checks per-mm `vm.max_map_count` (65530 by default), installs entries and tests joins.
7. After success record file access, reap shm on FIXED, apply labels, mount pins and ceilings.
   Populate best effort on POPULATE without NONBLOCK, explicit lock or eligible future lock without
   ONFAULT. Cold FUSE reads can release the BKL.

Only trusted, private, non-writable executable file slices qualify for `BundledLibc`. The loader
checks size/SHA-256 and discovers memop symbols in verified bytes. `map` registers PCs
within the mapped slice for MMU sync/pruning. Ordinary RO `FileMaps` keys use host dev/inode,
offset, length, ctime and size. The memfd snapshot uses its own dev/inode and zero version.
FUSE/tmpfs bypass the cache. Cached store views use an independent open.

### Anonymous writes and brk

Untouched private anon normally starts with W stripped. Writable non-grows-down pieces ≤1 MiB
can start writable on pagemap-readable hosts if inheriting anon ancestry or lacking mergeable
neighbours. `was_written` detects swapped or present-exclusive pages, including zero stores,
and conservatively retains contents on query failure. Before split, join, fork, move, protect,
discard or heap extension, `finish_write_probe` samples, write-protects unresolved entries, shoots
down and samples again. A racing write restores W. First trapped write establishes ancestry.

`brk_limited` returns the actual break. Below `brk_start`, overflow, end above task size,
occupied growth or future-memlock exhaustion leave it unchanged. Heap prot is RW plus personality
X. First `grow_heap` tries an adjoining unsealed, accounted, reserving private anon tail with
both names absent, both ceilings, matching prot and future lock, and no grows-down, dontdump,
dontfork or wipe flag. Spare bytes must fit without overlap in this mm. Discard before reuse.
On failure, `start_heap` tries a 256 MiB host reservation only at the first heap page for growth ≤256 MiB.
Fallback maps separate accounted anon. Shrink across a seal fails. In-page changes only set the
byte break. Growth ignores `mmap_top`, guard, mmap floor, `RLIMIT_DATA` and `RLIMIT_AS`.
Future-locked growth populates unless on-fault.

### Sealing, naming and unmapping

- `mseal` requires zero low 32 flag bits (dispatch drops the rest), page-aligned start and
  representable rounded end (`EINVAL`). Empty succeeds. Nonempty end above task size, gaps or
  insufficient split slots give `ENOMEM`. Check coverage and both unsealed boundaries before
  splitting and sealing. Re-sealing needs no split. Fork inherits seals.
- `PR_SET_VMA` checks subcommand then name before range. Null clears. An unreadable pointer
  gives `EFAULT`. Names allow 0–79 printable ASCII bytes except backslash, backtick, dollar
  and square brackets. Invalid length, forbidden bytes, misalignment or overflow give `EINVAL`.
  `set_vma_anon_name` accepts private anon, may-write shared zero and vDSO/vvar, else `EBADF`
  even on clear. Unchanged names skip splits. Required special-piece splits give `EINVAL`,
  insufficient slots `EAGAIN`. Apply across gaps then report `ENOMEM` unless a later piece
  fails first. Names survive fork/remap and constrain joins, heap growth and stack labels.
- `munmap` rejects misalignment, zero/overflow length or end above task size (`EINVAL`), then
  seals (`EPERM`). Interior cuts need one net slot (`ENOMEM`). Skip holes. Coalesce spans and
  prepare every boundary demotion before `cow_unmap` and endpoint splits. Demotion failure
  preserves translations, loans and backing. For each coalesced span, unmap PTEs only when
  `next_present` finds a present entry (else only expire page watches). Remove VMAs, queue exec
  invalidation and may-write shared FUSE flushes, note `tl_sweep::EPHEMERAL_CLOSED` for ephemeral
  inodes (`store::is_ephemeral_ino`, mirrored in `Mm::drop`), retain non-reserved backing in
  `graveyard` and mark dirty only if any span had a present PTE, and rebuild the shared
  index. Clear overlapping `vdso`, return loans. Syscall success reaps shm.

### Protection and MDWE

`PR_SET_MDWE` accepts zero or `REFUSE_EXEC_GAIN` optionally with `NO_INHERIT`. Invalid bits or
unused arguments give `EINVAL`, changing active refusal `EPERM`. Fork/exec use `inherited_mdwe`,
clearing policy with NO_INHERIT. Shmat checks W+X, the fixed-address floor and future-lock allowance.

`mprotect` checks the low 32 prot bits. Unknown bits (including PROT_SEM), both growth bits or
misalignment give `EINVAL` before empty success. Overflow gives `ENOMEM`. `PROT_GROWSDOWN`
extends to the first VMA's logical start even from a hole. Out of reach gives `ENOMEM`,
non-grows-down `EINVAL`. Otherwise an initial hole gives `ENOMEM`, `PROT_GROWSUP` on a containing
VMA `EINVAL`. `protect` stops at gaps (`ENOMEM`), seals (`EPERM` even for same prot) or denied
W/X ceilings (`EACCES`). READ_IMPLIES_EXEC adds X per readable may-exec piece. MDWE rejects
effective X gain or W+X (`EACCES`). Apply the valid prefix in runs of equal effective prot. Application errors
take precedence over recorded walk errors.

Preflight splits per run. Before W, `unshare` cached/fork-shared private views (FUSE remaps and
copies changed materialized pages). Before access, `back_reserved` supplies backing. Freeze probes.
Tracked `FilePages` prepare boundaries, restrict PTEs in place to new permissions without W,
preserve applicable watches and prefill on leaving no-access. For anon CoW install owner entries
under old nonwrite perms, then grant W around loans. On PTE failure attempt local restoration
and invalidation. Successful pieces retain their new prot and sticky charge when adding private
W without noreserve. Mark permission losses dirty only when `next_present` (sampled before mutating
entries) finds a present PTE, and queue exec changes.

### Remap, duplication and remnants

- Dispatch narrows `mremap` flags to 32 bits. Unknown flags, FIXED/DONTUNMAP without MAYMOVE,
  or DONTUNMAP with unequal raw lengths give `EINVAL`, then low unprivileged fixed target
  `EPERM`. Round lengths, require aligned old, positive new and no overflow. `prepare_remap`
  checks nonempty old-range seals (`EPERM`), mapping at old (`EFAULT`), fixed alignment/bounds/
  disjointness (`EINVAL`) and target seals (`EPERM`), in order. Freeze old probe.
- Fixed moves check `move_room(2)`, unmap target and shrinking tail, then require the retained
  source in one logical VMA (`EFAULT`). Nonfixed shrink/equal only needs any tail unmap after
  preflight. Growth requires one logical VMA and locked-byte allowance (`EAGAIN`). Nonfixed
  vvar growth gives `EFAULT` before space checks. In-place needs old end at tail end and
  `range_fits` up to task size. `grow_tail` extends reservations, shared anon/SysV (original
  backing extent), or exclusive private anon with spare bytes (discard first). Others need a
  continuation, files/FUSE at the next offset, anon inheriting probes only up to `EAGER_MAX`.
  Blocked growth without MAYMOVE gives `ENOMEM`.
- `move_room(extra)` requires count + extra < max minus three. Ordinary nonfixed moves use zero
  extra, all DONTUNMAP use two. `move_range` settles CoW, splits, publishes shared destinations
  and moves PTEs. On PTE failure reverse into retained source tables, invalidate temporary exec
  destinations and shoot down before restoring the shared index. Success retains host bytes.
  Faulted anon keeps offsets, untouched takes destination offsets, extensions continue the tail.
  Update SysV attachment bases, relocate a wholly moved vDSO or clear on partial overlap.
  `place_moved_vma` reinserts without another slot check.
- Zero old length duplicates. Check mapping (`EFAULT`) and seal, validate/unmap fixed target,
  then require shared non-foreign/non-GPU (`EINVAL`), MAYMOVE (`ENOMEM`) and memlock room
  (`EAGAIN`). No move margin. Files reuse source offset, shared anon/SysV alias original bytes
  (`SIGBUS` past extent), SysV gains an attachment. Ordinary remap reaps shm even on error and
  best-effort populates locked growth/dup unless on-fault.
- `MREMAP_DONTUNMAP` unmaps a fixed target before checking one-VMA coverage. Compute logical
  source bounds afterward, reserve endpoint splits plus remnant runs. Moved pieces keep locks,
  the whole old logical VMA unlocks. Zeroed anon remnants keep `anon_pgoff`. Only whole moves
  unlink `anon`/`has_anon_vma`. Private FUSE remaps its memfd, `file_len == 0`. Other private files
  yield `Refill` with retained fd/label/mount/flags/tmpfs/interpreter pins. Shared aliases need
  contiguous host bytes in one region, compatible pins, attachment and accessible prefix. Reap
  shm after success before syscall-side refills.

`remap_file_pages` requires zero prot, rounds start/size down and rejects empty/overflow range
or offset (`EINVAL`). Contiguous shared fd-backed pieces need equal host dev/inode and prot.
FUSE also needs the same open, page cache and write/exec ceilings. Shared anon/SysV fail.
Remap SHARED|FIXED with first-piece fd, write ceiling, label, mount, exec denial and lock.
Retain FUSE/tmpfs. Populate unless NONBLOCK.

### Locking, sync and residency

- Range lock/unlock floor start and wrap the offset-plus-length round-up. `mlock2` accepts only
  MLOCK_ONFAULT. Lock admission subtracts already locked overlap before checking wrapped end
  (`EINVAL`) or empty success. Zero effective allowance gives `EPERM`, excess `ENOMEM`. Unlock
  skips admission. `set_locked` stops at the first gap or failed split (`ENOMEM`) leaving earlier
  changes and skipping population. Droppable counts in admission but skips lock flags/splits.
- Eager locks then run `populate_mlock_step`, including on droppable slices. `PROT_NONE` gives
  `ENOMEM` after marking. FUSE fetches outside the BKL (`EINTR` or `ENOMEM` on error). Skip RO
  private anon, settle CoW and atomically write-touch writable private anon. ONFAULT skips this
  pass. `mlockall` needs CURRENT or FUTURE. CURRENT checks total size including droppable/no-access,
  locks eligible pieces, and best-effort populates unless ONFAULT, skipping no-access. FUTURE alone
  checks nonzero allowance. Replace both policy bits. `munlockall` clears all locks and both bits.
- `msync` rejects bad flags (including ASYNC+SYNC) or alignment (`EINVAL`), overflow (`ENOMEM`),
  then accepts empty. `next_msync` walks VMAs. Gaps give deferred `ENOMEM`, INVALIDATE
  on locked gives immediate `EBUSY`. SYNC retains a shared host file slice for unlocked sync or
  writes dirty shared FUSE bytes before daemon data sync.
- `mincore` rejects unaligned input (`EINVAL`), out-of-bounds/overflowing input end (`ENOMEM`),
  or invalid output end (vec + page count, `EFAULT`). `residency_chunk` returns up to 4096 pages of
  one VMA, zero for reserved/unbacked, one for borrowed. Direct output writes avoid stack growth.
  Earlier output survives faults.

### Advice and discard

`madvise` requires aligned start and checked rounded length/end. Accepted codes are 0–4, 8–11
and 16–24. Unknown values, including MADV_GUARD_INSTALL/REMOVE, count as stubs and give `EINVAL`
before empty success. Walks generally skip gaps, returning `ENOMEM` afterward. Per-VMA errors
override earlier gaps and preserve prior effects.

| Advice | VMA action |
| --- | --- |
| NORMAL, RANDOM, SEQUENTIAL, WILLNEED | Forward file-backed host slices. WILLNEED can include written anon and alone prefills up to 4 GiB of readable non-writable file PTEs excluding tmpfs/FUSE. Clip to `file_len`, skip reserved/foreign/GPU/Fill, host-page-align and coalesce slices in one region. `AdviseRange` retains backing across unlocked advice. WILLNEED fetches unread FUSE pages irrespective of prot, best effort. |
| FREE, COLD, PAGEOUT | Validate only. FREE needs unlocked private anon outside the vDSO base piece. COLD/PAGEOUT reject locked, foreign or GPU. Invalid types give `EINVAL`. |
| DONTDUMP/DODUMP, WIPEONFORK/KEEPONFORK, DONTFORK/DOFORK | Update flags per slice with split headroom (`ENOMEM`). WIPE needs private anon. Droppable rejects DODUMP and KEEPONFORK (`EINVAL`). Sealed non-writable private anon refuses FREE, REMOVE, both DONTNEED forms, WIPEONFORK and DONTFORK (`EPERM`). |
| POPULATE_READ/WRITE | Synchronous `PopulateWalk` requires requested R/W and excludes foreign/GPU (`EINVAL`). Refresh stale extents, fault tmpfs/tracked files, yield for FUSE or ≥64 KiB eligible file warming outside BKL. EOF gives `EFAULT`, FUSE interruption `EINTR`, other fill failures/retry exhaustion `EFAULT`. Reads preserve CoW and follow owner pages. Writes settle CoW, write-touch backing and install missing entries. |
| REMOVE | After seal check, locked/private anon/GPU give `EINVAL`, other private or never-writable `EACCES`. Ordinary shared ranges use `remove_host` within extent (punch or zero). Tmpfs revokes aliases including exec translations before punch. FUSE asks daemon to punch and zeroes materialized cache bytes. Service collected work before returning the walk error. |

`MADV_DONTNEED` rejects locked, foreign or GPU (`EINVAL`). `MADV_DONTNEED_LOCKED` permits and
preserves locks. On backed private anon, `discard_with_pagemap` freezes probes and pre-demotes
for a zap if pagemap is unreadable and the range has entries or loans, except in the recorded
vDSO base piece. It settles CoW and discards host bytes. The vDSO base piece restores selected image bytes and
skips watch expiration. Other pieces keep PTEs and expire watches unless a zap clears entries,
resets `present_run` and marks dirty.

For written private files, clip to EOF and unshare `cow` views first. Tracked files drop PTEs
before clearing fully covered private-copy records. Whole host file pages revert by discard.
Private FUSE restores edges from its memfd. Ordinary host-page edges and anonymous backing copies
return `Reread`s for `fill_private` (store inode, zero on missing object or unread tail). Queue
executable invalidations. Shared and unwritten private-file contents survive.

### Guest fault order

Retries leave PC unchanged and run pending signal delivery. The task holds the BKL.

1. On write, retry if `cow_break` succeeds.
2. Retry an already valid translation (another thread could have repaired it).
3. Retry on `try_fault_in == Ok(true)`. Anon fills skip loans. Missing read/exec CoW entries point
   at the owner without W. Tracked files can require quota or private-page admission.
4. `fill_wanted` identifies a permitted unread FUSE page. Fill success or `EINTR` goes through
   delivery/retry. Other fill failures or an error retained from step 3 constitute backing errors.
5. Otherwise `fault_past_eof` checks coverage, effective arm64 permissions and extent. Write
   grants read access. Execute alone permits only instruction fetch. Retry if growth through
   the retained file allows installation. Permitted access still past EOF gives a backing error.
6. Without a backing error, retry on successful `Cx::grow_stack`. Otherwise signal
   `SIGBUS/BUS_ADRERR` for backing failure, `SIGSEGV/SEGV_ACCERR` for mapped, or `SEGV_MAPERR` for a hole.

ESR combines instruction/data abort EC shifted by 26, IL, WnR for writes and fault status.
A non-backing error with a present leaf gives L3 permission fault. Otherwise the first populated
enclosing 2 MiB/1 GiB/512 GiB window selects translation level 3/2/1, default L0.

### Stack growth and checked user copies

`grow_down_limited` needs a hole at or above `mmap_min()` with a grows-down piece immediately
above. Require 256 guard pages if the nearest lower VMA is accessible and non-grows-down. Contiguous grows-down pieces with equal prot count toward current `RLIMIT_STACK`. Locked
growth must fit memlock too. Extend into spare low backing or reserve `clamp(current size, growth, limit − size)` (retry exact growth on failure). A new piece needs
one slot, inherits flags/name and adjusts `anon_pgoff`. Update `stack_low` when the main bottom
moves. Private grows-down mmap starts without spare low backing.

Syscall entry checks SP via `Cx::grow_stack_to`. Faults and signal frames call `Cx::grow_stack`.
Failed `Cx::read_user`/`write_user` calls retry after `grow_for` with both limits. This covers
get/put, file/vector buffers, getdents, vmsplice, waitid and FUSE prefault/ioctl copies. Pinned I/O
also retries growth. `grow_for_limited` can refresh a file extent and stops at an ungrowable hole.
Procfs mem accesses use the accessor's stack limit with unlimited memlock. Direct `Mm` copies
alone do not grow the stack.

### File faults, fills and EOF

- `fault_range` bounds tracked-page admission by backed EOF and the leaf boundary. Ordinary
  non-FUSE files with `file_id` and W clear can fill 16 MiB windows clipped to backed EOF.
  `try_fault_in` demands one page. Tmpfs charges via `FilePages::admit` and `TmpfsMapping::fault_range`,
  mapping ahead over contiguous allocated data only. Shared kernel copies demand up to 2 MiB
  where it fits, private tmpfs one page. Reads install RO. Shared writes update file times before
  W. Private writes detach and track copies. Ordinary private files track writes in software
  when host pagemap is unreadable.
- Each `Fill` retains its guest open. Per-inode `FillPages` holds a sparse memfd, size/staleness,
  generation, filled/materialized runs, read-ahead, writable opens and clean baselines.
  `file_len == 0` suppresses ordinary eager PTEs even for exec. `contents_len()` uses rounded
  inode EOF. Faults install only filled runs in the leaf. Invalidated private copies can survive.
- `window` spans 32 pages starting up to 16 before target. Sequential or adjacent-to-filled
  reads double the prior length/run (32–512 pages), bounded by filled runs and EOF. Daemon I/O
  runs unlocked. Drop replies racing invalidation. `Fill::store` writes missing runs only.
  Reaching recorded EOF covers the full window. Confirmed early EOF covers returned bytes rounded
  up to pages (minimum one). Other short replies cover whole pages only. Backward short reads
  missing the target retry at `window_from(page)`. Forward partials continue to one page or EOF.
  Refill overlays pending shared changes. Acknowledged writeback advances baselines.
- `INVAL_INODE` expires attrs. Nonnegative offsets also revoke filled runs and executable aliases
  across mms, sync and mark cache/size stale. The next fill can discover growth beyond former EOF.
  Kernel misses record (Fill, page) in thread-local `WANTED` and return `FUSE_RETRY`. Dispatch
  drains `take_wanted`, fills and retries. Socket recvfrom/recvmsg/accept result copies and
  individual recvmmsg records retry locally after consuming data.
- Ordinary file VMAs retain a dup fd plus offset through close/split/fork/remap. Private reuse keys on
  host dev/inode and prefers a pinned store open over an unpinned loader fd. Store mappings pin
  their backing even for RO opens, which can force cloning/copy-up to copy bytes.
  `refresh_file_extent` stats the fd. For private backing copied to anon or cached/fork-shared,
  remap only the previously inaccessible tail, clearing snapshot/version and retaining prefix.
- Before truncate/ftruncate/O_TRUNC shrinks the host file, `file_truncated` matches host dev/inode.
  `clip_file_mappings` removes post-EOF translations and copy records, queues exec invalidation,
  marks dirty and the caller syncs each available mm. Busy borrows may be skipped. Failed shrink
  may leave a clipped extent. Files app truncation holds affected kernels through the
  host change. Clipping, `punch_tmpfs` and `invalidate_fill` use `unmap_or_clear_superpages` on demotion OOM.
  It clears partial superpages whole, expires watches and lets valid neighbours refault.

### Kernel access and pinned I/O

`UserSlice` is an unchecked address/byte count. `read`/`write` require equal host buffer length.
`for_each_page` fast-paths single-page translations and coalesces within backed VMA slices.
Fill/tracked pages take per-page callbacks. Anon reads follow borrowed owners, writes fill own
runs out to 2 MiB windows and break CoW pages individually. Copies can stop after a prefix.
`translate` tries the PTE, demand fill, then translation again without breaking CoW.

`pin_io` pins a prefix for unlocked regular-file I/O, up to 16 host spans per `PinnedIo`.
Source pins stop at borrowed pages. For a CoW-overlapping destination span, cap requested bytes at
64 KiB and settle the span rounded outward to page boundaries. Destination pins ensure anon entries and
hold per-region `io_write_pins` until drop. Fork copies private write-pinned backing.
Release/reclaim skip pinned discard. Permission and extent checks precede copy fallback for
Fill, tracked pages, foreign/GPU and reservations, so an inaccessible reservation can fault.

`read_cstr` and `read_cstr_into` translate pagewise, excluding NUL from the limit
(`ENAMETOOLONG`, `EFAULT` or `FUSE_RETRY`). The fixed-buffer form can return `Ok(None)` on
capacity. `read_force` ignores prot, admits tracked pages, follows loans, zero-reads reservations
and requests missing fills. Holes, vvar and inaccessible EOF stop it. `write_kernel` resolves
fill needs and validates the whole backed extent before changes, settles CoW, backs reservations
and maintains entries even for written `PROT_NONE` anon. Later allocation is fallible.
`write_force` also refuses holes/non-writable shared backing before writing, invalidates the
page-aligned code range and syncs. `mapped_above` tests the highest VMA end. `check_mapped`
requires coverage through rounded length.

### Regions, queries and core dumps

`regions()` returns `Region { start, end, prot, shared, mergeable, name, file, locked, may_write,
may_exec, dontdump, wipeonfork, dontfork, growsdown, sealed, droppable, accounted, noreserve }`
with optional `file` (offset, guest inode). `PR_SET_MEMORY_MERGE` treats nonzero as enabled, survives
fork/exec and marks private anon outside vDSO mergeable for smaps. Shared zero renders
`[anon_shmem:name]`, else `/dev/zero (deleted)` if may-write or `/dev/zero` otherwise. File/SysV/GPU
use stored names. Remaining precedence is vDSO, vvar, heap, stack, `[anon:name]`. Empty names
render a colon inside the brackets. Stack covers the initial-SP piece and contiguous grows-down
pieces below with matching prot and name. Text maps escape newlines in file paths.

`PROCMAP_QUERY` resolves the live task under opener credentials, then filters `regions()` for
covering or next matching permissions, sharing and file status. Shared anon qualifies as
file-backed. Procfs supplies identity/name. Optional offset-zero GNU build ID uses bounded
`read_force` even on `PROT_NONE`. `PAGEMAP_SCAN` uses the mm captured at open. `mapped_ranges`
skips holes, `pagemap` supplies up to 512 pages per sample. Procfs marks each sampled page
WRITTEN, filters categories, coalesces and copies up to 128 records per batch with resumable
`walk_end`. Residency and file bits come from `kernel/oom`.

`dump_regions` emits one descriptor per piece. A piece starting at the recorded nonzero vDSO
base gets a full payload regardless of exclusions.
Other foreign/dontdump pieces have zero payload. Shared uses ANON_SHARED for file-less, SysV
or memfd/deleted labels, else MAPPED_SHARED. ANON_PRIVATE selects written/logically faulted anon
and written/currently writable private files. MAPPED_PRIVATE includes other private files.
ELF_HEADERS selects a readable offset-zero private file's first page if backed or Fill size is
stale, subject to the writer checking ELF magic. Default `dump_filter` is `0x33`. Non-private-file,
non-Fill pieces are sparse. The writer checks residency for holes and fetches cold FUSE pages.
`dump_page` rejects reservations/unbacked extents, reads borrowed pages via a readable PTE,
otherwise reads backing directly, zero-padding a short tail.

### Open references and teardown

Main `exe_open` outlives segment unmap and is cloned at fork. Non-overlay interpreter file pieces
share an `interp_open` across splits/fork until last reference drop. When the last user leaves
an exec mm, `remove_user` releases its main and remaining interpreter opens under the BKL.
`Drop for Mm` deducts queued unmapped fills, withdraws code-group membership/claims, records
final group or private code sources, then releases CoW. It takes the MMU for deferred or immediate
drop before VMA and graveyard fields release backing.

## Dependencies (inbound / outbound)

### Inbound

`syscall/misc.rs` handles prctl, `syscall/proc.rs` transfers policy at exec, and `pseudo.rs`
implements procfs queries. Loader, task, signal and namespace code call layout/fault helpers.
File I/O, sockets and ptrace consume guest access. IPC/futex, coredump and OOM consume VMA state.

### Outbound

CoW settles loans, MMU updates entries and synchronizes runners, hostmem manages backing. HAL
provides host VM/file operations. Store/tmpfs/FUSE provide pins, quota and I/O. Loader/vDSO
supply image bytes. IPC reaps shm.

## Invariants and gotchas

- Publish write-eligible shared ranges before new or moved PTEs, even with W disabled. Flush
  tentative translations before rollback. Remove old PTEs before pruning membership. `deny_write`
  rebuilds the index.
- Release mm borrows before unlocked host/daemon work and retain owned backing. Shootdown flushes
  existing translations, quiesce excludes runners. Never dereference a reservation placeholder.
- Fork/RSS rely on entries for private anon contents, including permission-zero entries. Borrowed
  pages may reside with an owner. Resolve loans before writing or discarding another mm's contents.

## Confirmed bugs / technical debt

- File-less shared anon reports zero device/inode/offset. SysV lacks a pathname. Private
  /dev/zero loses file identity. The naming predicate excludes memfd and already-unlinked tmpfs.
- File growth or private anon without exclusive spare backing needs a new host piece and VMA
  slot. Siblings, loans, host advice or the graveyard can pin backing. Shared DONTUNMAP remnants
  require one piece per compatible run.
- A failed extension, remnant installation or syscall-side refill after a successful PTE move
  can leave the source relocated.

## Open questions

None.

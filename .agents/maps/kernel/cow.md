# kernel/cow Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/cow.md` for the paired decision history (decisions from before the split are D6, D10, D11, D19, D24, D25 and the fork/copy-on-write parts of D15, D16, D18, D20, D22, D31 and D39 in `.agents/decisions/kernel/mm.md`).
>
> Verified: 2026-11-22 (split out of the kernel/mm full mapping of 2026-11-10 and its later maintenance; the boundary was checked against the source at the split)
>
> Maintained: 2026-12-02 (targeted verification only since the full mapping; latest change: extent-based fork loans, pinned writes and partial recall or remap failure)

## Responsibilities

`kernel/cow` implements address-space `fork` and page-granular copy-on-write in the soft page
tables:

- `Mm::fork`: commit estimation (`commit_too_big`), `anon_vma_fork` identity assignment, per-VMA
  host backing selection and carving, and lending written private anonymous pages;
- the fork-family loan table (`Loans` / `Loan`) and per-address-space `lent`/`borrowed` extents
  (`Cow`);
- copy-on-write fault breaking (`cow_break`), owner-side recall (`recall_range`), borrower
  materialization (`materialize_range`), loan return and owner repossession (`return_loans`,
  `repossess`);
- the copy-on-write helpers called by VMA mutations and teardown (`cow_settle`,
  `cow_unmap`/`give_back`, `Cow::cow_ranges`/`cow_entries`/`write_around`, `discard_unlent`).

Root: in `core/kernel/src/mm.rs`, the `fork` section (`Mm::fork`, `commit_too_big`, `carve`,
`spare_below`) and the `Copy-on-write` section (`MmRef`, `Loan`, `LoanTable`, `Loans`, `Runs`,
`Borrowed`, `Cow`, and the CoW `impl Mm` methods except `shootdown`, which belongs to
`kernel/mmu`).

Outside the module: address-space layout, VMA syscalls, fault dispatch order and kernel-memory
access (`kernel/mm`); host memory allocation, `spare` pools, `Carved`, `FileMaps` and deferred
release (`kernel/hostmem`); page-table population, `shootdown`, `quiesce`, `sync` and code groups
(`kernel/mmu`); resident-memory accounting and `Mm::release` (`kernel/oom`); clone/fork process
orchestration (`kernel/process`); futex key selection (`kernel/futex`).

## Key types

- `Loans` shares a `LoanTable` across a fork family. Its `BTreeMap` keys `Loan` extents by host
  start. Each stores a byte length, optional owner and borrower guest bases (`first` inline,
  `others` in a vector). Changing participants splits only the affected interval. Adjacent loans
  with matching participants and contiguous offsets can rejoin.
- `Cow` indexes lent lengths and `Borrowed` extents by guest start, independently of the host
  splits. `borrowed_pages` counts 4 KiB pages. Adjacent borrows coalesce when their host ranges are
  contiguous in the same pinned `HostRegion`.
- `Runs` — coalesces consecutive pages into runs for PTE updates; a run never crosses a VMA.
- `MmRef` — weak self-handle (`me`) recorded in loans.
- `Vma::accounted` records the sticky guest commit charge. For private anonymous memory,
  `written` tracks potential contents in a host piece, `has_anon_vma` tracks the identity of the
  logical VMA, and `anon` distinguishes child identities when comparing adjacent pieces.

## Public entry points

- **Process creation** (`kernel/process`): `Mm::fork`.
- **Faults and writes** (`kernel/mm`, `kernel/futex`, task run loop): `Mm::cow_break`.
- **VMA mutations and teardown** (`kernel/mm`): `cow_settle` (mremap moves, `MADV_DONTNEED`,
  `write_kernel`, `write_force`), `cow_unmap` and `give_back` (munmap), `Cow::cow_ranges`, `cow_entries`
  and `write_around` (mprotect), `discard_unlent` and `return_loans` (`Drop for Mm`).

## Data flow / lifecycle

### fork

- The caller quiesces the parent (`kernel/mmu`), then `fork` checks commit unless
  `vm.overcommit_memory` is 1 (`commit_too_big`: counts `accounted` mappings the child inherits,
  combining adjacent pieces using `same_vma`, including their page offsets and fork identity; `ENOMEM` when one exceeds RAM plus swap; a limit of 0 disables it; mode 2's
  strict accounting is not emulated). After a successful fork the parent's TLB flush waits for its `sync`.
- The child keeps the parent's membarrier registrations (Linux copies `membarrier_state`) and
  `memops`; execve starts a fresh `Mm` without them. Fork copies the MDWE mask unless
  `PR_MDWE_NO_INHERIT` clears it in the child.
- Private writable mmap or mprotect sets `accounted` unless the mapping has `MAP_NORESERVE`.
  Removing write permission preserves the charge. Forced kernel writes alone do not charge it.
  Splits, moves, extensions, DONTUNMAP remnants and fork preserve the charge.
- Private anonymous entries normally prefill without write permission until a guest write fault,
  kernel write or write-population; when `/proc/self/pagemap` is readable, small (`<= 1 MiB`)
  non-growsdown writable pieces that inherit `has_anon_vma` or have no mergeable neighbours can
  prefill writable (`probe_writes`) and detect first stores lazily via pagemap (`was_written`).
  Fork freezes probing (`finish_write_probe`) before computing identities and lending. First writes
  mark the host piece written and propagate `has_anon_vma` across the logical VMA. Compatible pieces
  joining it inherit that identity. Read faults, read-population and permission grants do not create
  it. DONTNEED retains it.
- Fork gives each faulted logical VMA a fresh child `anon` shared across its pieces; the
  parent's identity stays unchanged. Untouched anonymous VMAs and wiped child VMAs start with
  zero identity. Private files retain the host private-page test (present without the file bit,
  or swapped; unreadable pagemap counts as yes).
- Per VMA (`MADV_DONTFORK` VMAs are skipped; the child keeps seals, `dontdump` and `wipeonfork`):
  - private tmpfs mappings get a fresh private view of the pinned file. Fork copies only pages
    already written privately. Clean pages keep following the backing file and its quota.
  - shared mappings and reservations keep the parent's region. A read-only private file outside
    tmpfs shares its region and sets `cow` on both sides only if the region has no host I/O write
    pin. A pinned private file takes the private-copy path.
  - non-growsdown, non-reserved, non-heap anonymous VMAs of at most 1 MB
    are carved (`carve`) from one `spare` region (`kernel/hostmem`);
  - the heap (the anonymous VMA at the page-aligned `brk_start`, at most 256 MB) gets a `spare`
    region of 256 MB; a growsdown anonymous VMA with reserved room below (`spare_below`) gets a
    `spare` region of room plus length; other private anonymous VMAs get new anonymous memory
    (`kernel/hostmem`);
  - written private anonymous VMAs normally lend their touched runs. An active host I/O write pin
    requires an eager copy into the child's own backing. `MADV_WIPEONFORK` leaves the child its own
    zeroed memory. Droppable VMAs retain their flag, lack a commit charge and stay unlocked.
    Never-written VMAs need no loan.
  - ordinary writable private file VMAs remap their pinned file and inherit only private pages,
    including same-value writes. For small (`<= 64 KiB`, `FORK_FILE_VIEW_MAX`) ordinary VMAs
    (excluding `Fill`, tmpfs and musl snapshots), the parent VMA keeps a single-slot `ForkFileView`
    (`kernel/hostmem`) to reuse a released child's discarded `MAP_PRIVATE` view instead of calling
    `map_file`, and regions `<= 64 KiB` without `v.pages` sample `appine_hal::private_pages` once
    during the `anon_vma_fork` pass and reuse that bitmap in `copy_private_file`. Larger regions
    use host pagemap where readable; otherwise guest write faults record detached host pages across
    VMA splits. The verified musl snapshot keeps its own contents.
    A `Fill` VMA maps its host file privately again and copies the
    pages read that differ from it, keeping the same fill (pages either side reads later reach
    both), and is never carved.

### Lending and copy-on-write

- Lending (`lend`): VMAs of at most 16 pages lend every page. Larger ones read the host
  `/proc/self/pagemap` only over 2 MB leaf windows that have entries or CoW pages
  (`touched_windows`, merged up to 1 GB); untouched pages are known zero and the child keeps its
  own. `LendingPlan` groups contiguous touched pages into runs. If pagemap is unreadable, every page
  in the windows is lent. Pages the parent itself
  borrowed are re-lent from their owner. Parent and child get read-only entries for the lent pages
  (fork skips PTE installation for `PROT_NONE` VMAs). Fork maps all child runs first, then
  downgrades newly lent parent runs. On allocation failure it restores the attempted parent runs,
  including a partially mapped run. The lending plan pins the borrowed host regions until the
  unpublished child drops.
- Borrower write (`cow_break`): only for a writable private anonymous VMA whose page is borrowed
  or lent. A borrowed page is copied into the VMA's own slot (`materialize_range`), re-mapped with the
  VMA prot, the borrower's threads are shot down (`kernel/mmu`), and the loan is returned.
  A write breaks one 4 KiB page. Multi-page materialization stages read-only copies at VMA and 2 MiB
  leaf boundaries. On failure it restores the borrowed mappings and flushes changed translations
  before discarding unpinned copies.
- Owner write, munmap, mremap move or `MADV_DONTNEED` of a lent page (`recall_range`): every borrower
  copies first (interrupting its guest threads), then the owner gets write permission back
  (`repossess`). If a borrower cannot remap its copy, recall restores the outstanding and
  unattempted loans. The owner repossesses the completed prefix. Range operations propagate the
  error before using that page.
- Borrower munmap (`cow_unmap`/`give_back`) returns borrowed pages without copying; borrower
  mremap and `MADV_DONTNEED` copy first (`cow_settle`).
- When the last borrower returns a page (`return_loans`), the owner's entries are restored at once
  (`repossess`), in runs that never cross VMAs, without a flush. If demotion fails, the next write
  fault can retry. An owner write fault counts as handled only when the page translates writable.
- Before mprotect grants access, `cow_entries` installs CoW pages at their owners' host addresses
  with the old non-writable permissions (zero when leaving `PROT_NONE`). An allocation failure
  leaves the VMA permissions intact. The range then gets its new non-writable permissions before
  `write_around` grants writes to the intervening pages. Eager fill preserves existing entries.
- `try_fault_in` restores a missing CoW entry on read or execute at the owner's host address.
  Writes require a CoW break. Anonymous leaf-window fills and read-population skip CoW slots
  when filling PTEs. Read-population touches borrowed contents in the owner’s host memory.
- `Mm::release` returns borrowed pages only after redirecting their entries and flushing stale
  translations. A failed remap retains the loan for a later release or address-space destruction.
- Futex keys of private memory are the address space's id and the address, so computing a key does
  not copy a borrowed page (writing the word, as PI locks, robust lists and `FUTEX_WAKE_OP` do,
  breaks CoW); see `kernel/futex` and `kernel/mm`.
- Kernel writes (`kernel/mm`): `Mm::write` breaks CoW per page; `write_kernel` and `write_force`
  settle CoW (`cow_settle`). No-BKL fast-path writes go through the CPU's `translate(WRITE)` and
  fall back to the BKL path on failure.
- Owner destruction (`Drop for Mm`, exit/exec): borrowed pages are returned. If it has lent pages,
  their loans become orphans held by the borrowers' `Arc<HostRegion>`, and every non-lent page of
  its written (`was_written`), unpinned private anonymous regions is discarded (`discard_unlent`). Lent or
  borrowed pages are never written in place, even by a sole orphan borrower.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/process`: `Mm::fork` during `clone` without `CLONE_VM`, after `kernel/mmu`'s `quiesce`;
  task run loop calls `cow_break` first on write faults.
- `kernel/mm`: VMA mutations and teardown (`cow_settle`, `cow_unmap`/`give_back`,
  `Cow::cow_ranges`/`cow_entries`/`write_around`, `discard_unlent`, `return_loans`), `Mm::write`
  (`cow_break`).
- `kernel/futex`: `cow_break` before writing private futex words (PI locks, robust lists,
  `FUTEX_WAKE_OP`).
- `kernel/oom`: reads `Cow` extents and `Loans` (map counts for smaps, `Usage` borrowed spans,
  `Mm::release` detaching borrowed pages and leaving lent ones).

### Outbound

- `kernel/mm`: `Mm` fields (`vmas`, `me`, `dirty`, `shared_maps`, layout/exec fields), `same_vma`,
  `insert_vma`, `copy_private_file`, `OVERCOMMIT_MEMORY`.
- `kernel/hostmem`: `HostRegion`, `ForkFileView`, `spare::anonymous`, `Carved`, `Mm::new_anonymous`,
  `discard_host`, `copy_nonzero_pages`.
- `kernel/mmu`: `Mmu::map_shared`, `Mmu::protect`, `Mmu::protect_shared`, `shootdown`,
  `touched_windows` (relying on page-table entries for non-zero pages).
- `appine_hal`: `ram_and_swap`, `page_size`, `touched_pages`, `has_private_pages`, `private_pages`.

## Invariants and gotchas

- Lent and borrowed pages are never writable in place. `Mm::translate` (`kernel/mm`) does not
  break CoW, so any kernel code that writes guest memory through it must handle CoW pages itself.
- Every private anonymous page with content has a page-table entry, except borrowed pages in a
  `PROT_NONE` VMA (which fork's window search adds from the CoW extents). `fork`'s lending relies on
  `kernel/mm` keeping this invariant across kernel writes, mlock, `MAP_POPULATE`, mremap and
  `PROT_NONE`.
- `Loans` and `Cow` use `Rc`/`RefCell` and are correct only under the BKL; checking builds assert
  no borrow is held across a BKL release.
- CoW never mutably borrows two address spaces at once: borrower-side loan returns run inside the
  borrower's own operation or drop, and owner-side `recall_range` only takes shared borrows of
  borrowers. `return_loans` therefore borrows the owner directly (`owner.borrow().repossess`) so a
  violation fails loudly instead of silently leaking a loan-less lent entry, and fork
  checks that existing host loans cover the entire re-lent interval.
- Host `mincore` reports pages swapped to zram as absent, which is why `fork`'s touched-page check
  reads `/proc/self/pagemap` instead.
- Fork publishes the loan table, both guest extent maps and the parent's flush requirement only after all
  lending runs succeed. Rollback covers newly lent pages exclusively, so earlier loans stay read-only.

## Open questions

None.

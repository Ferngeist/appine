# kernel/futex Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/futex.md` for the paired decision history (decisions from before the split are D26, D44 and the futex halves of D32, D33 and D37 in `.agents/decisions/kernel/process.md`).
>
> Verified: 2026-11-11 (split out of the kernel/process full mapping of 2026-11-10; the boundary was checked against the source at the split)
>
> Maintained: 2026-11-29 (targeted verification only since the full mapping; latest change: Linux 6.12 `futex_wake`, `futex_wait` and `futex_requeue`, with common `FUTEX2_VALID_MASK` and value checks for `futex_waitv`)

## Responsibilities

`kernel/futex` handles classic futexes and the Linux 6.12 futex2 syscalls:

- futex keys for private, shared anonymous and shared file memory;
- the futex syscall's commands, argument checks and wake counts, `FUTEX_WAKE_OP`, and the futex2
  wake, wait, requeue and vector-wait operations;
- PI locks without priority inheritance, and handing them on when their owner exits or calls
  execve;
- robust lists and `clear_child_tid` wakes at thread exit and execve;
- the one waiter queue shared by the BKL path and the fast path.

Root: `core/kernel/src/futex.rs`; in `syscall/misc.rs` the futex handlers (`futex`,
`futex_wake_op`, `futex_wait_inner`, `futex_lock_pi`, `futex_unlock_pi`, `futex_waitv`, `futex_wake`,
`futex_wait`, `futex_requeue`, `futex_key`) and
`set_robust_list`/`get_robust_list`; the futex call of `syscall/fast.rs`.

Outside the module: the BKL, the waiting primitives, restart blocks and the fast path's record and
deadline hand-over (`kernel/process`); thread exit and execve, which call the robust-list and PI
hand-overs (`kernel/process`, `kernel/exec`); translating guest addresses (`kernel/mm`) and
breaking copy-on-write (`kernel/cow`); counting unimplemented commands (`kernel/signal`).

## Key types

- `futex::Key` — `Private{mm, addr, shared}`, `Host(address)` or `File{dev, ino, offset}`;
  `Futexes` — 256 cache-line-aligned `Mutex<Vec<Entry>>` hash buckets keyed by `Key`, plus a
  lock-free `AtomicUsize` `pi_count` (letting `pi_owners_exited` return immediately when zero);
  each `Entry` holds `(id, key, bitset, event, slot: Arc<WaiterSlot>, Option<PiWaiter>)`;
  `WaiterSlot` tracks `woken` and current bucket index across requeues; `Enqueued` skips locking on
  `leave()` when `slot.is_woken()` (a wake racing it counts as a wake), and removes from its
  current bucket on timeout/signal/unwind.

## Public entry points

- **Syscalls**: `futex` (#98), `futex_waitv` (#449), `futex_wake` (#454), `futex_wait` (#455),
  `futex_requeue` (#456), and `set_robust_list`/`get_robust_list`. The fast path handles classic
  `futex` waits and wakes.
- **Kernel-internal**: `exit_robust_list` (thread exit and execve), `pi_owners_exited` (thread
  exit and execve), `Shared::futexes` (the lock and queue).

## Data flow / lifecycle

### Futexes

- Keys follow Linux's `get_futex_key`: private memory, and any memory for an operation with
  `FUTEX_PRIVATE_FLAG`, is keyed by the address space's id and the address (with whether the
  operation was shared, so private and shared operations never meet), whatever page is there now;
  without the flag, shared anonymous memory (shared mappings, SysV shm) uses its host address and
  a shared file mapping (even a read-only one) (device, inode, offset), so processes sharing them
  meet. Kernel wakes (robust list, `clear_child_tid`) are shared operations. An unaligned address
  is `EINVAL`, a shared operation on an unreadable page `EFAULT`. Waiters live in 256 hash-sharded
  buckets (`Shared::futexes`); multi-bucket operations (`requeue`, `wake_op`, `futex_waitv`) acquire
  distinct bucket locks in strictly ascending bucket-index order.
- Supported: WAIT, WAKE, REQUEUE, CMP_REQUEUE, WAKE_OP, WAIT_BITSET, WAKE_BITSET,
  LOCK_PI, LOCK_PI2, TRYLOCK_PI, UNLOCK_PI; WAIT_REQUEUE_PI, CMP_REQUEUE_PI and `FUTEX_FD` return
  `ENOSYS` (counted as unimplemented). As in 6.1's `sys_futex`/`do_futex`: the command is
  everything but `FUTEX_PRIVATE_FLAG` and `FUTEX_CLOCK_REALTIME`; the timeout of a command taking
  one is read and checked first (`EFAULT`, `EINVAL`), then `FUTEX_CLOCK_REALTIME` with anything but
  the absolute waits is `ENOSYS`; a zero bitset is `EINVAL`. Wake counts of WAKE, WAKE_BITSET and
  WAKE_OP stop after the first waiter, so 0 and negative counts wake one; REQUEUE and CMP_REQUEUE
  refuse negative counts and wake none for 0.
- WAKE_OP (`futex_wake_op`): the word at the second address must be writable (`EFAULT`; a page
  not written since fork or without an entry is made writable first) and is changed atomically
  (set, add, or, and-not, xor; `FUTEX_OP_OPARG_SHIFT` makes the argument a shift count; another
  operation `ENOSYS` before the change); up to the first count of waiters on the first address
  are woken and, when the old value compares as asked with the 12-bit argument (`EQ`, `NE`, `LT`,
  `LE`, `GT`, `GE`; another comparison `ENOSYS` after the change), up to the fourth argument's
  count on the second.
- Waiters compare the word and enqueue under the bucket lock, then wait on their event. A
  mismatch returns `EAGAIN` even with an expired deadline. A concurrent wake takes precedence
  over timeout or interruption. Classic timed waits save the deadline in a restart block.
- Linux 6.12 futex2 uses `FUTEX2_VALID_MASK = 0x83`. Only the U32 size is supported, optionally
  with `FUTEX2_PRIVATE`. Other sizes and unknown bits (including `FUTEX2_NUMA`) return `EINVAL`.
  Values and wake/wait bitsets must fit in a `u32`. The same keys and buckets serve classic,
  futex2 and vector waiters.
- `futex_wake` checks the nonzero bitset and resolves the key even for a zero count. Zero wakes
  nobody, a negative count wakes at most one, and a positive count wakes up to that many matches.
- `futex_wait` and `futex_waitv` accept absolute monotonic or realtime deadlines. A null timeout
  ignores the clock. For `futex_wait` the kernel checks flags and value widths before reading the
  timeout, then rejects a zero mask. Expiry returns `ETIMEDOUT`. Timed and untimed futex2 waits
  return `ERESTARTSYS` on interruption, allowing a signal handler with `SA_RESTART` to restart them.
- `futex_requeue` requires zero syscall flags, two valid vector entries with matching private
  flags, and nonnegative counts. With both buckets locked it compares the source value even for
  zero counts. A match wakes up to the first count and moves up to the second, preserving each
  moved waiter's bitset. The return value counts both, including moves to the same key.
- `futex_waitv` takes zero syscall flags and 1 to 128 entries. Each entry has its own private flag,
  a zero reserved field and a checked 32-bit value. The whole vector is validated before key
  lookup. The return value is the index of the first entry woken.
  `set_robust_list` takes only the 24-byte head.
- Wake removes up to n matching waiters in FIFO order and signals their events after the BKL is
  released (or at once on the fast path). The robust list and `clear_child_tid` at thread exit and
  execve also wake waiters (`clear_child_tid` only when the address space is shared with another
  process); a robust lock word on a copy-on-write page (not written since fork) or a page without
  an entry is made writable first (`cow_break`, `fault_in`), as Linux faults it in.
- PI locks (6.1's `futex_lock_pi`, `futex_unlock_pi`, without priority inheritance: the host
  schedules the threads; BKL path only): the word holds the owner's tid as its own pid namespace
  sees it. LOCK_PI takes a word with no owner (keeping `FUTEX_OWNER_DIED`, adding
  `FUTEX_WAITERS` while PI waiters are queued); the caller's own word is `EDEADLK`; otherwise it
  sets `FUTEX_WAITERS`, then needs the owner to exist (`ESRCH`), and TRYLOCK_PI gives up
  (`EAGAIN`) while a lock queues as a PI waiter until the word is handed to it. A signal restarts
  it (`ERESTARTNOINTR`); the deadline (absolute, `CLOCK_REALTIME` for LOCK_PI, `CLOCK_MONOTONIC`
  for LOCK_PI2 unless `FUTEX_CLOCK_REALTIME`) ends it with `ETIMEDOUT`. UNLOCK_PI needs the caller
  to own the word (`EPERM`) and hands it to the first PI waiter (its tid with `FUTEX_WAITERS`,
  `wake_futex_pi`) or clears it. Plain wakes and requeues leave PI waiters alone.
- When a thread exits (after it leaves the task table) or completes `release_mm` during `execve`
  (passing `released_tid = Some(tid)`), every PI lock with waiters whose owner no longer exists,
  is 0 after robust-list `OWNER_DIED` cleanup, or matches `released_tid` goes to its first waiter
  with `FUTEX_WAITERS` and `FUTEX_OWNER_DIED` (`exit_pi_state_list`, `fixup_pi_state_owner`), so a
  robust mutex reports `EOWNERDEAD`; a waiter whose word cannot be written then is skipped until a
  later exit or execve.
- Lock order is BKL then futex lock; the fast path takes only the futex lock, so BKL and fast paths
  share one queue without lost wakeups.
- On the fast path (the conditions and the deadline hand-over are `kernel/process`'s fast path),
  `FUTEX_PRIVATE_FLAG` operations skip the `shared_maps` check (their key is always `Key::Private`
  even in shared mappings), while non-private operations check `!in_shared_map`; a wait compares
  and enqueues under the futex lock and sleeps on its event; dequeued means woken, still queued
  after waking hands over to the BKL path.

## Dependencies (inbound / outbound)

### Inbound

- The syscall dispatcher and the fast path (`kernel/process`).
- Thread exit (`kernel/process`: robust list, `clear_child_tid`, `pi_owners_exited`) and execve
  (`kernel/exec`: robust list, `clear_child_tid`, `pi_owners_exited`).

### Outbound

- `kernel/process`: `Shared`'s futex lock and queue, wait events, restart blocks and the task
  table for PI owners; `kernel/time`: `Expiry` deadlines and clock-jump handling.
- `kernel/mm`: `futex_key`, `translate`; `kernel/cow`: `cow_break`; `kernel/mmu`: `fault_in`.
- `kernel/ns`: owner tids as their pid namespace sees them; `kernel/signal`: counting
  unimplemented commands (`stub`).

## Invariants and gotchas

- Lock order is BKL, then futex bucket locks in strictly ascending bucket-index order; never the
  reverse, and any move across buckets must update `WaiterSlot::bucket` while holding both locks.
- Every kernel write to a futex word (WAKE_OP, the PI commands, robust lists, PI hand-overs at
  exit) goes through `writable_word`, which breaks copy-on-write or faults the page in first,
  since a plain `translate` does neither.

## Confirmed bugs / technical debt

- **PI futexes are partial:** no priority is inherited (waiters are served first come, first
  served, and owners are not boosted); `FUTEX_WAIT_REQUEUE_PI` and `FUTEX_CMP_REQUEUE_PI` are
  `ENOSYS` (glibc since 2.25 and musl do not use them).

## Open questions

- None recorded.

## To verify

- None beyond the full mapping's: the Linux 6.1 comparisons here were checked from knowledge of the
  kernel, not against its source.

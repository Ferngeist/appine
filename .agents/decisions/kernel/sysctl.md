# /proc/sys sysctls (kernel/sysctl) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/sysctl"`
>
> Last distilled: 2026-12-02 (HEAD = 44857822)
>
> Decisions on kernel/sysctl made before it was split from kernel/procfs keep their `kernel/procfs` tags and live in `.agents/decisions/kernel/procfs.md`: D16, D22 and the sysctl parts of D8, D9, D15, D21, D25, D28 and D31.

## Active

### D1: /proc/sys sysctls have a dedicated module

- **What**: kernel/sysctl owns the `sys/*` portion of `STATIC`, `RECORDED`, `recorded`, `recorded_value`, `NET_CONF4`, `NET_CONF6`, `PseudoNode::{Static(b"sys/..."), NetConf, NetSysctl}`, `sysctl_kind`, `ns_root_owner` (D8) and the `/proc/sys` dispatch arms in `core/kernel/src/pseudo.rs`.
- **Why**: `/proc/sys` sysctl tables, permission rules, namespace scoping and recorded sysctls needed a boundary separate from general procfs views.
- **Tradeoffs**: Pre-split decisions remain in `.agents/decisions/kernel/procfs.md`, and section/variant ownership inside `pseudo.rs` lives in `.agents/MODULES.md`.
- **Watch out**: Changes touching `open_pseudo`, namespace-scoped regeneration, `netconf::SYSCTLS` or `RECORDED` keys require reading `kernel/sysctl` together with `kernel/procfs`, `kernel/files`, `kernel/netns` or the backing subsystem map.
- **Source**: e0719858, 3dbd72b8

### D2: Namespace-sensitive sysctls bind at file lookup

- **What**: Pin network, IPC, UTS or PID namespace files as appropriate, resolve directory children in the reader's namespace and apply user limit writes to the opener's user namespace.
- **Why**: An open fd must retain its target across setns while shared directories stay traversable.
- **Tradeoffs**: Node equality uses immutable namespace identity.
- **Watch out**: Static net directories must not pin the lookup-time namespace.
- **Source**: 2609ab43, 3a90a0ef, fa00c503, 014c5dfd

### D3: Bridge filtering has a namespace sysctl

- **What**: Expose bridge-nf-call-iptables with a default of one and normalize nonzero signed inputs to one.
- **Why**: Guest policy controls whether bridge traffic reaches filtering.
- **Tradeoffs**: The recorded switch represents a Boolean.
- **Watch out**: Preserve per-namespace state.
- **Source**: f7ddba97

### D4: Sysctl writes apply handler-specific offset rules

- **What**: Distinguish numeric, string and bitmap behavior, including replacement or merging of reserved port ranges and the unsigned and IPv6 exceptions.
- **Why**: A shared generic offset rule diverges on repeated writes.
- **Tradeoffs**: Handlers maintain separate parse and position conventions.
- **Watch out**: Do not overwrite a string on a nonzero offset.
- **Source**: 68130f74, 6fcaff37

### D5: pid_max and UTS sysctls affect allocation and poll observers

- **What**: Bound PID allocation by the configured limit and advance per-name event counters when hostname or domain name changes.
- **Why**: Storing the values alone leaves allocator and poll behavior inconsistent.
- **Tradeoffs**: Allocation must also respect the configured minimum.
- **Watch out**: Wake only the matching UTS observers.
- **Source**: 4e279fa9

### D6: The Linux 6.12 ABI exposes the legacy TIOCSTI switch

- **What**: `kernel.osrelease` reports `6.12.0-appine`, and the root-owned 0644 `dev.tty.legacy_tiocsti` switch defaults to zero and reads back as zero or one.
- **Why**: The switch lets guests enable legacy controlling-terminal input injection under the Linux 6.12 permission and parsing rules.
- **Tradeoffs**: The switch is kernel-wide and a write-open requires global effective UID zero.
- **Watch out**: Any nonzero signed 32-bit integer enables the switch, while invalid or out-of-range input returns `EINVAL`.
- **Source**: f4ad3cf3

### D7: vm.memfd_noexec follows the caller's active PID namespace

- **What**: Each read or write resolves the active PID namespace, whose effective scope is the maximum of its local `vm.memfd_noexec` setting and its ancestors' settings.
- **Why**: An inherited descriptor must observe the caller's current scope and enforce the effective parent scope as the lower bound for a local write.
- **Tradeoffs**: The root-owned 0644 leaf needs its own handler to recheck global effective UID zero and `CAP_SYS_ADMIN` in the PID namespace's owning user namespace on every write.
- **Watch out**: Offset zero accepts one base-zero integer from the effective parent scope through 2, while a nonzero-offset write skips parsing and stores the current effective scope locally.
- **Source**: c3903020

### D8: IPC sysctl permissions use the pinned namespace's mapped root

- **What**: `SysctlKind` distinguishes IPC from network and generic tables so IPC and mqueue stat and open checks use UID and GID zero mapped through the pinned IPC namespace's owning user namespace.
- **Why**: Linux 6.12 grants IPC table access using the mapped owner and group mode bits.
- **Tradeoffs**: A caller relying only on `CAP_SYS_RESOURCE` can receive `EACCES` when opening these files for writing.
- **Watch out**: Keep `kernel.tainted` within bits 0–18 for this ABI and omit `kernel.io_uring_disabled` and `kernel.io_uring_group` while the io_uring syscalls return `ENOSYS`.
- **Source**: 3dbd72b8

## Superseded

- ~~Pinning static network-sysctl directories to the namespace used at lookup~~ → replaced by **D2** in fa00c503 (2026-11-23)

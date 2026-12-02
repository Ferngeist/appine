# kernel/nft Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/nft.md` for the paired decision history (pre-split decisions D4, D5, D8–D11 and the nftables half of D13 stay in `.agents/decisions/kernel/netns.md`).
>
> Verified: 2026-12-02 (full refresh; 12 adversarial claims verified: 5 confirmed, 7 partial patched, 0 refuted)
>
> Maintained: 2026-12-02 (targeted verification only since the full mapping; latest change: batch dispatch, set-element and interval-end expiration, destroy events, and hairpin marks)

## Responsibilities

`core/kernel/src/nft.rs` owns per-namespace nftables transactions, queries, notifications and
rule evaluation on synthetic packets. Namespace and socket code select hooks and apply verdicts.

## Key types

- `Nft` owns generation, table handles, tables and named recent/hashlimit indexes. `Table` holds
  chains and sets. A `Chain` has ordered rules and an optional `Base` (hook, priority, type,
  policy, counter presence).
- `Rule` holds expression bytes, userdata, rates and xt bindings. `Set` keeps initial elements
  in insertion order and indexes dynamic members by key. Both use `SetElement` for wire
  attributes and an optional deadline. `DynamicElement` also holds expressions and rates.
- `Peer` supplies socket port ID, ACK options and process PID/name. `Events` stages `NftEvent`
  records. `HandleResult` separates replies from multicast `NftNote` records tagged if echoed.
- `Packet` carries guest addresses, namespace-original destination, ports, protocol, UID/GID,
  hook, mark, connection state and callbacks. `Iif` supplies ingress index, name and address.
  `Eval` holds headers, registers, verdict, jump target, mark, DNAT/reject and rate state.

## Public entry points

| Entry point | Contract |
| --- | --- |
| `handle_with_notes`, `handle` | One netfilter datagram. Return `HandleResult` or just its sender replies, respectively. |
| `Nft::has_nat`, `Nft::has_filter` | Check a hook for active NAT or filter/route chains across families. |
| `Nft::nat` | Return `Outcome::Accept`, `Drop`, `Reject(errno)` or `Dnat(address, optional_port)`. |
| `Nft::filter_with_mark`, `Nft::filter_prerouting` | Return verdict and mark. PREROUTING takes pre/post views and a DNAT indicator. Test-only `filter` discards the mark. |
| `Nft::tracks(v6)` | Detect rules implying connection tracking in the IP family. |
| `addr_type` | Recognize IPv4 and IPv6 multicast. Classify `0.0.0.0` and `255.255.255.255` as IPv4 broadcast. Use the caller's locality callback to classify remaining addresses as local or unicast. |

Sockets read `Nft::generation`. `is_empty` is test-only on `Nft`. Netlink uses
`SetElemDump::{is_empty, remaining_bytes, next_datagram}`.

## Data flow / lifecycle

### Datagram and batch boundaries

`handle_with_notes` walks aligned netlink messages up to the first invalid length. An empty prefix gives no reply.
`Cred::ns_capable(&ns.owner, cap::NET_ADMIN)` gates reads and writes.
On denial only the first message gets `EPERM`.
Only a leading `NFNL_MSG_BATCH_BEGIN` selects batch handling. Otherwise every message uses
standalone dispatch. A later begin or end with `NLM_F_REQUEST` gives `EINVAL`. Standalone
messages without `NLM_F_REQUEST` or with type below 16 are ignored.

| Batch stage | Behavior |
| --- | --- |
| Begin | `NFNL_MSG_BATCH_BEGIN` needs no `NLM_F_REQUEST`. A declared length below 16 ends framing before the begin is parsed. A parsed 16–19-byte begin or a subsystem ID ≥ `NFNL_SUBSYS_COUNT` (13) gives `EINVAL`. In-range IDs other than nftables (10) give `EOPNOTSUPP`. Absent/zero `NFNL_BATCH_GENID` skips validation. A mismatched nonzero ID gives `ERESTART` (85). Only the begin gets these errors. |
| Stage | Clone the ruleset. ACK begin if requested. Later operations see earlier staged changes. Inner operations require `NLM_F_REQUEST` and the nftables subsystem (`EINVAL`). Queue requested success ACKs and all errors, continuing after errors. |
| End | A request-flagged `NFNL_MSG_BATCH_END` stops processing regardless of `res_id`. Ignore trailing messages. ACK end only on a successful batch when requested. Missing `NLM_F_REQUEST` gives `EINVAL`. |
| Abort | Discard the copy and events on failure or missing end. Return accumulated ACKs/errors in order. A nested begin with `NLM_F_REQUEST` discards all batch replies. Without the flag it queues `EINVAL` and processing continues. |
| Commit | Clear batch IDs, retain referenced recent lists and prune dead weak hashlimit entries before replacing the published ruleset. An outgoing rule can hold the last strong reference during pruning and leave a stale weak entry immediately after publication. |

Generation starts at 1 and wraps past zero to 1. It advances once per commit containing an
event-producing `NEWTABLE` or any successful non-`NEWTABLE` operation. Empty batches and
unchanged table declarations alone preserve it. An empty flush, duplicate nonexclusive element
or missing destroy can advance it silently. If the boot generation changes across a netfilter
request on an initial-namespace socket, `forward_all` rechecks port forwarding.

### Object declarations and references

#### Tables and flushes

Except for the table flush below, batch operations check family before opcode dispatch.
Families outside inet (1), ip (2), arp (3), netdev (5), bridge (7) and ip6 (10) give
`EAFNOSUPPORT`. Supplied declaration names must contain 1–255 bytes. Table handles come
from a namespace counter. Chains, rules and sets share their table's counter.

- Creation accepts `TABLE_F_DORMANT` and `TABLE_F_PERSIST` (default zero). `TABLE_F_OWNER`
  and unknown bits give `EOPNOTSUPP`. Socket-close teardown is unimplemented. For an existing
  table, `NLM_F_EXCL` gives `EEXIST`, `NLM_F_REPLACE` gives `EOPNOTSUPP`. Omitted or
  identical flags have no effect. Updates may toggle `DORMANT` while retaining `PERSIST`.
  Changing persistence gives `EOPNOTSUPP`. Replies carry stored flags and creation-time
  userdata. `TABLE_USE` counts chains plus sets.
- `DELTABLE` and `DESTROYTABLE` call `Nft::flush` before family validation if family is zero
  **or** both name and handle are absent. Flush filters by optional name and family (zero means
  all), ignores handle, and succeeds on an empty match. Targeted deletion prefers name to
  handle. Only targeted deletion with `NLM_F_NONREC` rejects remaining chains or sets (`EBUSY`).
- Per table, emit all `DELRULE`, then `DELSET`, then `DELCHAIN`, then `DELTABLE` events.
  Clear rules and sets before encoding chain use, and chains before table use. Whole-set
  deletion emits a set event without individual element events.

#### Chains and rules

- Base chains require hook and signed priority. Default type `filter` accepts hooks 0–5,
  `route` OUTPUT (3), `nat` hooks 0, 1, 3 and 4. Unknown type gives `ENOENT`, incompatible
  hook `EOPNOTSUPP`. Base policy is drop (0) or accept (1, default), otherwise `EINVAL`.
  Regular chains reject policy with `EOPNOTSUPP`.
- Existing chains accept base policy and userdata updates. Redeclared hooks must match number,
  priority and supplied type (`EOPNOTSUPP`). Adding a hook to a regular chain gives `EEXIST`.
  `CHAIN_HANDLE` with a new `CHAIN_NAME` renames in place, rewriting immediate and live initial
  verdict-map references. Collision or exclusive redeclaration gives `EEXIST`, replacement
  `EOPNOTSUPP`.
- `CHAIN_USE` counts local rules and incoming references from immediate verdicts and live
  initial verdict-map elements. Incoming references prevent deletion (`EBUSY`). `NLM_F_NONREC` also rejects contained rules. Recursive
  deletion emits rule, orphaned anonymous-set, then chain deletions.
- `NEWRULE` finds a chain by name or batch ID. Insert before `RULE_POSITION` or at the head,
  after that handle or at the tail with `NLM_F_APPEND`. Replacement by handle requires
  `NLM_F_REPLACE`, preserves slot and handle, and emits `DELRULE` then `NEWRULE`, both with
  `NLM_F_APPEND`. Without a handle, `DELRULE` clears the selected chain or all table rules.
- `check_exprs` admits the 40 names below and strips nested flags. A missing expression
  name gives `EINVAL`, an unlisted name `ENOENT`.
  `lookup`/`dynset` resolve batch set ID first, then name, and store the name. Immediate and
  element jump/goto verdicts resolve same-table targets to names. Chain name takes precedence
  over ID. Omitting both gives `EINVAL`, an unresolved selector `ENOENT`, and a base target
  `EOPNOTSUPP`. Rule installation gives `EMLINK` if a bounded
  walk of immediate edges reaches the source. Element validation has no source-chain walk.

#### Sets and elements

- `NEWSET` requires 1–64 key bytes and retains flags without a whitelist. Valid redeclaration
  succeeds unchanged unless exclusive (`EEXIST`). It checks the supplied name's length once,
  before expanding the first `%d` to the lowest unused number.
  Rule replacement/deletion and chain deletion remove `NFT_SET_ANONYMOUS` sets unused by
  `lookup` or `dynset`. These references block explicit `DELSET` with `EBUSY`.
- `NEWSETELEM`, `DELSETELEM` and `DESTROYSETELEM` prefer a matching batch set ID to the
  set name. Live dynamic entries match by key, live initial entries by key and flags.
  Duplicate adds succeed unless exclusive (`EEXIST`). An expired key can be added again.
- Initial elements retain normalized wire attributes and validated verdicts. A set default
  timeout requires `NFT_SET_TIMEOUT` and a named set. An element uses its explicit timeout
  or inherits the set default. Zero timeout gives permanent membership. A paired interval end
  inherits its start's deadline and omits `NFTA_SET_ELEM_EXPIRATION` from dumps and events.
  An unpaired initial end stays permanent. Explicit timeout or expiration attributes on an
  interval end or a set without `NFT_SET_TIMEOUT` give `EINVAL`. With a nonzero timeout,
  an omitted or zero expiration uses the full timeout. Expiration with zero timeout gives `EOPNOTSUPP`.
  Expiration above the timeout or millisecond conversion overflow gives `ERANGE`.
- `DELSETELEM` fails the batch on an absent or expired key. `DESTROYSETELEM` succeeds for
  absent tables and sets and skips each absent or expired key. Each live removal stages
  one `DELSETELEM` event in request order. Without an element list both operations drain
  the stores, emitting live initial members first, then live dynamic members.
- `DESTROYTABLE` through `DESTROYSET` map to their corresponding deletes, suppressing
  `ENOENT` and truncating that request's events on this error. Other errors propagate.
  After family validation, `NEWOBJ` and `NEWFLOWTABLE` give `EOPNOTSUPP` and unhandled
  batch opcodes, including queries, give `EINVAL`.

### Queries and multipart delivery

Successful non-dumps append a requested `NLMSG_ERROR` ACK. Dumps omit it. Errors always
reply. Success ACKs and capped errors (`NETLINK_CAP_ACK`) include the request header. Other
errors include the full request. `NETLINK_EXT_ACK` can attach a bad-attribute offset.

| Request | Reply and selection |
| --- | --- |
| `GETGEN` | `NEWGEN` with full generation and requester's PID/name. Nft query records carry the low 16 generation bits in `res_id`. |
| `GETTABLE`, `GETCHAIN` | Exact family and table name, plus chain name for a single chain. Dumps filter only by family (zero means all). |
| `GETRULE` | A single get also needs chain name and rule handle and always omits `RULE_POSITION`. Dumps allow family, optional table and/or chain. Dump flags include `NLM_F_MULTI` and `NLM_F_APPEND`. Dumps include the predecessor's handle in `RULE_POSITION` when one exists. |
| `GETSET` | Exact family, table and set name for a single get. Dump by family and optional table. |
| `GETSETELEM` | Dumps require both table and set names in the exact requested family. Non-dump gives `EOPNOTSUPP`. |
| `GETOBJ`, `GETFLOWTABLE` | Empty dump or `ENOENT` on single get. |
| Other subsystems | `CTNETLINK` and `CTNETLINK_EXP` give empty dumps, otherwise `EOPNOTSUPP`. `nft_compat` looks up name and type (1 means target) in 52 xt entries and returns `min(requested revision, listed maximum)`. Missing fields give `EINVAL`, unknown pairing `ENOENT`. |

Ordinary `NetlinkItem::Dump` entries use `DumpMessages` to pack pre-encoded records up to
`min(max, 32768)` bytes per receive, taking at least one. `NLMSG_DONE` has its own section.
Base chains report zero byte/packet counters only when requested at creation.

`GETSETELEM` snapshots live initial elements followed by live dynamic members. For timed members
other than interval ends, it reports the remaining `NFTA_SET_ELEM_EXPIRATION` in milliseconds
when the dump starts.
`SetElemDump` holds these encoded elements for subsequent reads. Each multipart `NEWSETELEM`
packs whole elements up to `min(max, 3776)` bytes including fixed overhead and alignment. The first element is always emitted, even if oversized.
Peek preserves the cursor. Every dump, including an empty set's, ends with an empty
`NEWSETELEM` and 20-byte `NLMSG_DONE`, together if both fit `max`, separately otherwise.

### Echoes and monitor notifications

Object events retain mutation-time attributes, request sequence and echo bit. Commit sets
`res_id = generation & 0xffff` on all records. Only a nonempty event list gets a trailing
`NFT_MSG_NEWGEN` (family zero, full generation, caller PID/name, first nonzero event sequence
or begin sequence).

`NLM_F_ECHO` on an operation echoes its records. On begin or any staged event it also echoes
`NEWGEN`. End echo alone has no effect. Unicast echoes precede all batch ACKs. Netlink then
multicasts committed records to same-namespace `NFNLGRP_NFTABLES` (group 7) subscribers,
skipping the sender for each already echoed record. Abort discards echoes and notifications.

### Packet evaluation and hook selection

`base_chains` selects non-dormant ip/inet or ip6/inet chains by hook and type, in ascending
signed priority. Registers start fresh per base chain. NAT carries the mark between its
chains and stops at the first drop, reject or DNAT. Filters continue after accept and stop
on drop/reject. Only filters return the mark to the caller.

The evaluator builds 20/40-byte IPv4/IPv6 headers and a 20-byte TCP SYN or 8-byte UDP header.
On ordinary socket paths OUTPUT NAT supports IPv4 and native IPv6. Inter-namespace PREROUTING
NAT and path filters (OUTPUT, PREROUTING, INPUT, FORWARD) require IPv4 or IPv4-mapped addresses.
IPv4 bridge hooks depend on bridge netfilter. External forwarding probes can run initial
PREROUTING NAT for native IPv6, but skip filters for native IPv6 destinations.

OUTPUT starts with the socket mark. A first filter step in the sender retains the resulting
mark for local delivery. Each namespace crossing starts a new visit at zero, including
the return leg when the initial namespace DNATs a published port back to the sender.
PREROUTING passes its resulting mark to INPUT or FORWARD in the same visit. With PREROUTING DNAT, priorities below
`PRI_NAT_DST` (−100) see the pre-DNAT packet, the rest see the post-DNAT packet regardless
of the NAT chain priority. Without DNAT all see the post view. The packet separately supplies
the destination as it entered this namespace.

`run_chain` evaluates rules in order. Break resumes at the next rule. Jump pushes a return
slot, goto transfers without pushing. Return or fallthrough pops a slot or yields the original
base policy on an empty stack. A missing target or seventeenth outstanding jump drops. The
100,000-step countdown accepts on the last attempted rule before evaluating it, per base
chain. The 128-bit and 32-bit register views overlap. Writes pad to four bytes.

### Expression coverage

| Installation whitelist (40 names) | Packet-time behavior |
| --- | --- |
| `bitwise`, `cmp`, `ct`, `dynset`, `fib`, `immediate`, `limit`, `lookup`, `match`, `meta`, `nat`, `payload`, `queue`, `quota`, `range`, `redir`, `reject`, `target` | 18 with evaluation paths. |
| `connlimit`, `counter`, `dup`, `last`, `log`, `masq`, `notrack`, `objref` | Eight always continue without effect. |
| `byteorder`, `exthdr`, `flow_offload`, `fwd`, `hash`, `inner`, `numgen`, `osf`, `rt`, `socket`, `synproxy`, `tproxy`, `tunnel`, `xfrm` | Fourteen break the current rule. Synthetic packets have no inner header. |

- `immediate` loads data or verdict. `payload` reads network/transport header slices and
  breaks on a write. `cmp` compares bytes, `range` tests inclusive bounds with inversion,
  `bitwise` implements mask/XOR and word shifts.
- `meta` reads header length, EtherType, mark, iif/oif indices and names, nfproto, L4 protocol
  and host packet type. On OUTPUT, `meta skuid` and `meta skgid` read the calling task's
  effective UID and GID. Absent interfaces read as zero/empty. Only mark
  writes take effect. `fib` returns source or destination address type.
- `ct` reads supplied state, original direction and zero status/mark. Writes have no effect.
  NAT probes use NEW. Ordinary path filters see ESTABLISHED for UDP when the destination
  remains in the socket's 16-entry history of recorded receive peers.
  `lookup` tests live dynamic keys first, then live initial exact keys or intervals. `KEY_END` is
  inclusive. For endpoint pairs the greatest endpoint ≤ key decides membership. Lookup supports
  inversion, map data loads and verdicts (including jumps).
- Native `nat` takes DNAT minimum address/port registers. `redir` selects OUTPUT loopback
  or the matching-family ingress address, retaining the destination when ingress lacks one.
  Both can preserve the port. `reject` drops with an ICMP/ICMPv6/ICMPX or TCP-reset errno.
  `queue` drops.
- xt targets implement DNAT, REDIRECT, MARK (revision ≥1), ACCEPT, DROP and REJECT. Other
  well-formed targets continue. xt matches implement `comment`, masked `mark`, `owner`
  (UID/GID ranges and socket presence), `conntrack` (state and masked original destination
  independently invertible), `state`, `addrtype`, `tcp`/`udp` (ports, protocol, synthetic
  TCP flags), and the stateful matches below. Other matches break the rule.

### Stateful evaluation

- Native `limit` uses packet/byte token buckets with optional inversion. xt `limit` derives
  bucket cost and capacity from average interval and burst. `quota` charges header length
  from an initial consumed count before testing its threshold (invertible). Per-rule rates
  are indexed by expression position, shared across batch copies and reset on replacement.
- `dynset` adds, updates or deletes keys and can promote a live initial entry with its deadline.
  All rules naming the set share per-key `limit`/`quota` buckets or counts. Nested `counter` continues.
  A nonzero expression timeout overrides the set default (ms). UPDATE refreshes an existing
  deadline only when the expression or set supplies a nonzero effective timeout.
  Lookup and dump skip expired members. Capacity defaults to 65,535. Batches clone member
  collections and retain rate references. Packet-time changes produce no generation or events.
- xt `recent` revisions 0/1 share histories by namespace and list name. SET, CHECK, UPDATE
  and REMOVE use masked source/destination addresses, inversion and, as applicable, hit counts,
  time windows, TTL checks and reaping. Each list holds 100 addresses at most. First match
  sets the mask. Increasing timestamp capacity replaces the staged history but keeps the mask.
  Abort preserves live history. Committed removal of the last reference releases the list.
- xt `hashlimit` revisions 1–3 share by namespace, family and name. Rules own the table,
  the index holds weak references. The first live table selects address prefixes,
  ports, limits and packet/byte buckets or revision-3 rate windows. Each access checks the GC
  clock and collects through the last elapsed tick before enforcing capacity.
  A packet needing a new key at capacity drops. Unchanged rules retain buckets across commits.
- `tracks(v6)` scans ip or ip6 plus inet, including dormant tables. Native `ct`, `nat`,
  `masq`, `redir`, `connlimit`, `flow_offload`, `synproxy` and xt names DNAT, SNAT,
  MASQUERADE, REDIRECT, NETMAP, CONNMARK, CT, conntrack, state or connmark qualify. An empty
  NAT chain alone does not. Accepted TCP sockets may also have a saved original destination.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/netlink` dispatches via `NetlinkSocket::handle` and `KernelHost::netfilter` with
  socket namespace, credentials and peer metadata. It queues replies, drains dumps, broadcasts
  notes and compares generations in `netlink_send`.
- `kernel/netns` constructs packets and selects hooks on socket paths and forwarding probes.
  `kernel/net` applies translated endpoints and socket verdicts at connect/send, consults
  `tracks` for `SO_ORIGINAL_DST` and rechecks port forwarding via `forward_all`.

### Outbound

- `kernel/ns` provides `NetNs::nft` and its namespace owner. `kernel/cred` implements
  the scoped capability check.
- `kernel/netlink` supplies wire encoders, reply items and ordinary dump packing.
  `kernel/route` decodes attributes. Packet callbacks obtain address type and output
  interface from `kernel/netns`.

## Invariants and gotchas

- A success ACK can describe staged work later rolled back. Unicast echoes precede batch
  ACKs, while multicast to a subscribed sender can follow them.
- Chain/set IDs expire at commit. Stored references use names. Unbound anonymous sets can
  survive until a cleanup operation.
- Hook-presence checks skip dormant tables but can match another family. xt revision probes can
  advertise unimplemented matches.
- Forwarding probes run the same stateful evaluator as socket traffic.

## Confirmed bugs / technical debt

- Promoting a verdict-map element into dynamic storage takes its target outside the chain-use
  and rename scans. Cycle validation also omits verdict-map edges.
- On OUTPUT, `meta skuid` and `meta skgid` use the calling task's effective UID and GID.
  Rules can therefore match different credentials from those recorded at socket creation.
- Header-only packets exclude application payload from byte limits, quotas and `meta len`.
  Counters do not accumulate. POSTROUTING, INPUT NAT, ingress and arp/bridge/netdev tables
  have no executing path. SNAT and masquerade have no translation effect.

## Open questions

None.

## To verify

- Linux 6.1 behavior for targeted `DELTABLE | NLM_F_NONREC` on a nonempty table and
  for generation changes on successful no-op operations other than table updates.

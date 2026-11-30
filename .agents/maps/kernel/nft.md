# kernel/nft Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/nft.md` for the paired decision history (not yet created; pre-split decisions D4, D5, D8–D11 and the nftables half of D13 stay in `.agents/decisions/kernel/netns.md`).
>
> Verified: 2026-11-15 (split out of the kernel/netns full mapping of 2026-11-03; the boundary was checked against the source at the split)
>
> Maintained: 2026-11-30 (targeted verification only since the full mapping; latest change: persistent table flags, idempotent table updates and inner expression evaluation)

## Responsibilities

`kernel/nft` owns nftables rulesets, the `NETLINK_NETFILTER` control plane and synthetic-packet
expression evaluation. Root: `core/kernel/src/nft.rs`. Namespace translation, path construction,
hook selection and forwarding remain in `kernel/netns`; socket error handling stays in `kernel/net`,
and netlink transport in `kernel/netlink`.

## Key types

- `Nft` — generation and tables; `Table`, `Chain`/`Base` (hook, priority, type, policy), `Rule`
  (raw expression attributes), `Set` (key length, flags, raw elements).
- `nft::Packet` (fake IP/TCP/UDP packet built from the socket), `Iif`, `Outcome` (accept, drop,
  reject with errno, dnat), `Eval`; namespace-side packet construction is in `kernel/netns`.

## Public entry points

- `nft::handle` and `nft::handle_with_notes` (returning `HandleResult` with sender replies/echoes
  and `NFNLGRP_NFTABLES` multicast `NftNote`s) handle one netfilter datagram.
- `Nft::nat`, `Nft::filter_with_mark`, `Nft::filter_prerouting`, `PRI_NAT_DST`, `has_nat`,
  `has_filter` and `tracks` serve namespace and socket callers.

## Data flow / lifecycle

### nftables control plane

- Each namespace owns a ruleset. Every request, including queries, needs `CAP_NET_ADMIN` over
  the namespace owner. Each datagram can contain one batch. Messages after its end are ignored.
- `BATCH_BEGIN` accepts an absent `NLM_F_REQUEST`. A short header or subsystem ID at or above
  `NFNL_SUBSYS_COUNT` gives `EINVAL`, another in-range subsystem gives `EOPNOTSUPP`, and a
  mismatched nonzero `NFNL_BATCH_GENID` gives `ERESTART`. Only the begin gets the error.
  A valid begin queues a success ACK if it carries `NLM_F_ACK`.
- Operations run on a ruleset copy. Inner messages, including `BATCH_END`, require `NLM_F_REQUEST`
  or give `EINVAL`. A valid end gets its requested `NLM_F_ACK` only if all operations succeeded.
  A failed or incomplete batch returns accumulated ACKs and errors and discards staged changes.
  A nested `BATCH_BEGIN` silently discards the batch and its replies. A successful end commits
  the copy. A batch consisting only of unchanged NEWTABLE requests leaves the generation unchanged.
  Other successful nonempty batches advance it.
- Tables support the inet, ip, ip6, arp, bridge and netdev families. Creation accepts `DORMANT`
  and `PERSIST`. Updates can toggle `DORMANT`. Omitting flags preserves both bits without an
  event. Changing `PERSIST`, requesting `OWNER` or setting unknown bits gives `EOPNOTSUPP`.
  Dumps, echoes and notifications carry the stored flags.
- Chains (base chains with hook, priority, type filter/nat/route, policy; existing chains can
  change policy and userdata and be renamed by handle with `CHAIN_HANDLE` + new `CHAIN_NAME`,
  updating rule and verdict-map references and returning `EEXIST` on collision; `EBUSY` when
  referenced by rules or verdict-map elements), rules (raw
  expressions; position, append, replace — replacing preserves the rule's handle), sets and elements
  (key length 1..64, `%d` names, anonymous sets dropped when unused; `EBUSY` while referenced;
  verdict-map elements validate jump targets and count toward `CHAIN_USE`).
  Stateful objects and flowtables `EOPNOTSUPP`; `DESTROY*` maps to delete ignoring `ENOENT`.
  `DELTABLE`/`DESTROYTABLE` with family 0 or without a name and handle flush instead (Linux's
  `nft_flush`, what `nft flush ruleset` sends): every table of the family, of all families for 0,
  only those with the name when one is given; matching nothing succeeds. Other requests with
  family 0 are `EAFNOSUPPORT`. `DELTABLE` honours `NLM_F_NONREC` (`EBUSY` when the table still has
  chains or sets).
- The 40 recognized expressions include `inner`, which breaks the rule on synthetic packets
  without an inner header. Jump targets must exist and be regular chains. Loops give `EMLINK`.
  Set references are rewritten to names. Other expression arguments are retained as supplied.
- Queries outside batches: `GETGEN`, dumps of tables, chains, rules (filters by table and chain),
  sets and elements in 6.8's format, returned as resumable `NetlinkItem::Dump` entries packed on
  demand to the caller's receive buffer; `GETSETELEM` (`SetElemDump`) splits elements across
  bounded multipart `NFT_MSG_NEWSETELEM` messages (at most `min(max, 3776)` bytes per chunk)
  followed by the trailing empty `NFT_MSG_NEWSETELEM` and `NLMSG_DONE`; `nft_compat` revision
  queries; empty ctnetlink dumps. Committed batches stage `NLM_F_ECHO` unicast replies
  and `NFNLGRP_NFTABLES` (group 7) multicast notifications for every
  created, updated, replaced, deleted or flushed object (cascading `DELRULE` → `DELSET` →
  `DELCHAIN` → `DELTABLE` and anonymous set drops), followed by a trailing `NFT_MSG_NEWGEN` with
  `res_id = generation & 0xffff`. Requested echoes, including `NEWGEN`, precede all batch ACKs.
  Failed batches emit no echoes or notifications. Base-chain counters are 0.
- An initial-namespace commit re-evaluates port forwarding.

### Expression evaluation

- Expressions: `meta` (len, protocol, mark get/set, iif/oif and names, skuid/skgid on OUTPUT,
  nfproto, l4proto, pkttype), `payload`, `cmp`, `bitwise`, `lookup`, `immediate`, `ct` (state is
  NEW, or ESTABLISHED for UDP to a peer already heard from; others no match), `fib` (address type
  only), `nat` (DNAT, range minimum; SNAT no-op), `redir` (127.0.0.1/`::1` on OUTPUT, the input
  interface's address on PREROUTING), `reject`, `queue` (drop), `limit` (a token bucket per rule
  expression, packets or bytes, `over` inverting) and `quota` (bytes counted per rule expression,
  `over` inverting); a packet's length, for them as for `meta len`, is its headers only. `counter`,
  `log`, `notrack`, `objref`, `last`, `masq`, `connlimit`, `dup` always match without
  effect. xt targets DNAT, REDIRECT, MARK, ACCEPT, DROP, REJECT (others no-ops) and matches
  comment, mark, owner, conntrack (state and masked original destination address, independently
  invertible, using the destination before DNAT in the evaluating namespace), state, addrtype,
  tcp, udp, limit (the same bucket from avg and burst), hashlimit (revisions 1–3), and recent
  (named per-netns address histories with SET, CHECK, UPDATE, REMOVE, masks, expiry, hit counts,
  TTL checks and optional reaping). Unknown or
  unevaluable expressions break the rule. Jumps to missing chains or deeper than 16 drop; 100,000
  steps accept; chains end in their policy.
- Native `dynset` adds, updates and deletes set members during evaluation. Limits and quotas
  keep separate state for each key. Updates refresh timeouts, and lookups and element dumps see
  live dynamic members. xt hashlimit rules sharing a table name and family in one network namespace
  use the same keyed state for packet, byte or rate-window matching.
- `kernel/netns` builds packets and selects hooks at connect/sendto and forwarding probes;
  matching-family base chains run in priority order. `Outcome` returns accept, drop, reject
  with errno or DNAT to that caller. `tracks()` decides whether `SO_ORIGINAL_DST` answers.
- POSTROUTING (nat and filter), INPUT-hook nat and arp/bridge/netdev tables are never evaluated
  by the integration; SNAT and MASQUERADE have no effect.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/netlink` dispatches `NETLINK_NETFILTER` requests through `KernelHost`.
- `kernel/netns` constructs packets and chooses hooks; `kernel/net` queries NAT/conntrack presence.

### Outbound

- `kernel/ns` owns `NetNs` and its `nft` field; `kernel/cred` checks namespace capability.
- `kernel/netlink` provides message/attribute encoding.
- `kernel/netlink` compares the initial ruleset generation before/after requests and calls
  `kernel/net` to refresh `kernel/netns` forwarding when it changes.

## Invariants and gotchas

- A named recent list holds at most 100 addresses. Its first installed match chooses the mask.
  History survives unrelated and rejected batches; increasing timestamp capacity or committing
  removal of the last referencing rule clears it.
- Rulesets are per network namespace; requests, including queries, require `CAP_NET_ADMIN`.
- Evaluation uses synthetic headers, not host packets. Hook placement and verdict application
  must stay consistent with `kernel/netns`; changing either side requires reading both maps.

## Confirmed bugs / technical debt

- Byte limits and quotas count headers only.
- POSTROUTING, SNAT and MASQUERADE have no effect; unsupported expression effects are listed above.

## Open questions

None.

## To verify

- Linux 6.1's results for `NLM_F_NONREC` on `DELTABLE` and generation bumps for no-op operations
  other than table updates.

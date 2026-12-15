/*
 * Tier 1 grouped soft-TLB checks: coalesce multiple memory accesses sharing a base or affine
 * alias into one range check with up to GROUP_SLOTS interleaved active groups.
 */
#define _GNU_SOURCE
#include "dbt_internal.h"

#ifdef DBT_SUPPORTED

/* ---- A group of accesses sharing one TLB check ---- */

/*
 * Several accesses in the same block based on the same register (function prologues and
 * epilogues, several fields of a struct) share one check: the leader checks the range the whole
 * group covers, after which T2 = the host address for the base's value before the leader
 * executes, and members access [T2, #offset] directly. Between members there may only be
 * instructions that do not write the base (except adding or subtracting a constant, whose
 * accumulated offset is recorded) and conditional branches, and SP may only change by multiples
 * of 16 (the leader's alignment check then also holds for the members).
 *
 * Other accesses (of other groups, or ungrouped) and instructions that use T2 may sit between
 * members: the leader stores the host base in the cpu's dbt_groups[slot], and the members after
 * them reload it first. The slot's address is a constant and can be loaded early, so members'
 * accesses need not wait for a TLB lookup: in python's interpreter loop, accesses on the stack
 * frame and code object bases interleave, and previously not one of a dozen or so checks in a
 * block could be saved. Mappings do not change while a block executes (the TLB is only refilled),
 * so the host base stays valid until the base changes. At most GROUP_SLOTS groups at once.
 *
 * Across pages the refill routine handles both pages, and the check fails if the host addresses
 * are not contiguous. Members after a conditional branch do not necessarily execute, and the
 * covered range may also include pages they cannot access, so a failed check exits with
 * R_UNGROUP and Tier 0 executes the leader; the second failure of the same leader invalidates this
 * block, and on retranslation it is no longer grouped (ungroup).
 */


/* A member's access instruction: host address = Rn + off, with the Rn and Rt fields 0. Returns
 * false if the immediate does not fit */
static bool member_insn(const struct memop *m, int64_t off, uint32_t *out)
{
    unsigned sz = m->size;
    if (m->structure) { /* LD1–LD4/ST1–ST4 have no offset */
        *out = m->final;
        return off == 0;
    }
    if (m->pair) {
        if (off & ((1 << sz) - 1) || off < -64 * (1 << sz) || off > 63 * (1 << sz))
            return false;
        *out = m->final | ((uint32_t)(off >> sz) & 0x7f) << 15;
        return true;
    }
    uint32_t common = m->final & 0xc4c00000; /* size, V, opc */
    if (off >= 0 && !(off & ((1 << sz) - 1)) && off >> sz < 4096) { /* unsigned offset */
        *out = common | 0x39000000 | (uint32_t)(off >> sz) << 10;
        return true;
    }
    if (off >= -256 && off < 256) { /* LDUR/STUR */
        *out = common | 0x38000000 | ((uint32_t)off & 0x1ff) << 12;
        return true;
    }
    return false;
}

/* The register borrowed for the host address when the immediate does not fit: a stolen Rt uses T1
 * (T0 and T1 for a pair) */
static unsigned member_scratch(const struct xlate *x, const struct memop *m)
{
    return m->pair && !m->simd && is_stolen(m->rt) ? T1 : T0;
}

bool dbt_member_fits(const struct xlate *x, const struct memop *m, int64_t off)
{
    uint32_t insn = 0;
    if (member_insn(m, off, &insn))
        return true;
    return !(m->pair && !m->simd && is_stolen(m->rt) && is_stolen(m->rt2));
}


/* Stolen registers are replaced by T0, T1, T2 in turn (emit_operands): three of them use T2 */
static bool uses_t2(const struct xlate *x, uint32_t insn, const struct operands *o)
{
    unsigned stolen[3], nstolen = 0;
    for (unsigned i = 0; i < o->n; i++) {
        unsigned r = (insn >> o->pos[i]) & 31, k;
        if ((r == 31 && o->sp[i]) || !is_stolen(r))
            continue;
        for (k = 0; k < nstolen && stolen[k] != r; k++)
            ;
        if (k == nstolen && nstolen++ == 2)
            return true;
        stolen[k] = r;
    }
    return false;
}

/*
 * Advance affine alias tracking (bit r set in *alias_mask => register r equals leader's base +
 * alias_off[r], with bit 31 = SP) across a non-memory instruction. Returns 0 if the instruction
 * ends the group or leaves no live aliases, 1 if allowed without touching T2, or 2 if it uses T2.
 */
static int keeps_group_step(const struct xlate *x, unsigned j, uint32_t insn, uint32_t *alias_mask,
                            int64_t alias_off[32])
{
    if (x->trace) {
        switch (x->trace[j].kind) {
        case TRACE_STEP_INSN:
            break;
        case TRACE_STEP_BL:
        case TRACE_STEP_BLR_GUARD:
            *alias_mask &= ~(1u << 30);
            return *alias_mask != 0;
        default:
            return 1;
        }
    }
    unsigned top = FIELD(insn, 28, 25);
    struct operands o = {.n = 0};
    if ((top & 7) == 7) { /* SIMD&FP data processing: only general-register operands matter */
        struct native_desc nd;
        if (!appine_simd_dp_decode(insn, &nd))
            return 0;
        for (unsigned i = 0; i < nd.n; i++) {
            add_operand(&o, nd.gpr[i].pos, false);
            if (nd.gpr[i].store) {
                unsigned r = (insn >> nd.gpr[i].pos) & 31;
                if (r < 31)
                    *alias_mask &= ~(1u << r);
            }
        }
        return *alias_mask ? (uses_t2(x, insn, &o) ? 2 : 1) : 0;
    }
    if (top == 0x8 || top == 0x9 || top == 0x5 || top == 0xd) {
        if (FIELD(insn, 28, 24) == 0x10) { /* ADR/ADRP: a stolen Rd only uses T0 */
            unsigned rd = insn & 31;
            if (rd < 31)
                *alias_mask &= ~(1u << rd);
            return *alias_mask != 0;
        }
        if (!dbt_dp_operands(insn, &o))
            return 0;
        uint32_t op = insn & 0xff800000;
        unsigned rd = insn & 31;
        if (dbt_affine_addsub_imm(op, rd)) {
            unsigned src = FIELD(insn, 9, 5);
            if ((*alias_mask >> src) & 1) {
                alias_off[rd] = alias_off[src] + dbt_affine_addsub_delta(insn);
                *alias_mask |= 1u << rd;
            } else {
                *alias_mask &= ~(1u << rd);
            }
        } else if ((insn & 0xffe0ffe0) == 0xaa0003e0) { /* MOV Xd, Xm (ORR Xd, XZR, Xm; 31 = XZR) */
            unsigned rm = FIELD(insn, 20, 16);
            if (rd < 31) {
                if (rm < 31 && ((*alias_mask >> rm) & 1)) {
                    alias_off[rd] = alias_off[rm];
                    *alias_mask |= 1u << rd;
                } else {
                    *alias_mask &= ~(1u << rd);
                }
            }
        } else if (o.writes_rd && (rd < 31 || o.sp[0])) {
            *alias_mask &= ~(1u << rd);
        }
        return *alias_mask ? (uses_t2(x, insn, &o) ? 2 : 1) : 0;
    }
    if (dbt_is_mrs_tpidr_el0(insn)) { /* MRS Xt, TPIDR_EL0 */
        unsigned rt = insn & 31;
        if (rt < 31)
            *alias_mask &= ~(1u << rt);
        return *alias_mask != 0; /* uses at most T0 for stolen Rt, never T2 */
    }
    return dbt_is_nogpr_ctrl(insn);
}

/* Same as keeps_group_step, for register-offset (M_REG) groups with fixed (rn, rm, option, shift) */
static int keeps_group_reg(const struct xlate *x, unsigned j, uint32_t insn, unsigned rn,
                           unsigned rm, unsigned option, unsigned shift, int64_t *delta)
{
    if (x->trace) {
        switch (x->trace[j].kind) {
        case TRACE_STEP_INSN:
            break;
        case TRACE_STEP_BL:
        case TRACE_STEP_BLR_GUARD:
            return (rn != 30 && rm != 30) ? 1 : 0;
        default:
            return 1;
        }
    }
    unsigned top = FIELD(insn, 28, 25);
    struct operands o = {.n = 0};
    if ((top & 7) == 7) {
        struct native_desc nd;
        if (!appine_simd_dp_decode(insn, &nd))
            return 0;
        for (unsigned i = 0; i < nd.n; i++) {
            add_operand(&o, nd.gpr[i].pos, false);
            if (nd.gpr[i].store) {
                unsigned r = (insn >> nd.gpr[i].pos) & 31;
                if (r < 31 && (r == rn || r == rm))
                    return 0;
            }
        }
        return uses_t2(x, insn, &o) ? 2 : 1;
    }
    if (top == 0x8 || top == 0x9 || top == 0x5 || top == 0xd) {
        if (FIELD(insn, 28, 24) == 0x10) {
            unsigned rd = insn & 31;
            return (rd == 31 || (rd != rn && rd != rm)) ? 1 : 0;
        }
        if (!dbt_dp_operands(insn, &o))
            return 0;
        uint32_t op = insn & 0xff800000;
        unsigned rd = insn & 31;
        if (dbt_affine_addsub_imm(op, rd) && FIELD(insn, 9, 5) == rd) {
            int64_t imm = dbt_affine_addsub_delta(insn);
            if (rd == rn && rn != rm) {
                if (rn == 31 && (imm & 15))
                    return 0;
                *delta += imm;
                return uses_t2(x, insn, &o) ? 2 : 1;
            }
            if (rd == rm && rm != 31 && rn != rm && (option == 3 || option == 7)) {
                *delta += (int64_t)((uint64_t)imm << shift);
                return uses_t2(x, insn, &o) ? 2 : 1;
            }
        }
        if (o.writes_rd) {
            if (rn == 31 ? (rd == 31 && o.sp[0]) : rd == rn)
                return 0;
            if (rm < 31 && rd == rm)
                return 0;
        }
        return uses_t2(x, insn, &o) ? 2 : 1;
    }
    if (dbt_is_mrs_tpidr_el0(insn)) { /* MRS Xt, TPIDR_EL0 */
        unsigned rt = insn & 31;
        return (rt == 31 || (rt != rn && rt != rm)) ? 1 : 0;
    }
    return dbt_is_nogpr_ctrl(insn);
}

/* Advance compile-time constant tracking across a non-memory instruction for same-page
 * constant-address grouping. Returns 0 if the instruction ends the group, 1 if allowed without
 * touching T2, or 2 if it uses T2. */
static int keeps_group_const(const struct xlate *x, unsigned j, uint32_t insn, uint64_t pc,
                             uint32_t *konst, uint64_t kval[31])
{
    if (x->trace) {
        switch (x->trace[j].kind) {
        case TRACE_STEP_INSN:
            break;
        case TRACE_STEP_BL:
        case TRACE_STEP_BLR_GUARD:
            *konst &= ~(1u << 30);
            return 1;
        default:
            return 1;
        }
    }
    unsigned top = FIELD(insn, 28, 25);
    struct operands o = {.n = 0};
    if ((top & 7) == 7) {
        struct native_desc nd;
        if (!appine_simd_dp_decode(insn, &nd))
            return 0;
        for (unsigned i = 0; i < nd.n; i++) {
            add_operand(&o, nd.gpr[i].pos, false);
            if (nd.gpr[i].store) {
                unsigned r = (insn >> nd.gpr[i].pos) & 31;
                if (r < 31)
                    *konst &= ~(1u << r);
            }
        }
        return uses_t2(x, insn, &o) ? 2 : 1;
    }
    if (top == 0x8 || top == 0x9 || top == 0x5 || top == 0xd) {
        if (FIELD(insn, 28, 24) == 0x10) { /* ADR/ADRP */
            unsigned rd = insn & 31;
            if (rd < 31) {
                kval[rd] = dbt_decode_adr(insn, pc);
                *konst |= 1u << rd;
            }
            return 1;
        }
        if (!dbt_dp_operands(insn, &o))
            return 0;
        uint32_t op = insn & 0xff800000u;
        unsigned rd = insn & 31;
        if (dbt_is_addsub_imm64(op)) {
            if (rd < 31) {
                unsigned rn = FIELD(insn, 9, 5);
                if (rn < 31 && ((*konst >> rn) & 1)) {
                    kval[rd] = kval[rn] + (uint64_t)dbt_affine_addsub_delta(insn);
                    *konst |= 1u << rd;
                } else {
                    *konst &= ~(1u << rd);
                }
            }
        } else if ((insn & 0xffe0ffe0u) == 0xaa0003e0u) { /* MOV Xd, Xm */
            unsigned rm = FIELD(insn, 20, 16);
            if (rd < 31) {
                if (rm < 31 && ((*konst >> rm) & 1)) {
                    kval[rd] = kval[rm];
                    *konst |= 1u << rd;
                } else {
                    *konst &= ~(1u << rd);
                }
            }
        } else if (o.writes_rd && rd < 31) {
            *konst &= ~(1u << rd);
        }
        return uses_t2(x, insn, &o) ? 2 : 1;
    }
    if (dbt_is_mrs_tpidr_el0(insn)) {
        unsigned rt = insn & 31;
        if (rt < 31)
            *konst &= ~(1u << rt);
        return 1;
    }
    return dbt_is_nogpr_ctrl(insn);
}

/* Single-page compile-time constant guest address of `m`, or false if unknown or cross-page. */
static bool const_memop_addr(const struct memop *m, uint32_t konst, const uint64_t kval[31],
                             uint64_t *addr_out)
{
    uint64_t addr;
    if (m->mode == M_LITERAL) {
        addr = (uint64_t)m->imm;
    } else if (m->mode != M_REG && m->rn < 31 && ((konst >> m->rn) & 1)) {
        addr = kval[m->rn] + (uint64_t)dbt_member_start(m, 0);
    } else {
        return false;
    }
    unsigned bytes = memop_bytes(m);
    if (((addr ^ (addr + bytes - 1)) >> APPINE_PAGE_SHIFT) != 0)
        return false;
    *addr_out = addr;
    return true;
}

static void update_memop_konst(const struct memop *m, uint32_t *konst, uint64_t kval[31])
{
    if (m->mode == M_PRE || m->mode == M_POST) {
        if (m->wb_reg) {
            if (m->rn < 31)
                *konst &= ~(1u << m->rn);
        } else if (m->rn < 31 && ((*konst >> m->rn) & 1)) {
            kval[m->rn] += (uint64_t)m->imm;
        }
    }
    if (m->load && !m->simd) {
        if (m->rt < 31)
            *konst &= ~(1u << m->rt);
        if (m->pair && m->rt2 < 31)
            *konst &= ~(1u << m->rt2);
    }
}

/* Whether insn is an inline-translated LDAR, STLR or feature-gated LDAPR (clobbers T2 via its
 * own TLB check, writes only Rt when *is_load is true, and never modifies Rn). */
static bool is_group_safe_atomic(uint32_t insn, bool *is_load)
{
    if (dbt_is_ldar_stlr(insn)) {
        *is_load = BIT(insn, 22) != 0;
        return true;
    }
    if (dbt_is_ldapr(insn) && appine_has(APPINE_HWCAP_LRCPC)) {
        *is_load = true;
        return true;
    }
    return false;
}

/* Update affine aliases across a memory access (joined or skipped). */
static void update_memop_aliases(const struct memop *m, uint32_t *alias_mask, int64_t alias_off[32])
{
    if (m->mode == M_PRE || m->mode == M_POST) {
        if (m->wb_reg)
            *alias_mask &= ~(1u << m->rn);
        else if ((*alias_mask >> m->rn) & 1)
            alias_off[m->rn] += m->imm;
    }
    if (m->load && !m->simd) {
        if (m->rt < 31)
            *alias_mask &= ~(1u << m->rt);
        if (m->pair && m->rt2 < 31)
            *alias_mask &= ~(1u << m->rt2);
    }
}

/* Whether adding member `m` at `start` keeps the group within GROUP_SPAN and emit_add_const range. */
static bool span_fits(const struct xlate *x, const struct memop *m, int64_t start, int64_t nlo,
                      int64_t nhi)
{
    return nhi - nlo <= GROUP_SPAN && start > -GROUP_OFF_LIMIT && start < GROUP_OFF_LIMIT &&
           nlo > -GROUP_OFF_LIMIT && nlo < GROUP_OFF_LIMIT && dbt_member_fits(x, m, start);
}

struct reg_join_state {
    uint64_t seen[FWD_JOIN_WORDS];
    uint64_t bad[FWD_JOIN_WORDS];
    uint64_t clob[FWD_JOIN_WORDS];
    int64_t delta[MAX_FWD_JOINS];
};

static void reg_join_record(const struct xlate *x, unsigned target, unsigned scan_limit,
                            int64_t delta, bool clob, struct reg_join_state *st)
{
    if (!target || target >= scan_limit)
        return;
    int js = x->join_slot[target];
    if (js < 0)
        return;
    unsigned jsu = (unsigned)js;
    if (!block_bit_test(st->seen, jsu)) {
        block_bit_set(st->seen, jsu);
        st->delta[js] = delta;
        if (clob)
            block_bit_set(st->clob, jsu);
        else
            block_bit_clear(st->clob, jsu);
    } else {
        if (st->delta[js] != delta)
            block_bit_set(st->bad, jsu);
        if (clob)
            block_bit_set(st->clob, jsu);
    }
}

static bool reg_join_meet(const struct xlate *x, unsigned idx, bool *dead, int64_t *delta,
                          bool *clob, const struct reg_join_state *st)
{
    int js = x->join_slot[idx];
    bool has_edge = js >= 0 && block_bit_test(st->seen, (unsigned)js);
    bool edge_bad = has_edge && block_bit_test(st->bad, (unsigned)js);
    bool edge_clob = has_edge && block_bit_test(st->clob, (unsigned)js);
    if (*dead) {
        if (!has_edge || edge_bad)
            return false;
        *delta = st->delta[js];
        *clob = edge_clob;
        *dead = false;
    } else if (has_edge) {
        if (edge_bad || st->delta[js] != *delta)
            return false;
        *clob = *clob || edge_clob;
    }
    return true;
}

static uint32_t intersect_aliases(uint32_t mask_a, const int64_t off_a[32], uint32_t mask_b,
                                  const int64_t off_b[32])
{
    uint32_t common = mask_a & mask_b;
    for (uint32_t bits = common; bits; bits &= bits - 1) {
        unsigned r = (unsigned)__builtin_ctz(bits);
        if (off_a[r] != off_b[r])
            common &= ~(1u << r);
    }
    return common;
}

static void alias_join_record(const struct xlate *x, unsigned target, unsigned scan_limit,
                              uint32_t alias_mask, const int64_t alias_off[32], bool clob,
                              struct alias_join_state *st)
{
    if (!target || target >= scan_limit)
        return;
    int js = x->join_slot[target];
    if (js < 0)
        return;
    unsigned jsu = (unsigned)js;
    if (!block_bit_test(st->seen, jsu)) {
        block_bit_set(st->seen, jsu);
        st->mask[js] = alias_mask;
        if (clob)
            block_bit_set(st->clob, jsu);
        else
            block_bit_clear(st->clob, jsu);
        for (uint32_t bits = alias_mask; bits; bits &= bits - 1) {
            unsigned r = (unsigned)__builtin_ctz(bits);
            st->off[js][r] = alias_off[r];
        }
    } else {
        st->mask[js] = intersect_aliases(st->mask[js], st->off[js], alias_mask, alias_off);
        if (clob)
            block_bit_set(st->clob, jsu);
    }
}

static bool alias_join_meet(const struct xlate *x, unsigned idx, bool *dead, uint32_t *alias_mask,
                            int64_t alias_off[32], bool *clob, const struct alias_join_state *st)
{
    int js = x->join_slot[idx];
    bool has_edge = js >= 0 && block_bit_test(st->seen, (unsigned)js);
    bool edge_clob = has_edge && block_bit_test(st->clob, (unsigned)js);
    if (*dead) {
        if (!has_edge || !st->mask[js])
            return false;
        *alias_mask = st->mask[js];
        for (uint32_t bits = *alias_mask; bits; bits &= bits - 1) {
            unsigned r = (unsigned)__builtin_ctz(bits);
            alias_off[r] = st->off[js][r];
        }
        *clob = edge_clob;
        *dead = false;
    } else if (has_edge) {
        *alias_mask = intersect_aliases(*alias_mask, alias_off, st->mask[js], st->off[js]);
        if (!*alias_mask)
            return false;
        *clob = *clob || edge_clob;
    }
    return true;
}

/* When g->lo is non-zero and 16-byte aligned, anchoring the group's host base at host(base + g->lo)
 * is free at the leader (addr_reg already holds base + g->lo) and keeps mod-16 alignment intact.
 * Anchor when it reduces out-of-range member immediates (e.g. LDP offsets > 504 B) or eliminates
 * the leader's -g->lo subtraction for known-address groups without regressing member encoding. */
static void maybe_anchor_group(struct xlate *x, struct group *g)
{
    if (g->lo == 0 || (g->lo & 15) != 0)
        return;
    unsigned miss0 = 0, miss_lo = 0;
    for (unsigned k = 0; k < g->n; k++) {
        uint32_t insn = xlate_insn(x, g->idx[k]);
        uint64_t pc = xlate_pc(x, g->idx[k]);
        struct memop m;
        if (!(BIT(insn, 26) ? dbt_decode_simd_memop(insn, pc, &m)
                            : dbt_decode_memop(insn, pc, &m)))
            return;
        int64_t off0 = g->off[k];
        int64_t off1 = off0 - (int64_t)g->lo;
        if (!dbt_member_fits(x, &m, off1))
            return;
        uint32_t dummy = 0;
        if (!member_insn(&m, off0, &dummy))
            miss0++;
        if (!member_insn(&m, off1, &dummy))
            miss_lo++;
    }
    if (miss_lo < miss0 || (g->known && miss_lo <= miss0)) {
        g->anchor = g->lo;
        for (unsigned k = 0; k < g->n; k++)
            g->off[k] -= g->anchor;
    }
}

/* Starting from access `lead` (instruction x->idx of the block), look ahead for members with the
 * same (or affine-aliased) base, or matching M_REG (rn, rm, option, shift); if there is at least
 * one member, fill in this group in a free slot and return the slot's index, otherwise return -1 */
int dbt_plan_group(struct xlate *x, const struct memop *lead)
{
    unsigned scan_limit = x->has_fwd ? x->dom_end[x->idx] : x->limit;
    if (x->idx + 1 >= scan_limit)
        return -1;
    if (!x->trace && dbt_insn_is_terminator(xlate_insn(x, x->idx + 1)) &&
        !(x->has_fwd && (x->fwd_target[x->idx + 1] || is_dead_term_idx(x, x->idx + 1))))
        return -1;
    uint8_t used_slots = x->active_groups | (x->hoist ? x->hoist->slot_mask : 0);
    uint8_t free_slots = (uint8_t)~used_slots;
    if (!free_slots)
        return -1;
    int slot = __builtin_ctz(free_slots);
    struct group *g = &x->groups[slot];
    unsigned rn = lead->rn;
    uint64_t pc0 = xlate_pc(x, x->idx);
    g->n = g->next = 0;
    g->anchor = 0;
    g->spill = false;
    g->known = false;
    g->kval = 0;
    if (dbt_is_nogroup(x->d, pc0))
        return -1;

    uint64_t lead_addr = 0;
    if (const_memop_addr(lead, x->konst, x->kval, &lead_addr) && dbt_member_fits(x, lead, 0)) {
        uint64_t lead_page = lead_addr >> APPINE_PAGE_SHIFT;
        int64_t clo = 0, chi = (int64_t)memop_bytes(lead);
        bool cwrite = !lead->load;
        bool cclob = false;
        uint32_t konst = x->konst;
        uint64_t kval[31];
        memcpy(kval, x->kval, sizeof(kval));
        g->idx[0] = x->idx;
        g->off[0] = 0;
        g->n = 1;
        update_memop_konst(lead, &konst, kval);
        bool cdead = false;
        for (unsigned j = x->idx + 1; j < scan_limit && g->n < GROUP_MAX; j++) {
            if (x->has_fwd && is_join_idx(x, j)) {
                konst = 0;
                cclob = true;
                cdead = false;
            } else if (cdead) {
                break;
            }
            uint32_t insn = xlate_insn(x, j);
            if (x->has_fwd && (is_dead_term_idx(x, j) || is_folded_uncond_b(x, j, insn))) {
                cdead = true;
                continue;
            }
            uint64_t pc = xlate_pc(x, j);
            unsigned top = FIELD(insn, 28, 25);
            if (top != 0x4 && top != 0x6 && top != 0xc && top != 0xe) {
                int keep = keeps_group_const(x, j, insn, pc, &konst, kval);
                if (!keep)
                    break;
                cclob |= keep == 2;
                continue;
            }
            if (dbt_is_atomic(insn)) {
                bool is_load;
                if (!is_group_safe_atomic(insn, &is_load))
                    break;
                unsigned rt = insn & 31;
                if (is_load && rt < 31)
                    konst &= ~(1u << rt);
                cclob = true;
                continue;
            }
            struct memop m;
            if (!(BIT(insn, 26) ? dbt_decode_simd_memop(insn, pc, &m) : dbt_decode_memop(insn, pc, &m)))
                break;
            if (m.prefetch)
                continue;
            uint64_t addr = 0;
            bool can_join = !is_grouped_idx(x, j) && const_memop_addr(&m, konst, kval, &addr) &&
                            (addr >> APPINE_PAGE_SHIFT) == lead_page;
            int64_t start = 0, nlo = 0, nhi = 0;
            if (can_join) {
                start = (int64_t)(addr - lead_addr);
                int64_t end = start + (int64_t)memop_bytes(&m);
                nlo = start < clo ? start : clo;
                nhi = end > chi ? end : chi;
                can_join = span_fits(x, &m, start, nlo, nhi);
            }
            if (!can_join) {
                update_memop_konst(&m, &konst, kval);
                cclob = true;
                continue;
            }
            clo = nlo;
            chi = nhi;
            cwrite |= !m.load;
            g->idx[g->n] = j;
            g->off[g->n] = (int32_t)start;
            g->spill |= cclob;
            cclob = false;
            g->n++;
            update_memop_konst(&m, &konst, kval);
        }
        if (g->n >= 2) {
            g->next = g->n;
            g->lo = (int32_t)clo;
            g->bytes = (unsigned)(chi - clo);
            g->write = cwrite;
            g->known = true;
            g->kval = lead_addr;
            maybe_anchor_group(x, g);
            for (unsigned k = 1; k < g->n; k++)
                x->grouped_bits[g->idx[k] >> 6] |= UINT64_C(1) << (g->idx[k] & 63);
            return slot;
        }
        g->n = 0;
        g->anchor = 0;
        g->spill = false;
    }
    if (lead->mode == M_LITERAL)
        return -1;
    int64_t lo = dbt_member_start(lead, 0), hi = lo + memop_bytes(lead);
    bool write = !lead->load;
    if (!dbt_member_fits(x, lead, lo))
        return -1;
    g->idx[0] = x->idx;
    g->off[0] = (int32_t)lo;
    g->n = 1;
    bool clobbered = false; /* an instruction used T2 after the previous member */

    if (lead->mode == M_REG) {
        unsigned rm = lead->rm, opt = lead->option, sh = lead->shift;
        int64_t delta = 0;
        bool overwritten = lead->load && !lead->simd &&
                           ((rn < 31 && lead->rt == rn) || (rm < 31 && lead->rt == rm));
        struct reg_join_state jst;
        memset(jst.seen, 0, sizeof(jst.seen));
        memset(jst.bad, 0, sizeof(jst.bad));
        memset(jst.clob, 0, sizeof(jst.clob));
        bool mdead = false;
        for (unsigned j = x->idx + 1; !overwritten && j < scan_limit && g->n < GROUP_MAX; j++) {
            if (x->has_fwd && is_join_idx(x, j)) {
                if (!reg_join_meet(x, j, &mdead, &delta, &clobbered, &jst))
                    break;
            } else if (mdead) {
                break;
            }
            uint32_t insn = xlate_insn(x, j);
            if (x->has_fwd && is_dead_term_idx(x, j)) {
                mdead = true;
                continue;
            }
            if (is_folded_uncond_b(x, j, insn)) {
                reg_join_record(x, x->fwd_target[j], scan_limit, delta, clobbered, &jst);
                mdead = true;
                continue;
            }
            unsigned top = FIELD(insn, 28, 25);
            if (top != 0x4 && top != 0x6 && top != 0xc && top != 0xe) {
                int keep = keeps_group_reg(x, j, insn, rn, rm, opt, sh, &delta);
                if (!keep)
                    break;
                clobbered |= keep == 2;
                if (x->has_fwd)
                    reg_join_record(x, x->fwd_target[j], scan_limit, delta, clobbered, &jst);
                continue;
            }
            struct memop m;
            uint64_t pc = xlate_pc(x, j);
            if (dbt_is_atomic(insn)) {
                bool is_load;
                if (!is_group_safe_atomic(insn, &is_load))
                    break;
                unsigned rt = insn & 31;
                if (is_load && rt < 31 && (rt == rn || rt == rm))
                    break;
                clobbered = true;
                continue;
            }
            if (!(BIT(insn, 26) ? dbt_decode_simd_memop(insn, pc, &m) : dbt_decode_memop(insn, pc, &m)))
                break;
            if (m.prefetch)
                continue;
            if (is_grouped_idx(x, j) || m.mode != M_REG || m.rn != rn || m.rm != rm ||
                m.option != opt || m.shift != sh) {
                if (m.load && !m.simd &&
                    ((rn < 31 && (m.rt == rn || (m.pair && m.rt2 == rn))) ||
                     (rm < 31 && (m.rt == rm || (m.pair && m.rt2 == rm)))))
                    break;
                if ((m.mode == M_PRE || m.mode == M_POST) && (m.rn == rn || (rm < 31 && m.rn == rm)))
                    break;
                clobbered = true;
                continue;
            }
            int64_t start = delta, end = start + memop_bytes(&m);
            int64_t nlo = start < lo ? start : lo, nhi = end > hi ? end : hi;
            if (!span_fits(x, &m, start, nlo, nhi)) {
                if (m.load && !m.simd && ((rn < 31 && m.rt == rn) || (rm < 31 && m.rt == rm)))
                    break;
                clobbered = true;
                continue;
            }
            lo = nlo;
            hi = nhi;
            write |= !m.load;
            g->idx[g->n] = j;
            g->off[g->n] = (int32_t)start;
            g->spill |= clobbered;
            clobbered = false;
            g->n++;
            overwritten = m.load && !m.simd && ((rn < 31 && m.rt == rn) || (rm < 31 && m.rt == rm));
        }
    } else {
        uint32_t alias_mask = 1u << rn;
        int64_t alias_off[32];
        alias_off[rn] = 0;
        /* Seed with any block-local affine aliases already established before the leader */
        if (x->affine_valid) {
            unsigned root = ((x->affine_valid >> rn) & 1) ? x->affine_base[rn] : rn;
            int64_t lead_off = ((x->affine_valid >> rn) & 1) ? x->affine_off[rn] : 0;
            if (root != rn) {
                alias_mask |= 1u << root;
                alias_off[root] = -lead_off;
            }
            for (uint32_t bits = x->affine_valid; bits; bits &= bits - 1) {
                unsigned r = (unsigned)__builtin_ctz(bits);
                if (r != rn && x->affine_base[r] == root) {
                    alias_mask |= 1u << r;
                    alias_off[r] = x->affine_off[r] - lead_off;
                }
            }
        }
        update_memop_aliases(lead, &alias_mask, alias_off);
        struct alias_join_state *jst = &x->alias_jst;
        memset(jst->seen, 0, sizeof(jst->seen));
        memset(jst->clob, 0, sizeof(jst->clob));
        bool adead = false;
        for (unsigned j = x->idx + 1; alias_mask && j < scan_limit && g->n < GROUP_MAX; j++) {
            if (x->has_fwd && is_join_idx(x, j)) {
                if (!alias_join_meet(x, j, &adead, &alias_mask, alias_off, &clobbered, jst))
                    break;
            } else if (adead) {
                break;
            }
            uint32_t insn = xlate_insn(x, j);
            if (x->has_fwd && is_dead_term_idx(x, j)) {
                adead = true;
                continue;
            }
            if (is_folded_uncond_b(x, j, insn)) {
                alias_join_record(x, x->fwd_target[j], scan_limit, alias_mask, alias_off, clobbered,
                                  jst);
                adead = true;
                continue;
            }
            unsigned top = FIELD(insn, 28, 25);
            if (top != 0x4 && top != 0x6 && top != 0xc && top != 0xe) {
                int keep = keeps_group_step(x, j, insn, &alias_mask, alias_off);
                if (!keep)
                    break;
                clobbered |= keep == 2;
                if (x->has_fwd)
                    alias_join_record(x, x->fwd_target[j], scan_limit, alias_mask, alias_off,
                                      clobbered, jst);
                continue;
            }
            struct memop m;
            uint64_t pc = xlate_pc(x, j);
            if (dbt_is_atomic(insn)) {
                bool is_load;
                if (!is_group_safe_atomic(insn, &is_load))
                    break;
                unsigned rt = insn & 31;
                if (is_load && rt < 31)
                    alias_mask &= ~(1u << rt);
                if (!alias_mask)
                    break;
                clobbered = true;
                continue;
            }
            if (!(BIT(insn, 26) ? dbt_decode_simd_memop(insn, pc, &m) : dbt_decode_memop(insn, pc, &m)))
                break;
            if (m.prefetch) /* generates no code */
                continue;
            bool can_join = !is_grouped_idx(x, j) && m.mode != M_LITERAL && m.mode != M_REG &&
                            ((alias_mask >> m.rn) & 1) &&
                            (m.rn != 31 || (rn == 31 && (alias_off[31] & 15) == 0));
            int64_t start = 0, nlo = 0, nhi = 0;
            if (can_join) {
                start = dbt_member_start(&m, alias_off[m.rn]);
                int64_t end = start + memop_bytes(&m);
                nlo = start < lo ? start : lo;
                nhi = end > hi ? end : hi;
                can_join = span_fits(x, &m, start, nlo, nhi);
            }
            if (!can_join) {
                update_memop_aliases(&m, &alias_mask, alias_off);
                if (!alias_mask)
                    break;
                clobbered = true;
                continue;
            }
            lo = nlo;
            hi = nhi;
            write |= !m.load;
            g->idx[g->n] = j;
            g->off[g->n] = (int32_t)start;
            g->spill |= clobbered;
            clobbered = false;
            g->n++;
            update_memop_aliases(&m, &alias_mask, alias_off);
        }
    }
    if (g->n < 2) {
        g->n = 0;
        return -1;
    }
    g->next = g->n; /* starts only after the leader's check is emitted */
    g->lo = (int32_t)lo;
    g->bytes = (unsigned)(hi - lo);
    g->write = write;
    maybe_anchor_group(x, g);
    for (unsigned k = 1; k < g->n; k++)
        x->grouped_bits[g->idx[k] >> 6] |= UINT64_C(1) << (g->idx[k] & 63);
    return slot;
}

/* Whether emitting `m` at `off` needs T0 or T1 as scratch/stolen-operand temporaries, in which
 * case the group's host base must reside in T2 rather than T1 or T0. */
static bool member_uses_t0_t1(const struct xlate *x, const struct memop *m, int64_t off)
{
    uint32_t insn = 0;
    if (!member_insn(m, off, &insn))
        return true;
    if (!m->simd && !m->structure) {
        if (is_stolen(m->rt))
            return true;
        if (m->pair && is_stolen(m->rt2))
            return true;
    }
    if (m->mode == M_PRE || m->mode == M_POST) {
        if (m->rn != 31 && is_stolen(m->rn))
            return true;
        if (m->wb_reg && m->rm != 31 && is_stolen(m->rm))
            return true;
    }
    return false;
}

/* Acquire a host register ({T2, T1, T0}) holding dbt_groups[slot] for emitting `m` at `off`.
 * Reuses a live grp_reg[] hit without reloading; promotes T1/T0 to T2 via MOV if `m` needs T0/T1;
 * otherwise reloads from cpu->dbt_groups[slot] into a free or LRU temp. */
unsigned dbt_grp_acquire(struct xlate *x, int slot, const struct memop *m, int64_t off,
                         bool can_reload)
{
    bool need_t2 = member_uses_t0_t1(x, m, off);
    int hit = dbt_grp_find(x, slot);
    if (hit >= 0) {
        if (hit == 0 || !need_t2) {
            x->grp_used[hit] = ++x->grp_tick;
            return dbt_grp_host_reg(x, (unsigned)hit);
        }
        emit(x, enc_mov(T2, dbt_grp_host_reg(x, (unsigned)hit)));
        dbt_grp_set(x, 0, slot);
        return T2;
    }
    if (!can_reload)
        appine_guard_fail(); /* plan_group ensures nothing clobbered T2 when spill is false */
    unsigned pick = 0;
    if (!need_t2) {
        bool found = false;
        for (unsigned k = 0; k < 3; k++) {
            if (x->grp_reg[k] >= 0)
                continue;
            bool has_tmp = (k == 1 && x->tmp_guest[1] >= 0) || (k == 2 && x->tmp_guest[0] >= 0);
            if (!has_tmp) {
                pick = k;
                found = true;
                break;
            }
        }
        if (!found) {
            for (unsigned k = 0; k < 3; k++) {
                if (x->grp_reg[k] < 0) {
                    pick = k;
                    found = true;
                    break;
                }
            }
        }
        if (!found) {
            pick = 0;
            for (unsigned k = 1; k < 3; k++) {
                if ((int16_t)(x->grp_used[k] - x->grp_used[pick]) < 0)
                    pick = k;
            }
        }
    }
    unsigned dst = dbt_grp_host_reg(x, pick);
    size_t goff = offsetof(struct appine_cpu, dbt_groups) + 8 * (size_t)slot;
    emit(x, enc_ldr_x(dst, CTX, goff));
    dbt_grp_set(x, pick, slot);
    return dst;
}

/* A member's (including the leader's) access: host address = base_reg + off, then base writeback */
void dbt_emit_member(struct xlate *x, const struct memop *m, int64_t off, unsigned base_reg)
{
    unsigned rn = m->rn == 31 ? REG_SP : m->rn, addr = base_reg;
    bool s1 = !m->simd && is_stolen(m->rt), s2 = m->pair && !m->simd && is_stolen(m->rt2);
    uint32_t insn = 0;
    if (!member_insn(m, off, &insn)) {
        addr = member_scratch(x, m);
        emit_add_const(x, addr, base_reg, off);
        member_insn(m, 0, &insn);
    }
    if (m->structure) {
        emit(x, insn | addr << 5);
    } else if (!m->pair) {
        unsigned rt = s1 ? T1 : m->rt;
        if (s1 && !m->load) {
            if (addr != T0 && x->tmp_guest[0] == (int8_t)m->rt)
                rt = T0;
            else
                emit_load_guest_cached(x, T1, m->rt);
        }
        emit(x, insn | addr << 5 | rt);
        if (s1 && m->load)
            emit_store_guest_cached(x, T1, m->rt);
    } else {
        unsigned h1 = s1 ? T0 : m->rt, h2 = s2 ? T1 : m->rt2;
        if (!m->load) {
            if (s1)
                emit_load_guest_cached(x, T0, m->rt);
            if (s2)
                emit_load_guest_cached(x, T1, m->rt2);
        }
        emit(x, insn | h2 << 10 | addr << 5 | h1);
        if (m->load) {
            if (s1)
                emit_store_guest_cached(x, T0, m->rt);
            if (s2)
                emit_store_guest_cached(x, T1, m->rt2);
        }
    }
    if (m->mode == M_PRE || m->mode == M_POST) {
        unsigned dst = rn == REG_SP ? SP_HOST : is_stolen(rn) ? T0 : rn;
        if (m->wb_reg) {
            unsigned inc = m->rm;
            if (is_stolen(inc)) {
                emit_load_guest_cached(x, T1, inc);
                inc = T1;
            }
            if (dst == T0)
                emit_load_guest_cached(x, T0, rn);
            emit(x, enc_add_lsl(dst, dst, inc, 0));
            if (dst == T0)
                dbt_tmp_kill(x, T0);
        } else {
            if (dst == T0)
                emit_load_guest_cached(x, T0, rn);
            emit_add_const(x, dst, dst, m->imm);
        }
        if (dst == T0)
            emit_store_guest_cached(x, T0, rn);
        if (rn == REG_SP)
            dbt_sp_moved(x, m->wb_reg ? 1 : m->imm);
    }
    x->st->insns_memory++;
}

/* The leader: check the range the whole group covers, T2 = the base's host address (stored in
 * the slot when some member reloads it), then do the leader's own access */
void dbt_emit_group(struct xlate *x, const struct memop *lead, uint64_t pc, int slot)
{
    struct group *g = &x->groups[slot];
    if (g->known) {
        uint64_t addr = g->kval + (uint64_t)(int64_t)g->lo;
        unsigned addr_reg = T0;
        if (lead->mode != M_LITERAL && lead->rn < 31 && !is_stolen(lead->rn)) {
            int64_t delta = dbt_member_start(lead, 0) + (int64_t)g->lo;
            if (delta == 0)
                addr_reg = lead->rn;
            else if (delta > -GROUP_OFF_LIMIT && delta < GROUP_OFF_LIMIT)
                emit_add_const(x, T0, lead->rn, delta);
            else
                emit_mov_const(x, T0, addr);
        } else {
            emit_mov_const(x, T0, addr);
        }
        dbt_emit_tlb_check_known_reg(x, pc, addr_reg, addr, g->bytes, g->write, R_UNGROUP);
        emit(x, enc_add_lsl(T2, T2, addr_reg, 0));
        emit_add_const(x, T2, T2, (int64_t)g->anchor - (int64_t)g->lo);
    } else {
        unsigned rn = lead->rn == 31 ? REG_SP : lead->rn;
        if (rn == REG_SP)
            dbt_emit_sp_check(x, pc);
        bool base_in_t0 = false;
        unsigned base = rn == REG_SP ? SP_HOST : rn;
        if (rn != REG_SP && is_stolen(rn)) {
            emit_load_guest_cached(x, T0, rn);
            base = T0;
            base_in_t0 = true;
        }
        if (lead->mode == M_REG) {
            unsigned idx = lead->rm;
            if (idx != 31 && is_stolen(idx)) {
                emit_load_guest_cached(x, T1, idx);
                idx = T1;
            }
            emit(x, enc_add_ext(T0, base, idx, lead->option, lead->shift));
            dbt_tmp_kill(x, T0);
            base = T0;
            base_in_t0 = true;
        }
        bool in_granule = rn == REG_SP && lead->mode != M_REG && (g->lo & 15) + g->bytes <= 16;
        uint64_t addr;
        unsigned addr_reg = T0;
        if (lead->mode != M_REG && dbt_known_address(x, rn, g->lo, g->bytes, &addr)) {
            if (g->lo == 0 && !base_in_t0)
                addr_reg = base;
            else
                emit_add_const(x, T0, base, g->lo);
            dbt_emit_tlb_check_known_reg(x, pc, addr_reg, addr, g->bytes, g->write, R_UNGROUP);
        } else {
            bool last_ready =
                dbt_emit_address_imm_reg(x, base, g->lo, g->bytes, in_granule, &addr_reg);
            dbt_emit_tlb_check_reg(x, pc, addr_reg, g->bytes, g->write, in_granule, last_ready,
                                   R_UNGROUP);
        }
        if (g->anchor != 0) {
            /* g->anchor == g->lo != 0, so addr_reg is T0 = base + g->lo (preserved across refill). */
            emit(x, enc_add_lsl(T2, T2, addr_reg, 0));
        } else if (base_in_t0) {
            /* T0 now holds base + g->lo (preserved across refill), so subtract g->lo to recover
             * host(base) for members. */
            emit(x, enc_add_lsl(T2, T2, T0, 0));
            emit_add_const(x, T2, T2, -g->lo);
        } else {
            emit(x, enc_add_lsl(T2, T2, base, 0));
        }
    }
    if (g->spill)
        emit(x, enc_str_x(T2, CTX, offsetof(struct appine_cpu, dbt_groups) + 8 * (size_t)slot));
    dbt_grp_set(x, 0, slot);
    x->active_groups |= (uint8_t)(1u << slot);
    g->next = 1;
    dbt_emit_member(x, lead, g->off[0], T2);
}


#endif /* DBT_SUPPORTED */

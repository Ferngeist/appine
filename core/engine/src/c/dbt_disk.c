/* Persistent clean translation templates. Disk records can begin at any alignment. */
#define _GNU_SOURCE
#include "dbt_internal.h"

void appine_dbt_buf_free(void *buf)
{
    free(buf);
}

#ifdef DBT_SUPPORTED

_Static_assert(__BYTE_ORDER__ == __ORDER_LITTLE_ENDIAN__, "Tier 1 requires little-endian AArch64");
#define APPINE_DBT_DISK_MAX_ENTRIES KEEP_MAX_BLOCKS

struct disk_header {
    char magic[8];
    uint32_t version, header_size, regs, flags;
    uint64_t fp[4];
    struct appine_dbt_source source;
    uint32_t entries, payload;
    uint64_t checksum;
};

struct record {
    uint64_t pc;
    uint32_t nguest, nhost, nrelocs, nlinks;
    uint32_t copied, remapped, memory, fallback, grouped, fast_loops;
};

_Static_assert(sizeof(struct disk_header) == 128 && offsetof(struct disk_header, checksum) == 120,
               "disk header layout");
_Static_assert(sizeof(struct record) == 48, "disk record layout");

static uint64_t read64(const void *p)
{
    uint64_t v;
    memcpy(&v, p, sizeof(v));
    return v;
}

static uint32_t read32(const void *p)
{
    uint32_t v;
    memcpy(&v, p, sizeof(v));
    return v;
}

static uint64_t rotate(uint64_t x, unsigned n)
{
    return (x << n) | (x >> (64 - n));
}

#define PRIME1 UINT64_C(11400714785074694791)
#define PRIME2 UINT64_C(14029467366897019727)
#define PRIME3 UINT64_C(1609587929392839161)
#define PRIME4 UINT64_C(9650029242287828579)
#define PRIME5 UINT64_C(2870177450012600261)

static uint64_t round64(uint64_t acc, uint64_t x)
{
    return rotate(acc + x * PRIME2, 31) * PRIME1;
}

/* XXH64 with seed zero over header[0..120) followed by the payload. Only one stripe
 * straddles the checksum field. */
static uint64_t checksum(const uint8_t *buf, size_t len)
{
    uint64_t lane[] = {PRIME1 + PRIME2, PRIME2, 0, 0 - PRIME1};
    size_t bytes = len - 8, i = 0;
    for (; i + 32 <= bytes; i += 32)
        for (size_t k = 0; k < 4; k++) {
            size_t off = i + 8 * k;
            lane[k] = round64(lane[k], read64(buf + off + (off >= 120 ? 8 : 0)));
        }
    uint64_t h = rotate(lane[0], 1) + rotate(lane[1], 7) + rotate(lane[2], 12) + rotate(lane[3], 18);
    for (unsigned k = 0; k < 4; k++)
        h = (h ^ round64(0, lane[k])) * PRIME1 + PRIME4;
    h += bytes;
    for (; i + 8 <= bytes; i += 8)
        h = rotate(h ^ round64(0, read64(buf + i + (i >= 120 ? 8 : 0))), 27) * PRIME1 + PRIME4;
    if (i + 4 <= bytes) {
        h = rotate(h ^ ((uint64_t)read32(buf + i + (i >= 120 ? 8 : 0)) * PRIME1), 23) * PRIME2 + PRIME3;
        i += 4;
    }
    for (; i < bytes; i++)
        h = rotate(h ^ (buf[i + (i >= 120 ? 8 : 0)] * PRIME5), 11) * PRIME1;
    h = (h ^ (h >> 33)) * PRIME2;
    h = (h ^ (h >> 29)) * PRIME3;
    return h ^ (h >> 32);
}

static bool valid_regs(enum appine_dbt_regs regs)
{
    return regs == APPINE_DBT_REGS_DEFAULT || regs == APPINE_DBT_REGS_GO;
}

void appine_dbt_cache_fingerprint(enum appine_dbt_regs regs, uint64_t out[4])
{
    memset(out, 0, 4 * sizeof(*out));
    if (!valid_regs(regs))
        return;
    const struct regs *r = &dbt_reg_sets[regs];
#define OFF(field) offsetof(struct appine_cpu, field)
    const uint64_t abi[] = {
        sizeof(struct appine_cpu), OFF(x), OFF(sp), OFF(pc), OFF(nzcv), OFF(fpcr), OFF(fpsr),
        OFF(tpidr_el0), OFF(pending), OFF(excl_size), OFF(dbt_fp_loaded), OFF(nwatch),
        OFF(dbt_jump_cache), OFF(dbt_rs), OFF(ivau_page), OFF(dbt_groups), OFF(tlb), OFF(stlb), OFF(dit),
        JC_OFF, JC_BITS, RS_SHIFT, APPINE_TLB_ENTRIES, APPINE_STLB_ENTRIES, MAX_BLOCK_INSNS,
        MAX_BLOCK_WORDS, ENTRY_CHECK_WORDS, TO_COUNT, GROUP_SPAN, GROUP_SLOTS, appine_guest_hwcap(),
        appine_guest_hwcap2(), appine_guest_midr(), appine_fpcr_write_mask(), appine_native_available(),
        regs, r->ctx, r->t0, r->t1, r->t2, r->sp,
    };
#undef OFF
    out[0] = APPINE_DBT_BUILD_FP_LO;
    out[1] = APPINE_DBT_BUILD_FP_HI;
    out[2] = PRIME1;
    out[3] = PRIME2;
    for (size_t i = 0; i < sizeof(abi) / sizeof(*abi); i++) {
        out[2] = round64(out[2], abi[i]);
        out[3] = round64(out[3], abi[i] ^ out[2]);
    }
}

static enum appine_dbt_regs regs_of(const struct appine_dbt *d)
{
    return (enum appine_dbt_regs)(d->r - dbt_reg_sets);
}

size_t appine_dbt_block_count(const struct appine_dbt *d)
{
    pthread_mutex_t *lock = (pthread_mutex_t *)&d->lock;
    pthread_mutex_lock(lock);
    size_t n = d->table_count - d->blocks_dead;
    pthread_mutex_unlock(lock);
    return n;
}

static bool valid_source(const struct appine_dbt_source *s)
{
    return s && s->start && s->len && !((s->start | s->len) & PAGE_MASK) &&
           s->start < (UINT64_C(1) << 48) && s->len <= (UINT64_C(1) << 48) - s->start;
}

static bool contains(const struct appine_dbt_source *s, uint64_t pc, uint32_t n)
{
    return pc >= s->start && pc < s->start + s->len && 4ull * n <= s->start + s->len - pc;
}

static size_t words_bytes(const struct record *e)
{
    return 4u * (e->nguest + e->nhost + e->nrelocs + 4u * e->nlinks);
}

static bool valid_entry(const struct record *e, const uint8_t *words, size_t available,
                        const struct appine_dbt_source *s, const struct regs *r)
{
    if ((e->pc & 3) || !e->nguest || e->nguest > MAX_BLOCK_INSNS || !contains(s, e->pc, e->nguest) ||
        e->nhost < ENTRY_CHECK_WORDS + 1 || e->nhost > MAX_BLOCK_WORDS ||
        e->nrelocs > MAX_RELOCS || e->nlinks > MAX_LINKS || words_bytes(e) > available ||
        e->fast_loops > 1 || e->grouped > e->memory ||
        (uint64_t)e->copied + e->remapped + e->memory + e->fallback > e->nguest)
        return false;
    if (!e->fast_loops && (e->pc & PAGE_MASK) + 4u * e->nguest > APPINE_PAGE_SIZE)
        return false;
    const uint8_t *host = words + 4 * e->nguest, *relocs = host + 4 * e->nhost;
    uint32_t kick = read32(host + 4);
    int64_t target = 1 + sext((kick >> 5) & 0x7ffff, 19);
    if (read32(host) != enc_ldr_x(r->t0, r->ctx, offsetof(struct appine_cpu, pending)) ||
        (kick & 0xff00001fu) != (0xb5000000u | r->t0) || target < ENTRY_CHECK_WORDS || target >= e->nhost)
        return false;
    for (unsigned k = 0; k < e->nrelocs; k++) {
        uint32_t reloc = read32(relocs + 4 * k), to = reloc & 15, idx = reloc >> 4;
        if ((to > TO_EXIT_FULL && to != TO_LOAD_FP && to != TO_RET_MISS) ||
            idx < ENTRY_CHECK_WORDS || idx >= e->nhost || (read32(host + 4 * idx) >> 26) != 5)
            return false;
    }
    const uint8_t *link = relocs + 4 * e->nrelocs;
    for (unsigned k = 0; k < e->nlinks; k++, link += 16) {
        uint32_t stub = read32(link) & ~LINK_FWD, branch = read32(link + 4);
        uint64_t pc = read64(link + 8);
        if (stub < ENTRY_CHECK_WORDS || (uint64_t)stub + 5 > e->nhost ||
            read32(host + 4 * stub) != enc_b(4) || (pc & 3) || (pc >> 48))
            return false;
        if (branch != NO_BRANCH) {
            if (branch < ENTRY_CHECK_WORDS || branch >= e->nhost || branch == stub)
                return false;
            uint32_t insn = read32(host + 4 * branch);
            if ((insn & 0x7e000000) != 0x36000000 && (insn & 0x7e000000) != 0x34000000 &&
                (insn & 0xff000010) != 0x54000000)
                return false;
        }
    }
    return true;
}

static bool validate(const uint8_t *buf, size_t len, const struct appine_dbt_source *s,
                     enum appine_dbt_regs regs, struct disk_header *h)
{
    if (!buf || len < sizeof(*h) || len > APPINE_DBT_DISK_MAX_BYTES || !valid_regs(regs) || !valid_source(s))
        return false;
    memcpy(h, buf, sizeof(*h));
    uint64_t fp[4];
    appine_dbt_cache_fingerprint(regs, fp);
    if (memcmp(h->magic, "APPDBTC1", 8) || h->version != 1 || h->header_size != sizeof(*h) ||
        h->regs != (unsigned)regs || h->flags || memcmp(h->fp, fp, sizeof(fp)) ||
        memcmp(&h->source, s, sizeof(*s)) || h->entries > APPINE_DBT_DISK_MAX_ENTRIES ||
        h->payload != len - sizeof(*h) || h->checksum != checksum(buf, len))
        return false;
    size_t pos = sizeof(*h);
    for (unsigned i = 0; i < h->entries; i++) {
        struct record e;
        if (len - pos < sizeof(e))
            return false;
        memcpy(&e, buf + pos, sizeof(e));
        pos += sizeof(e);
        if (!valid_entry(&e, buf + pos, len - pos, s, &dbt_reg_sets[regs]))
            return false;
        pos += words_bytes(&e);
    }
    return pos == len;
}

/* All consumers walk immutable, fully validated records. */
struct item {
    struct record e;
    const uint8_t *words;
    uint32_t *code;
};

static const uint8_t *next_item(const uint8_t *p, struct item *item)
{
    memcpy(&item->e, p, sizeof(item->e));
    item->words = p + sizeof(item->e);
    return item->words + words_bytes(&item->e);
}

static size_t template_size(const struct record *e)
{
    return (sizeof(struct template) + words_bytes(e) + 7) & ~(size_t)7;
}

int appine_dbt_import_templates(const uint8_t *buf, size_t len, const struct appine_dbt_source *s,
                                enum appine_dbt_regs regs, size_t *out)
{
    struct disk_header h;
    if (!out)
        return APPINE_EINVAL;
    *out = 0;
    if (!validate(buf, len, s, regs, &h))
        return APPINE_EINVAL;
    if (!h.entries)
        return APPINE_OK;
    size_t total = 0;
    struct item item;
    const uint8_t *p = buf + sizeof(h);
    for (unsigned i = 0; i < h.entries; i++) {
        p = next_item(p, &item);
        total += template_size(&item.e);
    }
    dbt_disk_lock_templates();
    uint8_t *arena = dbt_disk_reserve_templates(total);
    if (!arena) {
        dbt_disk_unlock_templates();
        return APPINE_ENOMEM;
    }
    p = buf + sizeof(h);
    for (unsigned i = 0; i < h.entries; i++) {
        p = next_item(p, &item);
        struct template *t = (void *)arena;
        *t = (struct template){.pc = item.e.pc, .r = &dbt_reg_sets[regs], .shared = true};
        _Static_assert(offsetof(struct template, fast_loops) - offsetof(struct template, nguest) == 36,
                       "template statistics layout");
        memcpy(&t->nguest, &item.e.nguest, 40);
        memcpy(t->words, item.words, words_bytes(&item.e));
        dbt_publish_template(t);
        arena += template_size(&item.e);
    }
    dbt_disk_unlock_templates();
    *out = h.entries;
    return APPINE_OK;
}

/* Open-addressed PC index into a dense list. A zero slot is empty, including for guest PC 0. */
struct batch {
    struct item *items;
    uint32_t *slots;
    size_t n, capacity, mask;
};

static bool batch_new(struct batch *b, size_t capacity)
{
    size_t slots = 2;
    while (slots < capacity * 2)
        slots *= 2;
    b->capacity = capacity;
    b->mask = slots - 1;
    b->items = dbt_zalloc(capacity * sizeof(*b->items));
    b->slots = dbt_zalloc(slots * sizeof(*b->slots));
    return b->items && b->slots;
}

static void batch_free(struct batch *b)
{
    dbt_zfree(b->items, b->capacity * sizeof(*b->items));
    dbt_zfree(b->slots, (b->mask + 1) * sizeof(*b->slots));
}

static uint32_t *batch_slot(const struct batch *b, uint64_t pc)
{
    uint64_t h = (pc >> 2) * PRIME1;
    size_t i = (h ^ (h >> 32)) & b->mask;
    while (b->slots[i] && b->items[b->slots[i] - 1].e.pc != pc)
        i = (i + 1) & b->mask;
    return &b->slots[i];
}

static size_t source_live(const struct appine_dbt *d, const struct appine_dbt_source *s)
{
    size_t n = 0;
    for (size_t i = 0; i < d->table_count; i++) {
        const struct block *b = &d->blocks[i];
        if (b->code && !b->tag && !b->parked && contains(s, b->pc, b->nguest))
            n++;
    }
    return n;
}

size_t appine_dbt_source_block_count(struct appine_dbt *d, const struct appine_dbt_source *s)
{
    if (!d || !valid_source(s))
        return 0;
    pthread_mutex_lock(&d->lock);
    size_t count = source_live(d, s);
    pthread_mutex_unlock(&d->lock);
    return count;
}

int appine_dbt_export_source(struct appine_dbt *d, const struct appine_dbt_source *s,
                             const uint8_t *base, size_t base_len, size_t min_blocks,
                             size_t min_host_bytes, uint8_t **out, size_t *len)
{
    if (!out || !len)
        return APPINE_EINVAL;
    *out = NULL;
    *len = 0;
    if (!d || !valid_source(s))
        return APPINE_EINVAL;
    enum appine_dbt_regs regs = regs_of(d);
    struct disk_header prior;
    bool merge = validate(base, base_len, s, regs, &prior);
    pthread_mutex_lock(&d->lock);
    size_t live = source_live(d, s);
    size_t capacity = live + (merge ? prior.entries : 0);
    if (capacity > APPINE_DBT_DISK_MAX_ENTRIES)
        capacity = APPINE_DBT_DISK_MAX_ENTRIES;
    if (!capacity || capacity < min_blocks) {
        pthread_mutex_unlock(&d->lock);
        return APPINE_OK;
    }
    struct batch b = {0};
    int rc = APPINE_OK;
    if (!batch_new(&b, capacity)) {
        rc = APPINE_ENOMEM;
        goto done;
    }
    size_t bytes = sizeof(struct disk_header), host_bytes = 0;
    if (merge) {
        const uint8_t *p = base + sizeof(prior);
        for (unsigned i = 0; i < prior.entries; i++) {
            struct item item = {0};
            p = next_item(p, &item);
            uint32_t *slot = batch_slot(&b, item.e.pc);
            if (!*slot) {
                b.items[b.n++] = item;
                *slot = (uint32_t)b.n;
                bytes += sizeof(item.e) + words_bytes(&item.e);
                host_bytes += 4 * item.e.nhost;
            }
        }
    }
    size_t emitted = b.n;
    dbt_disk_lock_templates();
    for (size_t i = 0; i < d->table_count; i++) {
        const struct block *block = &d->blocks[i];
        if (!block->code || block->parked || block->tag || !contains(s, block->pc, block->nguest))
            continue;
        const uint32_t *guest = d->words + block->words;
        uint32_t *slot = batch_slot(&b, block->pc);
        if (*slot) {
            struct item *prior_item = &b.items[*slot - 1];
            if (prior_item->words) {
                if (prior_item->e.nguest == block->nguest &&
                    !memcmp(prior_item->words, guest, 4 * block->nguest))
                    continue;
                /* A live PC supersedes the old version, including when the arena no longer
                 * contains its replacement. Keep its hash slot until selection is complete. */
                bytes -= sizeof(prior_item->e) + words_bytes(&prior_item->e);
                host_bytes -= 4 * prior_item->e.nhost;
                prior_item->words = NULL;
                emitted--;
            }
        }
        const struct template *t = dbt_disk_template(block->pc, guest, block->nguest, d->r);
        if (!t)
            continue;
        struct item item = {.e.pc = t->pc, .words = (const uint8_t *)t->words};
        memcpy(&item.e.nguest, &t->nguest, 40);
        size_t next = bytes + sizeof(item.e) + words_bytes(&item.e);
        if ((!*slot && b.n == b.capacity) || next > APPINE_DBT_DISK_MAX_BYTES ||
            !valid_entry(&item.e, item.words, words_bytes(&item.e), s, d->r))
            continue;
        if (!*slot)
            *slot = (uint32_t)++b.n;
        emitted++;
        b.items[*slot - 1] = item;
        bytes = next;
        host_bytes += 4 * t->nhost;
    }
    if (emitted >= min_blocks && host_bytes >= min_host_bytes && emitted) {
        uint8_t *buf = malloc(bytes);
        if (buf) {
            struct disk_header h = {.magic = "APPDBTC1", .version = 1, .header_size = sizeof(h),
                                    .regs = regs, .source = *s, .entries = (uint32_t)emitted,
                                    .payload = (uint32_t)(bytes - sizeof(h))};
            appine_dbt_cache_fingerprint(regs, h.fp);
            memcpy(buf, &h, sizeof(h));
            uint8_t *p = buf + sizeof(h);
            for (size_t i = 0; i < b.n; i++) {
                const struct item *item = &b.items[i];
                if (!item->words)
                    continue;
                memcpy(p, &item->e, sizeof(item->e));
                p += sizeof(item->e);
                memcpy(p, item->words, words_bytes(&item->e));
                p += words_bytes(&item->e);
            }
            *out = buf;
            *len = bytes;
        } else {
            rc = APPINE_ENOMEM;
        }
    }
    dbt_disk_unlock_templates();
done:
    pthread_mutex_unlock(&d->lock);
    batch_free(&b);
    if (*out) {
        uint64_t sum = checksum(*out, *len);
        memcpy(*out + offsetof(struct disk_header, checksum), &sum, sizeof(sum));
    }
    return rc;
}

int appine_dbt_merge_images(const uint8_t *a, size_t a_len, const uint8_t *b_buf, size_t b_len,
                            const struct appine_dbt_source *s, enum appine_dbt_regs regs,
                            uint8_t **out, size_t *len)
{
    if (!out || !len)
        return APPINE_EINVAL;
    *out = NULL;
    *len = 0;
    struct disk_header ha, hb;
    if (!validate(a, a_len, s, regs, &ha) || !validate(b_buf, b_len, s, regs, &hb))
        return APPINE_EINVAL;
    size_t capacity = (size_t)ha.entries + (size_t)hb.entries;
    if (capacity > APPINE_DBT_DISK_MAX_ENTRIES)
        capacity = APPINE_DBT_DISK_MAX_ENTRIES;
    if (!capacity)
        return APPINE_OK;
    struct batch batch = {0};
    if (!batch_new(&batch, capacity)) {
        batch_free(&batch);
        return APPINE_ENOMEM;
    }
    size_t bytes = sizeof(struct disk_header);
    const uint8_t *inputs[2] = {a + sizeof(ha), b_buf + sizeof(hb)};
    unsigned counts[2] = {ha.entries, hb.entries};
    for (unsigned src = 0; src < 2; src++) {
        const uint8_t *p = inputs[src];
        for (unsigned i = 0; i < counts[src]; i++) {
            struct item item = {0};
            p = next_item(p, &item);
            uint32_t *slot = batch_slot(&batch, item.e.pc);
            if (*slot || batch.n == batch.capacity)
                continue;
            size_t next = bytes + sizeof(item.e) + words_bytes(&item.e);
            if (next > APPINE_DBT_DISK_MAX_BYTES)
                continue;
            batch.items[batch.n++] = item;
            *slot = (uint32_t)batch.n;
            bytes = next;
        }
    }
    int rc = APPINE_OK;
    uint8_t *buf = malloc(bytes);
    if (!buf) {
        rc = APPINE_ENOMEM;
    } else {
        struct disk_header h = {.magic = "APPDBTC1", .version = 1, .header_size = sizeof(h),
                                .regs = regs, .source = *s, .entries = (uint32_t)batch.n,
                                .payload = (uint32_t)(bytes - sizeof(h))};
        appine_dbt_cache_fingerprint(regs, h.fp);
        memcpy(buf, &h, sizeof(h));
        uint8_t *p = buf + sizeof(h);
        for (size_t i = 0; i < batch.n; i++) {
            const struct item *item = &batch.items[i];
            memcpy(p, &item->e, sizeof(item->e));
            p += sizeof(item->e);
            memcpy(p, item->words, words_bytes(&item->e));
            p += words_bytes(&item->e);
        }
        uint64_t sum = checksum(buf, bytes);
        memcpy(buf + offsetof(struct disk_header, checksum), &sum, sizeof(sum));
        *out = buf;
        *len = bytes;
    }
    batch_free(&batch);
    return rc;
}

struct page_view {
    uint64_t page;
    const uint8_t *host;
};

/* -1 means stale code, 0 means unavailable, 1 means an exact match. Compare the first page
 * even if the second page of a fast loop is unavailable. */
static int guest_matches(const struct item *item, const struct appine_mmu *mmu,
                         const struct appine_dbt *d, struct page_view *view)
{
    uint64_t pc = item->e.pc;
    const uint8_t *words = item->words;
    size_t left = 4 * item->e.nguest;
    while (left) {
        uint64_t page = pc & ~PAGE_MASK;
        if (view->page != page) {
            view->page = page;
            view->host = appine_mmu_translate(mmu, page, APPINE_PROT_EXEC);
        }
        if (!view->host)
            return 0;
        size_t offset = pc & PAGE_MASK, bytes = APPINE_PAGE_SIZE - offset;
        if (bytes > left)
            bytes = left;
        if (memcmp(view->host + offset, words, bytes))
            return -1;
        if (d->shared && !in_shared_range(d, pc, bytes))
            return 0;
        pc += bytes;
        words += bytes;
        left -= bytes;
    }
    return 1;
}

static bool parked(const struct appine_dbt *d, uint64_t pc)
{
    unsigned bucket = page_bucket(pc >> APPINE_PAGE_SHIFT);
    if (d->page_parked[bucket])
        for (uint32_t j = d->page_head[bucket]; j; j = d->blocks[j - 1].next) {
            const struct block *b = &d->blocks[j - 1];
            if (b->pc == pc && !b->tag && b->parked)
                return true;
        }
    return false;
}

static void stage(const struct appine_dbt *d, const struct item *item)
{
    const uint8_t *host = item->words + 4 * item->e.nguest;
    const uint8_t *relocs = host + 4 * item->e.nhost;
    memcpy(rw(d, item->code), host, 4 * item->e.nhost);
    for (unsigned j = 0; j < item->e.nrelocs; j++) {
        uint32_t reloc = read32(relocs + 4 * j);
        uint32_t *site = item->code + (reloc >> 4);
        *rw(d, site) = enc_b((intptr_t)routine(d, reloc & 15) - (intptr_t)site);
    }
}

static void link_batch(const struct appine_dbt *d, const struct batch *batch, const struct item *item)
{
    const struct record *e = &item->e;
    const uint8_t *link = item->words + 4 * (e->nguest + e->nhost + e->nrelocs);
    for (unsigned j = 0; j < e->nlinks; j++, link += 16) {
        uint64_t pc = read64(link + 8);
        unsigned found;
        uint32_t index = *batch_slot(batch, pc);
        uint32_t *target = index ? batch->items[index - 1].code : dbt_table_find_for(d->table, pc, 0, &found);
        if (!target)
            continue;
        uint32_t stub = read32(link), branch = read32(link + 4);
        if (stub & LINK_FWD)
            target += ENTRY_CHECK_WORDS;
        uint32_t *site = item->code + (stub & ~LINK_FWD);
        if (target == site)
            continue;
        *rw(d, site) = enc_b((intptr_t)target - (intptr_t)site);
        if (branch != NO_BRANCH)
            dbt_relink_word(d, item->code + branch, target);
    }
}

struct verification {
    struct appine_dbt *d;
    const struct appine_mmu *mmu;
    const uint8_t *records;
    unsigned entries;
    struct batch *batch;
    size_t guest, host;
    bool mismatch;
    bool unguarded;
};

/* A file can be truncated while its executable PTE still points at the mapping. Only
 * scratch storage is modified until the entire pass succeeds. */
static enum appine_exit verify_guest(void *ctx, struct appine_cpu *cpu)
{
    (void)cpu;
    struct verification *v = ctx;
    if (!appine_guard_armed()) {
        v->unguarded = true;
        return APPINE_EXIT_NONE;
    }
    struct appine_dbt *d = v->d;
    appine_guard_hold(&d->lock, false);
    struct page_view view = {.page = UINT64_MAX};
    const uint8_t *p = v->records;
    for (unsigned i = 0; i < v->entries; i++) {
        struct item item = {0};
        p = next_item(p, &item);
        int matches = guest_matches(&item, v->mmu, d, &view);
        if (matches < 0) {
            v->mismatch = true;
            break;
        }
        uint64_t pc = item.e.pc;
        unsigned found;
        if (!matches || find_memop(d, pc) || dbt_table_find_for(d->table, pc, 0, &found) ||
            parked(d, pc) || dbt_nogroup_key(d, pc))
            continue;
        uint32_t *slot = batch_slot(v->batch, pc);
        if (*slot)
            continue;
        v->batch->items[v->batch->n++] = item;
        *slot = (uint32_t)v->batch->n;
        v->guest += item.e.nguest;
        v->host += item.e.nhost;
    }
    appine_guard_drop();
    return APPINE_EXIT_NONE;
}

int appine_dbt_prewarm_source(struct appine_dbt *d, const struct appine_mmu *mmu,
                              const uint8_t *buf, size_t len, const struct appine_dbt_source *s,
                              size_t *out)
{
    if (!out)
        return APPINE_EINVAL;
    *out = 0;
    struct disk_header h;
    if (!d || !mmu || !validate(buf, len, s, regs_of(d), &h))
        return APPINE_EINVAL;
    if (!h.entries)
        return APPINE_OK;
    struct batch b = {0};
    if (!batch_new(&b, h.entries)) {
        batch_free(&b);
        return APPINE_ENOMEM;
    }
    int rc = APPINE_OK;
    pthread_mutex_lock(&d->lock);
    /* A tagged space whose share() allocation failed has d->shared == NULL and treats every PC
     * as private; never publish tag-0 blocks into it. */
    if (d->poisoned || d->flush_wanted || d->flushing || (d->next_tag > 1 && !d->shared))
        goto done;
    struct verification v = {
        .d = d, .mmu = mmu, .records = buf + sizeof(h), .entries = h.entries, .batch = &b,
    };
    if (appine_guard_run(verify_guest, &v, NULL) == APPINE_EXIT_HOST_FAULT) {
        /* The guard released d->lock. */
        batch_free(&b);
        return APPINE_EINVAL;
    }
    if (v.unguarded)
        goto done;
    if (v.mismatch) {
        rc = APPINE_EINVAL;
        goto done;
    }
    if (!b.n || d->used_words + v.host > d->cache_words || d->table_count + b.n > TABLE_LIMIT ||
        d->words_used + v.guest > WORDS_LIMIT)
        goto done;
    unsigned bits = d->table->bits;
    if (d->table_occupied + b.n > ((size_t)3 << bits) / 4) {
        while (d->table_occupied - d->table_dead + b.n > ((size_t)3 << bits) / 4)
            bits++;
        if (!dbt_table_resize(d, bits)) {
            rc = APPINE_ENOMEM;
            goto done;
        }
    }
    uint32_t *start = d->cache + d->used_words, *code = start;
    for (size_t i = 0; i < b.n; i++) {
        b.items[i].code = code;
        stage(d, &b.items[i]);
        code += b.items[i].e.nhost;
    }
    for (size_t i = 0; i < b.n; i++)
        link_batch(d, &b, &b.items[i]);
    dbt_sync_range(d, start, code);
    __atomic_store_n(&d->used_words, d->used_words + v.host, __ATOMIC_RELAXED);
    /* An attached runner may already be preparing one of these PCs outside the lock. */
    dbt_advance_inval_seq(d);
    if (d->threads)
        d->had_peers = true;
    for (size_t i = 0; i < b.n; i++) {
        const struct item *item = &b.items[i];
        dbt_perf_map(item->code, 4 * item->e.nhost, item->e.pc);
        dbt_table_insert(d, item->e.pc, 0, item->code, item->words, item->e.nguest);
    }
    *out = b.n;
done:
    pthread_mutex_unlock(&d->lock);
    batch_free(&b);
    return rc;
}

#else
void appine_dbt_cache_fingerprint(enum appine_dbt_regs regs, uint64_t out[4])
{
    (void)regs;
    memset(out, 0, 4 * sizeof(*out));
}

size_t appine_dbt_block_count(const struct appine_dbt *d)
{
    (void)d;
    return 0;
}

size_t appine_dbt_source_block_count(struct appine_dbt *d, const struct appine_dbt_source *s)
{
    (void)d; (void)s;
    return 0;
}

int appine_dbt_export_source(struct appine_dbt *d, const struct appine_dbt_source *s,
                             const uint8_t *base, size_t base_len, size_t min_blocks,
                             size_t min_host_bytes, uint8_t **out, size_t *len)
{
    (void)d; (void)s; (void)base; (void)base_len; (void)min_blocks; (void)min_host_bytes;
    if (out) *out = NULL;
    if (len) *len = 0;
    return APPINE_EINVAL;
}

int appine_dbt_merge_images(const uint8_t *a, size_t a_len, const uint8_t *b, size_t b_len,
                            const struct appine_dbt_source *s, enum appine_dbt_regs regs,
                            uint8_t **out, size_t *len)
{
    (void)a; (void)a_len; (void)b; (void)b_len; (void)s; (void)regs;
    if (out) *out = NULL;
    if (len) *len = 0;
    return APPINE_EINVAL;
}

int appine_dbt_import_templates(const uint8_t *buf, size_t len, const struct appine_dbt_source *s,
                                enum appine_dbt_regs regs, size_t *out)
{
    (void)buf; (void)len; (void)s; (void)regs;
    if (out) *out = 0;
    return APPINE_EINVAL;
}

int appine_dbt_prewarm_source(struct appine_dbt *d, const struct appine_mmu *mmu,
                              const uint8_t *buf, size_t len, const struct appine_dbt_source *s,
                              size_t *out)
{
    (void)d; (void)mmu; (void)buf; (void)len; (void)s;
    if (out) *out = 0;
    return APPINE_EINVAL;
}
#endif

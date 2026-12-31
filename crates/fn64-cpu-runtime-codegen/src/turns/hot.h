// Block-clock fast path. The paired Rust types live in c_turn.rs.
// A turn starts at pc. Only finished turns are in completed and stalls.
typedef struct {
    uint64_t *regs;
    uint8_t *ram;
    uint32_t *tags;
    const uint32_t *data_tags;
    uint64_t *epoch, *pages;
    const uint64_t *pre_store_pages;
    uint32_t (*publish)(uint32_t, uint32_t, uint32_t, uint32_t, uint32_t);
    fn64_effect exit;
    uint32_t len, lo, hi, pre_store_lo, pre_store_hi, cond, stores, pc, budget, completed, turns, stalls, prefix;
} fn64_hot;

typedef fn64_effect (*fn64_op)(uint32_t, uint64_t *, uint32_t, uint32_t);
enum { WRITE, CHECKED, TRANSFER, CALL, JUMP, JUMP_LINK, YIELD, ANNUL, FALLTHROUGH };

static inline uint32_t live_word(const uint8_t *ram, uint32_t offset) {
    uint32_t value;
    __builtin_memcpy(&value, ram + offset, 4);
    return value;
}

static inline int unchanged(const uint8_t *ram, uint32_t offset,
                            const uint32_t *words, uint32_t count) {
    for (uint32_t j = 0; j < count; ++j)
        if (live_word(ram, offset + 4*j) != words[j]) return 0;
    return 1;
}

static inline uint64_t reg(const uint64_t *regs, uint32_t n) {
    return n ? regs[n - 1] : 0;
}

enum { COLD, LOAD, STORE, BOUNDARY };
static inline __attribute__((always_inline)) int access_kseg0(fn64_hot *h, uint32_t word, uint32_t retired) {
    uint32_t op = word >> 26, rt = (word >> 16) & 31;
    uint64_t offset = reg(h->regs, (word >> 21) & 31)
        + ((word & 65535u) ^ 32768u) - UINT64_C(32768) - UINT64_C(0xffffffff80000000);
    // len is rounded down to complete words. Lane XOR stays in that word.
    if (offset >= h->len || (offset & (op & 3))) return COLD;
    uint32_t p = (uint32_t)offset;
    // Only execute a tag-preserving hit here. Rust handles refills, dirty
    // transitions and uncached accesses. See primary_cache::unchanged.
    uint32_t tag = h->data_tags[(p >> 4) & 511];
    if ((tag & ~0x40000000u) != (0x80000000u | (p >> 12))) return COLD;
    if (op >= 40 && op != 55 && !(tag & 0x40000000u)) return COLD;
    uint64_t x;
    uint16_t half;
    uint32_t value;
    switch (op) {
    case 32: x = (uint64_t)(h->ram[p ^ 3] ^ 128u) - 128; break;
    case 36: x = h->ram[p ^ 3]; break;
    case 33: case 37:
        __builtin_memcpy(&half, h->ram + (p ^ 2), 2);
        x = op == 33 ? (uint64_t)(half ^ 32768u) - 32768 : half;
        break;
    case 55:
        if ((p & 7) || p + 8 > h->len) return COLD;
        x = ((uint64_t)live_word(h->ram, p) << 32) | live_word(h->ram, p+4);
        break;
    case 35: x = sx(live_word(h->ram, p)); break;
    case 39: x = live_word(h->ram, p); break;
    case 40: case 41: case 43: case 63:
        if (!h->stores) return COLD;
        if (op == 63 && ((p & 7) || p + 8 > h->len)) return COLD;
        {
            uint32_t width = op == 63 ? 8 : (op & 3) + 1;
            if (p < h->pre_store_hi && p + width > h->pre_store_lo) {
                uint32_t page = p >> 12;
                if ((h->pre_store_pages[page >> 6] >> (page & 63)) & 1) return COLD;
            }
        }
        value = (uint32_t)reg(h->regs, rt);
        if (op == 63) {
            uint32_t hi = reg(h->regs, rt) >> 32;
            __builtin_memcpy(h->ram + p + 4, &value, 4);
            __builtin_memcpy(h->ram + p, &hi, 4);
        } else if (op == 40) h->ram[p ^ 3] = (uint8_t)value;
        else if (op == 41) {
            half = (uint16_t)value;
            __builtin_memcpy(h->ram + (p ^ 2), &half, 2);
        } else __builtin_memcpy(h->ram + p, &value, 4);
        if (h->epoch) {
            h->pages[p >> 12] = ++*h->epoch;
        } else {
            uint32_t flags = h->publish(p, op == 63 ? 8 : (op & 3) + 1, value, h->completed + retired, h->stalls);
            h->stalls = 0;
            if (flags) h->hi = 0;
            if (flags & 1) return BOUNDARY;
        }
        return STORE;
    default: return COLD;
    }
    if (rt) h->regs[rt - 1] = x;
    return LOAD;
}

static inline uint32_t fetch(fn64_hot *h, uint32_t count) {
    uint32_t misses = 0;
    uint32_t first = (h->pc - 0x80000000u) >> 5;
    uint32_t last = (h->pc - 0x80000000u + 4*(count - 1)) >> 5;
    for (uint32_t line = first; line <= last; ++line) {
        uint32_t *tag = h->tags + (line & 511);
        uint32_t physical = (line >> 7) | 0x80000000u;
        if (*tag != physical) { *tag = physical; ++misses; }
    }
    return misses * C_TURN_MISS_CYCLES;
}

// Share the control loop across the many tiny shards in one translation unit.
static __attribute__((noinline)) void run_hot(fn64_hot *h, uint32_t base, uint32_t n,
        const uint32_t *words, const fn64_cost *cost, const uint16_t *fixed,
        fn64_op op, uint32_t available) {
    if (base - 0x80000000u >= h->len || available > (h->len - (base - 0x80000000u)) / 4) __builtin_trap();
    const uint8_t *code = h->ram + (base - 0x80000000u);
    for (;;) {
        uint32_t start = (h->pc - base) / 4;
        if (start >= n) return;
        uint32_t end = n;
        if (fixed) {
            uint32_t flags = fixed[start];
            uint32_t len = flags & 255;
            if (!len || ((flags & 256) && !(h->cond & 4))) return;
            if (!unchanged(code, 4*start, words + start, len + !!(flags & 512))) return;
            end = start + len;
        }
        uint32_t i = start;
        while (i < end && i - start < h->budget) {
            uint32_t word = words[i];
            if (!fixed && live_word(code, 4*i) != word) return;
            uint32_t count = cost[i].writes;
            if (count) {
                uint32_t left = h->budget - (i - start);
                if (count > left) count = left;
                if (count > end - i) count = end - i;
                if (!fixed && count > 1 && !unchanged(code, 4*i+4, words+i+1, count-1)) return;
                op(i, h->regs, h->cond, count);
                i += count;
                h->prefix = i - start;
                continue;
            }
            if (cost[i].checked) {
                int access = access_kseg0(h, word, i - start);
                if (!access) return;
                ++i;
                h->prefix = i - start;
                if (access >= STORE && fixed && !unchanged(code, 4*i, words+i, end-i)) {
                    h->exit.kind = CHECKED;
                    return;
                }
                if (access == BOUNDARY) return;
                continue;
            }
            if (i+1 >= available || h->budget - (i - start) < 2 ||
                cost[i+1].prohibited || (word >> 26) == 16 || (word >> 26) == 17) return;
            fn64_effect edge = op(i, h->regs, h->cond, 1);
            if (edge.kind < TRANSFER) return;
            if (edge.kind != ANNUL && !fixed && live_word(code, 4*i+4) != words[i+1]) return;
            uint64_t old = reg(h->regs, edge.dest);
            if (edge.dest) h->regs[edge.dest-1] = sx(base + 4*i + 8);
            if (edge.kind != ANNUL) {
                if (cost[i+1].writes) op(i+1, h->regs, h->cond, 1);
                else if (!cost[i+1].checked || !access_kseg0(h, words[i+1], i-start)) {
                    if (edge.dest) h->regs[edge.dest-1] = old;
                    return;
                }
            }
            h->prefix = i + 2 - start;
            uint32_t next = (uint32_t)edge.value;
            if ((edge.kind != TRANSFER && edge.kind != ANNUL && edge.kind != FALLTHROUGH)
                || next < h->lo || next >= h->hi || (next - base)/4 >= n) {
                h->exit = edge;
                return;
            }
            uint32_t stalls = cost[i+1].through - cost[start].through + cost[start].own
                + fetch(h, h->prefix);
            h->stalls += stalls;
            h->completed += h->prefix;
            ++h->turns;
            h->pc = next;
            uint32_t remaining = h->budget - h->prefix;
            h->prefix = 0;
            if (remaining <= stalls) return;
            h->budget = remaining - stalls;
            break;
        }
        if (h->prefix) return;
    }
}

/* mtn_rt_wasm.c -- the freestanding Mountain runtime for the wasm32 target (Document 21 §9.1, §9.8).
 *
 * No libc, no WASI. Everything the generated code needs from "libc" lives here: memory functions, a tiny
 * `dprintf`, an allocator, `exit`/`write` through the host (`mtn_host` namespace, Document 21 §9.5), the 128-bit
 * arithmetic helpers of the compiler runtime, and `pow`/`fmod`.
 *
 * M1: bump allocator (never reuses memory). The size-class allocator replaces it in M2.
 */
typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
typedef long long i64;
typedef int i32;
typedef __SIZE_TYPE__ usize;
typedef __builtin_va_list va_list;
#define va_start(a, b) __builtin_va_start(a, b)
#define va_end(a) __builtin_va_end(a)
#define va_arg(a, t) __builtin_va_arg(a, t)

#define HOST(name) __attribute__((import_module("mtn_host"), import_name(name)))
HOST("write") extern void mtn_host_write(i32 fd, const void *p, i32 len);
HOST("exit") extern void mtn_host_exit(i32 code);
HOST("nowMs") extern double mtn_host_now_ms(void);
HOST("fmtF64") extern void mtn_host_fmt_f64(i32 fd, double v, i32 newline);
#ifdef MTN_ASYNC
/* only in a module that uses `async` across the boundary (Document 21 §9.13) */
HOST("armTimer") extern void mtn_host_arm_timer(double ms);
HOST("settle") extern void mtn_host_settle(i32 id, i32 ptr);
void __mtn_host_settle(i32 id, i32 ptr) { mtn_host_settle(id, ptr); }
#endif

/* ------------------------------------------------------------------ process ------------------------------- */

__attribute__((noreturn)) void exit(int code) {
    mtn_host_exit(code);
    __builtin_unreachable(); /* the host never returns from `exit` (it throws); if it did, trap */
}

long write(int fd, const void *p, usize n) {
    mtn_host_write(fd, p, (i32)n);
    return (long)n;
}

/* ------------------------------------------------------------------ memory functions ---------------------- */

void *memcpy(void *restrict d, const void *restrict s, usize n) {
    u8 *dd = d;
    const u8 *ss = s;
    while (n--) *dd++ = *ss++;
    return d;
}

void *memmove(void *d, const void *s, usize n) {
    u8 *dd = d;
    const u8 *ss = s;
    if (dd == ss || n == 0) return d;
    if (dd < ss) {
        while (n--) *dd++ = *ss++;
    } else {
        dd += n;
        ss += n;
        while (n--) *--dd = *--ss;
    }
    return d;
}

void *memset(void *d, int c, usize n) {
    u8 *dd = d;
    while (n--) *dd++ = (u8)c;
    return d;
}

int memcmp(const void *a, const void *b, usize n) {
    const u8 *x = a, *y = b;
    for (; n; n--, x++, y++)
        if (*x != *y) return *x < *y ? -1 : 1;
    return 0;
}

usize strlen(const char *s) {
    usize n = 0;
    while (s[n]) n++;
    return n;
}

/* ------------------------------------------------------------------ allocator (Document 21 §9.8) ------------ */
/* Mountain's own size-class allocator for the single-threaded wasm module.
 *
 *  - Small blocks (size <= 2048 and alignment <= 16) come in 14 size classes:
 *        16 32 48 64 96 128 192 256 384 512 768 1024 1536 2048 bytes.
 *    A class is served from 16 KiB *chunks* (16 KiB aligned) that start with a 32-byte header; the blocks of a
 *    chunk are carved one by one (bump) and returned to the chunk's own free list. Chunks with room are kept on a
 *    per-class list; a chunk whose blocks are all free goes back to the page allocator.
 *  - Everything else is a page-granular "large" block (4 KiB pages; alignment up to any power of two): carved out
 *    of the free page runs (size-bucketed lists with boundary tags: a freed block is merged with its free neighbours in O(1)).
 *  - `memory.grow` is the only source of pages. A request that cannot be met is a panic "out of memory".
 *  - Every block is 16-byte aligned. `__mtn_dealloc(ptr, size, align)` needs the same `size`/`align` as the
 *    allocation only to tell small from large; the class of a small block is read from its chunk.
 *  - `__mtn_live_bytes()` is the number of bytes currently handed out (class size / page-rounded size).
 */
#define PAGE 4096u
#define CHUNK 16384u
#define NCLASS 14
static const u16 class_size[NCLASS] = { 16, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 1536, 2048 };

/* A free page run lives in the free memory itself: a header {size, next, prev} at its start and a copy of `size` in
 * its last 4 bytes (boundary tags). `page_flags` has two bits per 4 KiB page of the 4 GiB address space (256 KiB in .bss, so it
 * costs no file size); bit 0 marks the first page and bit 1 the last page of a free run. That is all that is needed to
 * find the free neighbours of a block that is freed (O(1) coalescing, no list walk), and the runs hang in size-bucketed
 * doubly linked lists (exact buckets for 1..64 pages, powers of two above), so "which run fits" does not walk all runs
 * (register 176: 20,000 holes followed by 20,000 larger allocations). */
typedef struct Run { usize size; struct Run *next, *prev; } Run;
typedef struct Chunk {
    struct Chunk *next, *prev; /* the per-class list of chunks that still have room */
    void *free;                /* free list of returned blocks */
    u32 klass;
    u32 live;                  /* blocks handed out */
    u32 bump;                  /* offset of the next never-used block */
    u32 in_list;
} Chunk;                       /* 32 bytes on wasm32 (padded below) */
#define CHUNK_HDR 32u

extern u8 __heap_base[];
#define NPAGES (1u << 20)
#define EXACT_BINS 64
#define NBINS (EXACT_BINS + 15)
#define SCAN_CAP 32
static u8 page_flags[NPAGES / 4]; /* 2 bits per page */
static Run *bins[NBINS];        /* free page runs by size */
static Chunk *partial[NCLASS];  /* chunks with room, per class */
static usize live_bytes;
static int heap_ready;

static void out_of_memory(void) {
    static const char m[] = "thread 'main' panicked: out of memory\n";
    write(2, m, sizeof m - 1);
    exit(101);
}

static usize align_up(usize x, usize a) { return (x + a - 1) & ~(a - 1); }

static unsigned page_of(usize addr) { return (unsigned)(addr / PAGE); }
static unsigned flags_at(usize addr) {
    unsigned p = page_of(addr);
    return p < NPAGES ? (unsigned)(page_flags[p >> 2] >> ((p & 3u) * 2u)) & 3u : 0;
}
static void pg_set(usize addr, unsigned bit) { unsigned p = page_of(addr); page_flags[p >> 2] |= (u8)(bit << ((p & 3u) * 2u)); }
static void pg_clear(usize addr, unsigned bit) { unsigned p = page_of(addr); page_flags[p >> 2] &= (u8)~(bit << ((p & 3u) * 2u)); }

static int bin_of(usize pages) {
    if (pages <= EXACT_BINS) return (int)pages - 1;
    return EXACT_BINS + (31 - __builtin_clz((unsigned)pages)) - 6;
}
/* the smallest run (in pages) that the bin can hold */
static usize bin_min(int b) { return b < EXACT_BINS ? (usize)b + 1 : (usize)1 << (b - EXACT_BINS + 6); }

/* records [addr, addr+bytes) as a free run (its neighbours are known not to be free) */
static void run_put(usize addr, usize bytes) {
    Run *r = (Run *)addr;
    int b = bin_of(bytes / PAGE);
    r->size = bytes;
    r->prev = 0;
    r->next = bins[b];
    if (r->next) r->next->prev = r;
    bins[b] = r;
    *(u32 *)(addr + bytes - 4) = (u32)bytes;
    pg_set(addr, 1);
    pg_set(addr + bytes - 1, 2);
}

/* takes a free run out of its bin and clears its marks */
static void run_take(Run *r) {
    int b = bin_of(r->size / PAGE);
    if (r->prev) r->prev->next = r->next; else bins[b] = r->next;
    if (r->next) r->next->prev = r->prev;
    pg_clear((usize)r, 1);
    pg_clear((usize)r + r->size - 1, 2);
}

/* returns [addr, addr+bytes) to the free runs, merging with a free neighbour on either side */
static void run_free(usize addr, usize bytes) {
    usize end = addr + bytes;
    if (flags_at(end) & 1) { /* the next run starts right here */
        Run *n = (Run *)end;
        usize nsize = n->size;
        run_take(n);
        bytes += nsize;
    }
    if (addr >= PAGE && (flags_at(addr - 1) & 2)) { /* the previous run ends right here */
        usize psize = *(u32 *)(addr - 4);
        Run *p = (Run *)(addr - psize);
        run_take(p);
        addr -= psize;
        bytes += psize;
    }
    run_put(addr, bytes);
}

/* `bytes` (a multiple of PAGE) at an address aligned to `align` (a power of two >= PAGE) out of the smallest bin
 * that has a run that fits. A bin whose smallest run fits whatever the alignment is taken at once; the other bins are
 * looked at for at most SCAN_CAP runs (a request may then grow the memory although a fitting run exists far down a
 * long list; that costs memory, never correctness). */
static usize run_alloc(usize bytes, usize align) {
    usize pages = bytes / PAGE;
    usize need = pages + align / PAGE - 1;
    for (int b = bin_of(pages); b < NBINS; b++) {
        int sure = bin_min(b) >= need;
        int seen = 0;
        for (Run *r = bins[b]; r && (sure || seen < SCAN_CAP); r = r->next, seen++) {
            usize a = (usize)r, end = a + r->size;
            usize s = align_up(a, align);
            if (s < a || s + bytes > end || s + bytes < s) continue;
            run_take(r);
            /* the head and the tail that are left over are not next to a free run: no merging needed */
            if (s > a) run_put(a, s - a);
            if (s + bytes < end) run_put(s + bytes, end - (s + bytes));
            return s;
        }
    }
    return 0;
}

static void heap_init(void) {
    heap_ready = 1;
    usize start = align_up((usize)__heap_base, CHUNK);
    usize end = (usize)__builtin_wasm_memory_size(0) * 65536u;
    if (start < end) run_free(start, end - start);
}

static usize pages_alloc(usize bytes, usize align) {
    if (!heap_ready) heap_init();
    if (align < PAGE) align = PAGE;
    usize p = run_alloc(bytes, align);
    if (p) return p;
    /* grow: enough for the block plus the worst alignment slack */
    usize need = bytes + align;
    if (need < bytes) out_of_memory();
    usize wasm_pages = (need + 65535u) / 65536u;
    if (wasm_pages < 16) wasm_pages = 16; /* grow by at least 1 MiB: a grow is expensive in the engine, 20,000 small ones are not */
    usize old = (usize)__builtin_wasm_memory_grow(0, wasm_pages);
    if (old == (usize)-1) out_of_memory();
    run_free(old * 65536u, wasm_pages * 65536u);
    p = run_alloc(bytes, align);
    if (!p) out_of_memory();
    return p;
}

static void list_remove(Chunk *c) {
    if (c->prev) c->prev->next = c->next; else partial[c->klass] = c->next;
    if (c->next) c->next->prev = c->prev;
    c->in_list = 0;
}
static void list_push(Chunk *c) {
    c->prev = 0;
    c->next = partial[c->klass];
    if (c->next) c->next->prev = c;
    partial[c->klass] = c;
    c->in_list = 1;
}

static int class_of(usize size) {
    for (int i = 0; i < NCLASS; i++)
        if (size <= class_size[i]) return i;
    return -1;
}

__attribute__((export_name("__mtn_alloc"))) void *__mtn_alloc(usize size, usize align) {
    if (align < 16) align = 16;
    if (size == 0) size = 1;
    if (size <= 2048 && align <= 16) {
        int k = class_of(size);
        usize bs = class_size[k];
        Chunk *c = partial[k];
        if (!c) {
            c = (Chunk *)pages_alloc(CHUNK, CHUNK);
            c->next = c->prev = 0;
            c->free = 0;
            c->klass = (u32)k;
            c->live = 0;
            c->bump = CHUNK_HDR;
            list_push(c);
        }
        void *blk;
        if (c->free) {
            blk = c->free;
            c->free = *(void **)blk;
        } else {
            blk = (u8 *)c + c->bump;
            c->bump += (u32)bs;
        }
        c->live++;
        if (!c->free && c->bump + bs > CHUNK) list_remove(c); /* full */
        live_bytes += bs;
        return blk;
    }
    usize bytes = align_up(size, PAGE);
    if (bytes < size) out_of_memory();
    void *p = (void *)pages_alloc(bytes, align);
    live_bytes += bytes;
    return p;
}

__attribute__((export_name("__mtn_dealloc"))) void __mtn_dealloc(void *ptr, usize size, usize align) {
    if (!ptr) return;
    if (align < 16) align = 16;
    if (size == 0) size = 1;
    if (size <= 2048 && align <= 16) {
        Chunk *c = (Chunk *)((usize)ptr & ~(usize)(CHUNK - 1));
        *(void **)ptr = c->free;
        c->free = ptr;
        live_bytes -= class_size[c->klass];
        if (--c->live == 0) {
            if (c->in_list) list_remove(c);
            run_free((usize)c, CHUNK);
        } else if (!c->in_list) {
            list_push(c);
        }
        return;
    }
    usize bytes = align_up(size, PAGE);
    live_bytes -= bytes;
    run_free((usize)ptr, bytes);
}

__attribute__((export_name("__mtn_live_bytes"))) usize __mtn_live_bytes(void) { return live_bytes; }

/* ------------------------------------------------------------------ dprintf ------------------------------- */
/* Supports exactly what the generated code uses: literal text, %lld %llu %g %s %.*s. A `%g` that is the last
 * conversion followed by "\n" is handed to the host as one call (the host formats it like C's printf). */

static void put_u64(char *buf, int *len, u64 v) {
    char tmp[24];
    int n = 0;
    do {
        tmp[n++] = (char)('0' + v % 10);
        v /= 10;
    } while (v);
    while (n) buf[(*len)++] = tmp[--n];
}

int dprintf(int fd, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    char buf[128];
    int len = 0;
#define FLUSH() do { if (len) { write(fd, buf, (usize)len); len = 0; } } while (0)
    while (*fmt) {
        if (*fmt != '%') {
            if (len == (int)sizeof buf) FLUSH();
            buf[len++] = *fmt++;
            continue;
        }
        fmt++;
        if (fmt[0] == 'l' && fmt[1] == 'l' && fmt[2] == 'd') {
            fmt += 3;
            i64 v = va_arg(ap, i64);
            if (len > (int)sizeof buf - 24) FLUSH();
            if (v < 0) {
                buf[len++] = '-';
                put_u64(buf, &len, (u64)0 - (u64)v);
            } else {
                put_u64(buf, &len, (u64)v);
            }
        } else if (fmt[0] == 'l' && fmt[1] == 'l' && fmt[2] == 'u') {
            fmt += 3;
            u64 v = va_arg(ap, u64);
            if (len > (int)sizeof buf - 24) FLUSH();
            put_u64(buf, &len, v);
        } else if (fmt[0] == 'g') {
            fmt++;
            double v = va_arg(ap, double);
            FLUSH();
            int nl = 0;
            if (fmt[0] == '\n' && fmt[1] == 0) {
                nl = 1;
                fmt++;
            }
            mtn_host_fmt_f64(fd, v, nl);
        } else if (fmt[0] == 's') {
            fmt++;
            const char *s = va_arg(ap, const char *);
            FLUSH();
            write(fd, s, strlen(s));
        } else if (fmt[0] == '.' && fmt[1] == '*' && fmt[2] == 's') {
            fmt += 3;
            int n = va_arg(ap, int);
            const char *s = va_arg(ap, const char *);
            FLUSH();
            write(fd, s, (usize)n);
        } else {
            if (len == (int)sizeof buf) FLUSH();
            buf[len++] = '%';
        }
    }
    FLUSH();
    va_end(ap);
    return 0;
}

/* ------------------------------------------------------------------ 128-bit helpers ------------------------ */

static inline u64 dbits(double x) { return __builtin_bit_cast(u64, x); }
static inline double dfrom(u64 b) { return __builtin_bit_cast(double, b); }

typedef unsigned __int128 u128;
typedef __int128 i128;

static inline u64 lo64(u128 x) { return (u64)x; }
static inline u64 hi64(u128 x) { return (u64)(x >> 64); }

/* 64x64 -> 128 by 32-bit limbs (no use of `*` on 128-bit values, so nothing here calls back into __multi3) */
static void mul64(u64 a, u64 b, u64 *hi, u64 *lo) {
    u64 a0 = a & 0xffffffffu, a1 = a >> 32, b0 = b & 0xffffffffu, b1 = b >> 32;
    u64 p00 = a0 * b0, p01 = a0 * b1, p10 = a1 * b0, p11 = a1 * b1;
    u64 mid = (p00 >> 32) + (p01 & 0xffffffffu) + (p10 & 0xffffffffu);
    *lo = (p00 & 0xffffffffu) | (mid << 32);
    *hi = p11 + (p01 >> 32) + (p10 >> 32) + (mid >> 32);
}

static u128 make(u64 hi, u64 lo) { return ((u128)hi << 64) | lo; }

i128 __multi3(i128 a, i128 b) {
    u64 al = lo64((u128)a), ah = hi64((u128)a), bl = lo64((u128)b), bh = hi64((u128)b);
    u64 h, l;
    mul64(al, bl, &h, &l);
    h += al * bh + ah * bl;
    return (i128)make(h, l);
}

i128 __ashlti3(i128 a, int b) {
    u64 lo = lo64((u128)a), hi = hi64((u128)a);
    b &= 127;
    if (b == 0) return a;
    if (b >= 64) return (i128)make(lo << (b - 64), 0);
    return (i128)make((hi << b) | (lo >> (64 - b)), lo << b);
}

i128 __lshrti3(i128 a, int b) {
    u64 lo = lo64((u128)a), hi = hi64((u128)a);
    b &= 127;
    if (b == 0) return a;
    if (b >= 64) return (i128)make(0, hi >> (b - 64));
    return (i128)make(hi >> b, (lo >> b) | (hi << (64 - b)));
}

i128 __ashrti3(i128 a, int b) {
    u64 lo = lo64((u128)a), hi = hi64((u128)a);
    i64 shi = (i64)hi;
    b &= 127;
    if (b == 0) return a;
    if (b >= 64) return (i128)make((u64)(shi >> 63), (u64)(shi >> (b - 64)));
    return (i128)make((u64)(shi >> b), (lo >> b) | (hi << (64 - b)));
}

/* unsigned division by shift-and-subtract; also yields the remainder */
static u128 udivmod(u128 n, u128 d, u128 *rem) {
    if (hi64(d) == 0 && hi64(n) == 0) {
        u64 q = lo64(n) / lo64(d);
        if (rem) *rem = lo64(n) - q * lo64(d);
        return q;
    }
    u128 q = 0, r = 0;
    for (int i = 127; i >= 0; i--) {
        r = (u128)__ashlti3((i128)r, 1) | (u128)(((n >> i) & 1) ? 1 : 0);
        if (r >= d) {
            r -= d;
            q |= (u128)1 << i;
        }
    }
    if (rem) *rem = r;
    return q;
}

u128 __udivti3(u128 a, u128 b) { return udivmod(a, b, 0); }
u128 __umodti3(u128 a, u128 b) {
    u128 r;
    udivmod(a, b, &r);
    return r;
}
i128 __divti3(i128 a, i128 b) {
    int neg = (a < 0) != (b < 0);
    u128 ua = a < 0 ? (u128)0 - (u128)a : (u128)a;
    u128 ub = b < 0 ? (u128)0 - (u128)b : (u128)b;
    u128 q = udivmod(ua, ub, 0);
    return (i128)(neg ? (u128)0 - q : q);
}
i128 __modti3(i128 a, i128 b) {
    u128 ua = a < 0 ? (u128)0 - (u128)a : (u128)a;
    u128 ub = b < 0 ? (u128)0 - (u128)b : (u128)b;
    u128 r;
    udivmod(ua, ub, &r);
    return (i128)(a < 0 ? (u128)0 - r : r);
}

/* signed multiply with overflow flag (`llvm.smul.with.overflow.i128`) */
i128 __muloti4(i128 a, i128 b, int *of) {
    const u128 TOP = (u128)1 << 127;
    *of = 0;
    if ((u128)a == TOP || (u128)b == TOP) {
        if (a == 0 || b == 0) return 0;
        if (a == 1) return b;
        if (b == 1) return a;
        *of = 1;
        return __multi3(a, b);
    }
    int neg = (a < 0) != (b < 0);
    u128 ua = a < 0 ? (u128)0 - (u128)a : (u128)a;
    u128 ub = b < 0 ? (u128)0 - (u128)b : (u128)b;
    u64 ah = hi64(ua), al = lo64(ua), bh = hi64(ub), bl = lo64(ub);
    if (ah != 0 && bh != 0) {
        *of = 1;
        return __multi3(a, b);
    }
    if (bh != 0) { /* make `b` the operand that fits in 64 bits */
        u64 t = ah; ah = bh; bh = t;
        t = al; al = bl; bl = t;
    }
    u64 h0, l0, h1, l1;
    mul64(al, bl, &h0, &l0);
    mul64(ah, bl, &h1, &l1);
    u64 top = h0 + l1;
    if (h1 != 0 || top < h0) *of = 1;
    u128 mag = make(top, l0);
    if (neg ? mag > TOP : mag >= TOP) *of = 1;
    return (i128)(neg ? (u128)0 - mag : mag);
}

/* 128-bit integer <-> float conversions (correct rounding: the top 64 bits plus a sticky bit are converted by
 * the hardware conversion, then scaled exactly by a power of two) */
static int clz128(u128 x) { return hi64(x) ? __builtin_clzll(hi64(x)) : 64 + __builtin_clzll(lo64(x)); }

static double u128_to_double(u128 x) {
    if (x == 0) return 0.0;
    int n = 128 - clz128(x); /* bit length */
    if (n <= 64) return (double)lo64(x);
    int sh = n - 64;
    u128 top = x >> sh;
    u64 t = lo64(top) | ((x & (((u128)1 << sh) - 1)) != 0 ? 1u : 0u);
    double d = (double)t;
    while (sh > 0) {
        int k = sh > 1000 ? 1000 : sh;
        d *= dfrom((u64)(k + 1023) << 52);
        sh -= k;
    }
    return d;
}
static float u128_to_float(u128 x) {
    if (x == 0) return 0.0f;
    int n = 128 - clz128(x);
    if (n <= 64) return (float)lo64(x);
    int sh = n - 64;
    u128 top = x >> sh;
    u64 t = lo64(top) | ((x & (((u128)1 << sh) - 1)) != 0 ? 1u : 0u);
    float d = (float)t;
    return d * (float)dfrom((u64)(sh + 1023) << 52);
}
double __floatuntidf(u128 x) { return u128_to_double(x); }
double __floattidf(i128 x) { return x < 0 ? -u128_to_double((u128)0 - (u128)x) : u128_to_double((u128)x); }
float __floatuntisf(u128 x) { return u128_to_float(x); }
float __floattisf(i128 x) { return x < 0 ? -u128_to_float((u128)0 - (u128)x) : u128_to_float((u128)x); }

static u128 double_to_u128(double a, int *neg, int *sat) {
    u64 b = dbits(a);
    *neg = (int)(b >> 63);
    int e = (int)((b >> 52) & 0x7ff) - 1075;
    u64 m = (b & ((1ull << 52) - 1)) | (1ull << 52);
    *sat = 0;
    if (((b >> 52) & 0x7ff) < 1023) return 0; /* |a| < 1 */
    if (e >= 76) { *sat = 1; return 0; }       /* |a| >= 2^128 */
    return e >= 0 ? (u128)m << e : (u128)(m >> -e);
}
u128 __fixunsdfti(double a) {
    int neg, sat;
    u128 r = double_to_u128(a, &neg, &sat);
    if (neg) return 0;
    return sat ? ~(u128)0 : r;
}
i128 __fixdfti(double a) {
    int neg, sat;
    u128 r = double_to_u128(a, &neg, &sat);
    const u128 TOP = (u128)1 << 127;
    if (sat || r > TOP || (r == TOP && !neg)) return (i128)(neg ? TOP : TOP - 1); /* saturate */
    return (i128)(neg ? (u128)0 - r : r);
}
u128 __fixunssfti(float a) { return __fixunsdfti((double)a); }
i128 __fixsfti(float a) { return __fixdfti((double)a); }

/* ------------------------------------------------------------------ math: fmod, pow ----------------------- */


double fmod(double x, double y) {
    u64 ux = dbits(x), uy = dbits(y);
    int ex = (int)((ux >> 52) & 0x7ff), ey = (int)((uy >> 52) & 0x7ff);
    u64 sx = ux >> 63;
    if ((uy << 1) == 0 || ex == 0x7ff || (uy << 1) > 0x7ffull << 53) return (x * y) / (x * y);
    if ((ux << 1) <= (uy << 1)) {
        if ((ux << 1) == (uy << 1)) return dfrom(sx << 63);
        return x;
    }
    u64 mx, my;
    if (ex == 0) {
        ex = 1;
        mx = ux & ((1ull << 52) - 1);
        while (!(mx >> 52)) { mx <<= 1; ex--; }
    } else {
        mx = (ux & ((1ull << 52) - 1)) | (1ull << 52);
    }
    if (ey == 0) {
        ey = 1;
        my = uy & ((1ull << 52) - 1);
        while (!(my >> 52)) { my <<= 1; ey--; }
    } else {
        my = (uy & ((1ull << 52) - 1)) | (1ull << 52);
    }
    for (; ex > ey; ex--) {
        if (mx >= my) {
            if (mx == my) return dfrom(sx << 63);
            mx -= my;
        }
        mx <<= 1;
    }
    if (mx >= my) {
        if (mx == my) return dfrom(sx << 63);
        mx -= my;
    }
    while (!(mx >> 52)) { mx <<= 1; ex--; }
    if (ex > 0) mx = (mx - (1ull << 52)) | ((u64)ex << 52);
    else mx >>= (1 - ex);
    return dfrom(mx | (sx << 63));
}

float fmodf(float x, float y) { return (float)fmod((double)x, (double)y); }

/* pow: log and exp in double-double arithmetic (about 100 bits), so the rounded result equals the correctly
 * rounded value except in astronomically rare cases; glibc's pow is correctly rounded in nearly all cases too. */
typedef struct { double h, l; } dd;

static dd two_sum(double a, double b) {
    double s = a + b, bb = s - a;
    dd r = { s, (a - (s - bb)) + (b - bb) };
    return r;
}
static dd quick_two_sum(double a, double b) {
    double s = a + b;
    dd r = { s, b - (s - a) };
    return r;
}
static void split(double a, double *hi, double *lo) { /* Veltkamp split (wasm has no fused multiply-add) */
    double t = 134217729.0 * a;
    *hi = t - (t - a);
    *lo = a - *hi;
}
static dd two_prod(double a, double b) {
    double p = a * b, ah, al, bh, bl;
    split(a, &ah, &al);
    split(b, &bh, &bl);
    dd r = { p, ((ah * bh - p) + ah * bl + al * bh) + al * bl };
    return r;
}
static dd dd_add(dd a, dd b) {
    dd s = two_sum(a.h, b.h), t = two_sum(a.l, b.l);
    s.l += t.h;
    s = quick_two_sum(s.h, s.l);
    s.l += t.l;
    return quick_two_sum(s.h, s.l);
}
static dd dd_mul(dd a, dd b) {
    dd p = two_prod(a.h, b.h);
    p.l += a.h * b.l + a.l * b.h;
    return quick_two_sum(p.h, p.l);
}
static dd dd_div(dd a, dd b) {
    double q1 = a.h / b.h;
    dd r = dd_add(a, (dd){ -0.0, 0.0 });
    dd p = dd_mul((dd){ q1, 0.0 }, b);
    r = dd_add(r, (dd){ -p.h, -p.l });
    double q2 = r.h / b.h;
    p = dd_mul((dd){ q2, 0.0 }, b);
    r = dd_add(r, (dd){ -p.h, -p.l });
    double q3 = r.h / b.h;
    dd q = quick_two_sum(q1, q2);
    return dd_add(q, (dd){ q3, 0.0 });
}

static const dd LN2 = { 6.93147180559945286227e-01, 2.31904681384629955842e-17 };

/* ln(x) for finite x > 0, as double-double */
static dd dd_log(double x) {
    u64 b = dbits(x);
    int e = 0;
    if (((b >> 52) & 0x7ff) == 0) { /* subnormal: scale up */
        x *= 18014398509481984.0; /* 2^54 */
        b = dbits(x);
        e = -54;
    }
    e += (int)((b >> 52) & 0x7ff) - 1023;
    double m = dfrom((b & ((1ull << 52) - 1)) | (1023ull << 52)); /* [1,2) */
    if (m > 1.4142135623730951) { m *= 0.5; e++; }
    /* ln m = 2 atanh(z), z = (m-1)/(m+1) */
    dd num = two_sum(m, -1.0), den = two_sum(m, 1.0);
    dd z = dd_div(num, den);
    dd z2 = dd_mul(z, z);
    dd sum = { 0.0, 0.0 }, term = z;
    for (int k = 1; k < 80; k += 2) {
        dd t = dd_div(term, (dd){ (double)k, 0.0 });
        sum = dd_add(sum, t);
        term = dd_mul(term, z2);
        if (__builtin_fabs(term.h) < 1e-36) break;
    }
    sum = dd_add(sum, sum);
    dd el = dd_mul((dd){ (double)e, 0.0 }, LN2);
    return dd_add(sum, el);
}

/* exp of a double-double, result as a double (handles overflow/underflow/subnormals by the caller's range) */
static double dd_exp_to_double(dd a) {
    double kf = __builtin_rint(a.h / LN2.h);
    dd r = dd_add(a, dd_mul((dd){ -kf, 0.0 }, LN2));
    /* reduce further: r / 2^8, then square 8 times */
    r.h *= 1.0 / 256.0;
    r.l *= 1.0 / 256.0;
    dd sum = { 1.0, 0.0 }, term = { 1.0, 0.0 };
    for (int i = 1; i < 40; i++) {
        term = dd_mul(term, r);
        term = dd_div(term, (dd){ (double)i, 0.0 });
        sum = dd_add(sum, term);
        if (__builtin_fabs(term.h) < 1e-36) break;
    }
    for (int i = 0; i < 8; i++) sum = dd_mul(sum, sum);
    double v = sum.h + sum.l;
    int k = (int)kf;
    /* scale by 2^k in steps so that subnormal results round once */
    while (k > 1000) { v *= 0x1p1000; k -= 1000; }
    while (k < -1000) { v *= 0x1p-1000; k += 1000; }
    return v * dfrom((u64)(k + 1023) << 52);
}

static int is_int_d(double y) { return __builtin_fabs(y) >= 4503599627370496.0 || y == __builtin_rint(y); }
static int is_odd_int(double y) {
    if (__builtin_fabs(y) >= 9007199254740992.0) return 0;
    double h = y * 0.5;
    return y == __builtin_rint(y) && h != __builtin_rint(h);
}

double pow(double x, double y) {
    const double inf = __builtin_inf();
    if (y == 0.0) return 1.0;
    if (x == 1.0) return 1.0;
    if (x != x || y != y) return x + y;
    if (__builtin_fabs(y) == inf) {
        double ax = __builtin_fabs(x);
        if (ax == 1.0) return 1.0;
        return ((ax > 1.0) == (y > 0)) ? inf : 0.0;
    }
    int xneg = (int)(dbits(x) >> 63);
    if (x == 0.0) {
        int odd = is_odd_int(y);
        if (y < 0) return (xneg && odd) ? -inf : inf;
        return (xneg && odd) ? -0.0 : 0.0;
    }
    if (__builtin_fabs(x) == inf) {
        int odd = is_odd_int(y);
        if (y < 0) return (xneg && odd) ? -0.0 : 0.0;
        return (xneg && odd) ? -inf : inf;
    }
    int sign = 0;
    if (xneg) {
        if (!is_int_d(y)) return (x - x) / (x - x); /* NaN */
        sign = is_odd_int(y);
        x = -x;
    }
    dd l = dd_log(x);
    dd p = dd_mul(l, (dd){ y, 0.0 });
    double r;
    if (p.h > 710.0) r = inf;
    else if (p.h < -746.0) r = 0.0;
    else r = dd_exp_to_double(p);
    return sign ? -r : r;
}

float powf(float x, float y) { return (float)pow((double)x, (double)y); }

/* ------------------------------------------------------------------ entry ---------------------------------- */

extern int __mtn_main(void); /* the generated `main` wrapper (named `__mtn_main` for wasm) */

#ifndef MTN_NO_START
#ifdef MTN_ASYNC
extern int __mtn_async_start(void);
__attribute__((export_name("_start"))) int _start(void) { return __mtn_async_start(); }
#else
__attribute__((export_name("_start"))) int _start(void) { return __mtn_main(); }
#endif
#endif

/* ================================================================================================================
 * Concurrency on wasm (Phase 15 M6; Document 21 §9.9). The same entry points as `runtime/mtn_rt.c`, single-threaded.
 *
 *  - There is one thread. A task is a closure (`K_SYNC`), a coroutine frame (`K_FUTURE`) or an actor mailbox
 *    (`K_ACTOR`). Ready tasks sit in ONE FIFO queue; a new task is queued behind the ready ones.
 *  - A task runs when the program BLOCKS (`join`, `recv` on an empty channel, `send` on a full one, `select`, a lock
 *    that is taken, `sleepMs`/`yieldNow`), when `main` returns (`__mtn_rt_shutdown` waits for every task and
 *    mailbox) or when another task suspends. A blocking operation of synchronous code RUNS OTHER READY TASKS ON THE
 *    CURRENT STACK until its condition holds ("help while waiting", rule 2).
 *  - If the condition is false, no task is ready and no timer is pending, the program ends with `panic`
 *    "deadlock: no task can make progress" and exit code 101 (rule 3; native would hang). A timer is waited for with
 *    `nowMs` while other tasks run (rule 4).
 *  - Because a helped task sits ABOVE the blocked frame on the one stack, it cannot let that frame continue before it
 *    returns itself. A helped task that blocks on something only the frame below can provide (for example a full
 *    bounded channel that the frame below drains after it resumes) therefore ends in the deadlock panic. That is
 *    the documented limit of the single-stack design (PROGRESS register 205); async tasks (`await`) do not have it
 *    because they suspend instead of blocking.
 *  - Every allocation goes through `__mtn_alloc`/`__mtn_dealloc`, and everything is freed by `__mtn_rt_shutdown`
 *    or when the last handle goes away, so `liveBytes()` is 0 at the end.
 * ============================================================================================================== */

typedef void (*thunk_fn)(void *code, void *env, void *out);
typedef void (*drop_fn)(void *slot);
typedef int (*poll_fn)(void *hdl);
typedef void (*take_fn)(void *hdl, void *out);
typedef void (*destroy_fn)(void *hdl);
typedef void (*dispatch_fn)(void *state, void *msg);

enum { K_SYNC = 0, K_FUTURE = 1, K_ACTOR = 3 };
#define ACTOR_BATCH 64
enum { S_QUEUED = 0, S_RUNNING = 1, S_NOTIFIED = 2, S_IDLE = 3 };

struct Chan;
typedef struct Task {
    int kind;
    thunk_fn thunk;
    void *code, *env;
    void *hdl;
    poll_fn poll;
    take_fn take;
    destroy_fn destroy;
    void *res;
    usize res_size;
    drop_fn res_drop;
    int done;
    int handle_alive;
    int state;
    int yielded;
    struct Task *waiters;
    struct Task *wait_next;
    struct Task *waiting_on;
    struct Chan *chan_wait;
    struct Task *chan_next;
    struct Task *next, *prev;
    void (*export_done)(void *res, i32 id); /* `export async fn`: hands the result to the glue (§9.13 item 1) */
    i32 export_id;
    int (*main_done)(void *res);           /* `async fn main` under the host: computes the exit code */
} Task;

typedef struct Msg {
    struct Msg *next;
    u64 pad; /* the payload starts 16 bytes after the node */
} Msg;

typedef struct Actor {
    Task task;
    void *state;
    usize state_size;
    dispatch_fn dispatch;
    drop_fn drop_state;
    usize msg_size;
    Msg *head, *tail;
    int scheduled;
    struct Actor *all_next;
} Actor;

typedef struct {
    u64 when;
    Task *t;
} TimerEnt;

static Task *g_qhead, *g_qtail; /* ready queue */
static long g_pending;          /* tasks not yet finished (queued, running or waiting) */
static Task *t_cur;             /* the future task being polled right now */
static Actor *g_actors;
static i32 g_exit_code;
static int g_code_set;    /* `main` has ended with this exit code */
static long g_hostpend;   /* promises of the host that tasks wait for (Document 21 §9.13 item 4) */
static TimerEnt *g_heap;
static usize g_nheap, g_capheap;

static void *rt_alloc(usize n) {
    void *p = __mtn_alloc(n ? n : 1, 16);
    memset(p, 0, n ? n : 1);
    return p;
}
static void rt_free(void *p, usize n) { __mtn_dealloc(p, n ? n : 1, 16); }

static __attribute__((noreturn)) void rt_panic(const char *msg) {
    write(2, "thread 'main' panicked: ", 24);
    usize n = 0;
    while (msg[n]) n++;
    write(2, msg, n);
    write(2, "\n", 1);
    exit(101);
}

static u64 now_ns(void) { return (u64)(mtn_host_now_ms() * 1000000.0); }

static void q_push_back(Task *t) {
    t->next = 0;
    t->prev = g_qtail;
    if (g_qtail) g_qtail->next = t; else g_qhead = t;
    g_qtail = t;
}
static void q_push_front(Task *t) {
    t->prev = 0;
    t->next = g_qhead;
    if (g_qhead) g_qhead->prev = t; else g_qtail = t;
    g_qhead = t;
}
static void q_remove(Task *t) {
    if (t->prev) t->prev->next = t->next; else g_qhead = t->next;
    if (t->next) t->next->prev = t->prev; else g_qtail = t->prev;
    t->next = t->prev = 0;
}

static void enqueue(Task *t, int front) {
    t->state = S_QUEUED;
    if (front) q_push_front(t); else q_push_back(t);
}

static void task_free(Task *t) {
    rt_free(t->res, t->res_size);
    rt_free(t, sizeof(Task));
}

static void wake(Task *t) {
    if (t->done) return;
    if (t->state == S_RUNNING) t->state = S_NOTIFIED;
    else if (t->state == S_IDLE) enqueue(t, 0);
}

static int finish(Task *t) {
    t->done = 1;
    g_pending--;
    for (Task *w = t->waiters; w;) {
        Task *n = w->wait_next;
        w->waiting_on = 0;
        w->wait_next = 0;
        wake(w);
        w = n;
    }
    t->waiters = 0;
    return !t->handle_alive;
}

/* ---- timers (min-heap) ---- */
static void heap_push(u64 when, Task *t) {
    if (g_nheap == g_capheap) {
        usize nc = g_capheap ? g_capheap * 2 : 64;
        TimerEnt *nh = rt_alloc(nc * sizeof(TimerEnt));
        if (g_heap) {
            memcpy(nh, g_heap, g_nheap * sizeof(TimerEnt));
            rt_free(g_heap, g_capheap * sizeof(TimerEnt));
        }
        g_heap = nh;
        g_capheap = nc;
    }
    usize i = g_nheap++;
    while (i > 0 && g_heap[(i - 1) / 2].when > when) {
        g_heap[i] = g_heap[(i - 1) / 2];
        i = (i - 1) / 2;
    }
    g_heap[i].when = when;
    g_heap[i].t = t;
}
static TimerEnt heap_pop(void) {
    TimerEnt top = g_heap[0];
    TimerEnt last = g_heap[--g_nheap];
    usize i = 0;
    for (;;) {
        usize c = 2 * i + 1;
        if (c >= g_nheap) break;
        if (c + 1 < g_nheap && g_heap[c + 1].when < g_heap[c].when) c++;
        if (g_heap[c].when >= last.when) break;
        g_heap[i] = g_heap[c];
        i = c;
    }
    if (g_nheap) g_heap[i] = last;
    return top;
}
/* wakes every task whose deadline has passed; returns how many */
static int fire_timers(void) {
    int n = 0;
    if (!g_nheap) return 0;
    u64 now = now_ns();
    while (g_nheap && g_heap[0].when <= now) {
        TimerEnt e = heap_pop();
        wake(e.t);
        n++;
    }
    return n;
}

/* ---- running tasks ---- */
static void run_actor(Task *t) {
    Actor *a = (Actor *)t;
    for (int n = 0; n < ACTOR_BATCH; n++) {
        Msg *m = a->head;
        if (!m) {
            a->scheduled = 0;
            g_pending--;
            return;
        }
        a->head = m->next;
        if (!a->head) a->tail = 0;
        Task *saved = t_cur;
        t_cur = 0;
        a->dispatch(a->state, (char *)m + 16); /* the handler owns the message */
        t_cur = saved;
        rt_free(m, 16 + a->msg_size);
    }
    if (a->head) {
        enqueue(t, 0);
    } else {
        a->scheduled = 0;
        g_pending--;
    }
}

static void run_task(Task *t) {
    Task *saved = t_cur;
    t->state = S_RUNNING;
    if (t->kind == K_ACTOR) {
        run_actor(t);
        return;
    }
    if (t->kind == K_SYNC) {
        t_cur = 0;
        t->thunk(t->code, t->env, t->res);
        t_cur = saved;
    } else {
        t_cur = t;
        int done = t->poll(t->hdl);
        t_cur = saved;
        if (!done) {
            if (t->state == S_NOTIFIED) {
                int y = t->yielded;
                t->yielded = 0;
                enqueue(t, y);
            } else {
                t->state = S_IDLE;
            }
            return;
        }
        if (t->res_size) t->take(t->hdl, t->res);
        t->destroy(t->hdl);
        t->hdl = 0;
        if (t->export_done) { /* the value moves to the glue */
            t->export_done(t->res, t->export_id);
            t->res_drop = 0;
        }
        if (t->main_done) {
            g_exit_code = t->main_done(t->res);
            g_code_set = 1;
            t->res_drop = 0;
        }
    }
    if (finish(t)) {
        if (t->res_drop) t->res_drop(t->res);
        task_free(t);
    }
}

/* runs the first ready task; 0 if none is ready */
static int run_one(void) {
    Task *t = g_qhead;
    if (!t) return 0;
    q_remove(t);
    run_task(t);
    return 1;
}

/* The one blocking primitive: runs other tasks (and waits for timers) until `ready(arg)` holds.
 * Every active call is a frame of a list on the C stack (innermost first). When nothing can run, the frames
 * below the innermost one are asked whether they could continue: if one could, the program is stuck only
 * because that frame sits under this one (Doc 21 §9.9 rule 6: stack inversion); if none could, it is a real
 * deadlock (rule 3). The `ready` functions only read state, so asking is harmless. */
typedef struct WaitFrame { int (*ready)(void *); void *arg; struct WaitFrame *outer; } WaitFrame;
static WaitFrame *g_wait_top;

static void block_until(int (*ready)(void *), void *arg) {
    WaitFrame me = {ready, arg, g_wait_top};
    g_wait_top = &me;
    while (!ready(arg)) {
        fire_timers();
        if (run_one()) continue;
        if (g_nheap) { /* nothing ready: wait for the earliest timer (other tasks cannot run before it) */
            u64 when = g_heap[0].when;
            while (now_ns() < when) {}
            continue;
        }
        if (g_hostpend > 0)
            rt_panic("a synchronous wait cannot finish while it waits for a JavaScript promise; use `await`");
        for (WaitFrame *f = me.outer; f; f = f->outer)
            if (f->ready(f->arg))
                rt_panic("synchronous tasks are blocked inside each other: the task below could continue, but it sits under the task that is waiting (the wasm build without --threads has one call stack). Use `async` tasks, or the threaded build planned for Phase 22.");
        rt_panic("deadlock: no task can make progress");
    }
    g_wait_top = me.outer;
}

void __mtn_rt_init(void) {}

static Task *task_new(int kind, usize res_size, drop_fn res_drop) {
    Task *t = rt_alloc(sizeof(Task));
    t->res = rt_alloc(res_size);
    t->kind = kind;
    t->res_size = res_size;
    t->res_drop = res_drop;
    t->handle_alive = 1;
    return t;
}

static void register_task(Task *t) {
    g_pending++;
    enqueue(t, 0);
}

void *__mtn_rt_spawn(thunk_fn thunk, void *code, void *env, usize res_size, drop_fn res_drop) {
    Task *t = task_new(K_SYNC, res_size, res_drop);
    t->thunk = thunk;
    t->code = code;
    t->env = env;
    register_task(t);
    return t;
}

static Task *spawn_future_impl(void *hdl, poll_fn poll, take_fn take, destroy_fn destroy, usize res_size, drop_fn res_drop) {
    Task *t = task_new(K_FUTURE, res_size, res_drop);
    t->hdl = hdl;
    t->poll = poll;
    t->take = take;
    t->destroy = destroy;
    register_task(t);
    return t;
}

void *__mtn_rt_spawn_future(void *hdl, poll_fn poll, take_fn take, destroy_fn destroy, usize res_size, drop_fn res_drop) {
    return spawn_future_impl(hdl, poll, take, destroy, res_size, res_drop);
}

void *__mtn_rt_actor_new(dispatch_fn dispatch, drop_fn drop_state, usize state_size, usize msg_size) {
    Actor *a = rt_alloc(sizeof(Actor));
    a->state = rt_alloc(state_size);
    a->state_size = state_size;
    a->dispatch = dispatch;
    a->drop_state = drop_state;
    a->msg_size = msg_size;
    a->task.kind = K_ACTOR;
    a->all_next = g_actors;
    g_actors = a;
    return a;
}

void *__mtn_rt_actor_state(void *actor) { return ((Actor *)actor)->state; }

void __mtn_rt_actor_send(void *actor, void *msg) {
    Actor *a = actor;
    Msg *m = rt_alloc(16 + a->msg_size);
    memcpy((char *)m + 16, msg, a->msg_size);
    if (a->tail) a->tail->next = m; else a->head = m;
    a->tail = m;
    if (!a->scheduled) {
        a->scheduled = 1;
        g_pending++;
        enqueue(&a->task, 0);
    }
}

static int join_ready(void *p) { return ((Task *)p)->done; }

void __mtn_rt_join(void *h, void *out) {
    Task *t = h;
    if (!t->done && t->state == S_QUEUED && t->kind == K_SYNC) { /* run exactly that task now, as native does */
        q_remove(t);
        run_task(t);
    }
    block_until(join_ready, t);
    t->handle_alive = 0;
    if (t->res_size) memcpy(out, t->res, t->res_size);
    task_free(t);
}

int __mtn_rt_await_join(void *h, void *out) {
    Task *t = h;
    if (t->done) {
        t->handle_alive = 0;
        if (t->res_size) memcpy(out, t->res, t->res_size);
        task_free(t);
        return 1;
    }
    Task *me = t_cur;
    if (!me) rt_panic("runtime: `await` outside a task");
    if (me->waiting_on != t) {
        me->waiting_on = t;
        me->wait_next = t->waiters;
        t->waiters = me;
    }
    return 0;
}

void __mtn_rt_yield(void) {
    Task *me = t_cur;
    if (!me) { /* `yieldNow()` in synchronous code: let the other ready tasks run once */
        int n = 0;
        for (Task *x = g_qhead; x; x = x->next) n++;
        while (n-- > 0 && run_one()) {}
        return;
    }
    me->yielded = 1;
    me->state = S_NOTIFIED;
}

u64 __mtn_rt_deadline_ns(u64 ms) {
    u64 now = now_ns();
    u64 add = ms > (~(u64)0 - now) / 1000000ull ? ~(u64)0 - now : ms * 1000000ull;
    return now + add;
}

static int sleep_ready(void *p) {
    return now_ns() >= *(u64 *)p;
}

int __mtn_rt_sleep_wait(u64 deadline, unsigned char *registered) {
    if (now_ns() >= deadline) return 1;
    if (!*registered) {
        Task *me = t_cur;
        if (!me) { /* synchronous `sleepMs`: other tasks run meanwhile, then we wait out the rest */
            u64 d = deadline;
            while (!sleep_ready(&d)) {
                fire_timers();
                if (!run_one()) {
                    while (!sleep_ready(&d)) {}
                }
            }
            return 1;
        }
        *registered = 1;
        heap_push(deadline, me);
    }
    return 0;
}

void __mtn_rt_handle_drop(void *h) {
    Task *t = h;
    if (!t) return;
    t->handle_alive = 0;
    if (t->done) {
        if (t->res_drop) t->res_drop(t->res);
        task_free(t);
    }
}

void __mtn_rt_block_on(void *hdl, poll_fn poll, take_fn take, destroy_fn destroy, usize res_size, drop_fn res_drop, void *out) {
    Task *t = spawn_future_impl(hdl, poll, take, destroy, res_size, res_drop);
    __mtn_rt_join(t, out);
}

void __mtn_rt_pin_to_core(usize n) { (void)n; }

__attribute__((unused)) static int idle_ready(void *p) {
    (void)p;
    return g_pending == 0;
}

static void free_runtime(void) {
    while (g_actors) {
        Actor *a = g_actors;
        g_actors = a->all_next;
        if (a->drop_state) a->drop_state(a->state);
        rt_free(a->state, a->state_size);
        rt_free(a, sizeof(Actor));
    }
    if (g_heap) rt_free(g_heap, g_capheap * sizeof(TimerEnt));
    g_heap = 0;
    g_capheap = g_nheap = 0;
}

#ifdef MTN_ASYNC
static void pump(void);
void __mtn_rt_shutdown(void) { pump(); } /* the host waits for the rest (`settle(0, code)`) */
#else
void __mtn_rt_shutdown(void) {
    block_until(idle_ready, 0);
    free_runtime();
}
#endif

/* ---- locks (`[8 x i32]`, all zero = unlocked) ---- */
typedef struct {
    u32 next, serving, parked, readers, wparked, pad[3];
} mtn_lk;

typedef struct { mtn_lk *l; u32 t; } GateWait;
static int gate_ready(void *p) { GateWait *g = p; return g->l->serving == g->t; }
static void gate_lock(mtn_lk *l) {
    GateWait g = {l, l->next++};
    block_until(gate_ready, &g);
}
static int gate_try(mtn_lk *l) {
    if (l->next != l->serving) return 0;
    l->next++;
    return 1;
}
static void gate_unlock(mtn_lk *l) { l->serving++; }

void __mtn_lock_mutex_lock(void *p) { gate_lock(p); }
int __mtn_lock_mutex_trylock(void *p) { return gate_try(p); }
void __mtn_lock_mutex_unlock(void *p) { gate_unlock(p); }

static int no_readers(void *p) { return ((mtn_lk *)p)->readers == 0; }
void __mtn_lock_rw_write(void *p) {
    mtn_lk *l = p;
    gate_lock(l);
    block_until(no_readers, l);
}
int __mtn_lock_rw_try_write(void *p) {
    mtn_lk *l = p;
    if (!gate_try(l)) return 0;
    if (l->readers != 0) {
        gate_unlock(l);
        return 0;
    }
    return 1;
}
void __mtn_lock_rw_write_unlock(void *p) { gate_unlock(p); }
void __mtn_lock_rw_read(void *p) {
    mtn_lk *l = p;
    gate_lock(l);
    l->readers++;
    gate_unlock(l);
}
int __mtn_lock_rw_try_read(void *p) {
    mtn_lk *l = p;
    if (!gate_try(l)) return 0;
    l->readers++;
    gate_unlock(l);
    return 1;
}
void __mtn_lock_rw_read_unlock(void *p) { ((mtn_lk *)p)->readers--; }

static int flag_clear(void *p) { return *(u32 *)p == 0; }
void __mtn_lock_spin_acquire(void *p) {
    block_until(flag_clear, p);
    *(u32 *)p = 1;
}
int __mtn_lock_spin_try(void *p) {
    u32 *f = p;
    if (*f) return 0;
    *f = 1;
    return 1;
}
void __mtn_lock_spin_release(void *p) { *(u32 *)p = 0; }

/* ---- channels ---- */
struct SelReg;
typedef struct SelReg {
    struct Chan *c;
    Task *task;
    void *w; /* unused on wasm (a synchronous select polls); kept so that the slot size matches the compiler's frame */
    struct SelReg *next;
} SelReg;

typedef struct Chan {
    usize esize, ealign, stride, lim;
    drop_fn drop;
    int bounded;
    unsigned char *buf;
    usize cap_cells, bufbytes, head, count;
    int senders, receivers, refs;
    Task *rq, *sq;
    SelReg *rsel;
} Chan;

static usize ch_align_up(usize v, usize a) { return (v + a - 1) / a * a; }

void *__mtn_chan_new(u64 esize_, u64 ealign_, drop_fn drop, u64 cap_) {
    usize esize = (usize)esize_, ealign = (usize)ealign_, cap = (usize)cap_;
    Chan *c = rt_alloc(sizeof(Chan));
    if (ealign < 1) ealign = 1;
    c->esize = esize;
    c->ealign = ealign;
    c->stride = ch_align_up(esize ? esize : 1, ealign);
    c->drop = drop;
    c->bounded = cap != 0;
    c->lim = cap;
    c->senders = c->receivers = 1;
    c->refs = 2;
    return c;
}

static unsigned char *ch_cell(Chan *c, usize i) { return c->buf + ((c->head + i) % c->cap_cells) * c->stride; }

static int ch_push(Chan *c, const void *val) {
    if (c->bounded && c->count >= c->lim) return 0;
    if (c->count == c->cap_cells) { /* grow (a bounded channel allocates all `lim` cells once) */
        usize nc = c->bounded ? c->lim : (c->cap_cells ? c->cap_cells * 2 : 8);
        usize align = c->ealign > 16 ? c->ealign : 16;
        usize nbytes = nc * c->stride;
        unsigned char *nb = __mtn_alloc(nbytes, align);
        for (usize i = 0; i < c->count; i++) memcpy(nb + i * c->stride, ch_cell(c, i), c->stride);
        if (c->buf) __mtn_dealloc(c->buf, c->bufbytes, align);
        c->buf = nb;
        c->bufbytes = nbytes;
        c->cap_cells = nc;
        c->head = 0;
    }
    memcpy(c->buf + ((c->head + c->count) % c->cap_cells) * c->stride, val, c->esize);
    c->count++;
    return 1;
}

static int ch_pop(Chan *c, void *out) {
    if (c->count == 0) return 0;
    memcpy(out, ch_cell(c, 0), c->esize);
    c->head = (c->head + 1) % c->cap_cells;
    c->count--;
    return 1;
}

static void ch_destroy(Chan *c) {
    for (usize i = 0; i < c->count; i++)
        if (c->drop) c->drop(ch_cell(c, i));
    if (c->buf) __mtn_dealloc(c->buf, c->bufbytes, c->ealign > 16 ? c->ealign : 16);
    rt_free(c, sizeof(Chan));
}
static void ch_unref(Chan *c) {
    if (--c->refs == 0) ch_destroy(c);
}

static void ch_wake_list(Task **list) {
    Task *w = *list;
    *list = 0;
    while (w) {
        Task *nx = w->chan_next;
        w->chan_next = 0;
        w->chan_wait = 0;
        wake(w);
        w = nx;
    }
}
static void ch_notify_recv(Chan *c) {
    ch_wake_list(&c->rq);
    for (SelReg *r = c->rsel; r; r = r->next)
        if (r->task) wake(r->task);
}
static void ch_notify_send(Chan *c) { ch_wake_list(&c->sq); }

void *__mtn_chan_sender_clone(void *p) {
    Chan *c = p;
    c->senders++;
    c->refs++;
    return c;
}
void *__mtn_chan_receiver_clone(void *p) {
    Chan *c = p;
    c->receivers++;
    c->refs++;
    return c;
}
void __mtn_chan_sender_drop(void *p) {
    Chan *c = p;
    if (!c) return;
    if (--c->senders == 0) ch_notify_recv(c);
    ch_unref(c);
}
void __mtn_chan_receiver_drop(void *p) {
    Chan *c = p;
    if (!c) return;
    if (--c->receivers == 0) ch_notify_send(c);
    ch_unref(c);
}

static int ch_can_send(void *p) { Chan *c = p; return c->receivers == 0 || !c->bounded || c->count < c->lim; }
static int ch_can_recv(void *p) { Chan *c = p; return c->count > 0 || c->senders == 0; }

int __mtn_chan_send(void *p, void *val) {
    Chan *c = p;
    for (;;) {
        if (c->receivers == 0) return 1;
        if (ch_push(c, val)) {
            ch_notify_recv(c);
            return 0;
        }
        block_until(ch_can_send, c);
    }
}
int __mtn_chan_try_send(void *p, void *val) {
    Chan *c = p;
    if (c->receivers == 0) return 1;
    if (!ch_push(c, val)) return 2;
    ch_notify_recv(c);
    return 0;
}
int __mtn_chan_recv(void *p, void *out) {
    Chan *c = p;
    for (;;) {
        if (ch_pop(c, out)) {
            ch_notify_send(c);
            return 1;
        }
        if (c->senders == 0) return 0;
        block_until(ch_can_recv, c);
    }
}
int __mtn_chan_try_recv(void *p, void *out) {
    Chan *c = p;
    if (!ch_pop(c, out)) return 0;
    ch_notify_send(c);
    return 1;
}

static void ch_unregister(Chan *c, Task *me, Task **list) {
    if (me->chan_wait != c) return;
    for (Task **pp = list; *pp; pp = &(*pp)->chan_next)
        if (*pp == me) {
            *pp = me->chan_next;
            break;
        }
    me->chan_next = 0;
    me->chan_wait = 0;
}

int __mtn_chan_send_poll(void *p, void *val) {
    Chan *c = p;
    Task *me = t_cur;
    if (!me) rt_panic("runtime: `await` of a channel operation outside a task");
    ch_unregister(c, me, &c->sq);
    if (c->receivers == 0) return 1;
    if (ch_push(c, val)) {
        ch_notify_recv(c);
        return 0;
    }
    me->chan_wait = c;
    me->chan_next = c->sq;
    c->sq = me;
    return 2;
}

int __mtn_chan_recv_poll(void *p, void *out) {
    Chan *c = p;
    Task *me = t_cur;
    if (!me) rt_panic("runtime: `await` of a channel operation outside a task");
    ch_unregister(c, me, &c->rq);
    if (ch_pop(c, out)) {
        ch_notify_send(c);
        return 1;
    }
    if (c->senders == 0) return 0;
    me->chan_wait = c;
    me->chan_next = c->rq;
    c->rq = me;
    return 2;
}

static int sel_scan(void **chs, int n, void **outs) {
    for (int i = 0; i < n; i++) {
        Chan *c = chs[i];
        if (ch_pop(c, outs[i])) {
            ch_notify_send(c);
            return i * 2 + 1;
        }
        if (c->senders == 0) return i * 2;
    }
    return -1;
}
typedef struct { void **chs; int n; } SelWait;
static int sel_ready(void *p) {
    SelWait *w = p;
    for (int i = 0; i < w->n; i++)
        if (ch_can_recv(w->chs[i])) return 1;
    return 0;
}
int __mtn_chan_select(void **chs, int n, void **outs) {
    for (;;) {
        int r = sel_scan(chs, n, outs);
        if (r >= 0) return r;
        SelWait w = {chs, n};
        block_until(sel_ready, &w);
    }
}

static void sel_reg(SelReg *r, Chan *c, Task *task) {
    r->c = c;
    r->task = task;
    r->next = c->rsel;
    c->rsel = r;
}
static void sel_unreg(SelReg *r) {
    Chan *c = r->c;
    if (!c) return;
    for (SelReg **pp = &c->rsel; *pp; pp = &(*pp)->next)
        if (*pp == r) {
            *pp = r->next;
            break;
        }
    r->c = 0;
    r->next = 0;
}
int __mtn_chan_select_poll(void **chs, int n, void **outs, void *regs_) {
    SelReg *regs = regs_;
    Task *me = t_cur;
    if (!me) rt_panic("runtime: `await` of a channel operation outside a task");
    for (int i = 0; i < n; i++) sel_unreg(&regs[i]);
    int r = sel_scan(chs, n, outs);
    if (r >= 0) return r;
    for (int i = 0; i < n; i++) sel_reg(&regs[i], chs[i], me);
    return -1;
}
usize __mtn_sel_reg_size(void) { return sizeof(SelReg); }

#ifdef MTN_ASYNC
/* ================================================================================================================
 * `async` across the boundary (Phase 15 M7; Document 21 §9.13).
 *
 *  - After EVERY entry from JavaScript (an `export async fn` call, `__mtn_resolve`/`__mtn_reject`, the timer) the
 *    runtime runs the ready tasks until none is ready (`pump`), then arms the host's timer for the earliest sleeping
 *    task (`mtn_host.armTimer`) and returns. Tasks that wait for a promise of the host arm nothing: the settling of the
 *    promise enters again.
 *  - A request is the call of one `import "js" async fn`; its id is chosen by the glue. `__mtn_rt_host_wait` suspends
 *    the calling task until the glue reports the id as settled.
 *  - `settle(0, code)` is the end of the program: `main` returned, no task is left, no timer, no promise (the glue's
 *    `run()` resolves with `code`).
 * ============================================================================================================== */
typedef struct { Task *waiter; int state; } HostReq; /* state: 0 free/unused, 1 waited for, 2 settled */
static HostReq *g_reqs;
static usize g_nreqs;
static int g_main_async, g_completed, g_in_pump, g_started;

static HostReq *req_at(u32 id) {
    if (id >= g_nreqs) {
        usize nn = g_nreqs ? g_nreqs : 16;
        while (nn <= id) nn *= 2;
        HostReq *nr = rt_alloc(nn * sizeof(HostReq));
        if (g_reqs) {
            memcpy(nr, g_reqs, g_nreqs * sizeof(HostReq));
            rt_free(g_reqs, g_nreqs * sizeof(HostReq));
        }
        g_reqs = nr;
        g_nreqs = nn;
    }
    return &g_reqs[id];
}

int __mtn_rt_host_wait(u32 id, unsigned char *registered) {
    HostReq *r = req_at(id);
    if (r->state == 2) {
        r->state = 0;
        r->waiter = 0;
        return 1;
    }
    if (!*registered) {
        *registered = 1;
        r->state = 1;
        r->waiter = t_cur;
        g_hostpend++;
    }
    return 0;
}

/* the end of the program, once: `main` is over and nothing is left to wait for */
static void try_complete(void) {
    if (g_completed || !g_code_set) return;
    if (g_pending != 0 || g_nheap != 0 || g_hostpend != 0) return;
    g_completed = 1;
    free_runtime();
    if (g_reqs) rt_free(g_reqs, g_nreqs * sizeof(HostReq));
    g_reqs = 0;
    g_nreqs = 0;
    mtn_host_settle(0, g_exit_code);
}

static void pump(void) {
    if (g_in_pump) return; /* an entry from inside a running task: the outer loop continues */
    g_in_pump = 1;
    for (;;) {
        fire_timers();
        if (!run_one()) break;
    }
    g_in_pump = 0;
    if (g_nheap) {
        u64 when = g_heap[0].when, now = now_ns();
        double ms = when > now ? (double)(when - now) / 1000000.0 : 0.0;
        mtn_host_arm_timer(ms);
    }
    try_complete();
    if (!g_completed && g_pending == 0 && g_hostpend == 0 && g_nheap == 0) { /* idle: give the tables back */
        if (g_reqs) rt_free(g_reqs, g_nreqs * sizeof(HostReq));
        g_reqs = 0;
        g_nreqs = 0;
        if (g_heap) rt_free(g_heap, g_capheap * sizeof(TimerEnt));
        g_heap = 0;
        g_capheap = 0;
    }
    /* a program that runs `main` and has nothing left that could wake a task: nothing will ever happen (§9.9 rule 3) */
    if (g_started && !g_completed && g_pending > 0 && !g_qhead && !g_nheap && g_hostpend == 0 && (g_code_set || g_main_async))
        rt_panic("deadlock: no task can make progress");
}

void __mtn_rt_pump(void) { pump(); }

void __mtn_rt_export_async(void *hdl, poll_fn poll, take_fn take, destroy_fn destroy, usize res_size, drop_fn res_drop, i32 id, void (*done)(void *, i32)) {
    Task *t = spawn_future_impl(hdl, poll, take, destroy, res_size, res_drop);
    t->handle_alive = 0;
    t->export_done = done;
    t->export_id = id;
}

void __mtn_rt_main_async(void *hdl, poll_fn poll, take_fn take, destroy_fn destroy, usize res_size, drop_fn res_drop, int (*done)(void *)) {
    Task *t = spawn_future_impl(hdl, poll, take, destroy, res_size, res_drop);
    t->handle_alive = 0;
    t->main_done = done;
    g_main_async = 1;
}

static void settle_req(u32 id) {
    if (id != 0) {
        HostReq *r = req_at(id);
        if (r->state == 1) {
            r->state = 2;
            g_hostpend--;
            if (r->waiter) wake(r->waiter);
        }
    }
    pump();
}
__attribute__((export_name("__mtn_resolve"))) void __mtn_resolve(u32 id) { settle_req(id); }
__attribute__((export_name("__mtn_reject"))) void __mtn_reject(u32 id) { settle_req(id); }

#ifndef MTN_NO_START
int __mtn_async_start(void) {
    g_started = 1;
    int code = __mtn_main();
    if (!g_main_async) {
        g_exit_code = code;
        g_code_set = 1;
    }
    pump();
    return 0;
}
#endif
#endif /* MTN_ASYNC */

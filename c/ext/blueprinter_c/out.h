/*
 * The JSON output buffer: a Ruby String written to through a raw pointer.
 *
 * Writing straight into the String that `render` returns avoids a second copy of the document, and because the garbage
 * collector owns the memory, an exception raised halfway through leaks nothing.
 */
#ifndef BLUEPRINTER_OUT_H
#define BLUEPRINTER_OUT_H

#include <ruby.h>
#include <ruby/encoding.h>
#include <stdint.h>
#include <string.h>

#if defined(__aarch64__)
#include <arm_neon.h>
#elif defined(__SSE2__)
#include <emmintrin.h>
#endif

#define COLD __attribute__((cold, noinline))
#define HOT_INLINE static inline __attribute__((always_inline))
#define LIKELY(x) __builtin_expect(!!(x), 1)
#define UNLIKELY(x) __builtin_expect(!!(x), 0)

/* Slack kept after every string so vector stores may run past the bytes they need. */
#define OUT_SLACK 18

typedef struct {
    VALUE string;
    char *ptr;
    size_t len;
    size_t cap;
} out_t;

static void out_init(out_t *o, size_t cap) {
    if (cap < 128) cap = 128;
    o->string = rb_str_buf_new((long)cap);
    rb_enc_associate_index(o->string, rb_utf8_encindex());
    o->ptr = RSTRING_PTR(o->string);
    o->len = 0;
    o->cap = cap;
}

COLD static void out_grow(out_t *o, size_t extra) {
    size_t expand = extra > o->cap ? extra : o->cap;
    rb_str_set_len(o->string, (long)o->len);
    rb_str_modify_expand(o->string, (long)expand);
    o->ptr = RSTRING_PTR(o->string);
    o->cap = o->len + expand;
}

HOT_INLINE void out_reserve(out_t *o, size_t extra) {
    if (UNLIKELY(o->cap - o->len < extra)) out_grow(o, extra);
}

/* Publishes the length and gives back memory when the buffer was noticeably oversized. */
static VALUE out_finish(out_t *o) {
    rb_str_set_len(o->string, (long)o->len);
    if (o->cap - o->len > o->len / 4 + 256) rb_str_resize(o->string, (long)o->len);
    return o->string;
}

HOT_INLINE void out_byte(out_t *o, char b) {
    out_reserve(o, 1);
    o->ptr[o->len++] = b;
}

HOT_INLINE void out_raw(out_t *o, const char *p, size_t n) {
    out_reserve(o, n);
    memcpy(o->ptr + o->len, p, n);
    o->len += n;
}

#define OUT_LITERAL(o, s) out_raw((o), (s), sizeof(s) - 1)

/* Copies 16 bytes and returns the index of the first byte to escape, or 16. */
HOT_INLINE unsigned out_copy16(const char *src, char *dst) {
#if defined(__aarch64__)
    uint8x16_t v = vld1q_u8((const uint8_t *)src);
    vst1q_u8((uint8_t *)dst, v);
    uint8x16_t hit = vorrq_u8(vcltq_u8(v, vdupq_n_u8(0x20)),
                              vorrq_u8(vceqq_u8(v, vdupq_n_u8('"')), vceqq_u8(v, vdupq_n_u8('\\'))));
    uint64_t mask = vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(vreinterpretq_u16_u8(hit), 4)), 0);
    return mask ? (unsigned)__builtin_ctzll(mask) / 4 : 16;
#elif defined(__SSE2__)
    __m128i v = _mm_loadu_si128((const __m128i *)src);
    _mm_storeu_si128((__m128i *)dst, v);
    __m128i control = _mm_cmpeq_epi8(_mm_min_epu8(v, _mm_set1_epi8(0x1f)), v);
    __m128i hit = _mm_or_si128(control, _mm_or_si128(_mm_cmpeq_epi8(v, _mm_set1_epi8('"')),
                                                    _mm_cmpeq_epi8(v, _mm_set1_epi8('\\'))));
    return (unsigned)__builtin_ctz((unsigned)_mm_movemask_epi8(hit) | 0x10000u);
#else
    memcpy(dst, src, 16);
    for (unsigned i = 0; i < 16; i++) {
        unsigned char b = (unsigned char)src[i];
        if (b < 0x20 || b == '"' || b == '\\') return i;
    }
    return 16;
#endif
}

/* True when any byte of the word is a control character, a quote, or a backslash. */
HOT_INLINE int out_needs_escape(uint64_t w) {
    const uint64_t ones = 0x0101010101010101ULL, high = 0x8080808080808080ULL;
    uint64_t quote = w ^ (ones * 0x22), slash = w ^ (ones * 0x5c);
    return (((w - ones * 0x20) & ~w) | ((quote - ones) & ~quote) | ((slash - ones) & ~slash)) & high ? 1 : 0;
}

/* Copies bytes up to the first one that needs escaping and returns how many were copied. */
HOT_INLINE size_t out_copy_clean(out_t *o, const char *p, size_t n) {
    char *start = o->ptr + o->len;
    size_t i = 0;
    while (i + 16 <= n) {
        unsigned hit = out_copy16(p + i, start + i);
        i += hit;
        if (hit < 16) {
            o->len += i;
            return i;
        }
    }
    if (i + 8 <= n) {
        uint64_t word;
        memcpy(&word, p + i, 8);
        if (!out_needs_escape(word)) {
            memcpy(start + i, &word, 8);
            i += 8;
        }
    }
    for (; i < n; i++) {
        unsigned char b = (unsigned char)p[i];
        if (b < 0x20 || b == '"' || b == '\\') break;
        start[i] = (char)b;
    }
    o->len += i;
    return i;
}

COLD static void out_escape(out_t *o, unsigned char b) {
    static const char hex[] = "0123456789abcdef";
    char shorthand = 0;
    switch (b) {
      case '"': case '\\': shorthand = (char)b; break;
      case '\n': shorthand = 'n'; break;
      case '\r': shorthand = 'r'; break;
      case '\t': shorthand = 't'; break;
      case '\b': shorthand = 'b'; break;
      case '\f': shorthand = 'f'; break;
    }
    if (shorthand) {
        char pair[2] = {'\\', shorthand};
        out_raw(o, pair, 2);
    } else {
        char code[6] = {'\\', 'u', '0', '0', hex[b >> 4], hex[b & 15]};
        out_raw(o, code, 6);
    }
}

/* Writes n bytes of valid UTF-8 as a quoted JSON string. */
static inline void out_quoted(out_t *o, const char *p, size_t n) {
    size_t i = 0;
    out_reserve(o, n + OUT_SLACK);
    o->ptr[o->len++] = '"';
    while (i < n) {
        i += out_copy_clean(o, p + i, n - i);
        if (i < n) {
            out_escape(o, (unsigned char)p[i++]);
            out_reserve(o, n - i + OUT_SLACK);
        }
    }
    o->ptr[o->len++] = '"';
}

/* Writes the digits of v ending just before `end` and returns where they start. */
HOT_INLINE char *out_digits(char *end, uint64_t v) {
    static const char pairs[] =
        "00010203040506070809101112131415161718192021222324252627282930313233343536373839404142434445464748495051525354"
        "555657585960616263646566676869707172737475767778798081828384858687888990919293949596979899";
    while (v >= 100) {
        end -= 2;
        memcpy(end, pairs + (v % 100) * 2, 2);
        v /= 100;
    }
    if (v >= 10) {
        end -= 2;
        memcpy(end, pairs + v * 2, 2);
    } else {
        *--end = (char)('0' + v);
    }
    return end;
}

HOT_INLINE void out_long(out_t *o, long v) {
    char buf[24], *end = buf + sizeof buf;
    char *p = out_digits(end, v < 0 ? 0 - (uint64_t)v : (uint64_t)v);
    if (v < 0) *--p = '-';
    out_raw(o, p, (size_t)(end - p));
}

/* Writes digits / 10^k, where k is at most 20. */
static void out_decimal(out_t *o, int negative, uint64_t digits, int k) {
    char buf[48], *end = buf + sizeof buf, *p = end;
    if (k == 0) *--p = '0';
    for (int i = 0; i < k; i++) {
        *--p = (char)('0' + digits % 10);
        digits /= 10;
    }
    *--p = '.';
    p = out_digits(p, digits);
    if (negative) *--p = '-';
    out_raw(o, p, (size_t)(end - p));
}

/*
 * Writes the shortest decimal that reads back as v, the one closest to v if there are several, as Float#to_s does.
 * Expects 1e-4 <= |v| < 1e15. Returns 0 for the few values it leaves to Float#to_s.
 */
static int out_double(out_t *o, double v) {
    static const double tens[] = {1, 1e1, 1e2, 1e3, 1e4};
    double size = v < 0 ? -v : v;

    /* Few decimals, the common case. Digits and power are exact, so dividing them rounds as parsing the text would. */
    for (int k = 0; k < 5; k++) {
        double scaled = size * tens[k];
        if (scaled >= 1e15) break;
        uint64_t digits = (uint64_t)(scaled + 0.5);
        if ((double)digits / tens[k] == size) {
            out_decimal(o, v < 0, digits, k);
            return 1;
        }
    }

#ifdef __SIZEOF_INT128__
    /*
     * size is m / 2^q with 3 <= q <= 66, and every decimal within half a step of 1 / 2^q reads back as it. k is the
     * fewest decimals whose spacing is no wider than that step, so at most one shorter decimal is in range. Everything is
     * scaled by 4 * 2^q * 10^k, which makes it whole and keeps it under 2^123.
     */
    uint64_t bits;
    memcpy(&bits, &size, sizeof bits);
    uint64_t m = bits & 0xfffffffffffffULL;
    int q = 1075 - (int)(bits >> 52);
    if (m == 0 || q < 3 || q > 66) return 0; /* The step below a power of two is narrower. */
    m |= 1ULL << 52;

    int k = (q * 1233 + 4095) >> 12; /* q * log10(2), rounded up */
    unsigned __int128 power = 1;
    for (int i = 0; i < k; i++) power *= 10;
    unsigned __int128 middle = power * (m * 4), half = power * 2;
    unsigned __int128 low = middle - half, high = middle + half;
    int shift = q + 2, inclusive = !(m & 1); /* Ties read back as the even neighbour. */
#define IN_RANGE(d) (((d) > low && (d) < high) || (inclusive && ((d) == low || (d) == high)))

    uint64_t digits = (uint64_t)(middle >> shift), shorter = digits / 10 * 10;
    unsigned __int128 below = (unsigned __int128)shorter << shift, above = (unsigned __int128)(shorter + 10) << shift;
    if (IN_RANGE(below) || IN_RANGE(above)) {
        digits = IN_RANGE(below) ? shorter : shorter + 10;
        while (k > 1 && digits % 10 == 0) {
            digits /= 10;
            k--;
        }
    } else {
        unsigned __int128 rest = middle - ((unsigned __int128)digits << shift), tie = (unsigned __int128)1 << (shift - 1);
        if (rest > tie || (rest == tie && (digits & 1))) digits++;
    }
#undef IN_RANGE
    out_decimal(o, v < 0, digits, k);
    return 1;
#else
    return 0;
#endif
}

#endif

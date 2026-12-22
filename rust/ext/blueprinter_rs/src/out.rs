//! The JSON output buffer: a Ruby String written to through a raw pointer.
//!
//! Writing straight into the String that `render` returns means there is no second copy of the document, and because
//! the garbage collector owns the memory, a Ruby exception that unwinds past us with `longjmp` leaks nothing.

use rb_sys::*;

pub struct Out {
    string: VALUE,
    ptr: *mut u8,
    len: usize,
    cap: usize,
}

const HEX: &[u8; 16] = b"0123456789abcdef";
/// Slack kept after every string so vector stores may run past the bytes they need.
const SLACK: usize = 18;

impl Out {
    pub const fn empty() -> Self {
        Out {
            string: 0,
            ptr: std::ptr::null_mut(),
            len: 0,
            cap: 0,
        }
    }

    pub unsafe fn with_capacity(cap: usize) -> Self {
        let cap = cap.max(128);
        let string = rb_str_buf_new(cap as _);
        rb_enc_associate_index(string, rb_utf8_encindex());
        Out {
            string,
            ptr: RSTRING_PTR(string) as *mut u8,
            len: 0,
            cap,
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Discards everything written after `len`.
    pub fn rewind(&mut self, len: usize) {
        self.len = len;
    }

    #[inline(always)]
    pub unsafe fn reserve(&mut self, extra: usize) {
        if self.cap - self.len < extra {
            self.grow(extra);
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn grow(&mut self, extra: usize) {
        let expand = extra.max(self.cap);
        rb_str_set_len(self.string, self.len as _);
        rb_str_modify_expand(self.string, expand as _);
        self.ptr = RSTRING_PTR(self.string) as *mut u8;
        self.cap = self.len + expand;
    }

    /// Publishes the length and gives back memory when the buffer was noticeably oversized.
    pub unsafe fn finish(&mut self) -> VALUE {
        rb_str_set_len(self.string, self.len as _);
        if self.cap - self.len > self.len / 4 + 256 {
            rb_str_resize(self.string, self.len as _);
        }
        self.string
    }

    #[inline(always)]
    pub unsafe fn byte(&mut self, b: u8) {
        self.reserve(1);
        *self.ptr.add(self.len) = b;
        self.len += 1;
    }

    #[inline(always)]
    pub unsafe fn raw(&mut self, bytes: &[u8]) {
        self.reserve(bytes.len());
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(self.len), bytes.len());
        self.len += bytes.len();
    }

    /// Writes `n` bytes of valid UTF-8 as a quoted JSON string.
    #[inline]
    pub unsafe fn quoted(&mut self, p: *const u8, n: usize) {
        self.reserve(n + SLACK);
        *self.ptr.add(self.len) = b'"';
        self.len += 1;
        let mut i = 0;
        while i < n {
            i += self.copy_clean(p.add(i), n - i);
            if i < n {
                self.escape(*p.add(i));
                i += 1;
                self.reserve(n - i + SLACK);
            }
        }
        *self.ptr.add(self.len) = b'"';
        self.len += 1;
    }

    /// Copies bytes up to the first one that needs escaping and returns how many were copied.
    #[inline(always)]
    unsafe fn copy_clean(&mut self, p: *const u8, n: usize) -> usize {
        let start = self.ptr.add(self.len);
        let mut i = 0;
        while i + 16 <= n {
            let hit = simd::copy16(p.add(i), start.add(i));
            if hit < 16 {
                self.len += i + hit;
                return i + hit;
            }
            i += 16;
        }
        if i + 8 <= n {
            let word = (p.add(i) as *const u64).read_unaligned();
            if !needs_escape(word) {
                (start.add(i) as *mut u64).write_unaligned(word);
                i += 8;
            }
        }
        while i < n {
            let b = *p.add(i);
            if b < 0x20 || b == b'"' || b == b'\\' {
                break;
            }
            *start.add(i) = b;
            i += 1;
        }
        self.len += i;
        i
    }

    #[cold]
    #[inline(never)]
    unsafe fn escape(&mut self, b: u8) {
        let short = match b {
            b'"' => b'"',
            b'\\' => b'\\',
            b'\n' => b'n',
            b'\r' => b'r',
            b'\t' => b't',
            0x08 => b'b',
            0x0c => b'f',
            _ => {
                let hex = [
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[(b >> 4) as usize],
                    HEX[(b & 15) as usize],
                ];
                return self.raw(&hex);
            }
        };
        self.raw(&[b'\\', short]);
    }
}

/// True when any byte of the word is a control character, a quote, or a backslash.
#[inline(always)]
fn needs_escape(w: u64) -> bool {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let zero_byte = |x: u64| x.wrapping_sub(ONES) & !x;
    let control = w.wrapping_sub(ONES * 0x20) & !w;
    (control | zero_byte(w ^ (ONES * 0x22)) | zero_byte(w ^ (ONES * 0x5c))) & HIGH != 0
}

#[cfg(target_arch = "aarch64")]
mod simd {
    use std::arch::aarch64::*;

    /// Copies 16 bytes and returns the index of the first byte to escape, or 16.
    #[inline(always)]
    pub unsafe fn copy16(src: *const u8, dst: *mut u8) -> usize {
        let v = vld1q_u8(src);
        vst1q_u8(dst, v);
        let hit = vorrq_u8(
            vcltq_u8(v, vdupq_n_u8(0x20)),
            vorrq_u8(
                vceqq_u8(v, vdupq_n_u8(b'"')),
                vceqq_u8(v, vdupq_n_u8(b'\\')),
            ),
        );
        let mask = vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(
            hit,
        ))));
        (mask.trailing_zeros() / 4) as usize
    }
}

#[cfg(target_arch = "x86_64")]
mod simd {
    use std::arch::x86_64::*;

    /// Copies 16 bytes and returns the index of the first byte to escape, or 16.
    #[inline(always)]
    pub unsafe fn copy16(src: *const u8, dst: *mut u8) -> usize {
        let v = _mm_loadu_si128(src as *const __m128i);
        _mm_storeu_si128(dst as *mut __m128i, v);
        let control = _mm_cmpeq_epi8(_mm_min_epu8(v, _mm_set1_epi8(0x1f)), v);
        let quote = _mm_cmpeq_epi8(v, _mm_set1_epi8(b'"' as i8));
        let slash = _mm_cmpeq_epi8(v, _mm_set1_epi8(b'\\' as i8));
        let mask = _mm_movemask_epi8(_mm_or_si128(control, _mm_or_si128(quote, slash))) as u32;
        (mask | 0x1_0000).trailing_zeros() as usize
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
mod simd {
    /// Copies 16 bytes and returns the index of the first byte to escape, or 16.
    #[inline(always)]
    pub unsafe fn copy16(src: *const u8, dst: *mut u8) -> usize {
        std::ptr::copy_nonoverlapping(src, dst, 16);
        (0..16)
            .find(|&i| {
                let b = *src.add(i);
                b < 0x20 || b == b'"' || b == b'\\'
            })
            .unwrap_or(16)
    }
}

// Derived from Gigatoken's MIT-licensed o200k scanner; scalar scanning remains the exact fallback.

use crate::pre_tokenizers::FusedPieceSink;

#[cfg(target_arch = "x86_64")]
#[inline]
fn avx512_scanner_available() -> bool {
    std::arch::is_x86_feature_detected!("avx512f")
        && std::arch::is_x86_feature_detected!("avx512bw")
        && std::arch::is_x86_feature_detected!("avx512vl")
        && std::arch::is_x86_feature_detected!("bmi1")
        && std::arch::is_x86_feature_detected!("bmi2")
        && std::arch::is_x86_feature_detected!("lzcnt")
        && std::arch::is_x86_feature_detected!("popcnt")
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn avx2_scanner_available() -> bool {
    std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("bmi1")
        && std::arch::is_x86_feature_detected!("bmi2")
        && std::arch::is_x86_feature_detected!("lzcnt")
        && std::arch::is_x86_feature_detected!("popcnt")
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn simd_scanner_available() -> bool {
    avx512_scanner_available() || avx2_scanner_available()
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn simd_scanner_available() -> bool {
    cfg!(target_arch = "aarch64")
}

// Target-feature sets must match the runtime guards above.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn movemask64(
    v0: std::arch::aarch64::uint8x16_t,
    v1: std::arch::aarch64::uint8x16_t,
    v2: std::arch::aarch64::uint8x16_t,
    v3: std::arch::aarch64::uint8x16_t,
) -> u64 {
    use std::arch::aarch64::*;
    unsafe {
        let magic = vld1q_u32([0xf0f1_f3f8, 0x0f1f_3f80, 0xf0f1_f3f8, 0x0f1f_3f80].as_ptr());
        let first = vpaddq_u32(
            vmulq_u32(vreinterpretq_u32_u8(v0), magic),
            vmulq_u32(vreinterpretq_u32_u8(v1), magic),
        );
        let second = vpaddq_u32(
            vmulq_u32(vreinterpretq_u32_u8(v2), magic),
            vmulq_u32(vreinterpretq_u32_u8(v3), magic),
        );
        let tables = uint8x16x2_t(vreinterpretq_u8_u32(first), vreinterpretq_u8_u32(second));
        let indices = vld1_u8([3, 7, 11, 15, 19, 23, 27, 31].as_ptr());
        let packed = vqtbl2_u8(tables, indices);
        vget_lane_u64::<0>(vreinterpret_u64_u8(packed))
    }
}

#[derive(Clone, Copy, Default)]
struct AsciiMasks {
    pub l: u64,
    pub d: u64,
    pub s: u64,
    pub wt: u64,
    pub n: u64,
    pub hi: u64,
    // Apostrophes, or C0/DEL control bytes in the DeepSeek specialization.
    pub ap: u64,
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl,bmi1,bmi2,lzcnt,popcnt")]
#[inline]
fn ascii_masks_avx512<const DEEPSEEK: bool>(bytes: &[u8], scan: usize) -> AsciiMasks {
    use std::arch::x86_64::*;
    unsafe {
        let v = _mm512_loadu_si512(bytes.as_ptr().add(scan) as *const _);
        let lowered = _mm512_or_si512(v, _mm512_set1_epi8(0x20));
        let l = _mm512_cmple_epu8_mask(
            _mm512_sub_epi8(lowered, _mm512_set1_epi8(b'a' as i8)),
            _mm512_set1_epi8(25),
        );
        let d = _mm512_cmple_epu8_mask(
            _mm512_sub_epi8(v, _mm512_set1_epi8(b'0' as i8)),
            _mm512_set1_epi8(9),
        );
        let s = _mm512_cmpeq_epi8_mask(v, _mm512_set1_epi8(b' ' as i8));
        let n = _mm512_cmpeq_epi8_mask(v, _mm512_set1_epi8(b'\r' as i8))
            | _mm512_cmpeq_epi8_mask(v, _mm512_set1_epi8(b'\n' as i8));
        let wt =
            _mm512_cmple_epu8_mask(_mm512_sub_epi8(v, _mm512_set1_epi8(9)), _mm512_set1_epi8(4))
                & !n;
        let hi = _mm512_movepi8_mask(v) as u64;
        let ap = if DEEPSEEK {
            _mm512_cmplt_epi8_mask(v, _mm512_set1_epi8(b' ' as i8))
                | _mm512_cmpeq_epi8_mask(v, _mm512_set1_epi8(0x7f))
        } else {
            _mm512_cmpeq_epi8_mask(v, _mm512_set1_epi8(b'\'' as i8))
        };
        AsciiMasks {
            l,
            d,
            s,
            wt,
            n,
            hi,
            ap,
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
#[inline(never)]
fn ascii_masks_avx2<const DEEPSEEK: bool>(bytes: &[u8], scan: usize) -> AsciiMasks {
    use std::arch::x86_64::*;
    unsafe {
        let le =
            |v: __m256i, lim: __m256i| -> __m256i { _mm256_cmpeq_epi8(_mm256_min_epu8(v, lim), v) };
        let mm = |m0: __m256i, m1: __m256i| -> u64 {
            (_mm256_movemask_epi8(m0) as u32 as u64)
                | ((_mm256_movemask_epi8(m1) as u32 as u64) << 32)
        };

        let p = bytes.as_ptr().add(scan);
        let v0 = _mm256_loadu_si256(p as *const _);
        let v1 = _mm256_loadu_si256(p.add(32) as *const _);

        let x20 = _mm256_set1_epi8(0x20);
        let ca = _mm256_set1_epi8(b'a' as i8);
        let c25 = _mm256_set1_epi8(25);
        let l = mm(
            le(_mm256_sub_epi8(_mm256_or_si256(v0, x20), ca), c25),
            le(_mm256_sub_epi8(_mm256_or_si256(v1, x20), ca), c25),
        );
        let c0 = _mm256_set1_epi8(b'0' as i8);
        let c9 = _mm256_set1_epi8(9);
        let d = mm(
            le(_mm256_sub_epi8(v0, c0), c9),
            le(_mm256_sub_epi8(v1, c0), c9),
        );
        let sp = _mm256_set1_epi8(b' ' as i8);
        let s = mm(_mm256_cmpeq_epi8(v0, sp), _mm256_cmpeq_epi8(v1, sp));
        let cr = _mm256_set1_epi8(b'\r' as i8);
        let lf = _mm256_set1_epi8(b'\n' as i8);
        let n = mm(
            _mm256_or_si256(_mm256_cmpeq_epi8(v0, cr), _mm256_cmpeq_epi8(v0, lf)),
            _mm256_or_si256(_mm256_cmpeq_epi8(v1, cr), _mm256_cmpeq_epi8(v1, lf)),
        );
        let c4 = _mm256_set1_epi8(4);
        let wt = mm(
            le(_mm256_sub_epi8(v0, c9), c4),
            le(_mm256_sub_epi8(v1, c9), c4),
        ) & !n;
        let hi = mm(v0, v1); // vpmovmskb takes the sign bit directly
        let ap = if DEEPSEEK {
            let del = _mm256_set1_epi8(0x7f);
            let controls = |v| _mm256_or_si256(_mm256_cmpgt_epi8(sp, v), _mm256_cmpeq_epi8(v, del));
            mm(controls(v0), controls(v1))
        } else {
            let apc = _mm256_set1_epi8(b'\'' as i8);
            mm(_mm256_cmpeq_epi8(v0, apc), _mm256_cmpeq_epi8(v1, apc))
        };
        AsciiMasks {
            l,
            d,
            s,
            wt,
            n,
            hi,
            ap,
        }
    }
}

#[inline(always)]
unsafe fn nn_at_full(bytes: &[u8], index: usize) -> bool {
    let byte = bytes[index];
    if byte < 0x80 {
        return !is_ascii_ws(byte);
    }
    let (codepoint, _) = unsafe { decode_cp_inbounds(bytes, index) };
    mask_class_of(codepoint) != MaskCharClass::Whitespace
}

#[inline(always)]
fn digit_run_splits3(d: u64) -> u64 {
    let mut b = d & !(d << 1);
    let mut c = d & (d >> 1) & (d >> 2) & (d >> 3);
    let mut sh = 3u32;
    while sh < 64 {
        b |= (b & c) << sh;
        c &= c >> sh;
        sh <<= 1;
    }
    b
}

trait MaskScheme {
    fn advance(bytes: &[u8], pos: usize) -> usize;

    // Returns disjoint trusted-start and scalar-fallback masks for a guarded batch.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn batch_masks(bytes: &[u8], scan: usize) -> (u64, u64);
}

// Emits trusted SIMD boundaries and uses scalar scanning until ambiguous regions end.
struct MaskState {
    pub pos: usize,
    scan: usize,
    mask_base: usize,
    rem: u64,
    batch_usable: u64,
    batch_bad: u64,
    scalar_until: usize,
    pre_base: usize,
    pre_usable: u64,
    pre_bad: u64,
}

impl MaskState {
    #[inline]
    fn new(pos: usize) -> Self {
        let scalar_until = if simd_scanner_available() {
            pos
        } else {
            usize::MAX
        };
        Self {
            pos,
            scan: pos,
            mask_base: pos,
            rem: 0,
            batch_usable: 0,
            batch_bad: 0,
            scalar_until,
            pre_base: usize::MAX,
            pre_usable: 0,
            pre_bad: 0,
        }
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[inline(always)]
    fn load_segment(&mut self, from_bit: u32) {
        let live = u64::MAX << from_bit;
        let seg_bad = self.batch_bad & live;
        if seg_bad == 0 {
            self.rem = self.batch_usable & live;
            self.batch_bad = 0;
        } else {
            let nb = seg_bad.trailing_zeros();
            self.rem = self.batch_usable & live & ((1u64 << nb) - 1);
            let rest = self.batch_usable & (u64::MAX << nb);
            self.scalar_until = if rest != 0 {
                self.mask_base + rest.trailing_zeros() as usize
            } else {
                self.mask_base + 64
            };
        }
        let at_start = self.pos == self.mask_base + from_bit as usize;
        self.rem &= !(u64::from(at_start) << from_bit);
    }

    #[inline(always)]
    fn for_each_span<S: MaskScheme>(&mut self, input: &str, sink: &mut impl FusedPieceSink) {
        let bytes = input.as_bytes();
        let len = bytes.len();
        loop {
            if self.rem != 0 {
                let rem = std::mem::take(&mut self.rem);
                unsafe { sink.push_mask(input, self.mask_base, &mut self.pos, rem) };
            }
            while self.pos < self.scalar_until {
                if self.pos >= len {
                    return;
                }
                let start = self.pos;
                let end = S::advance(bytes, start);
                self.pos = end;
                unsafe { sink.push_piece(input, start, end) };
            }
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            {
                if self.batch_bad != 0 && self.pos < self.mask_base + 64 {
                    self.load_segment((self.pos - self.mask_base) as u32);
                    continue;
                }
                self.batch_bad = 0;
                // Resume on the grid; `from_bit` masks stale run-internal bits.
                while self.scan + 64 <= self.pos {
                    self.scan += 64;
                }
                if self.scan + 70 > len {
                    self.scalar_until = usize::MAX;
                    continue;
                }
                let (usable, bad) = if self.pre_base == self.scan {
                    (self.pre_usable, self.pre_bad)
                } else {
                    S::batch_masks(bytes, self.scan)
                };
                self.mask_base = self.scan;
                self.scan += 64;
                self.batch_usable = usable;
                self.batch_bad = bad;
                if self.scan + 70 <= len {
                    let (u2, b2) = S::batch_masks(bytes, self.scan);
                    self.pre_base = self.scan;
                    self.pre_usable = u2;
                    self.pre_bad = b2;
                } else {
                    self.pre_base = usize::MAX;
                }
                if self.pos > self.mask_base {
                    self.load_segment((self.pos - self.mask_base) as u32);
                } else {
                    self.load_segment(0);
                }
            }
            #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
            {
                self.scalar_until = usize::MAX;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum MaskCharClass {
    Upper,
    Lower,
    Caseless,
    Mark,
    Number,
    Whitespace,
    Other,
}

const MASK_HAN: u8 = 1 << 3;

trait MaskFlavor {
    const CONTRACTIONS: bool;
    const THREE_DIGIT_NUMBERS: bool;
    const SLASH_PUNCT_TAIL: bool;
    const SIMD_UNICODE: bool;
}

// Two 4-bit tags per byte, low nibble first, filled in place: one pass over the disjoint
// general categories, then whitespace overrides and Han sets its bit. A flat byte table
// would be written twice as large and then packed.
fn build_mask_class_table() -> Box<[u8]> {
    use icu_properties::{
        CodePointMapData, CodePointSetData,
        props::{GeneralCategory, Script, WhiteSpace},
    };

    let other = MaskCharClass::Other as u8;
    let mut packed = vec![other | other << 4; 0x110000 / 2];
    for range in CodePointMapData::<GeneralCategory>::new().iter_ranges() {
        let class = match range.value {
            GeneralCategory::UppercaseLetter | GeneralCategory::TitlecaseLetter => {
                MaskCharClass::Upper
            }
            GeneralCategory::LowercaseLetter => MaskCharClass::Lower,
            GeneralCategory::ModifierLetter | GeneralCategory::OtherLetter => {
                MaskCharClass::Caseless
            }
            GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark => MaskCharClass::Mark,
            GeneralCategory::DecimalNumber
            | GeneralCategory::LetterNumber
            | GeneralCategory::OtherNumber => MaskCharClass::Number,
            _ => continue,
        };
        update_mask_tags(&mut packed, range.range, |_| class as u8);
    }
    for range in CodePointSetData::new::<WhiteSpace>().iter_ranges() {
        update_mask_tags(&mut packed, range, |_| MaskCharClass::Whitespace as u8);
    }
    for range in CodePointMapData::<Script>::new().iter_ranges_for_value(Script::Han) {
        update_mask_tags(&mut packed, range, |tag| tag | MASK_HAN);
    }
    packed.into_boxed_slice()
}

// Rewrites the packed tag of every code point in `range` through `apply`.
fn update_mask_tags(
    packed: &mut [u8],
    range: std::ops::RangeInclusive<u32>,
    apply: impl Fn(u8) -> u8,
) {
    let (mut first, last) = (*range.start() as usize, *range.end() as usize);
    if first & 1 == 1 {
        let byte = &mut packed[first >> 1];
        *byte = *byte & 0x0f | apply(*byte >> 4) << 4;
        first += 1;
    }
    let pairs_end = (last + 1) & !1;
    if first < pairs_end {
        for byte in &mut packed[first >> 1..pairs_end >> 1] {
            *byte = apply(*byte & 0x0f) | apply(*byte >> 4) << 4;
        }
    }
    if last & 1 == 0 && last >= first {
        let byte = &mut packed[last >> 1];
        *byte = *byte & 0xf0 | apply(*byte & 0x0f);
    }
}

static MASK_CLASS_TABLE: std::sync::LazyLock<Box<[u8]>> =
    std::sync::LazyLock::new(build_mask_class_table);

#[derive(Clone, Copy)]
struct MaskClassTable(&'static [u8]);

impl MaskClassTable {
    #[inline]
    fn get() -> Self {
        Self(&MASK_CLASS_TABLE)
    }

    #[inline(always)]
    fn tag_of(self, codepoint: u32) -> u8 {
        let packed = unsafe { *self.0.get_unchecked((codepoint >> 1) as usize) };
        packed >> ((codepoint & 1) << 2) & 0x0f
    }

    #[inline(always)]
    fn class_and_han(self, codepoint: u32) -> (MaskCharClass, bool) {
        let tag = self.tag_of(codepoint);
        let class = match tag & !MASK_HAN {
            0 => MaskCharClass::Upper,
            1 => MaskCharClass::Lower,
            2 => MaskCharClass::Caseless,
            3 => MaskCharClass::Mark,
            4 => MaskCharClass::Number,
            5 => MaskCharClass::Whitespace,
            _ => MaskCharClass::Other,
        };
        (class, tag & MASK_HAN != 0)
    }

    #[inline(always)]
    fn class_of(self, codepoint: u32) -> MaskCharClass {
        self.class_and_han(codepoint).0
    }

    #[inline(always)]
    fn is_han(self, codepoint: u32) -> bool {
        matches!(codepoint, 0x3400..=0x4dbf | 0x4e00..=0x9fff)
            || self.tag_of(codepoint) & MASK_HAN != 0
    }
}

#[inline(always)]
fn mask_class_of(codepoint: u32) -> MaskCharClass {
    MaskClassTable::get().class_of(codepoint)
}

#[inline(always)]
fn is_letter(byte: u8) -> bool {
    (byte | 0x20).wrapping_sub(b'a') < 26
}

#[inline(always)]
fn is_digit(byte: u8) -> bool {
    byte.wrapping_sub(b'0') < 10
}

#[inline(always)]
fn is_ascii_ws(byte: u8) -> bool {
    byte == b' ' || byte.wrapping_sub(9) < 5
}

#[inline(always)]
fn is_upper_ascii(byte: u8) -> bool {
    byte.wrapping_sub(b'A') < 26
}

#[inline(always)]
fn is_tail_byte<F: MaskFlavor>(byte: u8) -> bool {
    matches!(byte, b'\r' | b'\n') || (F::SLASH_PUNCT_TAIL && byte == b'/')
}

#[inline(always)]
unsafe fn decode_cp_inbounds(bytes: &[u8], pos: usize) -> (u32, usize) {
    unsafe {
        let first = *bytes.get_unchecked(pos) as u32;
        let second = (*bytes.get_unchecked(pos + 1) & 0x3f) as u32;
        if first < 0xe0 {
            return (((first & 0x1f) << 6) | second, 2);
        }
        let third = (*bytes.get_unchecked(pos + 2) & 0x3f) as u32;
        if first < 0xf0 {
            return (((first & 0x0f) << 12) | (second << 6) | third, 3);
        }
        let fourth = (*bytes.get_unchecked(pos + 3) & 0x3f) as u32;
        (
            ((first & 7) << 18) | (second << 12) | (third << 6) | fourth,
            4,
        )
    }
}

// Callers supply valid UTF-8 at a scalar boundary; the tail path handles fewer than four readable bytes.
#[inline(always)]
unsafe fn decode_cp(bytes: &[u8], pos: usize) -> (u32, usize) {
    if pos + 4 <= bytes.len() {
        return unsafe { decode_cp_inbounds(bytes, pos) };
    }
    let text = unsafe { std::str::from_utf8_unchecked(&bytes[pos..]) };
    let ch = unsafe { text.chars().next().unwrap_unchecked() };
    (ch as u32, ch.len_utf8())
}

#[inline(always)]
fn scan_kimi_han_run(bytes: &[u8], pos: usize) -> Option<usize> {
    if bytes[pos] < 0x80 {
        return None;
    }
    let classes = MaskClassTable::get();
    let (codepoint, length) = unsafe { decode_cp(bytes, pos) };
    if !classes.is_han(codepoint) {
        return None;
    }

    let mut end = pos + length;
    while end < bytes.len() && bytes[end] >= 0x80 {
        let (codepoint, length) = unsafe { decode_cp(bytes, end) };
        if !classes.is_han(codepoint) {
            break;
        }
        end += length;
    }
    Some(end)
}

#[inline(always)]
fn scan_kimi_punctuation_run(bytes: &[u8], pos: usize) -> Option<usize> {
    let classes = MaskClassTable::get();
    let first = bytes[pos];
    let first_end = if first < 0x80 {
        if is_letter(first) || is_digit(first) || is_ascii_ws(first) {
            return None;
        }
        pos + 1
    } else {
        let (codepoint, length) = unsafe { decode_cp(bytes, pos) };
        let (class, han) = classes.class_and_han(codepoint);
        if class != MaskCharClass::Other || han {
            return None;
        }
        pos + length
    };

    if first_end < bytes.len() {
        let next = bytes[first_end];
        let starts_word = if next < 0x80 {
            is_letter(next)
        } else {
            let (codepoint, _) = unsafe { decode_cp(bytes, first_end) };
            let (class, han) = classes.class_and_han(codepoint);
            !han && matches!(
                class,
                MaskCharClass::Upper
                    | MaskCharClass::Lower
                    | MaskCharClass::Caseless
                    | MaskCharClass::Mark
            )
        };
        if starts_word {
            return None;
        }
    }

    let mut end = first_end;
    while end < bytes.len() {
        let byte = bytes[end];
        if byte < 0x80 {
            if is_letter(byte) || is_digit(byte) || is_ascii_ws(byte) {
                break;
            }
            end += 1;
            continue;
        }
        let (codepoint, length) = unsafe { decode_cp(bytes, end) };
        let class = classes.class_of(codepoint);
        if !matches!(class, MaskCharClass::Other | MaskCharClass::Mark) {
            break;
        }
        end += length;
    }
    while matches!(bytes.get(end), Some(b'\r' | b'\n')) {
        end += 1;
    }
    Some(end)
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
unsafe fn char_through_mask(bytes: &[u8], pos: usize) -> (MaskCharClass, usize, usize) {
    let byte = bytes[pos - 1];
    if byte < 0x80 {
        let class = if is_upper_ascii(byte) {
            MaskCharClass::Upper
        } else if is_letter(byte) {
            MaskCharClass::Lower
        } else if is_digit(byte) {
            MaskCharClass::Number
        } else if is_ascii_ws(byte) {
            MaskCharClass::Whitespace
        } else {
            MaskCharClass::Other
        };
        return (class, pos - 1, pos);
    }
    let mut lead = pos - 1;
    while lead > 0 && bytes[lead] & 0xc0 == 0x80 {
        lead -= 1;
    }
    let (codepoint, length) = unsafe { decode_cp_inbounds(bytes, lead) };
    (mask_class_of(codepoint), lead, lead + length)
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn r50k_is_ws_at(bytes: &[u8], index: usize) -> bool {
    let byte = bytes[index];
    if byte < 0x80 {
        return is_ascii_ws(byte);
    }
    let (codepoint, _) = unsafe { decode_cp_inbounds(bytes, index) };
    mask_class_of(codepoint) == MaskCharClass::Whitespace
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn r50k_algebra(
    bytes: &[u8],
    scan: usize,
    masks: AsciiMasks,
    unicode: OUni,
    carries: (u64, u64, u64, u64, u64),
) -> (u64, u64) {
    let ascii_ws = masks.s | masks.wt | masks.n;
    let letter = masks.l | unicode.l;
    let digit = masks.d | unicode.n;
    let whitespace = ascii_ws | unicode.ws;
    let other = !(masks.l | masks.d | ascii_ws | masks.hi) | unicode.o;
    let (previous_letter, previous_digit, previous_space, previous_ws, previous_other) = carries;

    let same_run = (letter & ((letter << 1) | previous_letter))
        | (digit & ((digit << 1) | previous_digit))
        | (other & ((other << 1) | previous_other));
    let after_space = (masks.s << 1) | previous_space;
    let ordinary = !whitespace & !same_run & !after_space & !unicode.cont;

    let non_ws = !whitespace;
    let mut split =
        (ascii_ws & (non_ws >> 1)) | (unicode.w2 & (non_ws >> 2)) | (unicode.w3 & (non_ws >> 3));
    let edge_multi = (unicode.w2 & (1 << 62)) | (unicode.w3 & (1 << 61));
    let next = bytes[scan + 64];
    if next < 0x80 && edge_multi == 0 {
        split = (split & !(1 << 63)) | ((u64::from(!is_ascii_ws(next)) << 63) & ascii_ws);
    } else {
        let edge = edge_multi | ((1 << 63) & ascii_ws);
        if edge != 0 {
            if !r50k_is_ws_at(bytes, scan + 64) {
                split |= edge;
            } else {
                split &= !edge;
            }
        }
    }
    let previous_ws = (whitespace << 1) | previous_ws;
    let whitespace_boundary = (ascii_ws | unicode.w2 | unicode.w3) & (!previous_ws | split);
    let mut boundary = ordinary | whitespace_boundary;
    let mut bad = unicode.resid | (unicode.resid << 1) | (unicode.resid >> 1);

    let mut contractions = masks.ap & boundary & !bad;
    while contractions != 0 {
        let index = contractions.trailing_zeros() as usize;
        contractions &= contractions - 1;
        if index >= 61 {
            bad |= u64::MAX << index;
            break;
        }
        let length = match bytes[scan + index + 1] {
            b's' | b'd' | b'm' | b't' => 2,
            b'l' if bytes[scan + index + 2] == b'l' => 3,
            b'v' if bytes[scan + index + 2] == b'e' => 3,
            b'r' if bytes[scan + index + 2] == b'e' => 3,
            _ => 0,
        };
        if length != 0 {
            boundary &= !(1u64 << (index + 1));
            boundary |= 1u64 << (index + length);
        }
    }
    (boundary & !bad, bad)
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[cfg_attr(
    target_arch = "x86_64",
    target_feature(enable = "bmi1,bmi2,lzcnt,popcnt")
)]
#[inline(never)]
fn r50k_extended_masks(bytes: &[u8], scan: usize, masks: AsciiMasks) -> (u64, u64) {
    let mut claimed = OUni::default();
    let carries = if scan == 0 {
        (0, 0, 0, 0, 0)
    } else if bytes[scan - 1] < 0x80 {
        let byte = bytes[scan - 1];
        let letter = u64::from(is_letter(byte));
        let digit = u64::from(is_digit(byte));
        let whitespace = u64::from(is_ascii_ws(byte));
        (
            letter,
            digit,
            u64::from(byte == b' '),
            whitespace,
            u64::from(letter == 0 && digit == 0 && whitespace == 0),
        )
    } else {
        let (class, _, end) = unsafe { char_through_mask(bytes, scan) };
        let bytes_in_batch = if end > scan {
            (1u64 << (end - scan)) - 1
        } else {
            0
        };
        claimed.cont = bytes_in_batch;
        match class {
            MaskCharClass::Upper | MaskCharClass::Lower | MaskCharClass::Caseless => {
                claimed.l = bytes_in_batch;
                (1, 0, 0, 0, 0)
            }
            MaskCharClass::Number => {
                claimed.n = bytes_in_batch;
                (0, 1, 0, 0, 0)
            }
            MaskCharClass::Whitespace => {
                claimed.ws = bytes_in_batch;
                claimed.resid = bytes_in_batch;
                (0, 0, 0, 1, 0)
            }
            MaskCharClass::Mark | MaskCharClass::Other => {
                claimed.o = bytes_in_batch;
                (0, 0, 0, 0, 1)
            }
        }
    };

    let mut unicode = unsafe { classify_uni_mask::<false>(bytes, scan, masks.hi & !claimed.cont) };
    unicode.l |= claimed.l;
    unicode.n |= claimed.n;
    unicode.o |= claimed.o;
    unicode.ws |= claimed.ws;
    unicode.cont |= claimed.cont;
    unicode.resid |= claimed.resid;
    r50k_algebra(bytes, scan, masks, unicode, carries)
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[cfg_attr(
    target_arch = "x86_64",
    target_feature(enable = "bmi1,bmi2,lzcnt,popcnt")
)]
#[cfg_attr(target_arch = "aarch64", inline(always))]
#[cfg_attr(target_arch = "x86_64", inline)]
fn r50k_masks(bytes: &[u8], scan: usize, masks: AsciiMasks) -> (u64, u64) {
    if masks.hi != 0 || (scan != 0 && bytes[scan - 1] >= 0x80) {
        return r50k_extended_masks(bytes, scan, masks);
    }
    let carries = if scan == 0 {
        (0, 0, 0, 0, 0)
    } else {
        let byte = bytes[scan - 1];
        let letter = u64::from(is_letter(byte));
        let digit = u64::from(is_digit(byte));
        let whitespace = u64::from(is_ascii_ws(byte));
        (
            letter,
            digit,
            u64::from(byte == b' '),
            whitespace,
            u64::from(letter == 0 && digit == 0 && whitespace == 0),
        )
    };
    r50k_algebra(bytes, scan, masks, OUni::default(), carries)
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn r50k_batch_masks(bytes: &[u8], scan: usize) -> (u64, u64) {
    use std::arch::aarch64::*;
    debug_assert!(scan + 70 <= bytes.len());
    unsafe {
        let pointer = bytes.as_ptr().add(scan);
        let zero = vdupq_n_u8(0);
        let mut letters = [zero; 4];
        let mut digits = [zero; 4];
        let mut spaces = [zero; 4];
        let mut whitespace = [zero; 4];
        let mut apostrophes = [zero; 4];
        let mut high = [zero; 4];
        for index in 0..4 {
            let value = vld1q_u8(pointer.add(index * 16));
            let lower = vorrq_u8(value, vdupq_n_u8(0x20));
            letters[index] = vcleq_u8(vsubq_u8(lower, vdupq_n_u8(b'a')), vdupq_n_u8(25));
            digits[index] = vcleq_u8(vsubq_u8(value, vdupq_n_u8(b'0')), vdupq_n_u8(9));
            spaces[index] = vceqq_u8(value, vdupq_n_u8(b' '));
            whitespace[index] = vorrq_u8(
                spaces[index],
                vcleq_u8(vsubq_u8(value, vdupq_n_u8(9)), vdupq_n_u8(4)),
            );
            apostrophes[index] = vceqq_u8(value, vdupq_n_u8(b'\''));
            high[index] = vcltzq_s8(vreinterpretq_s8_u8(value));
        }
        let letter = movemask64(letters[0], letters[1], letters[2], letters[3]);
        let digit = movemask64(digits[0], digits[1], digits[2], digits[3]);
        let space = movemask64(spaces[0], spaces[1], spaces[2], spaces[3]);
        let ws = movemask64(whitespace[0], whitespace[1], whitespace[2], whitespace[3]);
        let high = movemask64(high[0], high[1], high[2], high[3]);
        let apostrophe_any = vorrq_u8(
            vorrq_u8(apostrophes[0], apostrophes[1]),
            vorrq_u8(apostrophes[2], apostrophes[3]),
        );
        let apostrophe = if vmaxvq_u8(apostrophe_any) == 0 {
            0
        } else {
            movemask64(
                apostrophes[0],
                apostrophes[1],
                apostrophes[2],
                apostrophes[3],
            )
        };
        r50k_masks(
            bytes,
            scan,
            AsciiMasks {
                l: letter,
                d: digit,
                s: space,
                wt: ws & !space,
                n: 0,
                hi: high,
                ap: apostrophe,
            },
        )
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn r50k_batch_masks(bytes: &[u8], scan: usize) -> (u64, u64) {
    debug_assert!(simd_scanner_available());
    if avx512_scanner_available() {
        return unsafe { r50k_batch_masks_avx512(bytes, scan) };
    }
    unsafe { r50k_batch_masks_avx2(bytes, scan) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl,bmi1,bmi2,lzcnt,popcnt")]
#[inline]
unsafe fn r50k_batch_masks_avx512(bytes: &[u8], scan: usize) -> (u64, u64) {
    let masks = ascii_masks_avx512::<false>(bytes, scan);
    r50k_masks(bytes, scan, masks)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
#[inline]
unsafe fn r50k_batch_masks_avx2(bytes: &[u8], scan: usize) -> (u64, u64) {
    let masks = ascii_masks_avx2::<false>(bytes, scan);
    r50k_masks(bytes, scan, masks)
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn qwen_ascii_carries(bytes: &[u8], scan: usize) -> OCarries {
    if scan == 0 {
        return OCarries::default();
    }
    let previous = bytes[scan - 1];
    let letter = is_letter(previous);
    let digit = is_digit(previous);
    let whitespace = is_ascii_ws(previous);
    let previous_two = scan >= 2
        && (bytes[scan - 2] == b' '
            || (!is_letter(bytes[scan - 2])
                && !is_digit(bytes[scan - 2])
                && !is_ascii_ws(bytes[scan - 2])));
    OCarries {
        pl: u64::from(letter),
        ps: u64::from(previous == b' '),
        pwt: u64::from(whitespace && !matches!(previous, b' ' | b'\r' | b'\n')),
        po: u64::from(!letter && !digit && !whitespace),
        pws: u64::from(whitespace),
        pd: u64::from(digit),
        c2_os: u64::from(previous_two),
        ..OCarries::default()
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn qwen_algebra<const WORD_MARKS: bool, const DIGITS3: bool>(
    bytes: &[u8],
    scan: usize,
    masks: AsciiMasks,
    carries: OCarries,
    mut unicode: OUni,
) -> (u64, u64) {
    if WORD_MARKS {
        unicode.l |= unicode.mk;
        unicode.o &= !unicode.mk;
    }

    let letter = masks.l | unicode.l;
    let whitespace_tail = masks.wt | unicode.ws;
    let other = !(masks.l | masks.d | masks.s | masks.wt | masks.n | masks.hi) | unicode.o;
    let whitespace = masks.s | whitespace_tail | masks.n;

    let one_byte = !(unicode.cont | unicode.lead2 | unicode.lead3 | unicode.lead4);
    let previous_other_or_space = ((other | masks.s) << 1) | carries.po | carries.ps;
    let two_back = ((previous_other_or_space & one_byte) << 1)
        | ((previous_other_or_space & unicode.lead2) << 2)
        | ((previous_other_or_space & unicode.lead3) << 3)
        | ((previous_other_or_space & unicode.lead4) << 4)
        | carries.c2_os
        | carries.b2b_in;
    let previous_letter = (letter << 1) | carries.pl;
    let previous_space = (masks.s << 1) | carries.ps;
    let previous_tail_ws = (whitespace_tail << 1) | carries.pwt;
    let previous_other = (other << 1) | carries.po;
    let absorbed_prefix = previous_other & !two_back;
    let letter_boundaries = letter
        & !unicode.cont
        & !previous_letter
        & !previous_space
        & !previous_tail_ws
        & !absorbed_prefix;

    let digit_boundaries = if DIGITS3 && masks.d & (masks.d >> 1) != 0 {
        digit_run_splits3(masks.d)
    } else if DIGITS3 {
        masks.d
    } else {
        masks.d | (unicode.n & !unicode.cont)
    };
    let punctuation_boundaries = other & !unicode.cont & !previous_other & !previous_space;

    let absorbed_newline_seed = masks.n & ((other << 1) | carries.po);
    let absorbed_newlines = if absorbed_newline_seed == 0 {
        0
    } else {
        smear_up(absorbed_newline_seed, masks.n)
    };
    let effective_whitespace = whitespace & !absorbed_newlines;
    let mut bad = unicode.resid | (unicode.resid << 1) | (unicode.resid >> 1);

    // Whitespace at byte 63 is complete only if the following scalar ends the run.
    let next = bytes[scan + 64];
    let next_non_whitespace = if next < 0x80 {
        !is_ascii_ws(next)
    } else {
        bad >> 63 == 0 && !r50k_is_ws_at(bytes, scan + 64)
    };
    if absorbed_newlines >> 63 != 0 && !next_non_whitespace {
        bad |= 1 << 63;
    }
    let non_whitespace = !effective_whitespace;
    if effective_whitespace >> 63 != 0 && !next_non_whitespace {
        if non_whitespace == 0 {
            return (0, u64::MAX);
        }
        let highest_non_whitespace = 63 - non_whitespace.leading_zeros();
        bad |= u64::MAX << (highest_non_whitespace + 1);
    }

    // Scalar fallback must preserve the phase of three-character number groups across deferred zones.
    if DIGITS3 {
        let seed = (masks.d & (bad << 1)) | (masks.d & carries.pd);
        if seed != 0 {
            bad |= smear_up(seed, masks.d);
        }
    }

    let whitespace_leads = (masks.s | masks.wt | masks.n | unicode.w2 | unicode.w3)
        & effective_whitespace
        & !absorbed_newlines;
    let previous_whitespace = (effective_whitespace << 1) | carries.pws;
    let edge_last = ((masks.s | masks.wt | masks.n) & (1 << 63))
        | (unicode.w2 & (1 << 62))
        | (unicode.w3 & (1 << 61));
    let next_non_whitespace_mask = u64::from(next_non_whitespace).wrapping_neg();
    let split_before_last = ((masks.s | masks.wt | masks.n) & (non_whitespace >> 1))
        | (unicode.w2 & (non_whitespace >> 2))
        | (unicode.w3 & (non_whitespace >> 3))
        | (edge_last & next_non_whitespace_mask);
    let mut whitespace_boundaries = whitespace_leads & (!previous_whitespace | split_before_last);

    let mut newline_runs = masks.n & effective_whitespace & !bad;
    while newline_runs != 0 {
        let first_newline = newline_runs.trailing_zeros();
        let gap_below = non_whitespace & ((1u64 << first_newline) - 1);
        let run_start = if gap_below == 0 {
            0
        } else {
            64 - gap_below.leading_zeros()
        };
        let run_end = (non_whitespace & (u64::MAX << first_newline)).trailing_zeros();
        let run = (u64::MAX << run_start) & !u64::MAX.unbounded_shl(run_end);
        whitespace_boundaries &= !run;
        whitespace_boundaries |= 1 << run_start;
        let last_newline = 63 - (masks.n & run).leading_zeros();
        if last_newline + 1 < run_end {
            whitespace_boundaries |= 1 << (last_newline + 1);
            let tail = whitespace_leads & run & (u64::MAX << (last_newline + 1));
            whitespace_boundaries |= 1 << (63 - tail.leading_zeros());
        }
        newline_runs &= !run;
    }

    let mut boundaries =
        letter_boundaries | digit_boundaries | punctuation_boundaries | whitespace_boundaries;

    let mut contractions = masks.ap & boundaries & !bad;
    while contractions != 0 {
        let index = contractions.trailing_zeros() as usize;
        contractions &= contractions - 1;
        if index >= 61 {
            bad |= u64::MAX << index;
            break;
        }
        let first = bytes[scan + index + 1];
        if first >= 0x80 {
            bad |= 0b111 << index;
            continue;
        }
        let length = match first | 0x20 {
            b's' | b'd' | b'm' | b't' => 2,
            b'l' if bytes[scan + index + 2] | 0x20 == b'l' => 3,
            b'v' if bytes[scan + index + 2] | 0x20 == b'e' => 3,
            b'r' if bytes[scan + index + 2] | 0x20 == b'e' => 3,
            _ => 0,
        };
        if length != 0 {
            boundaries &= !(1 << (index + 1));
            boundaries |= 1 << (index + length);
        }
    }

    (boundaries & !bad, bad)
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[cfg_attr(
    target_arch = "x86_64",
    target_feature(enable = "bmi1,bmi2,lzcnt,popcnt")
)]
#[inline(never)]
fn qwen_extended_masks<const WORD_MARKS: bool, const DIGITS3: bool>(
    bytes: &[u8],
    scan: usize,
    masks: AsciiMasks,
) -> (u64, u64) {
    let mut claimed = OUni::default();
    let carries = if scan == 0 {
        OCarries::default()
    } else if bytes[scan - 1] < 0x80 && (scan < 2 || bytes[scan - 2] < 0x80) {
        qwen_ascii_carries(bytes, scan)
    } else {
        let (class, lead, end) = unsafe { char_through_mask(bytes, scan) };
        let claimed_bytes = if end > scan {
            (1 << (end - scan)) - 1
        } else {
            0
        };
        claimed.cont = claimed_bytes;
        let previous_two_other_or_space = if lead == 0 {
            false
        } else if bytes[lead - 1] == b' ' {
            true
        } else {
            let previous_two = unsafe { char_through_mask(bytes, lead) }.0;
            matches!(previous_two, MaskCharClass::Other)
                || (!WORD_MARKS && previous_two == MaskCharClass::Mark)
        };
        let mut carries = OCarries {
            c2_os: u64::from(end <= scan && previous_two_other_or_space),
            b2b_in: if end > scan {
                u64::from(previous_two_other_or_space) << (end - scan)
            } else {
                0
            },
            pd: u64::from(class == MaskCharClass::Number),
            ..OCarries::default()
        };
        match class {
            MaskCharClass::Upper | MaskCharClass::Lower | MaskCharClass::Caseless => {
                claimed.l = claimed_bytes;
                carries.pl = 1;
            }
            MaskCharClass::Mark if WORD_MARKS => {
                claimed.l = claimed_bytes;
                carries.pl = 1;
            }
            MaskCharClass::Mark | MaskCharClass::Other => {
                claimed.o = claimed_bytes;
                carries.po = 1;
            }
            MaskCharClass::Number => {
                claimed.n = claimed_bytes;
                claimed.resid = claimed_bytes;
            }
            MaskCharClass::Whitespace => {
                claimed.ws = claimed_bytes;
                claimed.resid = claimed_bytes;
                let previous_byte = bytes[scan - 1];
                carries.ps = u64::from(previous_byte == b' ');
                carries.pwt = u64::from(
                    previous_byte >= 0x80 || !matches!(previous_byte, b' ' | b'\r' | b'\n'),
                );
                carries.pws = 1;
            }
        }
        carries
    };

    let mut unicode =
        unsafe { classify_uni_mask::<DIGITS3>(bytes, scan, masks.hi & !claimed.cont) };
    unicode.l |= claimed.l;
    unicode.n |= claimed.n;
    unicode.o |= claimed.o;
    unicode.ws |= claimed.ws;
    unicode.cont |= claimed.cont;
    unicode.resid |= claimed.resid;
    qwen_algebra::<WORD_MARKS, DIGITS3>(bytes, scan, masks, carries, unicode)
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[cfg_attr(
    target_arch = "x86_64",
    target_feature(enable = "bmi1,bmi2,lzcnt,popcnt")
)]
#[cfg_attr(target_arch = "aarch64", inline(always))]
#[cfg_attr(target_arch = "x86_64", inline)]
fn qwen_masks<const WORD_MARKS: bool, const DIGITS3: bool>(
    bytes: &[u8],
    scan: usize,
    masks: AsciiMasks,
) -> (u64, u64) {
    if masks.hi != 0
        || (scan >= 1 && bytes[scan - 1] >= 0x80)
        || (scan >= 2 && bytes[scan - 2] >= 0x80)
    {
        return qwen_extended_masks::<WORD_MARKS, DIGITS3>(bytes, scan, masks);
    }
    qwen_algebra::<WORD_MARKS, DIGITS3>(
        bytes,
        scan,
        masks,
        qwen_ascii_carries(bytes, scan),
        OUni::default(),
    )
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn ascii_masks_neon<const DEEPSEEK: bool>(bytes: &[u8], scan: usize) -> AsciiMasks {
    use std::arch::aarch64::*;
    debug_assert!(scan + 64 <= bytes.len());
    unsafe {
        let pointer = bytes.as_ptr().add(scan);
        let zero = vdupq_n_u8(0);
        let mut letters = [zero; 4];
        let mut digits = [zero; 4];
        let mut spaces = [zero; 4];
        let mut whitespace = [zero; 4];
        let mut newlines = [zero; 4];
        let mut apostrophes = [zero; 4];
        let mut high = [zero; 4];
        for index in 0..4 {
            let value = vld1q_u8(pointer.add(index * 16));
            let lower = vorrq_u8(value, vdupq_n_u8(0x20));
            letters[index] = vcleq_u8(vsubq_u8(lower, vdupq_n_u8(b'a')), vdupq_n_u8(25));
            digits[index] = vcleq_u8(vsubq_u8(value, vdupq_n_u8(b'0')), vdupq_n_u8(9));
            spaces[index] = vceqq_u8(value, vdupq_n_u8(b' '));
            whitespace[index] = vorrq_u8(
                spaces[index],
                vcleq_u8(vsubq_u8(value, vdupq_n_u8(9)), vdupq_n_u8(4)),
            );
            newlines[index] = vorrq_u8(
                vceqq_u8(value, vdupq_n_u8(b'\r')),
                vceqq_u8(value, vdupq_n_u8(b'\n')),
            );
            apostrophes[index] = if DEEPSEEK {
                vorrq_u8(
                    vcltq_u8(value, vdupq_n_u8(b' ')),
                    vceqq_u8(value, vdupq_n_u8(0x7f)),
                )
            } else {
                vceqq_u8(value, vdupq_n_u8(b'\''))
            };
            high[index] = vcltzq_s8(vreinterpretq_s8_u8(value));
        }
        let letter = movemask64(letters[0], letters[1], letters[2], letters[3]);
        let digit = movemask64(digits[0], digits[1], digits[2], digits[3]);
        let space = movemask64(spaces[0], spaces[1], spaces[2], spaces[3]);
        let ws = movemask64(whitespace[0], whitespace[1], whitespace[2], whitespace[3]);
        let newline = movemask64(newlines[0], newlines[1], newlines[2], newlines[3]);
        let high = movemask64(high[0], high[1], high[2], high[3]);
        let apostrophe_any = vorrq_u8(
            vorrq_u8(apostrophes[0], apostrophes[1]),
            vorrq_u8(apostrophes[2], apostrophes[3]),
        );
        let apostrophe = if vmaxvq_u8(apostrophe_any) == 0 {
            0
        } else {
            movemask64(
                apostrophes[0],
                apostrophes[1],
                apostrophes[2],
                apostrophes[3],
            )
        };
        AsciiMasks {
            l: letter,
            d: digit,
            s: space,
            wt: ws & !space & !newline,
            n: newline,
            hi: high,
            ap: apostrophe,
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn qwen_batch_masks<const WORD_MARKS: bool, const DIGITS3: bool>(
    bytes: &[u8],
    scan: usize,
) -> (u64, u64) {
    debug_assert!(scan + 70 <= bytes.len());
    qwen_masks::<WORD_MARKS, DIGITS3>(bytes, scan, ascii_masks_neon::<false>(bytes, scan))
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn qwen_batch_masks<const WORD_MARKS: bool, const DIGITS3: bool>(
    bytes: &[u8],
    scan: usize,
) -> (u64, u64) {
    debug_assert!(simd_scanner_available());
    if avx512_scanner_available() {
        return unsafe { qwen_batch_masks_avx512::<WORD_MARKS, DIGITS3>(bytes, scan) };
    }
    unsafe { qwen_batch_masks_avx2::<WORD_MARKS, DIGITS3>(bytes, scan) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl,bmi1,bmi2,lzcnt,popcnt")]
#[inline]
unsafe fn qwen_batch_masks_avx512<const WORD_MARKS: bool, const DIGITS3: bool>(
    bytes: &[u8],
    scan: usize,
) -> (u64, u64) {
    qwen_masks::<WORD_MARKS, DIGITS3>(bytes, scan, ascii_masks_avx512::<false>(bytes, scan))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
#[inline]
unsafe fn qwen_batch_masks_avx2<const WORD_MARKS: bool, const DIGITS3: bool>(
    bytes: &[u8],
    scan: usize,
) -> (u64, u64) {
    qwen_masks::<WORD_MARKS, DIGITS3>(bytes, scan, ascii_masks_avx2::<false>(bytes, scan))
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn smear_up(seed: u64, within: u64) -> u64 {
    let mut a = seed;
    let mut m = within;
    let mut sh = 1u32;
    while sh < 64 {
        a |= (a << sh) & m;
        m &= m << sh;
        sh <<= 1;
    }
    a
}

// Every byte of a Unicode scalar carries its class, so byte adjacency represents character adjacency.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[derive(Clone, Copy, Default)]
struct OUni {
    l: u64,
    u: u64,
    cl: u64,
    n: u64,
    o: u64,
    ws: u64,
    w2: u64,
    w3: u64,
    lead2: u64,
    lead3: u64,
    lead4: u64,
    cont: u64,
    resid: u64,
    // Scalar overrun and resume masking discard mark-dependent boundaries beyond the four-byte smear.
    mk: u64,
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[derive(Clone, Copy, Default)]
struct OCarries {
    pl: u64,
    pu: u64,
    pcl: u64,
    ps: u64,
    pwt: u64,
    po: u64,
    pws: u64,
    pd: u64,
    c2_os: u64,
    b2b_in: u64,
    // An absorbed tail at scan - 1 seeds continuation at bit 0.
    p_abs: bool,
    force_bad_lead: bool,
}

// Walk backward to distinguish absorbed punctuation tails from fresh runs; `None` means unresolved.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn prev_tail_absorbed<F: MaskFlavor>(bytes: &[u8], scan: usize) -> Option<bool> {
    debug_assert!(scan >= 1 && is_tail_byte::<F>(bytes[scan - 1]));
    let mut r = scan - 1;
    let mut steps = 0;
    while r > 0 && is_tail_byte::<F>(bytes[r - 1]) {
        r -= 1;
        steps += 1;
        if steps > 8 {
            return None;
        }
    }
    let run = &bytes[r..scan];
    let mut trigger = usize::MAX;
    let mut seen_slash = false;
    for (j, &b) in run.iter().enumerate() {
        if b == b'/' {
            seen_slash = true;
            continue;
        }
        if seen_slash {
            trigger = j;
            break;
        }
        if j == 0 {
            if r == 0 {
                continue;
            }
            let pb = bytes[r - 1];
            let pred_punct = if pb < 0x80 {
                if !is_letter(pb) && !is_digit(pb) && !is_ascii_ws(pb) {
                    Some(true)
                } else {
                    Some(false)
                }
            } else {
                let mut k = r - 1;
                while k > 0 && bytes[k] & 0xC0 == 0x80 {
                    k -= 1;
                }
                let (cp, _) = unsafe { decode_cp(bytes, k) };
                match mask_class_of(cp) {
                    MaskCharClass::Other => Some(true),
                    MaskCharClass::Mark => None,
                    _ => Some(false),
                }
            };
            match pred_punct {
                Some(true) => {
                    trigger = 0;
                    break;
                }
                Some(false) => {}
                None => return None,
            }
        }
    }
    Some(scan - 1 - r >= trigger)
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn c2_os_ascii<F: MaskFlavor>(bytes: &[u8], idx: usize) -> Option<u64> {
    let b2 = bytes[idx];
    if F::SLASH_PUNCT_TAIL && b2 == b'/' {
        return prev_tail_absorbed::<F>(bytes, idx + 1).map(|abs| u64::from(!abs));
    }
    Some(u64::from(
        b2 == b' ' || (!is_letter(b2) && !is_digit(b2) && !is_ascii_ws(b2)),
    ))
}

// Requires ASCII before `scan > 0` (also at `scan - 2` if present), excluding tail-class bytes.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn ascii_carries<F: MaskFlavor>(bytes: &[u8], scan: usize) -> OCarries {
    let b = bytes[scan - 1];
    debug_assert!(!is_tail_byte::<F>(b));
    let bit = |c: bool| u64::from(c);
    let (l, d, w) = (is_letter(b), is_digit(b), is_ascii_ws(b));
    let (c2_os, c2_unresolved) = if scan >= 2 {
        match c2_os_ascii::<F>(bytes, scan - 2) {
            Some(v) => (v, false),
            None => (0, true),
        }
    } else {
        (0, false)
    };
    OCarries {
        force_bad_lead: c2_unresolved,
        pl: bit(l),
        pu: bit(is_upper_ascii(b)),
        pcl: 0,
        ps: bit(b == b' '),
        pwt: bit(w && b != b' '), // \r\n excluded by the debug_assert
        po: bit(!l && !d && !w),
        pws: bit(w),
        pd: bit(d),
        c2_os,
        b2b_in: 0,
        p_abs: false,
    }
}

// An absorbed tail ended the preceding token, so only its continuation carry survives.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(never)]
fn tail_carries<F: MaskFlavor>(bytes: &[u8], scan: usize) -> OCarries {
    match prev_tail_absorbed::<F>(bytes, scan) {
        Some(true) => OCarries {
            p_abs: true,
            ..OCarries::default()
        },
        Some(false) => {
            let b = bytes[scan - 1];
            let bit = |c: bool| u64::from(c);
            if scan >= 2 && bytes[scan - 2] >= 0x80 {
                return OCarries {
                    force_bad_lead: true,
                    ..OCarries::default()
                };
            }
            let c2_os = if scan >= 2 {
                let b2 = bytes[scan - 2];
                bit(b2 == b' ' || (!is_letter(b2) && !is_digit(b2) && !is_ascii_ws(b2)))
            } else {
                0
            };
            OCarries {
                po: bit(b == b'/'),
                pws: bit(b != b'/'),
                c2_os,
                ..OCarries::default()
            }
        }
        None => OCarries {
            force_bad_lead: true,
            ..OCarries::default()
        },
    }
}

// SAFETY: requires `scan + 70 <= bytes.len()` for four-byte scalars starting anywhere in the batch.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
unsafe fn classify_uni_mask<const DEFER_NUMBERS: bool>(
    bytes: &[u8],
    scan: usize,
    mut m: u64,
) -> OUni {
    let classes = MaskClassTable::get();
    let mut u = OUni::default();
    while m != 0 {
        let i = m.trailing_zeros() as usize;
        m &= m - 1;
        let b = bytes[scan + i];
        if b < 0xE0 {
            if b < 0xC2 {
                u.resid |= 1 << i; // stray continuation byte (invalid UTF-8)
                continue;
            }
            let lead = 1u64 << i;
            let chm = 3u64 << i;
            let b1 = unsafe { *bytes.get_unchecked(scan + i + 1) };
            let cp = ((b as u32 & 0x1F) << 6) | (b1 as u32 & 0x3F);
            match classes.class_of(cp) {
                MaskCharClass::Upper => {
                    u.l |= chm;
                    u.u |= chm;
                }
                MaskCharClass::Lower => u.l |= chm,
                MaskCharClass::Caseless => {
                    u.l |= chm;
                    u.cl |= chm;
                }
                MaskCharClass::Mark => {
                    u.o |= chm;
                    u.mk |= chm;
                }
                MaskCharClass::Number => {
                    u.n |= chm;
                    if DEFER_NUMBERS {
                        u.resid |= chm;
                    }
                }
                MaskCharClass::Other => u.o |= chm,
                MaskCharClass::Whitespace => {
                    u.ws |= chm;
                    if i + 2 > 64 {
                        u.resid |= chm;
                    } else {
                        u.w2 |= lead;
                    }
                }
            }
            u.lead2 |= lead;
            u.cont |= chm & !lead;
            m &= !chm;
            continue;
        }
        let l = if b < 0xF0 { 3 } else { 4 };
        let chm = ((1u64 << l) - 1) << i;
        let lead = 1u64 << i;
        let (cp, _) = unsafe { decode_cp_inbounds(bytes, scan + i) };
        match classes.class_of(cp) {
            MaskCharClass::Upper => {
                u.l |= chm;
                u.u |= chm;
            }
            MaskCharClass::Lower => u.l |= chm,
            MaskCharClass::Caseless => {
                u.l |= chm;
                u.cl |= chm;
            }
            MaskCharClass::Mark => {
                u.o |= chm;
                u.mk |= chm;
            }
            MaskCharClass::Number => {
                u.n |= chm;
                if DEFER_NUMBERS {
                    u.resid |= chm;
                }
            }
            MaskCharClass::Other => u.o |= chm,
            MaskCharClass::Whitespace => {
                u.ws |= chm;
                if i + l > 64 || l == 4 {
                    u.resid |= chm; // straddling-out ws stays a bad zone
                } else {
                    u.w3 |= lead;
                }
            }
        }
        if l == 3 {
            u.lead3 |= lead;
        } else {
            u.lead4 |= lead;
        }
        u.cont |= chm & !lead;
        m &= !chm;
    }
    u
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[derive(Clone, Copy, Default)]
struct OAsciiExtra {
    up: u64,
    sl: u64,
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[cfg_attr(
    target_arch = "x86_64",
    target_feature(enable = "bmi1,bmi2,lzcnt,popcnt")
)]
#[inline(never)]
fn extended_masks<F: MaskFlavor>(
    bytes: &[u8],
    scan: usize,
    am: AsciiMasks,
    ax: OAsciiExtra,
) -> (u64, u64) {
    let mut cl = OUni::default();
    let cr = if scan == 0 {
        OCarries::default()
    } else if bytes[scan - 1] < 0x80 && is_tail_byte::<F>(bytes[scan - 1]) {
        tail_carries::<F>(bytes, scan)
    } else if bytes[scan - 1] < 0x80 && (scan < 2 || bytes[scan - 2] < 0x80) {
        ascii_carries::<F>(bytes, scan)
    } else {
        let (c1, j1, e1) = unsafe { char_through_mask(bytes, scan) };
        let chm = if e1 > scan {
            (1u64 << (e1 - scan)) - 1
        } else {
            0
        };
        cl.cont = chm;
        let (c2v, c2_defer) = if j1 == 0 {
            (0, false)
        } else if F::SLASH_PUNCT_TAIL && bytes[j1 - 1] == b'/' {
            match prev_tail_absorbed::<F>(bytes, j1) {
                Some(abs) => (u64::from(!abs), false),
                None => (0, true),
            }
        } else {
            let c2c = unsafe { char_through_mask(bytes, j1) }.0;
            (
                u64::from(
                    bytes[j1 - 1] == b' '
                        || matches!(c2c, MaskCharClass::Other | MaskCharClass::Mark),
                ),
                c2c == MaskCharClass::Mark,
            )
        };
        let mut c = OCarries::default();
        if e1 > scan {
            c.b2b_in = c2v << (e1 - scan);
        } else {
            c.c2_os = c2v;
        }
        if c2_defer {
            c.force_bad_lead = true;
        }
        c.pd = u64::from(c1 == MaskCharClass::Number);
        match c1 {
            MaskCharClass::Upper => {
                cl.l |= chm;
                cl.u |= chm;
                c.pl = 1;
                c.pu = 1;
            }
            MaskCharClass::Lower => {
                cl.l |= chm;
                c.pl = 1;
            }
            MaskCharClass::Caseless => {
                cl.l |= chm;
                cl.cl |= chm;
                c.pl = 1;
                c.pcl = 1;
            }
            MaskCharClass::Mark => {
                cl.o |= chm;
                cl.mk |= chm | 1; // Bit 0 defers boundaries even when the mark precedes this batch.
                c.po = 1;
            }
            MaskCharClass::Number => {
                cl.n |= chm;
                cl.resid |= chm;
            }
            MaskCharClass::Other => {
                cl.o |= chm;
                c.po = 1;
            }
            MaskCharClass::Whitespace => {
                cl.ws |= chm;
                if e1 > scan {
                    cl.resid |= chm;
                }
                let pb = bytes[scan - 1];
                c.ps = u64::from(pb == b' ');
                let nl = pb == b'\r' || pb == b'\n';
                c.pwt = u64::from(pb < 0x80 && pb != b' ' && !nl || pb >= 0x80);
                c.pws = 1;
            }
        }
        c
    };

    let mut uni = if am.hi != 0 {
        unsafe { classify_uni_mask::<true>(bytes, scan, am.hi & !cl.cont) }
    } else {
        OUni::default()
    };
    uni.l |= cl.l;
    uni.u |= cl.u;
    uni.cl |= cl.cl;
    uni.n |= cl.n;
    uni.o |= cl.o;
    uni.ws |= cl.ws;
    uni.cont |= cl.cont;
    uni.resid |= cl.resid;
    uni.mk |= cl.mk;

    mask_algebra::<F>(bytes, scan, am, ax, cr, uni)
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn mask_algebra<F: MaskFlavor>(
    bytes: &[u8],
    scan: usize,
    am: AsciiMasks,
    ax: OAsciiExtra,
    cr: OCarries,
    uni: OUni,
) -> (u64, u64) {
    let OCarries {
        pl,
        pu,
        pcl,
        ps,
        pwt,
        po,
        pws,
        pd,
        c2_os,
        b2b_in,
        p_abs,
        force_bad_lead,
    } = cr;
    let contm = uni.cont;

    let lb = am.l | uni.l;
    let ub = ax.up | uni.u;
    let clb = uni.cl;
    let sb = am.s;
    let wtb = am.wt | uni.ws;
    let ob = !(am.l | am.d | am.s | am.wt | am.n | am.hi) | uni.o;
    let ws_all = sb | wtb | am.n;

    let tcls = if F::SLASH_PUNCT_TAIL {
        am.n | ax.sl
    } else {
        am.n
    };
    let abs_seed = (am.n & ((ob << 1) | po)) | (u64::from(p_abs) & tcls);
    let abs_t = if abs_seed == 0 {
        0
    } else {
        smear_up(abs_seed, tcls)
    };
    let ob_eff = ob & !abs_t;

    let len1 = !(contm | uni.lead2 | uni.lead3 | uni.lead4);
    let c_test = ((ob_eff | sb) << 1) | po | ps; // bit 0: byte scan-1 in O|S
    let b2back = ((c_test & len1) << 1)
        | ((c_test & uni.lead2) << 2)
        | ((c_test & uni.lead3) << 3)
        | ((c_test & uni.lead4) << 4)
        | c2_os
        | b2b_in;
    let p_l = (lb << 1) | pl;
    let p_u = (ub << 1) | pu;
    let p_cl = (clb << 1) | pcl;
    let p_s = (sb << 1) | ps;
    let p_wt = (wtb << 1) | pwt;
    let p_o = (ob_eff << 1) | po;
    let absorb = p_o & !b2back;
    let p_sl = p_l & !p_u & !p_cl;
    let b_su = ub & !contm & p_sl;
    let b_letters = (lb & !contm & !p_l & !p_s & !p_wt & !absorb) | b_su;

    let b_digits = if F::THREE_DIGIT_NUMBERS && am.d & (am.d >> 1) != 0 {
        digit_run_splits3(am.d)
    } else {
        am.d
    };

    let b_punct = ob_eff & !contm & !p_o & !p_s;

    let resid = uni.resid;
    let mut bad = resid | resid << 1 | resid >> 1;
    let mk = uni.mk;
    if mk != 0 {
        bad |= mk | mk << 1 | mk << 2 | mk << 3 | mk << 4 | mk >> 1;
    }
    // Uppercase after a caseless letter depends on run phase and lookahead; use scalar scanning.
    bad |= ub & !contm & ((clb << 1) | pcl);
    if force_bad_lead {
        bad |= smear_up(tcls & 1, tcls) << 1 | 0b11;
    }

    let ws_eff = ws_all & !abs_t;

    let nb64 = bytes[scan + 64]; // in bounds: scan + 70 <= len
    let nn64 = if nb64 < 0x80 {
        !is_ascii_ws(nb64)
    } else {
        bad >> 63 == 0 && unsafe { nn_at_full(bytes, scan + 64) }
    };
    let nn64m = u64::from(nn64).wrapping_neg();

    // Defer crossing whitespace: its last newline may be in the next batch; tail carries resolve there.
    let nonws = !ws_eff;
    if ws_eff >> 63 != 0 && !nn64 {
        if nonws == 0 {
            return (0, u64::MAX);
        }
        let h = 63 - nonws.leading_zeros();
        bad |= u64::MAX << (h + 1);
    }

    if F::THREE_DIGIT_NUMBERS {
        let seed = (am.d & (bad << 1)) | (am.d & pd);
        if seed != 0 {
            bad |= smear_up(seed, am.d);
        }
    }

    let ws_leads1 = (am.s | am.wt | am.n) & ws_eff;
    let ws_leads = (ws_leads1 | uni.w2 | uni.w3) & !abs_t;
    let p_ws = (ws_eff << 1) | pws;
    let edge_last = (ws_leads1 & (1 << 63)) | (uni.w2 & (1 << 62)) | (uni.w3 & (1 << 61));
    let split_ok = (ws_leads1 & (nonws >> 1))
        | (uni.w2 & (nonws >> 2))
        | (uni.w3 & (nonws >> 3))
        | (edge_last & nn64m);
    let mut b_ws = ws_leads & (!p_ws | split_ok);

    // Split a newline-containing run after its last unabsorbed newline, then apply tail rules.
    let mut runs_n = am.n & ws_eff & !bad;
    while runs_n != 0 {
        let f = runs_n.trailing_zeros();
        let below_gap = nonws & ((1u64 << f) - 1);
        let a = if below_gap == 0 {
            0
        } else {
            64 - below_gap.leading_zeros()
        };
        let e = (nonws & (u64::MAX << f)).trailing_zeros();
        let run_mask = (u64::MAX << a) & !u64::MAX.unbounded_shl(e);
        b_ws &= !run_mask;
        b_ws |= 1u64 << a;
        let q = 63 - (am.n & run_mask).leading_zeros();
        if (q + 1) < e {
            b_ws |= 1u64 << (q + 1);
            let tail = run_mask & (u64::MAX << (q + 1));
            let tail_leads = ws_leads & tail;
            b_ws |= 1u64 << (63 - tail_leads.leading_zeros());
        }
        runs_n &= !run_mask;
    }

    let mut boundary = b_letters | b_digits | b_punct | b_ws;

    if F::CONTRACTIONS {
        let mut cand = am.ap & boundary & p_l & !bad;
        let mut last_forced = usize::MAX;
        while cand != 0 {
            let i = cand.trailing_zeros() as usize;
            cand &= cand - 1;
            if i <= 2 {
                bad |= 0b111u64 << i;
                continue;
            }
            if i >= 61 {
                bad |= u64::MAX << i;
                break;
            }
            if i == last_forced {
                continue;
            }
            // A suffix may already be consumed outside last_forced (e.g. "x'll'd"); defer ambiguous boundaries.
            let p = scan + i;
            let prev_suffix_possible = (bytes[p - 2] == b'\''
                && matches!(bytes[p - 1] | 0x20, b's' | b'd' | b'm' | b't'))
                || (p >= 3
                    && bytes[p - 3] == b'\''
                    && (matches!(
                        (bytes[p - 2] | 0x20, bytes[p - 1] | 0x20),
                        (b'l', b'l') | (b'v', b'e') | (b'r', b'e')
                    ) || (bytes[p - 2] == 0xC5 && bytes[p - 1] == 0xBF)));
            if prev_suffix_possible {
                bad |= 0b111u64 << i;
                continue;
            }
            let b1 = bytes[scan + i + 1];
            if b1 >= 0x80 {
                bad |= 0b111u64 << i;
                continue;
            }
            let k = match b1 | 0x20 {
                b's' | b'd' | b'm' | b't' => 2,
                b'l' if bytes[scan + i + 2] | 0x20 == b'l' => 3,
                b'v' if bytes[scan + i + 2] | 0x20 == b'e' => 3,
                b'r' if bytes[scan + i + 2] | 0x20 == b'e' => 3,
                _ => 0,
            };
            if k != 0 {
                boundary &= !(1u64 << i);
                boundary &= !(((1u64 << (k - 1)) - 1) << (i + 1));
                boundary |= 1u64 << (i + k);
                last_forced = i + k;
            }
        }
    }

    (boundary & !bad, bad)
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn ascii_batch_carries<F: MaskFlavor>(bytes: &[u8], scan: usize) -> OCarries {
    if scan == 0 {
        OCarries::default()
    } else if is_tail_byte::<F>(bytes[scan - 1]) {
        tail_carries::<F>(bytes, scan)
    } else {
        ascii_carries::<F>(bytes, scan)
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn batch_masks<F: MaskFlavor>(bytes: &[u8], scan: usize) -> (u64, u64) {
    use std::arch::aarch64::*;
    debug_assert!(scan + 70 <= bytes.len());
    unsafe {
        let p = bytes.as_ptr().add(scan);
        let zero = vdupq_n_u8(0);
        let mut vs = [zero; 4];
        let mut hi_any = zero;
        for (i, v) in vs.iter_mut().enumerate() {
            *v = vld1q_u8(p.add(16 * i));
            hi_any = vorrq_u8(hi_any, *v);
        }

        if !F::SIMD_UNICODE
            && (vmaxvq_u8(hi_any) >= 0x80
                || (scan >= 1 && bytes[scan - 1] >= 0x80)
                || (scan >= 2 && bytes[scan - 2] >= 0x80))
        {
            return (0, u64::MAX);
        }

        let mut lv = [zero; 4];
        let mut casev = [zero; 4];
        let mut dv = [zero; 4];
        let mut sv = [zero; 4];
        let mut wsv = [zero; 4];
        let mut nv = [zero; 4];
        let mut apv = [zero; 4];
        let newline_table =
            vld1q_u8([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0, 0, 0xff, 0, 0].as_ptr());
        for i in 0..4 {
            let v = vs[i];
            let lowered = vorrq_u8(v, vdupq_n_u8(0x20));
            lv[i] = vcleq_u8(vsubq_u8(lowered, vdupq_n_u8(b'a')), vdupq_n_u8(25));
            casev[i] = vtstq_u8(v, vdupq_n_u8(0x20));
            dv[i] = vcleq_u8(vsubq_u8(v, vdupq_n_u8(b'0')), vdupq_n_u8(9));
            sv[i] = vceqq_u8(v, vdupq_n_u8(b' '));
            wsv[i] = vorrq_u8(sv[i], vcleq_u8(vsubq_u8(v, vdupq_n_u8(9)), vdupq_n_u8(4)));
            nv[i] = vqtbl1q_u8(newline_table, v);
            apv[i] = vceqq_u8(v, vdupq_n_u8(b'\''));
        }
        let l64 = movemask64(lv[0], lv[1], lv[2], lv[3]);
        let bit5 = movemask64(casev[0], casev[1], casev[2], casev[3]);
        let u64_ = l64 & !bit5;
        let d64 = movemask64(dv[0], dv[1], dv[2], dv[3]);
        let wsa = movemask64(wsv[0], wsv[1], wsv[2], wsv[3]);
        let s64 = wsa & bit5;
        let n64 = movemask64(nv[0], nv[1], nv[2], nv[3]);

        let ap64 = if F::CONTRACTIONS {
            let ap_any = vorrq_u8(vorrq_u8(apv[0], apv[1]), vorrq_u8(apv[2], apv[3]));
            if vmaxvq_u8(ap_any) != 0 {
                movemask64(apv[0], apv[1], apv[2], apv[3])
            } else {
                0
            }
        } else {
            0
        };
        let sl64 = if F::SLASH_PUNCT_TAIL
            && (n64 != 0 || (scan != 0 && is_tail_byte::<F>(bytes[scan - 1])))
        {
            let s0 = vceqq_u8(vld1q_u8(p), vdupq_n_u8(b'/'));
            let s1 = vceqq_u8(vld1q_u8(p.add(16)), vdupq_n_u8(b'/'));
            let s2 = vceqq_u8(vld1q_u8(p.add(32)), vdupq_n_u8(b'/'));
            let s3 = vceqq_u8(vld1q_u8(p.add(48)), vdupq_n_u8(b'/'));
            movemask64(s0, s1, s2, s3)
        } else {
            0
        };

        let am = AsciiMasks {
            l: l64,
            d: d64,
            s: s64,
            wt: wsa & !s64 & !n64,
            n: n64,
            hi: 0,
            ap: ap64,
        };
        let ax = OAsciiExtra { up: u64_, sl: sl64 };

        if F::SIMD_UNICODE
            && (vmaxvq_u8(hi_any) >= 0x80
                || (scan >= 1 && bytes[scan - 1] >= 0x80)
                || (scan >= 2 && bytes[scan - 2] >= 0x80))
        {
            let h0 = vcltzq_s8(vreinterpretq_s8_u8(vs[0]));
            let h1 = vcltzq_s8(vreinterpretq_s8_u8(vs[1]));
            let h2 = vcltzq_s8(vreinterpretq_s8_u8(vs[2]));
            let h3 = vcltzq_s8(vreinterpretq_s8_u8(vs[3]));
            let mut am = am;
            am.hi = movemask64(h0, h1, h2, h3);
            return extended_masks::<F>(bytes, scan, am, ax);
        }

        let cr = ascii_batch_carries::<F>(bytes, scan);
        mask_algebra::<F>(bytes, scan, am, ax, cr, OUni::default())
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn batch_masks<F: MaskFlavor>(bytes: &[u8], scan: usize) -> (u64, u64) {
    debug_assert!(simd_scanner_available());
    if avx512_scanner_available() {
        unsafe { batch_masks_avx512::<F>(bytes, scan) }
    } else {
        unsafe { batch_masks_avx2::<F>(bytes, scan) }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl,bmi1,bmi2,lzcnt,popcnt")]
#[inline]
fn ascii_extra_avx512(bytes: &[u8], scan: usize) -> OAsciiExtra {
    use std::arch::x86_64::*;
    unsafe {
        let v = _mm512_loadu_si512(bytes.as_ptr().add(scan) as *const _);
        let up = _mm512_cmple_epu8_mask(
            _mm512_sub_epi8(v, _mm512_set1_epi8(b'A' as i8)),
            _mm512_set1_epi8(25),
        );
        let sl = _mm512_cmpeq_epi8_mask(v, _mm512_set1_epi8(b'/' as i8));
        OAsciiExtra { up, sl }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
#[inline(never)]
fn ascii_extra_avx2(bytes: &[u8], scan: usize) -> OAsciiExtra {
    use std::arch::x86_64::*;
    unsafe {
        let le =
            |v: __m256i, lim: __m256i| -> __m256i { _mm256_cmpeq_epi8(_mm256_min_epu8(v, lim), v) };
        let mm = |m0: __m256i, m1: __m256i| -> u64 {
            (_mm256_movemask_epi8(m0) as u32 as u64)
                | ((_mm256_movemask_epi8(m1) as u32 as u64) << 32)
        };
        let p = bytes.as_ptr().add(scan);
        let v0 = _mm256_loadu_si256(p as *const _);
        let v1 = _mm256_loadu_si256(p.add(32) as *const _);
        let ca = _mm256_set1_epi8(b'A' as i8);
        let c25 = _mm256_set1_epi8(25);
        let up = mm(
            le(_mm256_sub_epi8(v0, ca), c25),
            le(_mm256_sub_epi8(v1, ca), c25),
        );
        let slc = _mm256_set1_epi8(b'/' as i8);
        let sl = mm(_mm256_cmpeq_epi8(v0, slc), _mm256_cmpeq_epi8(v1, slc));
        OAsciiExtra { up, sl }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl,bmi1,bmi2,lzcnt,popcnt")]
#[inline]
fn batch_masks_avx512<F: MaskFlavor>(bytes: &[u8], scan: usize) -> (u64, u64) {
    debug_assert!(scan + 70 <= bytes.len());
    if !F::SIMD_UNICODE {
        use std::arch::x86_64::*;
        let hi = unsafe {
            _mm512_movepi8_mask(_mm512_loadu_si512(bytes.as_ptr().add(scan) as *const _))
        };
        if hi != 0
            || (scan >= 1 && bytes[scan - 1] >= 0x80)
            || (scan >= 2 && bytes[scan - 2] >= 0x80)
        {
            return (0, u64::MAX);
        }
    }
    let am = ascii_masks_avx512::<false>(bytes, scan);
    let ax = ascii_extra_avx512(bytes, scan);
    if F::SIMD_UNICODE
        && (am.hi != 0
            || (scan >= 1 && bytes[scan - 1] >= 0x80)
            || (scan >= 2 && bytes[scan - 2] >= 0x80))
    {
        return extended_masks::<F>(bytes, scan, am, ax);
    }
    let cr = ascii_batch_carries::<F>(bytes, scan);
    mask_algebra::<F>(bytes, scan, am, ax, cr, OUni::default())
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
#[inline]
fn batch_masks_avx2<F: MaskFlavor>(bytes: &[u8], scan: usize) -> (u64, u64) {
    debug_assert!(scan + 70 <= bytes.len());
    if !F::SIMD_UNICODE {
        use std::arch::x86_64::*;
        let hi = unsafe {
            let p = bytes.as_ptr().add(scan);
            let m0 = _mm256_movemask_epi8(_mm256_loadu_si256(p as *const _)) as u32;
            let m1 = _mm256_movemask_epi8(_mm256_loadu_si256(p.add(32) as *const _)) as u32;
            m0 as u64 | (m1 as u64) << 32
        };
        if hi != 0
            || (scan >= 1 && bytes[scan - 1] >= 0x80)
            || (scan >= 2 && bytes[scan - 2] >= 0x80)
        {
            return (0, u64::MAX);
        }
    }
    let am = ascii_masks_avx2::<false>(bytes, scan);
    let ax = ascii_extra_avx2(bytes, scan);
    if F::SIMD_UNICODE
        && (am.hi != 0
            || (scan >= 1 && bytes[scan - 1] >= 0x80)
            || (scan >= 2 && bytes[scan - 2] >= 0x80))
    {
        return extended_masks::<F>(bytes, scan, am, ax);
    }
    let cr = ascii_batch_carries::<F>(bytes, scan);
    mask_algebra::<F>(bytes, scan, am, ax, cr, OUni::default())
}

struct R50kScheme;

impl MaskScheme for R50kScheme {
    #[inline(always)]
    fn advance(bytes: &[u8], pos: usize) -> usize {
        let input = unsafe { std::str::from_utf8_unchecked(bytes) };
        super::advance_gpt2(input, pos, false)
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[inline(always)]
    fn batch_masks(bytes: &[u8], scan: usize) -> (u64, u64) {
        r50k_batch_masks(bytes, scan)
    }
}

struct QwenScheme;

impl MaskScheme for QwenScheme {
    #[inline(always)]
    fn advance(bytes: &[u8], pos: usize) -> usize {
        let input = unsafe { std::str::from_utf8_unchecked(bytes) };
        super::advance_qwen(input, pos)
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[inline(always)]
    fn batch_masks(bytes: &[u8], scan: usize) -> (u64, u64) {
        qwen_batch_masks::<false, false>(bytes, scan)
    }
}

struct QwenMarkScheme;

impl MaskScheme for QwenMarkScheme {
    #[inline(always)]
    fn advance(bytes: &[u8], pos: usize) -> usize {
        let input = unsafe { std::str::from_utf8_unchecked(bytes) };
        super::scan_qwen::<true, 1>(input, pos).expect("Qwen3.5 token boundary")
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[inline(always)]
    fn batch_masks(bytes: &[u8], scan: usize) -> (u64, u64) {
        qwen_batch_masks::<true, false>(bytes, scan)
    }
}

struct PhiGlmScheme;

impl MaskScheme for PhiGlmScheme {
    #[inline(always)]
    fn advance(bytes: &[u8], pos: usize) -> usize {
        let input = unsafe { std::str::from_utf8_unchecked(bytes) };
        super::scan_qwen::<false, 3>(input, pos).expect("Phi/GLM token boundary")
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[inline(always)]
    fn batch_masks(bytes: &[u8], scan: usize) -> (u64, u64) {
        qwen_batch_masks::<false, true>(bytes, scan)
    }
}

struct ContractionScheme;

impl MaskFlavor for ContractionScheme {
    const CONTRACTIONS: bool = true;
    const THREE_DIGIT_NUMBERS: bool = true;
    const SLASH_PUNCT_TAIL: bool = true;
    const SIMD_UNICODE: bool = true;
}

impl MaskScheme for ContractionScheme {
    #[inline(always)]
    fn advance(bytes: &[u8], pos: usize) -> usize {
        let input = unsafe { std::str::from_utf8_unchecked(bytes) };
        super::scan_llama::<true, 3>(input, pos).expect("mask-scanner token boundary")
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[inline(always)]
    fn batch_masks(bytes: &[u8], scan: usize) -> (u64, u64) {
        batch_masks::<Self>(bytes, scan)
    }
}

struct KimiScheme;

impl MaskFlavor for KimiScheme {
    const CONTRACTIONS: bool = true;
    const THREE_DIGIT_NUMBERS: bool = true;
    const SLASH_PUNCT_TAIL: bool = false;
    const SIMD_UNICODE: bool = false;
}

impl MaskScheme for KimiScheme {
    #[inline(always)]
    fn advance(bytes: &[u8], pos: usize) -> usize {
        if let Some(end) = scan_kimi_han_run(bytes, pos) {
            return end;
        }
        if let Some(end) = scan_kimi_punctuation_run(bytes, pos) {
            return end;
        }
        let input = unsafe { std::str::from_utf8_unchecked(bytes) };
        super::scan_kimi(input, pos).expect("Kimi token boundary")
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[inline(always)]
    fn batch_masks(bytes: &[u8], scan: usize) -> (u64, u64) {
        batch_masks::<Self>(bytes, scan)
    }
}

struct PlainScheme;

impl MaskFlavor for PlainScheme {
    const CONTRACTIONS: bool = false;
    const THREE_DIGIT_NUMBERS: bool = false;
    const SLASH_PUNCT_TAIL: bool = true;
    const SIMD_UNICODE: bool = true;
}

impl MaskScheme for PlainScheme {
    #[inline(always)]
    fn advance(bytes: &[u8], pos: usize) -> usize {
        let input = unsafe { std::str::from_utf8_unchecked(bytes) };
        super::scan_llama::<false, 1>(input, pos).expect("mask-scanner token boundary")
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[inline(always)]
    fn batch_masks(bytes: &[u8], scan: usize) -> (u64, u64) {
        batch_masks::<Self>(bytes, scan)
    }
}

#[inline(never)]
pub(super) fn for_each_r50k_match_into<S: FusedPieceSink>(input: &str, sink: &mut S) {
    walk::<R50kScheme, _>(input, sink);
}

#[inline(never)]
pub(super) fn for_each_kimi_match_into<S: FusedPieceSink>(input: &str, sink: &mut S) {
    walk::<KimiScheme, _>(input, sink);
}

#[inline(never)]
pub(super) fn for_each_qwen_match_into<
    const WORD_MARKS: bool,
    const DIGITS: usize,
    S: FusedPieceSink,
>(
    input: &str,
    sink: &mut S,
) {
    if WORD_MARKS {
        debug_assert_eq!(DIGITS, 1);
        walk::<QwenMarkScheme, _>(input, sink);
    } else if DIGITS == 3 {
        walk::<PhiGlmScheme, _>(input, sink);
    } else {
        debug_assert_eq!(DIGITS, 1);
        walk::<QwenScheme, _>(input, sink);
    }
}

#[inline(never)]
pub(super) fn for_each_match_into<
    const CONTRACTIONS: bool,
    const DIGITS: usize,
    S: FusedPieceSink,
>(
    input: &str,
    sink: &mut S,
) {
    if CONTRACTIONS {
        debug_assert_eq!(DIGITS, 3);
        walk::<ContractionScheme, _>(input, sink);
    } else {
        debug_assert_eq!(DIGITS, 1);
        walk::<PlainScheme, _>(input, sink);
    }
}

#[inline(always)]
fn walk<S: MaskScheme, E: FusedPieceSink>(input: &str, sink: &mut E) {
    let mut state = MaskState::new(0);
    state.for_each_span::<S>(input, sink);
}

// DeepSeek first isolates numbers and CJK, then applies its main pattern. A
// window starts at a known piece boundary, so three-digit groups need no carry.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn deepseek_ascii_ends(masks: AsciiMasks, shift: u32, last_block: bool) -> (u64, bool) {
    // Keep original lane positions, even in the backwards-loaded final
    // window, and only consider ASCII bytes at and after the known boundary.
    let start = 1u64 << shift;
    let from_start = start.wrapping_neg();
    let hi = masks.hi & from_start;
    let eof = hi == 0 && last_block;
    let live = (hi.wrapping_sub(1) & !hi) & from_start;
    let l = masks.l & live;
    let d = masks.d & live;
    let n = masks.n & live;
    let s = masks.s & live;
    let w = (masks.wt | masks.n | masks.s) & live;
    let other = masks.ap & live & !w;
    let p = live & !(l | d | w | other);

    let p_starts = p & !((p | s) << 1);
    let optional_prefix = other | (w & !n) | p_starts;
    let word_starts = l & !(l << 1);
    // A punctuation byte prefixes ASCII letters only if it starts its own
    // piece. The end of a punctuation run (including `space + punct`) can't.
    let prefixes = (word_starts >> 1) & optional_prefix;
    let word_starts = (word_starts & !(prefixes << 1)) | prefixes;

    let digits = if d & (d << 1) & (d << 2) & (d << 3) != 0 {
        digit_run_splits3(d)
    } else {
        d & !(d << 1)
    };
    let gap_starts = other & !(other << 1);

    // Punctuation absorbs its contiguous CR/LF suffix. The remaining whitespace
    // matches through the last CR/LF in each run; a non-newline suffix leaves
    // its last byte before non-whitespace, unless isolated by the number stage.
    let punct_newline = n & (p << 1);
    let w = if punct_newline == 0 {
        w
    } else {
        w & !smear_up(punct_newline, n)
    };
    let live_newlines = n & w;
    let mut after_newline = w & !n & (live_newlines << 1);
    if after_newline != 0 {
        after_newline &= !smear_down(live_newlines >> 1, w);
        if !eof {
            // A trailing whitespace run can still have another newline off the
            // window. Its start is stable, but its last newline is not yet known.
            let non_ws = live & !w;
            let trailing_ws_start = 64 - non_ws.leading_zeros();
            after_newline &= !u64::MAX.unbounded_shl(trailing_ws_start);
        }
    }
    let last_ws = w & !n & ((live & !(w | d)) >> 1);
    let ws_starts = (w & !(w << 1)) | after_newline | last_ws;
    let starts = (word_starts | p_starts | digits | gap_starts | ws_starts) & !start;
    (starts, eof)
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn smear_down(seed: u64, within: u64) -> u64 {
    let mut a = seed & within;
    let mut m = within;
    let mut sh = 1u32;
    while sh < 64 {
        a |= (a >> sh) & m;
        m &= m >> sh;
        sh <<= 1;
    }
    a
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl,bmi1,bmi2,lzcnt,popcnt")]
unsafe fn deepseek_masks_avx512(bytes: &[u8], scan: usize, shift: u32) -> (u64, bool) {
    deepseek_ascii_ends(
        ascii_masks_avx512::<true>(bytes, scan),
        shift,
        scan + 64 == bytes.len(),
    )
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
unsafe fn deepseek_masks_avx2(bytes: &[u8], scan: usize, shift: u32) -> (u64, bool) {
    deepseek_ascii_ends(
        ascii_masks_avx2::<true>(bytes, scan),
        shift,
        scan + 64 == bytes.len(),
    )
}

#[inline(never)]
pub(in crate::pre_tokenizers) fn for_each_deepseek_piece_into(
    input: &str,
    sink: &mut impl FusedPieceSink,
) {
    if input.len() >= 64 {
        #[cfg(target_arch = "x86_64")]
        {
            if avx512_scanner_available() {
                return walk_deepseek(input, sink, |bytes, scan, shift| unsafe {
                    deepseek_masks_avx512(bytes, scan, shift)
                });
            }
            if avx2_scanner_available() {
                return walk_deepseek(input, sink, |bytes, scan, shift| unsafe {
                    deepseek_masks_avx2(bytes, scan, shift)
                });
            }
        }
        #[cfg(target_arch = "aarch64")]
        return walk_deepseek(input, sink, |bytes, scan, shift| {
            deepseek_ascii_ends(
                ascii_masks_neon::<true>(bytes, scan),
                shift,
                scan + 64 == bytes.len(),
            )
        });
    }
    super::for_each_deepseek_piece(input, |start, end| unsafe {
        sink.push_piece(input, start, end)
    });
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(always)]
fn walk_deepseek(
    input: &str,
    sink: &mut impl FusedPieceSink,
    batch_masks: impl Fn(&[u8], usize, u32) -> (u64, bool),
) {
    let bytes = input.as_bytes();
    let last_block = bytes.len() - 64;
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos].is_ascii() {
            // Restart at the last proved boundary. A final short window reuses
            // the last 64 readable bytes and discards the lanes before `pos`.
            let scan = pos.min(last_block);
            let (ends, eof) = batch_masks(bytes, scan, (pos - scan) as u32);
            if ends != 0 {
                unsafe { sink.push_mask(input, scan, &mut pos, ends) };
            }
            if eof {
                // The final end is one past the rightmost lane.
                if pos < bytes.len() {
                    unsafe { sink.push_piece(input, pos, bytes.len()) };
                }
                return;
            }
            if ends != 0 {
                continue;
            }
        }
        // A Unicode piece or an unresolved piece covering the whole ASCII
        // prefix: advance that one piece and restart SIMD at its exact end.
        let end = advance_deepseek_mask_fallback(input, pos);
        unsafe { sink.push_piece(input, pos, end) };
        pos = end;
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(never)]
fn advance_deepseek_mask_fallback(input: &str, pos: usize) -> usize {
    super::advance_deepseek_piece(input, pos)
}

#[cfg(test)]
mod deepseek_tests {
    use super::*;

    #[derive(Default)]
    struct Boundaries {
        ends: Vec<usize>,
        masked_pieces: u32,
    }

    impl FusedPieceSink for Boundaries {
        unsafe fn push_piece(&mut self, input: &str, start: usize, end: usize) {
            assert_eq!(start, self.ends.last().copied().unwrap_or(0));
            assert!(start < end && input.is_char_boundary(end));
            self.ends.push(end);
        }

        unsafe fn push_mask(
            &mut self,
            input: &str,
            mask_base: usize,
            start: &mut usize,
            mut mask: u64,
        ) {
            self.masked_pieces += mask.count_ones();
            while mask != 0 {
                let end = mask_base + mask.trailing_zeros() as usize;
                mask &= mask - 1;
                unsafe { self.push_piece(input, *start, end) };
                *start = end;
            }
        }
    }

    fn compare_scalar(input: &str) -> Boundaries {
        let mut scalar = Vec::new();
        super::super::for_each_deepseek_piece(input, |_, end| scalar.push(end));
        let mut batches = Boundaries::default();
        for_each_deepseek_piece_into(input, &mut batches);
        assert_eq!(batches.ends, scalar, "{input:?}");
        // Exercise AVX2 even when the public dispatcher would prefer AVX-512.
        #[cfg(target_arch = "x86_64")]
        if input.len() >= 64 && avx512_scanner_available() && avx2_scanner_available() {
            let mut avx2 = Boundaries::default();
            walk_deepseek(input, &mut avx2, |bytes, scan, shift| unsafe {
                deepseek_masks_avx2(bytes, scan, shift)
            });
            assert_eq!(avx2.ends, scalar, "AVX2: {input:?}");
        }
        batches
    }

    #[test]
    fn deepseek_mask_exhausts_ascii_classes_and_byte_pairs_at_seams() {
        // Letter, digit, space, CR/LF, other whitespace, punctuation, other.
        // The initial digits place each sequence across the first window seam.
        let alphabet = ['A', '9', ' ', '\r', '\t', '!', '\0'];
        let mut input = "123".repeat(20);
        for mut index in 0..alphabet.len().pow(6) {
            input.truncate(60);
            for _ in 0..6 {
                input.push(alphabet[index % alphabet.len()]);
                index /= alphabet.len();
            }
            input.push_str("Z!123\n  \ra");
            compare_scalar(&input);
        }
        for first in 0..=127 {
            for second in 0..=127 {
                input.truncate(60);
                input.push_str(". \n");
                input.push(char::from(first));
                input.push(char::from(second));
                input.push_str("Aa一\u{301}343 É!");
                compare_scalar(&input);
            }
        }
    }

    fn seam_inputs() -> Vec<String> {
        let mut inputs = Vec::new();
        for prefix in 52..=68 {
            for transition in [
                "987654321987654321２٥৭3",
                " !a !!b !abcd\u{301} À \u{301}c",
                ".\r\n\r  \r\n \t\r\n  \t!z",
                " \r  \t\n \t\r\n \t  12  3\t  !z\n   ",
                "  一龥ぁあ・カナ゛zzz \u{301}é \u{200b}!a",
                "\0\u{7f}a \u{2029}a\u{2003}\u{2003}☃\u{0300}ab",
            ] {
                // Place the transition around the vector edge, then test it
                // again near EOF (including a backwards-loaded final window).
                let input = format!("{}{transition}", "0".repeat(prefix));
                inputs.push(format!("{input}{}", " end 12 ?!?\r\n".repeat(9)));
                inputs.push(input);
            }
        }
        for atom in ["a", "1", "?", " ", "\0", " \n", "!\r\n", "\t ", "一"] {
            let run = atom.repeat(180);
            inputs.push(format!("First 123?{run}é0 !a"));
        }
        inputs
    }

    #[test]
    fn deepseek_mask_matches_scalar_and_batches_ascii() {
        for input in seam_inputs() {
            compare_scalar(&input);
        }
        let input = "Plain ASCII with ~punctuation and triples 456789.\r\n".repeat(100);
        let batches = compare_scalar(&input);
        if simd_scanner_available() {
            assert!(batches.masked_pieces as usize >= batches.ends.len() - 1);
        }
    }

    #[test]
    #[ignore = "set SNAPTOKENS_DEEPSEEK_FIXTURES to a directory with DeepSeek V3.2 and R1 tokenizer.json files"]
    fn deepseek_mask_matches_hf_tokenizers_0222() {
        use tokenizers::pre_tokenizers::PreTokenizerWrapper;
        use tokenizers::{OffsetReferential, OffsetType, PreTokenizedString, PreTokenizer};

        let fixtures =
            std::path::PathBuf::from(std::env::var_os("SNAPTOKENS_DEEPSEEK_FIXTURES").unwrap());
        let mut inputs = seam_inputs();
        inputs.push(
            "English with 10000003 and @tag, #title.\n\n  \t !a ¿cómo está? 中文日本語.\r\n"
                .repeat(500),
        );
        if let Some(path) = std::env::var_os("SNAPTOKENS_DEEPSEEK_CORPUS") {
            let bytes = std::fs::read(path).unwrap();
            for chunk in bytes.chunks(1024 * 1024).take(4) {
                inputs.push(String::from_utf8_lossy(chunk).into_owned());
            }
        }
        for name in ["deepseek-v3-2", "deepseek-r1"] {
            let path = fixtures.join(format!("{name}.json"));
            let ours = crate::Tokenizer::load_file(&path).unwrap();
            let hf = tokenizers::Tokenizer::from_file(&path).unwrap();
            let mut config: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let mut splits = config["pre_tokenizer"].take();
            splits["pretokenizers"].as_array_mut().unwrap().truncate(3);
            let hf_splits: PreTokenizerWrapper = serde_json::from_value(splits).unwrap();
            for (index, input) in inputs.iter().enumerate() {
                let runs = compare_scalar(input);
                let mut hf_runs = PreTokenizedString::from(input.as_str());
                hf_splits.pre_tokenize(&mut hf_runs).unwrap();
                let hf_ends: Vec<_> = hf_runs
                    .get_splits(OffsetReferential::Original, OffsetType::Byte)
                    .into_iter()
                    .map(|(_, (_, end), _)| end)
                    .collect();
                assert!(
                    runs.ends == hf_ends,
                    "{name} input {index}: split boundaries diverged"
                );
                let hf_ids = hf.encode(input.as_str(), false).unwrap();
                let ids = ours.encode(input, false).unwrap();
                assert!(
                    ids == hf_ids.get_ids(),
                    "{name} input {index}: token IDs diverged"
                );
            }
            let short: Vec<_> = inputs
                .iter()
                .filter(|input| input.len() < 4096)
                .map(String::as_str)
                .collect();
            crate::pre_tokenizers::assert_encodings_match(&ours, &hf, &short);
        }
    }
}

#[cfg(test)]
mod mask_class_table_tests {
    use super::*;

    // The table as the flat byte builder produced it before packing in place.
    fn reference_table() -> Box<[u8]> {
        use icu_properties::{
            CodePointMapData, CodePointSetData,
            props::{GeneralCategory, GeneralCategoryGroup, Script, WhiteSpace},
        };

        let mut classes = vec![MaskCharClass::Other as u8; 0x110000];
        let categories = CodePointMapData::<GeneralCategory>::new();
        for (category, class) in [
            (GeneralCategory::UppercaseLetter, MaskCharClass::Upper),
            (GeneralCategory::TitlecaseLetter, MaskCharClass::Upper),
            (GeneralCategory::LowercaseLetter, MaskCharClass::Lower),
            (GeneralCategory::ModifierLetter, MaskCharClass::Caseless),
            (GeneralCategory::OtherLetter, MaskCharClass::Caseless),
        ] {
            for range in categories.iter_ranges_for_value(category) {
                classes[*range.start() as usize..=*range.end() as usize].fill(class as u8);
            }
        }
        for (group, class) in [
            (GeneralCategoryGroup::Mark, MaskCharClass::Mark),
            (GeneralCategoryGroup::Number, MaskCharClass::Number),
        ] {
            for range in categories.iter_ranges_for_group(group) {
                classes[*range.start() as usize..=*range.end() as usize].fill(class as u8);
            }
        }
        for range in CodePointSetData::new::<WhiteSpace>().iter_ranges() {
            classes[*range.start() as usize..=*range.end() as usize]
                .fill(MaskCharClass::Whitespace as u8);
        }
        for range in CodePointMapData::<Script>::new().iter_ranges_for_value(Script::Han) {
            for class in &mut classes[*range.start() as usize..=*range.end() as usize] {
                *class |= MASK_HAN;
            }
        }
        classes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| pair[0] | pair[1] << 4)
            .collect()
    }

    #[test]
    fn packed_builder_matches_flat_builder() {
        assert!(*MASK_CLASS_TABLE == reference_table());
    }

    #[test]
    fn update_mask_tags_handles_every_nibble_alignment() {
        for first in 0..6u32 {
            for last in first..6 {
                let mut packed = vec![0x77u8; 4];
                update_mask_tags(&mut packed, first..=last, |tag| tag & 1);
                for cp in 0..8u32 {
                    let tag = packed[cp as usize >> 1] >> ((cp & 1) * 4) & 0x0f;
                    assert_eq!(tag, if (first..=last).contains(&cp) { 1 } else { 7 });
                }
            }
        }
    }
}

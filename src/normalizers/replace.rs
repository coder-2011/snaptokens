use std::borrow::Cow;
use std::ptr;

use fancy_regex::{NoExpand, Regex};
use serde::de::Error as _;
use serde_json::Value;

use super::Error;

/// Extra capacity slack (bytes) reserved on the single-byte replacement output
/// buffer so 8/16-byte run wild-copies and 4-byte short-replacement stores
/// stay strictly in-bounds without per-iteration bounds checks.
const WILD_COPY_SLACK: usize = 16;

#[derive(Clone, Debug)]
enum Pattern {
    Literal(String),
    Regex(Regex),
}

impl Pattern {
    fn from_json(value: Value) -> Result<Self, Error> {
        if let Value::String(s) = value {
            return Ok(Self::Literal(s));
        }

        let Value::Object(mut obj) = value else {
            return Err(
                serde_json::Error::custom("Replace.pattern must be a string or an object").into(),
            );
        };

        if let Some(Value::String(literal)) = obj.remove("String") {
            return Ok(Self::Literal(literal));
        }

        if let Some(Value::String(regex)) = obj.remove("Regex") {
            return Ok(Self::Regex(Regex::new(&regex)?));
        }

        Err(serde_json::Error::custom("Replace.pattern object must contain String or Regex").into())
    }
}

/// A literal or regular-expression text replacement.
#[derive(Clone, Debug)]
pub struct Replace {
    pattern: Pattern,
    content: String,
}

impl Replace {
    /// Builds a replacement normalizer from a JSON pattern and replacement text.
    pub fn from_config(pattern: Value, content: String) -> Result<Self, Error> {
        Ok(Self {
            pattern: Pattern::from_json(pattern)?,
            content,
        })
    }

    /// Returns the needle and replacement when this is a literal replacement.
    pub(crate) fn literal_parts(&self) -> Option<(&str, &str)> {
        match &self.pattern {
            Pattern::Literal(needle) => Some((needle, &self.content)),
            Pattern::Regex(_) => None,
        }
    }

    /// Applies the replacement, borrowing input when no match occurs.
    pub fn normalize<'a>(&self, input: &'a str) -> Cow<'a, str> {
        match &self.pattern {
            Pattern::Literal(needle) => replace_literal(input, needle, &self.content),
            Pattern::Regex(re) => re.replace_all(input, NoExpand(&self.content)),
        }
    }
}

fn replace_literal<'a>(input: &'a str, needle: &str, replacement: &str) -> Cow<'a, str> {
    if needle.is_empty() {
        return Cow::Owned(input.replace(needle, replacement));
    }
    if input.len() < needle.len() {
        return Cow::Borrowed(input);
    }
    if needle.len() == 1 {
        // A 1-byte valid UTF-8 needle is necessarily ASCII (`< 0x80`), so every
        // matching byte index is guaranteed to be a valid UTF-8 char boundary.
        return replace_single_byte(input, needle.as_bytes()[0], replacement);
    }
    replace_multi_byte(input, needle, replacement)
}

fn replace_multi_byte<'a>(input: &'a str, needle: &str, replacement: &str) -> Cow<'a, str> {
    // Valid UTF-8 is self-synchronizing, so every byte match of a valid UTF-8
    // `needle` inside valid UTF-8 `input` starts and ends on char boundaries.
    let mut matches = memchr::memmem::find_iter(input.as_bytes(), needle.as_bytes());
    let Some(first_match) = matches.next() else {
        return Cow::Borrowed(input);
    };

    let initial_cap = if replacement.len() > needle.len() {
        input.len().saturating_add(input.len() / 2)
    } else {
        input.len()
    };
    let mut output = String::with_capacity(initial_cap);
    output.push_str(&input[..first_match]);
    output.push_str(replacement);

    let mut previous_end = first_match + needle.len();
    for next_match in matches {
        output.push_str(&input[previous_end..next_match]);
        output.push_str(replacement);
        previous_end = next_match + needle.len();
    }

    output.push_str(&input[previous_end..]);
    Cow::Owned(output)
}

fn replace_single_byte<'a>(input: &'a str, needle: u8, replacement: &str) -> Cow<'a, str> {
    let src = input.as_bytes();
    if src.len() < 512 {
        let mut matches = memchr::memchr_iter(needle, src);
        let Some(first_match) = matches.next() else {
            return Cow::Borrowed(input);
        };
        let initial_cap = if replacement.len() > 1 {
            src.len().saturating_add(src.len() / 2)
        } else {
            src.len()
        };
        let mut output = String::with_capacity(initial_cap);
        output.push_str(&input[..first_match]);
        output.push_str(replacement);
        let mut previous_end = first_match + 1;
        for next_match in matches {
            output.push_str(&input[previous_end..next_match]);
            output.push_str(replacement);
            previous_end = next_match + 1;
        }
        output.push_str(&input[previous_end..]);
        return Cow::Owned(output);
    }
    let count = count_byte(src, needle);
    if count == 0 {
        return Cow::Borrowed(input);
    }

    let repl = replacement.as_bytes();
    let repl_len = repl.len();
    let exact_len = if repl_len >= 1 {
        src.len()
            .checked_add(
                count
                    .checked_mul(repl_len - 1)
                    .expect("replacement output length overflow"),
            )
            .expect("replacement output length overflow")
    } else {
        src.len() - count
    };

    let cap = exact_len
        .checked_add(WILD_COPY_SLACK)
        .expect("replacement output capacity overflow");
    let mut out = Vec::<u8>::with_capacity(cap);

    match repl_len {
        0 => fill_replace_dispatch::<0>(src, needle, repl, &mut out, exact_len),
        1..=4 => fill_replace_dispatch::<1>(src, needle, repl, &mut out, exact_len),
        _ => fill_replace_dispatch::<2>(src, needle, repl, &mut out, exact_len),
    }

    // SAFETY: `input` and `replacement` are valid UTF-8, and `needle` is a
    // 1-byte ASCII byte (`< 0x80`), so every cut is a valid UTF-8 boundary and
    // concatenating valid UTF-8 slices produces valid UTF-8.
    Cow::Owned(unsafe { String::from_utf8_unchecked(out) })
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn avx512_replace_available() -> bool {
    std::arch::is_x86_feature_detected!("avx512f")
        && std::arch::is_x86_feature_detected!("avx512bw")
        && std::arch::is_x86_feature_detected!("bmi1")
        && std::arch::is_x86_feature_detected!("popcnt")
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn avx2_replace_available() -> bool {
    std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("bmi1")
        && std::arch::is_x86_feature_detected!("popcnt")
}

#[inline]
fn count_byte(bytes: &[u8], needle: u8) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 64 && avx512_replace_available() {
            // SAFETY: AVX-512F/BW/BMI1/POPCNT verified above.
            return unsafe { count_byte_avx512(bytes, needle) };
        }
        if bytes.len() >= 32 && avx2_replace_available() {
            // SAFETY: AVX2/BMI1/POPCNT verified above.
            return unsafe { count_byte_avx2(bytes, needle) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if bytes.len() >= 16 {
            // SAFETY: NEON is baseline on aarch64.
            return unsafe { count_byte_neon(bytes, needle) };
        }
    }
    count_byte_scalar(bytes, needle)
}

#[inline]
fn count_byte_scalar(bytes: &[u8], needle: u8) -> usize {
    let mut count = 0usize;
    for &b in bytes {
        count += usize::from(b == needle);
    }
    count
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,popcnt")]
unsafe fn count_byte_avx512(bytes: &[u8], needle: u8) -> usize {
    use std::arch::x86_64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let needle_vec = _mm512_set1_epi8(needle as i8);
    let mut i = 0usize;
    let mut count = 0usize;

    while i + 256 <= len {
        let (v0, v1, v2, v3) = unsafe {
            (
                _mm512_loadu_si512(ptr.add(i).cast()),
                _mm512_loadu_si512(ptr.add(i + 64).cast()),
                _mm512_loadu_si512(ptr.add(i + 128).cast()),
                _mm512_loadu_si512(ptr.add(i + 192).cast()),
            )
        };
        let c0 = _mm512_cmpeq_epi8_mask(v0, needle_vec).count_ones() as usize;
        let c1 = _mm512_cmpeq_epi8_mask(v1, needle_vec).count_ones() as usize;
        let c2 = _mm512_cmpeq_epi8_mask(v2, needle_vec).count_ones() as usize;
        let c3 = _mm512_cmpeq_epi8_mask(v3, needle_vec).count_ones() as usize;
        count += c0 + c1 + c2 + c3;
        i += 256;
    }

    while i + 64 <= len {
        let v = unsafe { _mm512_loadu_si512(ptr.add(i).cast()) };
        count += _mm512_cmpeq_epi8_mask(v, needle_vec).count_ones() as usize;
        i += 64;
    }

    count + count_byte_scalar(&bytes[i..], needle)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,popcnt")]
unsafe fn count_byte_avx2(bytes: &[u8], needle: u8) -> usize {
    use std::arch::x86_64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let needle_vec = _mm256_set1_epi8(needle as i8);
    let mut i = 0usize;
    let mut count = 0usize;

    while i + 128 <= len {
        let (v0, v1, v2, v3) = unsafe {
            (
                _mm256_loadu_si256(ptr.add(i).cast()),
                _mm256_loadu_si256(ptr.add(i + 32).cast()),
                _mm256_loadu_si256(ptr.add(i + 64).cast()),
                _mm256_loadu_si256(ptr.add(i + 96).cast()),
            )
        };
        let c0 = (_mm256_movemask_epi8(_mm256_cmpeq_epi8(v0, needle_vec)) as u32).count_ones();
        let c1 = (_mm256_movemask_epi8(_mm256_cmpeq_epi8(v1, needle_vec)) as u32).count_ones();
        let c2 = (_mm256_movemask_epi8(_mm256_cmpeq_epi8(v2, needle_vec)) as u32).count_ones();
        let c3 = (_mm256_movemask_epi8(_mm256_cmpeq_epi8(v3, needle_vec)) as u32).count_ones();
        count += (c0 + c1 + c2 + c3) as usize;
        i += 128;
    }

    while i + 32 <= len {
        let v = unsafe { _mm256_loadu_si256(ptr.add(i).cast()) };
        let m = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, needle_vec)) as u32;
        count += m.count_ones() as usize;
        i += 32;
    }

    count + count_byte_scalar(&bytes[i..], needle)
}

#[cfg(target_arch = "aarch64")]
unsafe fn count_byte_neon(bytes: &[u8], needle: u8) -> usize {
    use std::arch::aarch64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let needle_vec = vdupq_n_u8(needle);
    let mut i = 0usize;
    let mut count = 0usize;

    while i + 16 <= len {
        let mut acc = vdupq_n_u8(0);
        // Up to 252 iterations keeps each u8 lane <= 252 (no u8 overflow).
        let block_end = (i + 252 * 16).min(len - (len - i) % 16);
        while i < block_end {
            let v = unsafe { vld1q_u8(ptr.add(i)) };
            let eq = vceqq_u8(v, needle_vec);
            acc = vsubq_u8(acc, eq);
            i += 16;
        }
        count += vaddlvq_u8(acc) as usize;
    }

    count + count_byte_scalar(&bytes[i..], needle)
}

#[inline(always)]
unsafe fn write_repl<const REPL_KIND: u8>(
    repl4: &[u8; 4],
    repl_ptr: *const u8,
    repl_len: usize,
    dst: &mut *mut u8,
) {
    // SAFETY: Caller guarantees `out.capacity() >= exact_len + WILD_COPY_SLACK`
    // and at least `repl_len` bytes remain before `exact_len`, so writing 4 bytes
    // (when `REPL_KIND == 1`, `repl_len <= 4`) or `repl_len` bytes stays strictly
    // within `out.capacity()`.
    unsafe {
        if REPL_KIND == 1 {
            ptr::copy_nonoverlapping(repl4.as_ptr(), *dst, 4);
            *dst = (*dst).add(repl_len);
        } else if REPL_KIND == 2 {
            ptr::copy_nonoverlapping(repl_ptr, *dst, repl_len);
            *dst = (*dst).add(repl_len);
        }
    }
}

#[inline]
fn make_repl4(repl: &[u8]) -> [u8; 4] {
    let mut repl4 = [0u8; 4];
    let n = repl.len().min(4);
    repl4[..n].copy_from_slice(&repl[..n]);
    repl4
}

fn fill_replace_dispatch<const REPL_KIND: u8>(
    src: &[u8],
    needle: u8,
    repl: &[u8],
    out: &mut Vec<u8>,
    exact_len: usize,
) {
    #[cfg(target_arch = "x86_64")]
    {
        if src.len() >= 64 && avx512_replace_available() {
            // SAFETY: AVX-512F/BW/BMI1/POPCNT verified above, `src.len() >= 64`,
            // and `out.capacity() >= exact_len + WILD_COPY_SLACK`.
            unsafe { fill_replace_avx512::<REPL_KIND>(src, needle, repl, out, exact_len) };
            return;
        }
        if src.len() >= 32 && avx2_replace_available() {
            // SAFETY: AVX2/BMI1/POPCNT verified above, `src.len() >= 32`,
            // and `out.capacity() >= exact_len + WILD_COPY_SLACK`.
            unsafe { fill_replace_avx2::<REPL_KIND>(src, needle, repl, out, exact_len) };
            return;
        }
    }
    if src.len() < 32 {
        // SAFETY: `out.capacity() >= exact_len + WILD_COPY_SLACK`.
        unsafe { fill_replace_scalar::<REPL_KIND>(src, needle, repl, out, exact_len) };
    } else {
        // SAFETY: `out.capacity() >= exact_len + WILD_COPY_SLACK`.
        unsafe { fill_replace_memchr::<REPL_KIND>(src, needle, repl, out, exact_len) };
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,bmi1,popcnt")]
unsafe fn fill_replace_avx512<const REPL_KIND: u8>(
    src: &[u8],
    needle: u8,
    repl: &[u8],
    out: &mut Vec<u8>,
    exact_len: usize,
) {
    use std::arch::x86_64::*;

    let len = src.len();
    let src_ptr = src.as_ptr();
    let repl_ptr = repl.as_ptr();
    let repl_len = repl.len();
    let repl4 = make_repl4(repl);
    let needle_vec = _mm512_set1_epi8(needle as i8);
    // Keeping `chunk_start + 64 <= len - 16` guarantees `prev_end + 16 <= len`
    // for every match inside the chunk, enabling branchless 8/16-byte wild copies.
    let safe_end = len - WILD_COPY_SLACK;

    let mut chunk_start = 0usize;
    let mut prev_end = 0usize;
    let out_start = out.as_mut_ptr();
    let mut dst = out_start;

    while chunk_start + 64 <= safe_end {
        let v = unsafe { _mm512_loadu_si512(src_ptr.add(chunk_start).cast()) };
        let mut mask = _mm512_cmpeq_epi8_mask(v, needle_vec);
        while mask != 0 {
            let match_pos = chunk_start + mask.trailing_zeros() as usize;
            let run_len = match_pos - prev_end;
            unsafe {
                if run_len <= 8 {
                    ptr::copy_nonoverlapping(src_ptr.add(prev_end), dst, 8);
                } else if run_len <= 16 {
                    ptr::copy_nonoverlapping(src_ptr.add(prev_end), dst, 16);
                } else {
                    ptr::copy_nonoverlapping(src_ptr.add(prev_end), dst, run_len);
                }
                dst = dst.add(run_len);
                write_repl::<REPL_KIND>(&repl4, repl_ptr, repl_len, &mut dst);
            }
            prev_end = match_pos + 1;
            mask &= mask - 1;
        }
        chunk_start += 64;
    }

    while chunk_start + 64 <= len {
        let v = unsafe { _mm512_loadu_si512(src_ptr.add(chunk_start).cast()) };
        let mut mask = _mm512_cmpeq_epi8_mask(v, needle_vec);
        while mask != 0 {
            let match_pos = chunk_start + mask.trailing_zeros() as usize;
            let run_len = match_pos - prev_end;
            unsafe {
                if run_len != 0 {
                    ptr::copy_nonoverlapping(src_ptr.add(prev_end), dst, run_len);
                    dst = dst.add(run_len);
                }
                write_repl::<REPL_KIND>(&repl4, repl_ptr, repl_len, &mut dst);
            }
            prev_end = match_pos + 1;
            mask &= mask - 1;
        }
        chunk_start += 64;
    }

    unsafe {
        finish_replace_tail::<REPL_KIND>(
            src_ptr,
            len,
            chunk_start,
            prev_end,
            needle,
            &repl4,
            repl_ptr,
            repl_len,
            out,
            out_start,
            dst,
            exact_len,
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,popcnt")]
unsafe fn fill_replace_avx2<const REPL_KIND: u8>(
    src: &[u8],
    needle: u8,
    repl: &[u8],
    out: &mut Vec<u8>,
    exact_len: usize,
) {
    use std::arch::x86_64::*;

    let len = src.len();
    let src_ptr = src.as_ptr();
    let repl_ptr = repl.as_ptr();
    let repl_len = repl.len();
    let repl4 = make_repl4(repl);
    let needle_vec = _mm256_set1_epi8(needle as i8);
    let safe_end = len - WILD_COPY_SLACK;

    let mut chunk_start = 0usize;
    let mut prev_end = 0usize;
    let out_start = out.as_mut_ptr();
    let mut dst = out_start;

    while chunk_start + 32 <= safe_end {
        let v = unsafe { _mm256_loadu_si256(src_ptr.add(chunk_start).cast()) };
        let mut mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, needle_vec)) as u32;
        while mask != 0 {
            let match_pos = chunk_start + mask.trailing_zeros() as usize;
            let run_len = match_pos - prev_end;
            unsafe {
                if run_len <= 8 {
                    ptr::copy_nonoverlapping(src_ptr.add(prev_end), dst, 8);
                } else if run_len <= 16 {
                    ptr::copy_nonoverlapping(src_ptr.add(prev_end), dst, 16);
                } else {
                    ptr::copy_nonoverlapping(src_ptr.add(prev_end), dst, run_len);
                }
                dst = dst.add(run_len);
                write_repl::<REPL_KIND>(&repl4, repl_ptr, repl_len, &mut dst);
            }
            prev_end = match_pos + 1;
            mask &= mask - 1;
        }
        chunk_start += 32;
    }

    while chunk_start + 32 <= len {
        let v = unsafe { _mm256_loadu_si256(src_ptr.add(chunk_start).cast()) };
        let mut mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, needle_vec)) as u32;
        while mask != 0 {
            let match_pos = chunk_start + mask.trailing_zeros() as usize;
            let run_len = match_pos - prev_end;
            unsafe {
                if run_len != 0 {
                    ptr::copy_nonoverlapping(src_ptr.add(prev_end), dst, run_len);
                    dst = dst.add(run_len);
                }
                write_repl::<REPL_KIND>(&repl4, repl_ptr, repl_len, &mut dst);
            }
            prev_end = match_pos + 1;
            mask &= mask - 1;
        }
        chunk_start += 32;
    }

    unsafe {
        finish_replace_tail::<REPL_KIND>(
            src_ptr,
            len,
            chunk_start,
            prev_end,
            needle,
            &repl4,
            repl_ptr,
            repl_len,
            out,
            out_start,
            dst,
            exact_len,
        );
    }
}

unsafe fn fill_replace_scalar<const REPL_KIND: u8>(
    src: &[u8],
    needle: u8,
    repl: &[u8],
    out: &mut Vec<u8>,
    exact_len: usize,
) {
    let repl4 = make_repl4(repl);
    let out_start = out.as_mut_ptr();
    unsafe {
        finish_replace_tail::<REPL_KIND>(
            src.as_ptr(),
            src.len(),
            0,
            0,
            needle,
            &repl4,
            repl.as_ptr(),
            repl.len(),
            out,
            out_start,
            out_start,
            exact_len,
        );
    }
}

unsafe fn fill_replace_memchr<const REPL_KIND: u8>(
    src: &[u8],
    needle: u8,
    repl: &[u8],
    out: &mut Vec<u8>,
    exact_len: usize,
) {
    let src_ptr = src.as_ptr();
    let repl_ptr = repl.as_ptr();
    let repl_len = repl.len();
    let repl4 = make_repl4(repl);
    let out_start = out.as_mut_ptr();
    let mut dst = out_start;
    let mut prev_end = 0usize;

    for match_pos in memchr::memchr_iter(needle, src) {
        let run_len = match_pos - prev_end;
        unsafe {
            if run_len != 0 {
                ptr::copy_nonoverlapping(src_ptr.add(prev_end), dst, run_len);
                dst = dst.add(run_len);
            }
            write_repl::<REPL_KIND>(&repl4, repl_ptr, repl_len, &mut dst);
        }
        prev_end = match_pos + 1;
    }

    let tail_len = src.len() - prev_end;
    unsafe {
        if tail_len != 0 {
            ptr::copy_nonoverlapping(src_ptr.add(prev_end), dst, tail_len);
            dst = dst.add(tail_len);
        }
        debug_assert_eq!(dst.offset_from(out_start) as usize, exact_len);
        out.set_len(exact_len);
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
unsafe fn finish_replace_tail<const REPL_KIND: u8>(
    src_ptr: *const u8,
    len: usize,
    mut i: usize,
    mut prev_end: usize,
    needle: u8,
    repl4: &[u8; 4],
    repl_ptr: *const u8,
    repl_len: usize,
    out: &mut Vec<u8>,
    out_start: *mut u8,
    mut dst: *mut u8,
    exact_len: usize,
) {
    unsafe {
        while i < len {
            if *src_ptr.add(i) == needle {
                let run_len = i - prev_end;
                if run_len != 0 {
                    ptr::copy_nonoverlapping(src_ptr.add(prev_end), dst, run_len);
                    dst = dst.add(run_len);
                }
                write_repl::<REPL_KIND>(repl4, repl_ptr, repl_len, &mut dst);
                prev_end = i + 1;
            }
            i += 1;
        }
        let tail_len = len - prev_end;
        if tail_len != 0 {
            ptr::copy_nonoverlapping(src_ptr.add(prev_end), dst, tail_len);
            dst = dst.add(tail_len);
        }
        debug_assert_eq!(dst.offset_from(out_start) as usize, exact_len);
        out.set_len(exact_len);
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use serde_json::json;

    use super::*;

    #[test]
    fn literal_replace() {
        let repl = Replace::from_config(json!({"String": " "}), "▁".to_string()).unwrap();
        assert_eq!(repl.normalize("a b c"), "a▁b▁c");
    }

    #[test]
    fn literal_no_change_borrowed() {
        let repl = Replace::from_config(json!({"String": "x"}), "y".to_string()).unwrap();
        let out = repl.normalize("abc");
        assert_eq!(out, "abc");
        assert!(matches!(out, Cow::Borrowed(_)));
    }

    #[test]
    fn regex_replace() {
        let repl = Replace::from_config(json!({"Regex": "\\s+"}), " ".to_string()).unwrap();
        assert_eq!(repl.normalize("hello   world"), "hello world");
    }

    #[test]
    fn accepts_plain_string_pattern() {
        let repl = Replace::from_config(json!("."), " ".to_string()).unwrap();
        assert_eq!(repl.normalize("hello.world"), "hello world");
    }

    #[test]
    fn literal_empty_pattern_is_not_noop() {
        let repl = Replace::from_config(json!(""), "-".to_string()).unwrap();
        assert_eq!(repl.normalize("ab"), "-a-b-");
    }

    #[test]
    fn regex_replacement_content_is_literal() {
        let repl = Replace::from_config(json!({"Regex": "([a-z]+)"}), "$1".to_string()).unwrap();
        assert_eq!(repl.normalize("abc"), "$1");
    }

    #[test]
    fn literal_matches_preserve_unicode_empty_and_overlap_semantics() {
        for input in ["", "a", "é", "ababa", "aaaa", "aé中é", "🚀🚀", "\0a\0"] {
            for needle in ["", "a", "aba", "aa", "é", "🚀", "\0", "missing"] {
                for replacement in ["", "$1", "中中"] {
                    let result = replace_literal(input, needle, replacement);
                    assert_eq!(result, input.replace(needle, replacement));
                    assert_eq!(matches!(result, Cow::Borrowed(_)), !input.contains(needle));
                }
            }
        }
    }

    #[test]
    fn single_byte_replace_differential_across_simd_boundaries() {
        let replacements = ["", "_", "▁", "🚀", "long-replacement-string"];
        // Test exact lengths across scalar, AVX2, AVX-512, and wild-copy slack boundaries.
        for len in [
            0, 1, 2, 7, 8, 15, 16, 17, 31, 32, 33, 47, 48, 49, 63, 64, 65, 79, 80, 81, 127, 128,
            129, 140, 255, 256, 257, 513, 4096,
        ] {
            // 1. No matches -> must borrow.
            let no_match = "a".repeat(len);
            for repl in replacements {
                let actual = replace_literal(&no_match, " ", repl);
                assert!(matches!(actual, Cow::Borrowed(_)));
                assert_eq!(actual, no_match);
            }

            // 2. All matches.
            let all_match = " ".repeat(len);
            for repl in replacements {
                let actual = replace_literal(&all_match, " ", repl);
                assert_eq!(actual, all_match.replace(' ', repl));
                assert_eq!(matches!(actual, Cow::Borrowed(_)), len == 0);
            }

            // 3. Prose-like mixed run lengths (0, 1, 5, 8, 9, 16, 17, 40 bytes between spaces)
            //    plus multi-byte UTF-8 characters between ASCII spaces.
            if len > 0 {
                let mut mixed = String::with_capacity(len);
                let pattern = [
                    "a",
                    " ",
                    "  ",
                    "hello",
                    " ",
                    "12345678",
                    " ",
                    "123456789",
                    " ",
                    "0123456789abcdef",
                    " ",
                    "0123456789abcdefg",
                    " ",
                    "é日本語🚀",
                    " ",
                ];
                let mut p = 0;
                while mixed.len() < len {
                    mixed.push_str(pattern[p % pattern.len()]);
                    p += 1;
                }
                while !mixed.is_char_boundary(len.min(mixed.len())) {
                    mixed.pop();
                }
                let cut = len.min(mixed.len());
                let sample = &mixed[..cut];
                for repl in replacements {
                    let actual = replace_literal(sample, " ", repl);
                    assert_eq!(actual, sample.replace(' ', repl));
                    assert_eq!(matches!(actual, Cow::Borrowed(_)), !sample.contains(' '));
                }
            }
        }

        // 4. Single match placed at every byte position in a 160-byte buffer.
        for pos in 0..160 {
            let mut s = vec![b'x'; 160];
            s[pos] = b' ';
            let s = String::from_utf8(s).unwrap();
            for repl in replacements {
                let actual = replace_literal(&s, " ", repl);
                assert_eq!(actual, s.replace(' ', repl), "pos={pos}, repl={repl:?}");
                assert!(matches!(actual, Cow::Owned(_)));
            }
        }
    }

    #[test]
    fn single_byte_backends_agree_on_all_repl_kinds() {
        let sample =
            "a  hello 12345678 123456789 0123456789abcdef 0123456789abcdefg é日本語🚀 ".repeat(5);
        let src = sample.as_bytes();
        let expected_count = count_byte_scalar(src, b' ');
        assert_eq!(count_byte(src, b' '), expected_count);
        #[cfg(target_arch = "x86_64")]
        {
            if avx2_replace_available() {
                assert_eq!(unsafe { count_byte_avx2(src, b' ') }, expected_count);
            }
            if avx512_replace_available() {
                assert_eq!(unsafe { count_byte_avx512(src, b' ') }, expected_count);
            }
        }

        for repl in ["", "_", "▁", "🚀", "longer-than-four"] {
            let expected = sample.replace(' ', repl);
            let repl_bytes = repl.as_bytes();
            let exact_len = expected.len();
            let run_fill = |f: unsafe fn(&[u8], u8, &[u8], &mut Vec<u8>, usize)| {
                let mut out = Vec::with_capacity(exact_len + WILD_COPY_SLACK);
                unsafe { f(src, b' ', repl_bytes, &mut out, exact_len) };
                assert_eq!(String::from_utf8(out).unwrap(), expected);
            };
            match repl_bytes.len() {
                0 => {
                    run_fill(fill_replace_scalar::<0>);
                    run_fill(fill_replace_memchr::<0>);
                    #[cfg(target_arch = "x86_64")]
                    {
                        if avx2_replace_available() {
                            run_fill(fill_replace_avx2::<0>);
                        }
                        if avx512_replace_available() {
                            run_fill(fill_replace_avx512::<0>);
                        }
                    }
                }
                1..=4 => {
                    run_fill(fill_replace_scalar::<1>);
                    run_fill(fill_replace_memchr::<1>);
                    #[cfg(target_arch = "x86_64")]
                    {
                        if avx2_replace_available() {
                            run_fill(fill_replace_avx2::<1>);
                        }
                        if avx512_replace_available() {
                            run_fill(fill_replace_avx512::<1>);
                        }
                    }
                }
                _ => {
                    run_fill(fill_replace_scalar::<2>);
                    run_fill(fill_replace_memchr::<2>);
                    #[cfg(target_arch = "x86_64")]
                    {
                        if avx2_replace_available() {
                            run_fill(fill_replace_avx2::<2>);
                        }
                        if avx512_replace_available() {
                            run_fill(fill_replace_avx512::<2>);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn multi_byte_replace_differential_and_overlaps() {
        let cases = [
            ("▁hello▁world▁▁", "▁", " "),
            ("▁hello▁world▁▁", "▁", ""),
            ("▁hello▁world▁▁", "▁", "___long___"),
            ("aaaaaaa", "aa", "X"),
            ("aaaaaaa", "aaa", "XYZW"),
            ("ababababa", "aba", "Z"),
            ("no matches here at all", "▁", " "),
            ("short", "longer_needle", "x"),
            ("éééé", "éé", "🚀🚀"),
        ];
        for (input, needle, repl) in cases {
            let actual = replace_literal(input, needle, repl);
            assert_eq!(actual, input.replace(needle, repl));
            assert_eq!(matches!(actual, Cow::Borrowed(_)), !input.contains(needle));
        }

        // Large multi-byte UTF-8 replacement across SIMD boundaries.
        let large = "▁word123▁日本語▁".repeat(200);
        for repl in [" ", "", "___"] {
            let actual = replace_literal(&large, "▁", repl);
            assert_eq!(actual, large.replace('▁', repl));
            assert!(matches!(actual, Cow::Owned(_)));
        }
    }

    #[test]
    fn pattern_object_preserves_literal_precedence_and_regex_fallback() {
        let literal =
            Replace::from_config(json!({"String": "a", "Regex": "["}), "b".into()).unwrap();
        assert_eq!(literal.normalize("a"), "b");
        let regex =
            Replace::from_config(json!({"String": null, "Regex": "a+"}), "b".into()).unwrap();
        assert_eq!(regex.normalize("aaa"), "b");
        for pattern in [
            json!(null),
            json!([]),
            json!({"String": 3}),
            json!({"Regex": false}),
        ] {
            assert!(Replace::from_config(pattern, "b".into()).is_err());
        }
    }
}

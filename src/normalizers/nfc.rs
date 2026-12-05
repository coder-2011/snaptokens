use std::borrow::Cow;

use unicode_normalization_alignments::{IsNormalized, UnicodeNormalization, is_nfc_quick};

/// First UTF-8 byte value that can introduce a code point `>= U+0300`.
///
/// Every code point in `U+0000..=U+02FF` is assigned (frozen by the Unicode
/// Stability Policy), already NFC, has `CCC == 0`, starts its NFD with a
/// `< U+0300` starter, and never combines backwards with a preceding character.
/// In valid UTF-8, characters `< U+0300` encode exclusively with bytes
/// `< 0xCC` (`0x00..=0x7F` or `0xC2..=0xCB` followed by `0x80..=0xBF`), while
/// every character `>= U+0300` begins with a lead byte `>= 0xCC`
/// (`0xCC..=0xF4`).
const NFC_PASSTHROUGH_BYTE_BOUND: u8 = 0xCC;

/// Maximum gap of `< 0xCC` bytes between two `>= 0xCC` runs before splitting
/// into separate NFC island passes. Coalescing short gaps keeps dense non-ASCII
/// text with spaces/punctuation in a single pass while skipping long ASCII and
/// Latin spans at SIMD speed.
const ISLAND_COALESCE_GAP: usize = 32;

/// NFC (Canonical Decomposition, followed by Canonical Composition) normalizer.
///
/// Applies Unicode NFC normalization matching Hugging Face `tokenizers`
/// (`unicode-normalization-alignments` 0.1.12 / Unicode 9.0.0). If the input is
/// already in NFC form the original string is returned without allocation.
#[derive(Debug)]
pub struct Nfc;

impl Nfc {
    /// Normalize `input` to NFC form.
    ///
    /// Returns `Cow::Borrowed` when the input is already NFC, avoiding
    /// allocation. Uses SIMD scanning to skip `< U+0300` (ASCII and
    /// Latin-1/Extended-A/B) runs, normalizing only islands containing
    /// code points `>= U+0300` (plus one preceding `< U+0300` character).
    #[inline]
    pub fn normalize<'a>(&self, input: &'a str) -> Cow<'a, str> {
        match find_byte_ge_cc(input.as_bytes()) {
            None => Cow::Borrowed(input),
            Some(first_pos) => normalize_with_islands(input, first_pos),
        }
    }
}

fn normalize_with_islands(input: &str, mut pos: usize) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    // Invariant: `cursor` is a valid UTF-8 char boundary, and either
    // `cursor == 0` or the character at `cursor` is `< U+0300` (an exact NFC
    // split boundary). `bytes[cursor..pos]` contains only bytes `< 0xCC`.
    let mut cursor = 0usize;
    let mut output: Option<String> = None;
    let mut copied_up_to = 0usize;

    loop {
        // Include the single `< U+0300` character immediately preceding `pos`,
        // because a combining mark at `pos` can compose with or reorder into it.
        // Every byte in `bytes[cursor..pos]` is `< 0xCC`, so characters there
        // are strictly 1-byte ASCII (`< 0x80`) or 2-byte UTF-8 (`0xC2..=0xCB`,
        // `0x80..=0xBF`).
        let island_start = if pos > cursor {
            if bytes[pos - 1] < 0x80 {
                pos - 1
            } else {
                pos - 2
            }
        } else {
            pos
        };

        // Advance to an ASCII byte (`< 0x80`), which is guaranteed to be a
        // valid UTF-8 char boundary and an exact NFC split boundary, coalescing
        // nearby `>= 0xCC` runs separated by fewer than `ISLAND_COALESCE_GAP`
        // `< 0xCC` bytes.
        let mut scan = pos + 1;
        let island_end = loop {
            let Some(rel_ascii) = find_ascii(&bytes[scan..]) else {
                break len;
            };
            let ascii_pos = scan + rel_ascii;
            let lookahead_end = (ascii_pos + ISLAND_COALESCE_GAP).min(len);
            if let Some(rel_next) = find_byte_ge_cc(&bytes[ascii_pos + 1..lookahead_end]) {
                scan = ascii_pos + 1 + rel_next + 1;
            } else {
                break ascii_pos;
            }
        };

        let island = &input[island_start..island_end];
        if is_nfc_quick(island.chars()) != IsNormalized::Yes {
            normalize_island(
                input,
                island_start,
                island_end,
                &mut output,
                &mut copied_up_to,
            );
        }

        cursor = island_end;
        let Some(rel_pos) = find_byte_ge_cc(&bytes[cursor..]) else {
            break;
        };
        pos = cursor + rel_pos;
    }

    match output {
        Some(mut out) => {
            out.push_str(&input[copied_up_to..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(input),
    }
}

fn normalize_island(
    input: &str,
    island_start: usize,
    island_end: usize,
    output: &mut Option<String>,
    copied_up_to: &mut usize,
) {
    let island = &input[island_start..island_end];
    let mut orig = island.char_indices();
    let mut norm = island.nfc();
    loop {
        match (orig.next(), norm.next()) {
            (Some((byte_idx, orig_ch)), Some((norm_ch, _))) => {
                if orig_ch != norm_ch {
                    let out = output.get_or_insert_with(|| String::with_capacity(input.len()));
                    out.push_str(&input[*copied_up_to..island_start + byte_idx]);
                    out.push(norm_ch);
                    for (ch, _) in norm {
                        out.push(ch);
                    }
                    *copied_up_to = island_end;
                    return;
                }
            }
            (None, None) => return,
            (Some((byte_idx, _)), None) => {
                let out = output.get_or_insert_with(|| String::with_capacity(input.len()));
                out.push_str(&input[*copied_up_to..island_start + byte_idx]);
                *copied_up_to = island_end;
                return;
            }
            (None, Some((norm_ch, _))) => {
                let out = output.get_or_insert_with(|| String::with_capacity(input.len()));
                out.push_str(&input[*copied_up_to..island_end]);
                out.push(norm_ch);
                for (ch, _) in norm {
                    out.push(ch);
                }
                *copied_up_to = island_end;
                return;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn avx512_available() -> bool {
    std::arch::is_x86_feature_detected!("avx512f")
        && std::arch::is_x86_feature_detected!("avx512bw")
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn avx2_available() -> bool {
    std::arch::is_x86_feature_detected!("avx2")
}

/// Returns the index of the first byte `>= 0xCC`, or `None` if all bytes are `< 0xCC`.
#[inline]
fn find_byte_ge_cc(bytes: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 64 && avx512_available() {
            // SAFETY: `avx512f` and `avx512bw` verified above, and `bytes.len() >= 64`.
            return unsafe { find_byte_ge_cc_avx512(bytes) };
        }
        if bytes.len() >= 32 && avx2_available() {
            // SAFETY: `avx2` verified above, and `bytes.len() >= 32`.
            return unsafe { find_byte_ge_cc_avx2(bytes) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if bytes.len() >= 16 {
            // SAFETY: NEON is baseline on aarch64, and `bytes.len() >= 16`.
            return unsafe { find_byte_ge_cc_neon(bytes) };
        }
    }
    find_byte_ge_cc_swar(bytes)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn find_byte_ge_cc_avx512(bytes: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let threshold = _mm512_set1_epi8(NFC_PASSTHROUGH_BYTE_BOUND as i8);
    let mut i = 0usize;

    while i + 256 <= len {
        let (v0, v1, v2, v3) = unsafe {
            (
                _mm512_loadu_si512(ptr.add(i).cast()),
                _mm512_loadu_si512(ptr.add(i + 64).cast()),
                _mm512_loadu_si512(ptr.add(i + 128).cast()),
                _mm512_loadu_si512(ptr.add(i + 192).cast()),
            )
        };
        let max01 = _mm512_max_epu8(v0, v1);
        let max23 = _mm512_max_epu8(v2, v3);
        let max = _mm512_max_epu8(max01, max23);
        if _mm512_cmpge_epu8_mask(max, threshold) != 0 {
            let m0 = _mm512_cmpge_epu8_mask(v0, threshold);
            if m0 != 0 {
                return Some(i + m0.trailing_zeros() as usize);
            }
            let m1 = _mm512_cmpge_epu8_mask(v1, threshold);
            if m1 != 0 {
                return Some(i + 64 + m1.trailing_zeros() as usize);
            }
            let m2 = _mm512_cmpge_epu8_mask(v2, threshold);
            if m2 != 0 {
                return Some(i + 128 + m2.trailing_zeros() as usize);
            }
            let m3 = _mm512_cmpge_epu8_mask(v3, threshold);
            return Some(i + 192 + m3.trailing_zeros() as usize);
        }
        i += 256;
    }

    while i + 64 <= len {
        let v = unsafe { _mm512_loadu_si512(ptr.add(i).cast()) };
        let m = _mm512_cmpge_epu8_mask(v, threshold);
        if m != 0 {
            return Some(i + m.trailing_zeros() as usize);
        }
        i += 64;
    }

    if i < len {
        // Overlapping tail load: `bytes[..i]` contains no byte `>= 0xCC`, so
        // any match in `bytes[len - 64..len]` must occur at index `>= i`.
        let tail_start = len - 64;
        let v = unsafe { _mm512_loadu_si512(ptr.add(tail_start).cast()) };
        let m = _mm512_cmpge_epu8_mask(v, threshold);
        if m != 0 {
            return Some(tail_start + m.trailing_zeros() as usize);
        }
    }

    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_byte_ge_cc_avx2(bytes: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let threshold = _mm256_set1_epi8(NFC_PASSTHROUGH_BYTE_BOUND as i8);
    let ge_mask = |v: __m256i| -> u32 {
        let cmp = _mm256_cmpeq_epi8(_mm256_max_epu8(v, threshold), v);
        _mm256_movemask_epi8(cmp) as u32
    };
    let mut i = 0usize;

    while i + 128 <= len {
        let (v0, v1, v2, v3) = unsafe {
            (
                _mm256_loadu_si256(ptr.add(i).cast()),
                _mm256_loadu_si256(ptr.add(i + 32).cast()),
                _mm256_loadu_si256(ptr.add(i + 64).cast()),
                _mm256_loadu_si256(ptr.add(i + 96).cast()),
            )
        };
        let max01 = _mm256_max_epu8(v0, v1);
        let max23 = _mm256_max_epu8(v2, v3);
        let max = _mm256_max_epu8(max01, max23);
        if ge_mask(max) != 0 {
            let m0 = ge_mask(v0);
            if m0 != 0 {
                return Some(i + m0.trailing_zeros() as usize);
            }
            let m1 = ge_mask(v1);
            if m1 != 0 {
                return Some(i + 32 + m1.trailing_zeros() as usize);
            }
            let m2 = ge_mask(v2);
            if m2 != 0 {
                return Some(i + 64 + m2.trailing_zeros() as usize);
            }
            let m3 = ge_mask(v3);
            return Some(i + 96 + m3.trailing_zeros() as usize);
        }
        i += 128;
    }

    while i + 32 <= len {
        let v = unsafe { _mm256_loadu_si256(ptr.add(i).cast()) };
        let m = ge_mask(v);
        if m != 0 {
            return Some(i + m.trailing_zeros() as usize);
        }
        i += 32;
    }

    if i < len {
        let tail_start = len - 32;
        let v = unsafe { _mm256_loadu_si256(ptr.add(tail_start).cast()) };
        let m = ge_mask(v);
        if m != 0 {
            return Some(tail_start + m.trailing_zeros() as usize);
        }
    }

    None
}

#[cfg(target_arch = "aarch64")]
unsafe fn find_byte_ge_cc_neon(bytes: &[u8]) -> Option<usize> {
    use std::arch::aarch64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0usize;

    while i + 64 <= len {
        let (v0, v1, v2, v3) = unsafe {
            (
                vld1q_u8(ptr.add(i)),
                vld1q_u8(ptr.add(i + 16)),
                vld1q_u8(ptr.add(i + 32)),
                vld1q_u8(ptr.add(i + 48)),
            )
        };
        let max = vmaxq_u8(vmaxq_u8(v0, v1), vmaxq_u8(v2, v3));
        if vmaxvq_u8(max) >= NFC_PASSTHROUGH_BYTE_BOUND {
            return find_byte_ge_cc_swar(&bytes[i..i + 64]).map(|off| i + off);
        }
        i += 64;
    }

    while i + 16 <= len {
        let v = unsafe { vld1q_u8(ptr.add(i)) };
        if vmaxvq_u8(v) >= NFC_PASSTHROUGH_BYTE_BOUND {
            return find_byte_ge_cc_swar(&bytes[i..i + 16]).map(|off| i + off);
        }
        i += 16;
    }

    find_byte_ge_cc_swar(&bytes[i..]).map(|off| i + off)
}

/// Carry-free SWAR test: sets bit 7 of each byte lane iff that byte is `>= 0xCC`.
#[inline]
fn ge_cc_mask_u64(word: u64) -> u64 {
    // `b >= 0xCC` iff `(b & 0x80) != 0` and `(b & 0x7F) >= 0x4C`.
    // Adding `0x34 = 0x80 - 0x4C` to the low 7 bits sets bit 7 iff
    // `(b & 0x7F) >= 0x4C`, with max sum `0x7F + 0x34 = 0xB3 <= 0xFF` (no carry).
    let low7 = word & 0x7F7F_7F7F_7F7F_7F7F;
    word & (low7 + 0x3434_3434_3434_3434) & 0x8080_8080_8080_8080
}

#[inline]
fn find_byte_ge_cc_swar(bytes: &[u8]) -> Option<usize> {
    let len = bytes.len();
    let mut i = 0usize;
    while i + 8 <= len {
        let word = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let mask = ge_cc_mask_u64(word);
        if mask != 0 {
            return Some(i + (mask.trailing_zeros() as usize / 8));
        }
        i += 8;
    }
    while i < len {
        if bytes[i] >= NFC_PASSTHROUGH_BYTE_BOUND {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Returns the index of the first ASCII byte (`< 0x80`), or `None` if all bytes
/// are non-ASCII (`>= 0x80`).
#[inline]
fn find_ascii(bytes: &[u8]) -> Option<usize> {
    // Most non-ASCII islands in Latin/mixed text are 1-2 code points (2-6 bytes),
    // so check a short prefix before dispatching to SIMD.
    let prefix = bytes.len().min(8);
    for (idx, &b) in bytes[..prefix].iter().enumerate() {
        if b < 0x80 {
            return Some(idx);
        }
    }
    let rest = &bytes[prefix..];
    if rest.is_empty() {
        return None;
    }
    find_ascii_long(rest).map(|off| prefix + off)
}

#[inline]
fn find_ascii_long(bytes: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 64 && avx512_available() {
            // SAFETY: `avx512f` and `avx512bw` verified above, and `bytes.len() >= 64`.
            return unsafe { find_ascii_avx512(bytes) };
        }
        if bytes.len() >= 32 && avx2_available() {
            // SAFETY: `avx2` verified above, and `bytes.len() >= 32`.
            return unsafe { find_ascii_avx2(bytes) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if bytes.len() >= 16 {
            // SAFETY: NEON is baseline on aarch64, and `bytes.len() >= 16`.
            return unsafe { find_ascii_neon(bytes) };
        }
    }
    find_ascii_swar(bytes)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn find_ascii_avx512(bytes: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0usize;

    while i + 256 <= len {
        let (v0, v1, v2, v3) = unsafe {
            (
                _mm512_loadu_si512(ptr.add(i).cast()),
                _mm512_loadu_si512(ptr.add(i + 64).cast()),
                _mm512_loadu_si512(ptr.add(i + 128).cast()),
                _mm512_loadu_si512(ptr.add(i + 192).cast()),
            )
        };
        let all_hi = _mm512_and_si512(_mm512_and_si512(v0, v1), _mm512_and_si512(v2, v3));
        if _mm512_movepi8_mask(all_hi) != u64::MAX {
            let m0 = !_mm512_movepi8_mask(v0);
            if m0 != 0 {
                return Some(i + m0.trailing_zeros() as usize);
            }
            let m1 = !_mm512_movepi8_mask(v1);
            if m1 != 0 {
                return Some(i + 64 + m1.trailing_zeros() as usize);
            }
            let m2 = !_mm512_movepi8_mask(v2);
            if m2 != 0 {
                return Some(i + 128 + m2.trailing_zeros() as usize);
            }
            let m3 = !_mm512_movepi8_mask(v3);
            return Some(i + 192 + m3.trailing_zeros() as usize);
        }
        i += 256;
    }

    while i + 64 <= len {
        let v = unsafe { _mm512_loadu_si512(ptr.add(i).cast()) };
        let m = !_mm512_movepi8_mask(v);
        if m != 0 {
            return Some(i + m.trailing_zeros() as usize);
        }
        i += 64;
    }

    if i < len {
        let tail_start = len - 64;
        let v = unsafe { _mm512_loadu_si512(ptr.add(tail_start).cast()) };
        let m = !_mm512_movepi8_mask(v);
        if m != 0 {
            return Some(tail_start + m.trailing_zeros() as usize);
        }
    }

    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_ascii_avx2(bytes: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0usize;

    while i + 128 <= len {
        let (v0, v1, v2, v3) = unsafe {
            (
                _mm256_loadu_si256(ptr.add(i).cast()),
                _mm256_loadu_si256(ptr.add(i + 32).cast()),
                _mm256_loadu_si256(ptr.add(i + 64).cast()),
                _mm256_loadu_si256(ptr.add(i + 96).cast()),
            )
        };
        let all_hi = _mm256_and_si256(_mm256_and_si256(v0, v1), _mm256_and_si256(v2, v3));
        if (_mm256_movemask_epi8(all_hi) as u32) != u32::MAX {
            let m0 = !(_mm256_movemask_epi8(v0) as u32);
            if m0 != 0 {
                return Some(i + m0.trailing_zeros() as usize);
            }
            let m1 = !(_mm256_movemask_epi8(v1) as u32);
            if m1 != 0 {
                return Some(i + 32 + m1.trailing_zeros() as usize);
            }
            let m2 = !(_mm256_movemask_epi8(v2) as u32);
            if m2 != 0 {
                return Some(i + 64 + m2.trailing_zeros() as usize);
            }
            let m3 = !(_mm256_movemask_epi8(v3) as u32);
            return Some(i + 96 + m3.trailing_zeros() as usize);
        }
        i += 128;
    }

    while i + 32 <= len {
        let v = unsafe { _mm256_loadu_si256(ptr.add(i).cast()) };
        let m = !(_mm256_movemask_epi8(v) as u32);
        if m != 0 {
            return Some(i + m.trailing_zeros() as usize);
        }
        i += 32;
    }

    if i < len {
        let tail_start = len - 32;
        let v = unsafe { _mm256_loadu_si256(ptr.add(tail_start).cast()) };
        let m = !(_mm256_movemask_epi8(v) as u32);
        if m != 0 {
            return Some(tail_start + m.trailing_zeros() as usize);
        }
    }

    None
}

#[cfg(target_arch = "aarch64")]
unsafe fn find_ascii_neon(bytes: &[u8]) -> Option<usize> {
    use std::arch::aarch64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0usize;

    while i + 64 <= len {
        let (v0, v1, v2, v3) = unsafe {
            (
                vld1q_u8(ptr.add(i)),
                vld1q_u8(ptr.add(i + 16)),
                vld1q_u8(ptr.add(i + 32)),
                vld1q_u8(ptr.add(i + 48)),
            )
        };
        let min = vminq_u8(vminq_u8(v0, v1), vminq_u8(v2, v3));
        if vminvq_u8(min) < 0x80 {
            return find_ascii_swar(&bytes[i..i + 64]).map(|off| i + off);
        }
        i += 64;
    }

    while i + 16 <= len {
        let v = unsafe { vld1q_u8(ptr.add(i)) };
        if vminvq_u8(v) < 0x80 {
            return find_ascii_swar(&bytes[i..i + 16]).map(|off| i + off);
        }
        i += 16;
    }

    find_ascii_swar(&bytes[i..]).map(|off| i + off)
}

#[inline]
fn find_ascii_swar(bytes: &[u8]) -> Option<usize> {
    let len = bytes.len();
    let mut i = 0usize;
    while i + 8 <= len {
        let word = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let mask = (!word) & 0x8080_8080_8080_8080;
        if mask != 0 {
            return Some(i + (mask.trailing_zeros() as usize / 8));
        }
        i += 8;
    }
    while i < len {
        if bytes[i] < 0x80 {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;
    use tokenizers::Normalizer as HfNormalizer;

    fn assert_nfc_matches_reference(input: &str) {
        let actual = Nfc.normalize(input);
        let mut hf_str = tokenizers::NormalizedString::from(input);
        tokenizers::normalizers::NFC.normalize(&mut hf_str).unwrap();
        assert_eq!(
            actual.as_ref(),
            hf_str.get(),
            "mismatch vs HF for {input:?}"
        );
        assert_eq!(
            matches!(actual, Cow::Borrowed(_)),
            input == hf_str.get(),
            "Borrowed invariant mismatch for {input:?}"
        );
    }

    #[test]
    fn normalization_preserves_borrowed_input_until_composition_is_needed() {
        for (input, expected) in [
            ("", ""),
            ("hello world", "hello world"),
            ("é", "é"),
            ("e\u{301}", "é"),
            ("cafe\u{301}!", "café!"),
            ("\u{1100}\u{1161}\u{11A8}", "각"),
        ] {
            let actual = Nfc.normalize(input);
            assert_eq!(actual, expected, "{input:?}");
            assert_eq!(
                matches!(actual, Cow::Borrowed(_)),
                input == expected,
                "{input:?}"
            );
            assert_nfc_matches_reference(input);
        }
    }

    #[test]
    fn pure_ascii_and_latin_passthrough_lengths() {
        for len in [
            0, 1, 2, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127, 128, 129, 255, 256, 257,
            513, 4096,
        ] {
            let ascii = "a".repeat(len);
            let actual = Nfc.normalize(&ascii);
            assert!(matches!(actual, Cow::Borrowed(_)));
            assert_eq!(actual, ascii);

            // All `< U+0300` (bytes strictly `< 0xCC`) including 2-byte Latin-1/Extended chars.
            let mut latin = "é".repeat(len);
            latin.push_str(&"Àß\u{02FF}".repeat(len.min(64)));
            assert_nfc_matches_reference(&latin);
        }
    }

    #[test]
    fn combining_marks_at_simd_and_swar_offsets() {
        for offset in [
            0, 1, 2, 7, 8, 9, 15, 16, 17, 30, 31, 32, 33, 62, 63, 64, 65, 126, 127, 128, 129, 254,
            255, 256, 257, 511, 512, 4095, 4096,
        ] {
            let prefix = "x".repeat(offset);
            // ASCII starter + combining mark
            assert_nfc_matches_reference(&format!("{prefix}a\u{0301}"));
            assert_nfc_matches_reference(&format!("{prefix}a\u{0301}tail"));
            // 2-byte `< U+0300` starter + combining mark (composes to 3-byte U+1EBF)
            assert_nfc_matches_reference(&format!("{prefix}\u{00EA}\u{0301}"));
            assert_nfc_matches_reference(&format!("{prefix}\u{00EA}\u{0301}tail"));
            // 2-byte `< U+0300` starter whose NFD reorders with combining dot below
            assert_nfc_matches_reference(&format!("{prefix}\u{00C0}\u{0323}"));
            assert_nfc_matches_reference(&format!("{prefix}\u{00C0}\u{0323}tail"));
            // Already-NFC `>= U+0300` char at boundary
            assert_nfc_matches_reference(&format!("{prefix}—tail"));
            assert_nfc_matches_reference(&format!("{prefix}日本語tail"));
        }
    }

    #[test]
    fn hangul_multi_mark_reordering_and_coalescing_gaps() {
        let cases = [
            // Hangul L + V, L + V + T, LV + T
            "\u{1100}\u{1161}",
            "\u{1100}\u{1161}\u{11A8}",
            "\u{AC00}\u{11A8}",
            "prefix \u{1100}\u{1161}\u{11A8} middle \u{AC00}\u{11A8} suffix",
            // Multi-mark canonical reordering + composition
            "a\u{0301}\u{0323}",
            "a\u{0323}\u{0301}",
            "e\u{0302}\u{0323}\u{0301}",
            "o\u{0308}\u{0304}\u{0323}",
            "\u{03D3}", // GREEK UPSILON WITH ACUTE AND HOOK SYMBOL -> U+03D2 U+0301? Check vs ICU
            "\u{212B}", // ANGSTROM SIGN -> U+00C5
            "\u{1F71}", // GREEK SMALL LETTER ALPHA WITH OXIA -> U+03AC
            // Pure non-ASCII (already NFC and needing composition)
            "日本語のテキストと한국어와РусскийиΕλληνικά🚀",
            "日本語のテキスト e\u{0301} 한국어 \u{1100}\u{1161}\u{11A8} Русский a\u{0301}\u{0323}",
        ];
        for case in cases {
            assert_nfc_matches_reference(case);
        }

        // Sweep gap sizes around ISLAND_COALESCE_GAP (32) with both NFC and non-NFC islands.
        for gap in 0..=40 {
            let spacer = "x".repeat(gap);
            assert_nfc_matches_reference(&format!("a\u{0301}{spacer}e\u{0301}"));
            assert_nfc_matches_reference(&format!("—{spacer}e\u{0301}"));
            assert_nfc_matches_reference(&format!("a\u{0301}{spacer}—"));
            assert_nfc_matches_reference(&format!("—{spacer}—"));
            assert_nfc_matches_reference(&format!("a\u{0301}{spacer}\u{00C0}\u{0323}{spacer}z"));
            assert_nfc_matches_reference(&format!("日本語{spacer}한국어{spacer}a\u{0301}"));
        }
    }

    #[test]
    fn exhaustive_passthrough_bound_and_all_scalars_match_hf() {
        // Every code point `< 0x0300` must be NFC-normalized and have all UTF-8 bytes `< 0xCC`.
        let mut all_lt_300 = String::new();
        for cp in 0u32..0x0300 {
            let ch = char::from_u32(cp).unwrap();
            let mut buf = [0u8; 4];
            let encoded = ch.encode_utf8(&mut buf);
            assert!(
                encoded
                    .as_bytes()
                    .iter()
                    .all(|&b| b < NFC_PASSTHROUGH_BYTE_BOUND),
                "U+{cp:04X} had byte >= 0xCC"
            );
            assert_eq!(
                is_nfc_quick(encoded.chars()),
                IsNormalized::Yes,
                "U+{cp:04X} quick-check not Yes"
            );
            all_lt_300.push(ch);
        }
        assert_nfc_matches_reference(&all_lt_300);

        // Pair every `< 0x0300` char with representative combining marks.
        for cp in 0u32..0x0300 {
            let ch = char::from_u32(cp).unwrap();
            let mut s = String::with_capacity(64);
            for mark in ['\u{0300}', '\u{0301}', '\u{0308}', '\u{0323}', '\u{0327}'] {
                s.clear();
                s.push('p');
                s.push(ch);
                s.push(mark);
                s.push('q');
                assert_nfc_matches_reference(&s);
            }
        }

        // Every Unicode scalar value must match HF's NFC output and Cow::Borrowed invariant.
        let mut buf = [0u8; 4];
        let mut expected = String::with_capacity(16);
        for ch in '\u{0000}'..='\u{10FFFF}' {
            let s = ch.encode_utf8(&mut buf);
            let actual = Nfc.normalize(s);
            expected.clear();
            for (c, _) in s.nfc() {
                expected.push(c);
            }
            assert_eq!(
                actual.as_ref(),
                expected.as_str(),
                "scalar U+{:04X}",
                ch as u32
            );
            assert_eq!(
                matches!(actual, Cow::Borrowed(_)),
                s == expected.as_str(),
                "Cow mismatch for U+{:04X}",
                ch as u32
            );
        }
    }

    #[test]
    fn hf_unicode9_parity_todhri_nag_mundari_and_controls() {
        // Issue #79 regressions: Unicode 15/16 additions must stay uncomposed/unreordered
        // to match HF tokenizers 0.22.2 (unicode-normalization-alignments 0.1.12 / UCD 9.0.0).
        let long_ascii = "x".repeat(64);
        let unchanged = [
            "\u{105D2}\u{0307}",  // Todhri (Unicode 16.0): must NOT compose to U+105C9
            "a\u{1E4EC}\u{0300}", // Nag Mundari (Unicode 15.0): must NOT reorder/compose
            "\u{105C9}",          // Precomposed Todhri control
            "prefix \u{105D2}\u{0307} mid a\u{1E4EC}\u{0300} suffix",
            long_ascii.as_str(),
        ];
        for case in unchanged {
            let actual = Nfc.normalize(case);
            assert_eq!(actual.as_ref(), case, "unexpected change for {case:?}");
            assert!(
                matches!(actual, Cow::Borrowed(_)),
                "expected Borrowed for {case:?}"
            );
            assert_nfc_matches_reference(case);
        }

        // Negative controls where NFC MUST compose or reorder, including mixed with Issue #79 cases.
        let long_mixed = format!(
            "{}a\u{1E4EC}\u{0300}{}e\u{0301}",
            "x".repeat(40),
            "y".repeat(40)
        );
        let mixed = [
            "e\u{0301}",
            "a\u{0323}\u{0300}",
            "\u{00C0}\u{0323}",
            "\u{1100}\u{1161}\u{11A8}",
            "\u{105D2}\u{0307} e\u{0301} a\u{1E4EC}\u{0300}",
            "e\u{0301}\u{105D2}\u{0307}a\u{1E4EC}\u{0300}e\u{0301}",
            long_mixed.as_str(),
        ];
        for case in mixed {
            assert_nfc_matches_reference(case);
        }
    }

    #[test]
    fn hf_unicode9_parity_end_to_end_tokenizer_ids() {
        use tokenizers::models::bpe::{BPE, Vocab};
        use tokenizers::pre_tokenizers::byte_level::ByteLevel;

        // Byte-ID BPE vocabulary with no merges, ByteLevel (no regex, no prefix space), and NFC.
        let mut bs: Vec<u32> = (33..=126).collect();
        bs.extend(161..=172);
        bs.extend(174..=255);
        let mut vocab = Vocab::default();
        let mut extra = 0u32;
        for b in 0u32..256 {
            let ch = if bs.contains(&b) {
                char::from_u32(b).unwrap()
            } else {
                let c = char::from_u32(256 + extra).unwrap();
                extra += 1;
                c
            };
            vocab.insert(ch.to_string(), b);
        }
        let mut hf = tokenizers::Tokenizer::new(BPE::new(vocab, vec![]));
        hf.with_normalizer(Some(tokenizers::normalizers::NFC));
        hf.with_pre_tokenizer(Some(ByteLevel::new(false, false, false)));

        let json_str = hf.to_string(false).unwrap();
        let json_val: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        let snap_json = crate::Tokenizer::from_json(json_val).unwrap();

        // Also verify `.st` snapshot roundtrip.
        let tmp_dir =
            std::env::temp_dir().join(format!("snaptokens-nfc-issue79-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let json_path = tmp_dir.join("tokenizer.json");
        let st_path = tmp_dir.join("tokenizer.st");
        let _ = std::fs::remove_file(&st_path);
        std::fs::write(&json_path, &json_str).unwrap();
        let snap_st_build = crate::Tokenizer::load_file_with_st_cache(&json_path).unwrap();
        let snap_st_load = crate::Tokenizer::load_file_with_st_cache(&st_path).unwrap();

        let cases = [
            "e\u{0301}",
            "\u{105D2}\u{0307}",
            "\u{105C9}",
            "a\u{1E4EC}\u{0300}",
            "prefix \u{105D2}\u{0307} e\u{0301} a\u{1E4EC}\u{0300} \u{1100}\u{1161}\u{11A8}",
        ];
        let expected: Vec<Vec<u32>> = cases
            .iter()
            .map(|s| hf.encode(*s, false).unwrap().get_ids().to_vec())
            .collect();

        for (label, tok) in [
            ("json", &snap_json),
            ("st-build", &snap_st_build),
            ("st-load", &snap_st_load),
        ] {
            for (s, exp) in cases.iter().zip(&expected) {
                assert_eq!(tok.encode(s, false).unwrap(), *exp, "{label} scalar {s:?}");
            }
            assert_eq!(
                tok.encode_batch(&cases, false).unwrap(),
                expected,
                "{label} batch"
            );
            let (flat_ids, lengths) = tok.encode_batch_ragged(&cases, false).unwrap();
            let mut offset = 0;
            let mut rows = Vec::with_capacity(lengths.len());
            for len in lengths {
                rows.push(flat_ids[offset..offset + len].to_vec());
                offset += len;
            }
            assert_eq!(offset, flat_ids.len(), "{label} ragged total len");
            assert_eq!(rows, expected, "{label} ragged");
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn swar_and_simd_scanners_match_scalar() {
        for b in 0u8..=255 {
            for pos in 0..16 {
                let mut buf = [0x41u8; 16];
                buf[pos] = b;
                let expected = buf.iter().position(|&x| x >= NFC_PASSTHROUGH_BYTE_BOUND);
                assert_eq!(
                    find_byte_ge_cc_swar(&buf),
                    expected,
                    "byte=0x{b:02X}, pos={pos}"
                );
                assert_eq!(find_byte_ge_cc(&buf), expected, "byte=0x{b:02X}, pos={pos}");
            }
            for pos in 0..16 {
                let mut buf = [0x80u8; 16];
                buf[pos] = b;
                let expected = buf.iter().position(|&x| x < 0x80);
                assert_eq!(
                    find_ascii_swar(&buf),
                    expected,
                    "ascii byte=0x{b:02X}, pos={pos}"
                );
                assert_eq!(
                    find_ascii(&buf),
                    expected,
                    "ascii byte=0x{b:02X}, pos={pos}"
                );
            }
        }

        // Exercise AVX-512, AVX2, and SWAR directly across 256+ byte buffers with matches
        // at every position (including unrolled 4x, single-vector, and overlapping-tail paths).
        for len in [32, 33, 63, 64, 65, 127, 128, 129, 255, 256, 257, 300] {
            let mut ge_buf = vec![0xCBu8; len];
            let mut ascii_buf = vec![0x80u8; len];
            let check = |ge: &[u8], asc: &[u8]| {
                let exp_ge = ge.iter().position(|&x| x >= NFC_PASSTHROUGH_BYTE_BOUND);
                let exp_asc = asc.iter().position(|&x| x < 0x80);
                assert_eq!(find_byte_ge_cc_swar(ge), exp_ge);
                assert_eq!(find_byte_ge_cc(ge), exp_ge);
                assert_eq!(find_ascii_swar(asc), exp_asc);
                assert_eq!(find_ascii(asc), exp_asc);
                #[cfg(target_arch = "x86_64")]
                {
                    if len >= 32 && avx2_available() {
                        assert_eq!(unsafe { find_byte_ge_cc_avx2(ge) }, exp_ge);
                        assert_eq!(unsafe { find_ascii_avx2(asc) }, exp_asc);
                    }
                    if len >= 64 && avx512_available() {
                        assert_eq!(unsafe { find_byte_ge_cc_avx512(ge) }, exp_ge);
                        assert_eq!(unsafe { find_ascii_avx512(asc) }, exp_asc);
                    }
                }
            };
            check(&ge_buf, &ascii_buf);
            for pos in [0, 1, 31, 32, 63, 64, 127, 128, 191, 192, 255, len - 1]
                .into_iter()
                .filter(|&p| p < len)
            {
                ge_buf[pos] = 0xCC;
                ascii_buf[pos] = 0x7F;
                check(&ge_buf, &ascii_buf);
                ge_buf[pos] = 0xCB;
                ascii_buf[pos] = 0x80;
            }
        }
    }
}

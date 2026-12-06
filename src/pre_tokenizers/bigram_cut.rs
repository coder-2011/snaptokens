use crate::models::bpe::BigramBridgeTable;

use super::FusedPieceSink;

#[cfg(target_arch = "x86_64")]
const SIMD_SCALAR: u8 = 0;
#[cfg(target_arch = "x86_64")]
const SIMD_AVX2: u8 = 1;

#[cfg(target_arch = "x86_64")]
#[inline]
fn detect_simd_tier() -> u8 {
    // Use 256-bit AVX2 rather than 512-bit ZMM to avoid AVX-512 turbo downclocking
    // on downstream scalar BPE merges.
    if std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("bmi1")
        && std::arch::is_x86_feature_detected!("bmi2")
        && std::arch::is_x86_feature_detected!("lzcnt")
        && std::arch::is_x86_feature_detected!("popcnt")
    {
        return SIMD_AVX2;
    }
    SIMD_SCALAR
}

// Precomputed exact bigram cut plan: an 8 KiB direct cut table plus five 128-bit ASCII bitsets
// derived purely from `cut(prev, cur)` so SIMD resolves ~85% of pairs without table lookups.
pub(crate) struct SimdBigramCut {
    cut_bits: Box<[u64; 1024]>,
    #[cfg(target_arch = "x86_64")]
    space_byte: u8,
    #[cfg(target_arch = "x86_64")]
    simd_tier: u8,
    #[cfg(target_arch = "x86_64")]
    l_bits: [u8; 16],
    #[cfg(target_arch = "x86_64")]
    u_to_l_bits: [u8; 16],
    #[cfg(target_arch = "x86_64")]
    cut_before_s_bits: [u8; 16],
    #[cfg(target_arch = "x86_64")]
    cut_after_s_bits: [u8; 16],
    #[cfg(target_arch = "x86_64")]
    self_cut_bits: [u8; 16],
    // Bit 0: hi (>=0x80), bit 1: in_U2L, bit 2: is_S, bit 3: in_cut_before_S.
    #[cfg(target_arch = "x86_64")]
    carry_lut: [u8; 256],
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn set_ascii_bit(bits: &mut [u8; 16], byte: u8) {
    debug_assert!(byte < 128);
    bits[(byte >> 3) as usize] |= 1u8 << (byte & 7);
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn get_ascii_bit(bits: &[u8; 16], byte: u8) -> bool {
    byte < 128 && (bits[(byte >> 3) as usize] & (1u8 << (byte & 7))) != 0
}

impl SimdBigramCut {
    pub(crate) fn build(table: &BigramBridgeTable, replace: Option<(u8, u8, u8)>) -> Box<Self> {
        let mut cut_bits = Box::new([0u64; 1024]);
        let (has_rep, from, first, last) = match replace {
            Some((from, first, last)) => (true, from, first, last),
            None => (false, 0, 0, 0),
        };
        for prev in 0..=255u8 {
            let mapped_prev = if has_rep && prev == from { last } else { prev };
            let row = (prev as usize) << 8;
            for cur in 0..=255u8 {
                if (cur & 0xC0) == 0x80 {
                    continue;
                }
                let mapped_cur = if has_rep && cur == from { first } else { cur };
                if !table.is_bridgeable(mapped_prev, mapped_cur) {
                    let pair = row | cur as usize;
                    cut_bits[pair >> 6] |= 1u64 << (pair & 63);
                }
            }
        }

        #[cfg(not(target_arch = "x86_64"))]
        {
            return Box::new(Self { cut_bits });
        }

        #[cfg(target_arch = "x86_64")]
        {
            let is_cut_fn = |p: u8, c: u8| -> bool {
                let pair = (p as usize) << 8 | c as usize;
                (cut_bits[pair >> 6] >> (pair & 63)) & 1 != 0
            };

            let space_byte = match replace {
                Some((f, _, _)) if f < 128 => f,
                _ => b' ',
            };

            // Build a maximal 0-cut ASCII clique `L` seeded from lowercase ASCII letters.
            let mut in_l = [false; 128];
            for b in b'a'..=b'z' {
                if b != space_byte {
                    in_l[b as usize] = true;
                }
            }
            loop {
                let mut worst_byte = 0usize;
                let mut worst_conflicts = 0usize;
                for b in 0..128 {
                    if !in_l[b] {
                        continue;
                    }
                    let mut conflicts = usize::from(is_cut_fn(b as u8, b as u8));
                    for (y, &member) in in_l.iter().enumerate() {
                        if member {
                            conflicts += usize::from(is_cut_fn(b as u8, y as u8));
                            conflicts += usize::from(is_cut_fn(y as u8, b as u8));
                        }
                    }
                    if conflicts > worst_conflicts {
                        worst_conflicts = conflicts;
                        worst_byte = b;
                    }
                }
                if worst_conflicts == 0 {
                    break;
                }
                in_l[worst_byte] = false;
            }
            for b in 0..128u8 {
                if b == space_byte || in_l[b as usize] || is_cut_fn(b, b) {
                    continue;
                }
                let compatible = (0..128u8)
                    .filter(|&y| in_l[y as usize])
                    .all(|y| !is_cut_fn(b, y) && !is_cut_fn(y, b));
                if compatible {
                    in_l[b as usize] = true;
                }
            }

            let mut l_bits = [0u8; 16];
            let mut u_to_l_bits = [0u8; 16];
            let mut cut_before_s_bits = [0u8; 16];
            let mut cut_after_s_bits = [0u8; 16];
            let mut self_cut_bits = [0u8; 16];

            for b in 0..128u8 {
                if in_l[b as usize] {
                    set_ascii_bit(&mut l_bits, b);
                }
                if (0..128u8)
                    .filter(|&y| in_l[y as usize])
                    .all(|y| !is_cut_fn(b, y))
                {
                    set_ascii_bit(&mut u_to_l_bits, b);
                }
                if is_cut_fn(b, space_byte) {
                    set_ascii_bit(&mut cut_before_s_bits, b);
                }
                if is_cut_fn(space_byte, b) {
                    set_ascii_bit(&mut cut_after_s_bits, b);
                }
                if is_cut_fn(b, b) {
                    set_ascii_bit(&mut self_cut_bits, b);
                }
            }

            let mut carry_lut = [0u8; 256];
            for b in 0..=255u8 {
                let mut flags = 0u8;
                if b >= 0x80 {
                    flags |= 1 << 0;
                } else {
                    if get_ascii_bit(&u_to_l_bits, b) {
                        flags |= 1 << 1;
                    }
                    if b == space_byte {
                        flags |= 1 << 2;
                    }
                    if get_ascii_bit(&cut_before_s_bits, b) {
                        flags |= 1 << 3;
                    }
                }
                carry_lut[b as usize] = flags;
            }

            Box::new(Self {
                cut_bits,
                space_byte,
                simd_tier: detect_simd_tier(),
                l_bits,
                u_to_l_bits,
                cut_before_s_bits,
                cut_after_s_bits,
                self_cut_bits,
                carry_lut,
            })
        }
    }

    #[inline(always)]
    pub(crate) fn is_cut(&self, prev: u8, cur: u8) -> bool {
        let pair = (prev as usize) << 8 | cur as usize;
        // SAFETY: `pair >> 6` is in `0..1024`.
        (unsafe { *self.cut_bits.get_unchecked(pair >> 6) } >> (pair & 63)) & 1 != 0
    }

    #[inline]
    pub(crate) fn stream_pieces(&self, text: &str, sink: &mut impl FusedPieceSink) {
        let bytes = text.as_bytes();
        if bytes.is_empty() {
            return;
        }
        if bytes.len() == 1 {
            // SAFETY: `0..1` is the full non-empty valid UTF-8 text.
            unsafe { sink.push_piece(text, 0, 1) };
            return;
        }
        #[cfg(target_arch = "x86_64")]
        {
            if self.simd_tier == SIMD_AVX2 && bytes.len() >= 33 {
                // SAFETY: `simd_tier == SIMD_AVX2` was set after runtime feature detection.
                unsafe { self.stream_pieces_avx2(text, sink) };
                return;
            }
        }
        self.stream_pieces_scalar(text, sink);
    }

    fn stream_pieces_scalar(&self, text: &str, sink: &mut impl FusedPieceSink) {
        let bytes = text.as_bytes();
        let mut start = 0;
        let mut base = 1;
        while base + 64 <= bytes.len() {
            let block: &[u8; 65] = bytes[base - 1..base + 64].try_into().unwrap();
            let mut mask = 0u64;
            for j in 0..64 {
                let pair = (block[j] as usize) << 8 | block[j + 1] as usize;
                let bit = (unsafe { *self.cut_bits.get_unchecked(pair >> 6) } >> (pair & 63)) & 1;
                mask |= bit << j;
            }
            if mask != 0 {
                unsafe { sink.push_mask(text, base, &mut start, mask) };
            }
            base += 64;
        }
        let mut mask = 0u64;
        for index in base..bytes.len() {
            let pair = (bytes[index - 1] as usize) << 8 | bytes[index] as usize;
            let bit = (unsafe { *self.cut_bits.get_unchecked(pair >> 6) } >> (pair & 63)) & 1;
            mask |= bit << (index - base);
        }
        if mask != 0 {
            unsafe { sink.push_mask(text, base, &mut start, mask) };
        }
        unsafe { sink.push_piece(text, start, bytes.len()) };
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt,popcnt")]
    unsafe fn stream_pieces_avx2(&self, text: &str, sink: &mut impl FusedPieceSink) {
        use std::arch::x86_64::*;

        const BIT_LUT: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];

        let broadcast16 = |arr: &[u8; 16]| -> __m256i {
            let v128 = unsafe { _mm_loadu_si128(arr.as_ptr().cast()) };
            _mm256_broadcastsi128_si256(v128)
        };
        let test_mask = |lut_bytes: __m256i, bit: __m256i| -> u32 {
            let zero = _mm256_setzero_si256();
            let hit = _mm256_and_si256(lut_bytes, bit);
            !(_mm256_movemask_epi8(_mm256_cmpeq_epi8(hit, zero)) as u32)
        };

        let bit_lut = broadcast16(&BIT_LUT);
        let l_lut = broadcast16(&self.l_bits);
        let u2l_lut = broadcast16(&self.u_to_l_bits);
        let cbs_lut = broadcast16(&self.cut_before_s_bits);
        let cas_lut = broadcast16(&self.cut_after_s_bits);
        let sc_lut = broadcast16(&self.self_cut_bits);
        let space_vec = _mm256_set1_epi8(self.space_byte as i8);
        let mask_0f = _mm256_set1_epi8(0x0F);
        let mask_c0 = _mm256_set1_epi8(0xC0u8 as i8);
        let val_80 = _mm256_set1_epi8(0x80u8 as i8);

        let bytes = text.as_bytes();
        let len = bytes.len();
        let ptr = bytes.as_ptr();
        let cut_bits = self.cut_bits.as_ptr();

        let init = self.carry_lut[bytes[0] as usize];
        let mut prev_hi = u32::from(init & 1);
        let mut prev_u2l = u32::from((init >> 1) & 1);
        let mut prev_s = u32::from((init >> 2) & 1);
        let mut prev_cbs = u32::from((init >> 3) & 1);

        let mut start = 0usize;
        let mut base = 1usize;

        while base + 32 <= len {
            let vp = unsafe { _mm256_loadu_si256(ptr.add(base - 1).cast()) };
            let vc = unsafe { _mm256_loadu_si256(ptr.add(base).cast()) };

            let hi_c = _mm256_movemask_epi8(vc) as u32;
            let cont_c =
                _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_and_si256(vc, mask_c0), val_80))
                    as u32;
            let is_s_c = _mm256_movemask_epi8(_mm256_cmpeq_epi8(vc, space_vec)) as u32;
            let same = _mm256_movemask_epi8(_mm256_cmpeq_epi8(vp, vc)) as u32;

            let shr = _mm256_and_si256(_mm256_srli_epi16(vc, 3), mask_0f);
            let bit = _mm256_shuffle_epi8(bit_lut, vc);
            let in_l_c = test_mask(_mm256_shuffle_epi8(l_lut, shr), bit);
            let in_u2l_c = test_mask(_mm256_shuffle_epi8(u2l_lut, shr), bit);
            let in_cbs_c = test_mask(_mm256_shuffle_epi8(cbs_lut, shr), bit);
            let in_cas_c = test_mask(_mm256_shuffle_epi8(cas_lut, shr), bit);
            let in_sc_c = test_mask(_mm256_shuffle_epi8(sc_lut, shr), bit);

            let hi_p = (hi_c << 1) | prev_hi;
            let in_u2l_p = (in_u2l_c << 1) | prev_u2l;
            let is_s_p = (is_s_c << 1) | prev_s;
            let in_cbs_p = (in_cbs_c << 1) | prev_cbs;

            let def_cut = (is_s_c & in_cbs_p) | (is_s_p & in_cas_c) | (same & in_sc_c);
            let def_nocut = cont_c
                | (is_s_c & !hi_p & !in_cbs_p)
                | (is_s_p & !hi_c & !in_cas_c)
                | (same & !hi_c & !in_sc_c)
                | (in_u2l_p & in_l_c);

            let mut mask = u64::from(def_cut);
            let mut unknown = !(def_cut | def_nocut);
            while unknown != 0 {
                let j = unknown.trailing_zeros() as usize;
                unknown &= unknown - 1;
                let p = unsafe { *ptr.add(base - 1 + j) } as usize;
                let c = unsafe { *ptr.add(base + j) } as usize;
                let pair = (p << 8) | c;
                let cut_bit = (unsafe { *cut_bits.add(pair >> 6) } >> (pair & 63)) & 1;
                mask |= cut_bit << j;
            }

            if mask != 0 {
                unsafe { sink.push_mask(text, base, &mut start, mask) };
            }
            prev_hi = hi_c >> 31;
            prev_u2l = in_u2l_c >> 31;
            prev_s = is_s_c >> 31;
            prev_cbs = in_cbs_c >> 31;
            base += 32;
        }

        let mut tail_mask = 0u64;
        for index in base..len {
            let p = unsafe { *ptr.add(index - 1) } as usize;
            let c = unsafe { *ptr.add(index) } as usize;
            let pair = (p << 8) | c;
            let cut_bit = (unsafe { *cut_bits.add(pair >> 6) } >> (pair & 63)) & 1;
            tail_mask |= cut_bit << (index - base);
        }
        if tail_mask != 0 {
            unsafe { sink.push_mask(text, base, &mut start, tail_mask) };
        }
        unsafe { sink.push_piece(text, start, len) };
    }
}

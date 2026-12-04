use std::ops::ControlFlow;

// Statically dispatched so matching can be inlined into candidate visitation.
pub(super) trait Candidates {
    fn visit(self, emit: impl FnMut(usize) -> ControlFlow<()>) -> ControlFlow<()>;
}

impl<I: Iterator<Item = usize>> Candidates for I {
    #[inline]
    fn visit(self, mut emit: impl FnMut(usize) -> ControlFlow<()>) -> ControlFlow<()> {
        for pos in self {
            emit(pos)?;
        }
        ControlFlow::Continue(())
    }
}

pub(super) struct StartPositions<'a> {
    pub(super) needles: &'a [u8],
    pub(super) start_set: &'a [bool; 256],
    pub(super) bytes: &'a [u8],
}

impl Candidates for StartPositions<'_> {
    #[inline]
    fn visit(self, emit: impl FnMut(usize) -> ControlFlow<()>) -> ControlFlow<()> {
        let scan = select_scan(self.bytes.len());
        self.visit_with(scan, emit)
    }
}

impl StartPositions<'_> {
    #[inline]
    fn visit_with(
        self,
        scan: Option<(Scan, usize)>,
        mut emit: impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let Some((scan, width)) = scan else {
            return self.scalar_from(0).visit(emit);
        };
        if self.needles.len() > u8::BITS as usize {
            return self.scalar_from(0).visit(emit);
        }
        let tables = StartBytes::new(self.needles);
        let bytes = self.bytes;
        let full_mask = if LANE_SHIFT == 0 {
            u64::MAX >> (64 - width)
        } else {
            0x1111_1111_1111_1111
        };
        let mut next = 0;
        while bytes.len() - next >= width {
            // SAFETY: select_scan checked the target features; scan only reads full vectors.
            let (used, mut mask) = unsafe { scan(&tables, &bytes[next..]) };
            next += used;
            if mask == 0 {
                break;
            }
            let base = next - width;
            if mask == full_mask {
                for pos in base..next {
                    emit(pos)?;
                }
            } else {
                while mask != 0 {
                    let lane = mask.trailing_zeros() as usize >> LANE_SHIFT;
                    mask &= mask - 1;
                    emit(base + lane)?;
                }
            }
        }
        self.scalar_from(next).visit(emit)
    }

    #[inline]
    fn scalar_from(&self, offset: usize) -> impl Iterator<Item = usize> {
        self.bytes[offset..]
            .iter()
            .enumerate()
            .filter(|&(_, &byte)| self.start_set[usize::from(byte)])
            .map(move |(i, _)| offset + i)
    }
}

struct StartBytes {
    low: [u8; 16],
    high: [u8; 16],
}

impl StartBytes {
    #[inline]
    fn new(bytes: &[u8]) -> Self {
        let mut tables = Self {
            low: [0; 16],
            high: [0; 16],
        };
        // A bit can survive both lookups only when both nibbles name the same byte.
        for (bit, &byte) in (0..u8::BITS).zip(bytes) {
            tables.low[usize::from(byte & 15)] |= 1 << bit;
            tables.high[usize::from(byte >> 4)] |= 1 << bit;
        }
        tables
    }
}

// A scan skips empty vectors and returns (bytes consumed, candidates in the last vector).
// The feature-gated kernels only read complete vectors. A zero mask leaves a scalar tail.
type Scan = unsafe fn(&StartBytes, &[u8]) -> (usize, u64);

// NEON's narrowing shift extracts candidates into every fourth bit of the mask.
const LANE_SHIFT: usize = if cfg!(all(target_arch = "aarch64", target_endian = "little")) {
    2
} else {
    0
};

#[inline]
fn select_scan(_len: usize) -> Option<(Scan, usize)> {
    #[cfg(target_arch = "x86_64")]
    {
        if _len >= 64
            && std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx512bw")
        {
            return Some((scan_avx512, 64));
        }
        if _len >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            return Some((scan_avx2, 32));
        }
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    if _len >= 16 && std::arch::is_aarch64_feature_detected!("neon") {
        return Some((scan_neon, 16));
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn scan_avx512(starts: &StartBytes, bytes: &[u8]) -> (usize, u64) {
    use std::arch::x86_64::*;
    unsafe {
        let low = _mm512_broadcast_i32x4(_mm_loadu_si128(starts.low.as_ptr().cast()));
        let high = _mm512_broadcast_i32x4(_mm_loadu_si128(starts.high.as_ptr().cast()));
        let nibble = _mm512_set1_epi8(15);
        let end = bytes.len() & !63;
        for base in (0..end).step_by(64) {
            let v = _mm512_loadu_si512(bytes.as_ptr().add(base).cast());
            let l = _mm512_shuffle_epi8(low, _mm512_and_si512(v, nibble));
            let h = _mm512_shuffle_epi8(high, _mm512_and_si512(_mm512_srli_epi16(v, 4), nibble));
            let mask = _mm512_test_epi8_mask(l, h);
            if mask != 0 {
                return (base + 64, mask);
            }
        }
        (end, 0)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_avx2(starts: &StartBytes, bytes: &[u8]) -> (usize, u64) {
    use std::arch::x86_64::*;
    unsafe {
        let low = _mm256_broadcastsi128_si256(_mm_loadu_si128(starts.low.as_ptr().cast()));
        let high = _mm256_broadcastsi128_si256(_mm_loadu_si128(starts.high.as_ptr().cast()));
        let nibble = _mm256_set1_epi8(15);
        let zero = _mm256_setzero_si256();
        let end = bytes.len() & !31;
        for base in (0..end).step_by(32) {
            let v = _mm256_loadu_si256(bytes.as_ptr().add(base).cast());
            let l = _mm256_shuffle_epi8(low, _mm256_and_si256(v, nibble));
            let h = _mm256_shuffle_epi8(high, _mm256_and_si256(_mm256_srli_epi16(v, 4), nibble));
            let empty = _mm256_cmpeq_epi8(_mm256_and_si256(l, h), zero);
            let mask = !_mm256_movemask_epi8(empty) as u32;
            if mask != 0 {
                return (base + 32, u64::from(mask));
            }
        }
        (end, 0)
    }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[target_feature(enable = "neon")]
unsafe fn scan_neon(starts: &StartBytes, bytes: &[u8]) -> (usize, u64) {
    use std::arch::aarch64::*;
    unsafe {
        let low = vld1q_u8(starts.low.as_ptr());
        let high = vld1q_u8(starts.high.as_ptr());
        let nibble = vdupq_n_u8(15);
        let end = bytes.len() & !15;
        for base in (0..end).step_by(16) {
            let v = vld1q_u8(bytes.as_ptr().add(base));
            let l = vqtbl1q_u8(low, vandq_u8(v, nibble));
            let h = vqtbl1q_u8(high, vshrq_n_u8::<4>(v));
            let hits = vtstq_u8(l, h);
            let sparse = vshrn_n_u16::<4>(vreinterpretq_u16_u8(hits));
            let mask = vget_lane_u64::<0>(vreinterpret_u64_u8(sparse)) & 0x1111_1111_1111_1111;
            if mask != 0 {
                return (base + 16, mask);
            }
        }
        (end, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_needle_set_falls_back_before_scanning() {
        unsafe fn must_not_scan(_: &StartBytes, _: &[u8]) -> (usize, u64) {
            panic!("oversized needle set must use scalar fallback")
        }
        let needles: Vec<u8> = (0..9).collect();
        let start_set = std::array::from_fn(|i| needles.contains(&(i as u8)));
        let bytes = [8, 9, 0, 8, 255];
        let positions = StartPositions {
            needles: &needles,
            start_set: &start_set,
            bytes: &bytes,
        };
        let mut actual = Vec::new();
        let result = positions.visit_with(Some((must_not_scan, 1)), |i| {
            actual.push(i);
            ControlFlow::Continue(())
        });
        assert_eq!(result, ControlFlow::Continue(()));
        assert_eq!(actual, [0, 2, 3]);
    }

    #[test]
    fn start_positions_match_scalar_at_every_lane_and_tail() {
        let scans = [None, select_scan(512), select_scan(63)];
        let mut bytes: Vec<_> = (0..=255).collect();
        let mut seed = 401u32;
        bytes.extend((0..512).map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 16) as u8
        }));
        bytes.extend([0xff; 128]);
        bytes.extend([0x30; 128]);
        let bytes = bytes.as_slice();
        let inputs = (0..=129)
            .flat_map(|len| [1, 127, 655, 767, 895].map(move |start| &bytes[start..start + len]));
        for needles in [
            &[0x02, 0x9c, 0xa3, 0xfe][..],
            &[0x00, 0x80, 0xc0, 0xf3, 0xff, 0xa1, 0x83, 0x05][..],
        ] {
            let start_set = std::array::from_fn(|i| needles.contains(&(i as u8)));
            for bytes in std::iter::once(bytes).chain(inputs.clone()) {
                let expected: Vec<_> = bytes
                    .iter()
                    .enumerate()
                    .filter_map(|(i, byte)| needles.contains(byte).then_some(i))
                    .collect();
                for scan in scans {
                    let mut actual = Vec::new();
                    let positions = StartPositions {
                        needles,
                        start_set: &start_set,
                        bytes,
                    };
                    let ret = positions.visit_with(scan, |i| {
                        actual.push(i);
                        ControlFlow::Continue(())
                    });
                    assert_eq!(ret, ControlFlow::Continue(()));
                    assert_eq!(actual, expected);
                }
            }
        }
    }
}

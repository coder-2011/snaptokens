use std::collections::HashMap;

use super::{INVALID_TOKEN, ParsedMergeMap, TokenId};

const GRID_BITS: u32 = 9;
const GRID_DIM: u32 = 1 << GRID_BITS;
const GRID_EMPTY: u16 = u16::MAX;
const GRID_SPILL: u16 = u16::MAX - 1;

pub(super) const PACKED_ID_BITS: u32 = 18;
pub(super) const RANK_SUB_BITS: u32 = 7;
const PACKED_CODE_BITS: u32 = PACKED_ID_BITS + RANK_SUB_BITS;
const PACKED_CODE_MASK: u64 = (1 << PACKED_CODE_BITS) - 1;

const COMPACT_21_BITS: u32 = 21;
const COMPACT_21_MASK: u64 = (1 << COMPACT_21_BITS) - 1;

const PAIR_FILTER_BITS: u32 = 20;
const PAIR_FILTER_SHIFT: u32 = 64 - (PAIR_FILTER_BITS - 6);
const PAIR_FILTER_MIN_MERGES: usize = 1024;

const PAIR_EMPTY: u64 = u64::MAX;
pub(super) const NO_CODE: u32 = u32::MAX;
pub(super) const NO_MERGE_VAL: u64 = u64::MAX;

pub(super) const SMALL_MERGE_MAX: usize = 128;
pub(super) const SMALL_KEY_BITS: u32 = 7;
pub(super) const SMALL_KEY_MASK: u32 = (1 << SMALL_KEY_BITS) - 1;

const _: () = assert!(2 * PACKED_ID_BITS + PACKED_CODE_BITS <= 64);
const _: () = assert!(PACKED_CODE_BITS + SMALL_KEY_BITS <= 32);
const _: () = assert!(SMALL_MERGE_MAX <= (1 << SMALL_KEY_BITS) && SMALL_MERGE_MAX < 255);
const _: () = assert!(std::mem::size_of::<PackedBucket>() == 64);
const _: () = assert!(std::mem::size_of::<PairLine>() == 64);

#[inline(always)]
fn prefetch_read(ptr: *const u8) {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        std::arch::x86_64::_mm_prefetch(ptr as *const i8, std::arch::x86_64::_MM_HINT_T0);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = ptr;
}

/// 128 KiB L2-resident blocked Bloom filter (2 bits per key in one `u64` word)
/// rejecting non-merging pairs outside the dense 512x512 grid.
#[derive(Clone)]
struct PairFilter {
    bits: Box<[u64]>,
}

impl PairFilter {
    fn empty() -> Self {
        Self {
            bits: vec![0u64; 1 << (PAIR_FILTER_BITS - 6)].into_boxed_slice(),
        }
    }

    #[inline(always)]
    fn insert(&mut self, key: u64) {
        let (word, mask) = Self::word_mask(key);
        // SAFETY: `word < 2^(PAIR_FILTER_BITS - 6) == self.bits.len()`.
        unsafe { *self.bits.get_unchecked_mut(word) |= mask };
    }

    #[inline(always)]
    fn word_mask(key: u64) -> (usize, u64) {
        let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let word = (h >> PAIR_FILTER_SHIFT) as usize;
        let mask = (1u64 << (h & 63)) | (1u64 << ((h >> 6) & 63));
        (word, mask)
    }

    #[inline(always)]
    fn may_merge(&self, key: u64) -> bool {
        let (word, mask) = Self::word_mask(key);
        // SAFETY: `word < 2^(PAIR_FILTER_BITS - 6) == self.bits.len()`.
        unsafe { (*self.bits.get_unchecked(word) & mask) == mask }
    }
}

#[inline(always)]
fn bucket_home(key: u64, nb: usize) -> usize {
    let h = (key ^ (key >> 29)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ((h as u128 * nb as u128) >> 64) as usize
}

/// One 64-byte cache line holding 8 rank-coded merges:
/// `((ca << 18) | cb) << 25 | code` (top 3 bits zero, `u64::MAX` = empty).
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct PackedBucket {
    e: [u64; 8],
}

/// One 64-byte cache line holding 5 general merges:
/// `kp = (ca << 42) | (cb << 21) | cp` (bit 63 zero, `u64::MAX` = empty), `rank: u32`.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct PairLine {
    kp: [u64; 5],
    rank: [u32; 5],
    _pad: u32,
}

#[derive(Clone)]
pub(super) struct RankCodedStorage {
    grid_dim: u32,
    byte_pair_code: Box<[u32]>,
    code_grid: Box<[u32]>,
    pair_filter: Option<PairFilter>,
    buckets: Box<[PackedBucket]>,
    first_rank: Box<[u32]>,
}

impl RankCodedStorage {
    #[inline(always)]
    pub(super) fn byte_pair_code(&self, left_byte: u8, right_byte: u8) -> u32 {
        // SAFETY: callers only enter the ByteLevel raw path when `byte_pair_code.len() == 65536`.
        unsafe {
            *self
                .byte_pair_code
                .get_unchecked(left_byte as usize * 256 + right_byte as usize)
        }
    }

    #[inline(always)]
    fn packed_key(ca: u32, cb: u32) -> u64 {
        ((ca as u64) << PACKED_ID_BITS) | cb as u64
    }

    #[inline(always)]
    pub(super) fn prefetch(&self, ca: u32, cb: u32) {
        if (ca | cb) < self.grid_dim {
            let idx = ((ca as usize) << GRID_BITS) | cb as usize;
            // SAFETY: `ca < grid_dim`, `cb < grid_dim <= 512`, `code_grid.len() == grid_dim * 512`.
            prefetch_read(unsafe { self.code_grid.as_ptr().add(idx) } as *const u8);
            return;
        }
        if (ca | cb) >> PACKED_ID_BITS != 0 {
            return;
        }
        let key = Self::packed_key(ca, cb);
        if self.pair_filter.as_ref().is_none_or(|f| f.may_merge(key)) {
            let b = bucket_home(key, self.buckets.len());
            // SAFETY: `b < buckets.len()`.
            prefetch_read(unsafe { self.buckets.as_ptr().add(b) } as *const u8);
        }
    }

    #[inline(always)]
    pub(super) fn lookup(&self, ca: u32, cb: u32) -> u32 {
        if (ca | cb) < self.grid_dim {
            let idx = ((ca as usize) << GRID_BITS) | cb as usize;
            // SAFETY: `ca < grid_dim`, `cb < grid_dim <= 512`, `code_grid.len() == grid_dim * 512`.
            return unsafe { *self.code_grid.get_unchecked(idx) };
        }
        if (ca | cb) >> PACKED_ID_BITS != 0 {
            return NO_CODE;
        }
        let key = Self::packed_key(ca, cb);
        if let Some(pf) = &self.pair_filter
            && !pf.may_merge(key)
        {
            return NO_CODE;
        }
        let nb = self.buckets.len();
        let mut b = bucket_home(key, nb);
        loop {
            // SAFETY: `b < nb == self.buckets.len()`.
            let bk = unsafe { self.buckets.get_unchecked(b) };
            let mut code = NO_CODE;
            for &entry in &bk.e {
                if (entry >> PACKED_CODE_BITS) == key {
                    code = (entry & PACKED_CODE_MASK) as u32;
                }
            }
            if code != NO_CODE || bk.e[7] == PAIR_EMPTY {
                return code;
            }
            b += 1;
            if b == nb {
                b = 0;
            }
        }
    }

    #[inline(always)]
    fn decode_rank_and_compact(&self, code: u32) -> (u32, u32) {
        let cp = code >> RANK_SUB_BITS;
        let rank = self.first_rank[cp as usize] + (code & ((1 << RANK_SUB_BITS) - 1));
        (rank, cp)
    }

    fn iter_compact(&self, mut emit: impl FnMut(u32, u32, u32, u32)) {
        for ca in 0..self.grid_dim {
            let row = (ca as usize) << GRID_BITS;
            for cb in 0..self.grid_dim {
                let code = self.code_grid[row | cb as usize];
                if code != NO_CODE {
                    let (rank, cp) = self.decode_rank_and_compact(code);
                    emit(ca, cb, rank, cp);
                }
            }
        }
        for bk in &self.buckets {
            for &entry in &bk.e {
                if entry == PAIR_EMPTY {
                    break;
                }
                let key = entry >> PACKED_CODE_BITS;
                let ca = (key >> PACKED_ID_BITS) as u32;
                let cb = (key & ((1 << PACKED_ID_BITS) - 1)) as u32;
                let code = (entry & PACKED_CODE_MASK) as u32;
                let (rank, cp) = self.decode_rank_and_compact(code);
                emit(ca, cb, rank, cp);
            }
        }
    }
}

#[derive(Clone)]
enum GeneralPairTable {
    Empty,
    Compact(Box<[PairLine]>),
    Wide(HashMap<u64, (u32, u32)>),
}

#[derive(Clone)]
pub(super) struct GeneralStorage {
    grid_dim: u32,
    byte_pair_initial: Box<[u64]>,
    top_index: Box<[u16]>,
    top_values: Box<[u64]>,
    pair_filter: Option<PairFilter>,
    table: GeneralPairTable,
}

impl GeneralStorage {
    #[inline(always)]
    pub(super) fn byte_pair_initial(&self, left_byte: u8, right_byte: u8) -> u64 {
        // SAFETY: callers only enter the ByteLevel raw path when `byte_pair_initial.len() == 65536`.
        unsafe {
            *self
                .byte_pair_initial
                .get_unchecked(left_byte as usize * 256 + right_byte as usize)
        }
    }

    #[inline(always)]
    fn pair_key_21(ca: u32, cb: u32) -> u64 {
        ((ca as u64) << COMPACT_21_BITS) | cb as u64
    }

    #[inline(always)]
    pub(super) fn prefetch(&self, ca: u32, cb: u32) {
        if (ca | cb) < self.grid_dim {
            let idx = ((ca as usize) << GRID_BITS) | cb as usize;
            // SAFETY: `ca < grid_dim`, `cb < grid_dim <= 512`, `top_index.len() == grid_dim * 512`.
            prefetch_read(unsafe { self.top_index.as_ptr().add(idx) } as *const u8);
            return;
        }
        if let GeneralPairTable::Compact(lines) = &self.table {
            if (ca | cb) >> COMPACT_21_BITS != 0 {
                return;
            }
            let key = Self::pair_key_21(ca, cb);
            if self.pair_filter.as_ref().is_none_or(|f| f.may_merge(key)) {
                let b = bucket_home(key, lines.len());
                // SAFETY: `b < lines.len()`.
                prefetch_read(unsafe { lines.as_ptr().add(b) } as *const u8);
            }
        }
    }

    /// Returns packed `(rank << 32) | compact_product`, or `NO_MERGE_VAL` (`u64::MAX`).
    /// Safe even when `rank == u32::MAX` because `compact_product < u32::MAX`.
    #[inline(always)]
    pub(super) fn lookup(&self, ca: u32, cb: u32) -> u64 {
        if (ca | cb) < self.grid_dim {
            let idx = ((ca as usize) << GRID_BITS) | cb as usize;
            // SAFETY: `ca < grid_dim`, `cb < grid_dim <= 512`, `top_index.len() == grid_dim * 512`.
            let slot = unsafe { *self.top_index.get_unchecked(idx) };
            if slot < GRID_SPILL {
                // SAFETY: every non-sentinel `top_index` entry is `< top_values.len()`.
                return unsafe { *self.top_values.get_unchecked(slot as usize) };
            }
            if slot == GRID_EMPTY {
                return NO_MERGE_VAL;
            }
        }
        match &self.table {
            GeneralPairTable::Empty => NO_MERGE_VAL,
            GeneralPairTable::Compact(lines) => {
                if (ca | cb) >> COMPACT_21_BITS != 0 {
                    return NO_MERGE_VAL;
                }
                let key = Self::pair_key_21(ca, cb);
                if let Some(pf) = &self.pair_filter
                    && !pf.may_merge(key)
                {
                    return NO_MERGE_VAL;
                }
                let nb = lines.len();
                let mut b = bucket_home(key, nb);
                loop {
                    // SAFETY: `b < nb == lines.len()`.
                    let line = unsafe { lines.get_unchecked(b) };
                    let mut val = NO_MERGE_VAL;
                    for i in 0..5 {
                        let kp = line.kp[i];
                        if (kp >> COMPACT_21_BITS) == key {
                            let cp = kp & COMPACT_21_MASK;
                            val = ((line.rank[i] as u64) << 32) | cp;
                        }
                    }
                    if val != NO_MERGE_VAL || line.kp[4] == PAIR_EMPTY {
                        return val;
                    }
                    b += 1;
                    if b == nb {
                        b = 0;
                    }
                }
            }
            GeneralPairTable::Wide(map) => {
                let key = ((ca as u64) << 32) | cb as u64;
                map.get(&key).map_or(NO_MERGE_VAL, |&(rank, cp)| {
                    ((rank as u64) << 32) | cp as u64
                })
            }
        }
    }

    fn iter_compact(&self, mut emit: impl FnMut(u32, u32, u32, u32)) {
        for ca in 0..self.grid_dim {
            let row = (ca as usize) << GRID_BITS;
            for cb in 0..self.grid_dim {
                let slot = self.top_index[row | cb as usize];
                if slot < GRID_SPILL {
                    let val = self.top_values[slot as usize];
                    emit(ca, cb, (val >> 32) as u32, val as u32);
                }
            }
        }
        match &self.table {
            GeneralPairTable::Empty => {}
            GeneralPairTable::Compact(lines) => {
                for line in lines {
                    for i in 0..5 {
                        let kp = line.kp[i];
                        if kp == PAIR_EMPTY {
                            break;
                        }
                        let cp = (kp & COMPACT_21_MASK) as u32;
                        let cb = ((kp >> COMPACT_21_BITS) & COMPACT_21_MASK) as u32;
                        let ca = (kp >> (2 * COMPACT_21_BITS)) as u32;
                        emit(ca, cb, line.rank[i], cp);
                    }
                }
            }
            GeneralPairTable::Wide(map) => {
                for (&key, &(rank, cp)) in map {
                    emit((key >> 32) as u32, key as u32, rank, cp);
                }
            }
        }
    }
}

#[derive(Clone)]
pub(super) enum MergeStorage {
    RankCoded(RankCodedStorage),
    General(GeneralStorage),
}

/// Unified rank-remapped BPE merge table replacing `RankedMergeMap`,
/// `MergeAdjacency`, and the per-family dense shortcut tables.
#[derive(Clone)]
pub(super) struct CompactMergeTable {
    merge_count: usize,
    compact_id: Box<[u32]>,
    unmap: Box<[u32]>,
    unmap_offset: Option<u32>,
    byte_compact: [u32; 256],
    storage: MergeStorage,
}

trait MergeSource: Copy {
    fn len(self) -> usize;
    fn for_each(self, f: impl FnMut(u32, u32, u32, u32));
}

impl MergeSource for &ParsedMergeMap {
    #[inline(always)]
    fn len(self) -> usize {
        HashMap::len(self)
    }

    #[inline(always)]
    fn for_each(self, mut f: impl FnMut(u32, u32, u32, u32)) {
        for (&(left, right), &(rank, prod)) in self {
            f(left, right, rank, prod);
        }
    }
}

impl MergeSource for (&[u64], &[u64]) {
    #[inline(always)]
    fn len(self) -> usize {
        self.0.len()
    }

    #[inline(always)]
    fn for_each(self, mut f: impl FnMut(u32, u32, u32, u32)) {
        for (&key, &val) in self.0.iter().zip(self.1) {
            f(
                (key >> 32) as u32,
                key as u32,
                (val >> 32) as u32,
                val as u32,
            );
        }
    }
}

impl CompactMergeTable {
    pub(super) fn from_parsed(
        parsed: &ParsedMergeMap,
        vocab_size: usize,
        byte_to_initial_token: &[TokenId; 256],
        byte_fallback: bool,
    ) -> Self {
        Self::from_source(parsed, vocab_size, byte_to_initial_token, byte_fallback)
    }

    pub(super) fn from_packed_pairs(
        ranked_keys: &[u64],
        ranked_values: &[u64],
        vocab_size: usize,
        byte_to_initial_token: &[TokenId; 256],
        byte_fallback: bool,
    ) -> Self {
        Self::from_source(
            (ranked_keys, ranked_values),
            vocab_size,
            byte_to_initial_token,
            byte_fallback,
        )
    }

    fn from_source(
        merges: impl MergeSource,
        vocab_size: usize,
        byte_to_initial_token: &[TokenId; 256],
        byte_fallback: bool,
    ) -> Self {
        let merge_count = merges.len();
        let mut compact = vec![INVALID_TOKEN; vocab_size];
        let mut next = 0u32;
        let has_byte_atoms = !byte_fallback
            && byte_to_initial_token
                .iter()
                .any(|&id| id != INVALID_TOKEN && (id as usize) < vocab_size);

        if merge_count == 0 {
            let mut byte_compact = [INVALID_TOKEN; 256];
            if has_byte_atoms {
                let mut byte_ids: Vec<u32> = byte_to_initial_token
                    .iter()
                    .copied()
                    .filter(|&id| id != INVALID_TOKEN && (id as usize) < vocab_size)
                    .collect();
                byte_ids.sort_unstable();
                byte_ids.dedup();
                for id in byte_ids {
                    compact[id as usize] = next;
                    next += 1;
                }
                for (b, &id) in byte_to_initial_token.iter().enumerate() {
                    if id != INVALID_TOKEN && (id as usize) < vocab_size {
                        byte_compact[b] = compact[id as usize];
                    }
                }
            }
            let mut unmap = vec![INVALID_TOKEN; next as usize];
            for (ext, &c) in compact.iter().enumerate() {
                if c != INVALID_TOKEN {
                    unmap[c as usize] = ext as u32;
                }
            }
            let unmap_offset = compute_unmap_offset(&unmap);
            let byte_pair_initial = if has_byte_atoms {
                vec![NO_MERGE_VAL; 65536].into_boxed_slice()
            } else {
                Box::new([])
            };
            return Self {
                merge_count: 0,
                compact_id: compact.into_boxed_slice(),
                unmap: unmap.into_boxed_slice(),
                unmap_offset,
                byte_compact,
                storage: MergeStorage::General(GeneralStorage {
                    grid_dim: 0,
                    byte_pair_initial,
                    top_index: Box::new([]),
                    top_values: Box::new([]),
                    pair_filter: None,
                    table: GeneralPairTable::Empty,
                }),
            };
        }

        // Stored as `u64` with `u64::MAX` sentinel so `rank == u32::MAX` remains distinct.
        let mut lowest_prod_rank = vec![u64::MAX; vocab_size];
        let mut max_rank = 0u32;
        if has_byte_atoms {
            merges.for_each(|_, _, rank, prod| {
                if rank > max_rank {
                    max_rank = rank;
                }
                let slot = &mut lowest_prod_rank[prod as usize];
                let r = rank as u64;
                if r < *slot {
                    *slot = r;
                }
            });

            let mut byte_ids: Vec<u32> = byte_to_initial_token
                .iter()
                .copied()
                .filter(|&id| id != INVALID_TOKEN && (id as usize) < vocab_size)
                .collect();
            byte_ids.sort_unstable();
            byte_ids.dedup();
            for id in byte_ids {
                compact[id as usize] = next;
                next += 1;
            }

            // Order products by ascending lowest producing rank.
            let mut used_direct = false;
            if (max_rank as usize) < merge_count.saturating_add(1024) && max_rank < 4_000_000 {
                let mut rank_to_prod = vec![INVALID_TOKEN; max_rank as usize + 1];
                let mut collision = false;
                for (prod, &r) in lowest_prod_rank.iter().enumerate() {
                    if r != u64::MAX && compact[prod] == INVALID_TOKEN {
                        if rank_to_prod[r as usize] != INVALID_TOKEN {
                            collision = true;
                            break;
                        }
                        rank_to_prod[r as usize] = prod as u32;
                    }
                }
                if !collision {
                    for prod in rank_to_prod {
                        if prod != INVALID_TOKEN {
                            compact[prod as usize] = next;
                            next += 1;
                        }
                    }
                    used_direct = true;
                }
            }
            if !used_direct {
                let mut products: Vec<u64> = lowest_prod_rank
                    .iter()
                    .enumerate()
                    .filter(|&(p, &r)| r != u64::MAX && compact[p] == INVALID_TOKEN)
                    .map(|(p, &r)| (r << 32) | p as u64)
                    .collect();
                products.sort_unstable();
                for packed in products {
                    let prod = packed as u32;
                    compact[prod as usize] = next;
                    next += 1;
                }
            }

            let mut leftover = Vec::new();
            merges.for_each(|a, b, _, _| {
                if compact[a as usize] == INVALID_TOKEN {
                    compact[a as usize] = u32::MAX - 1;
                    leftover.push(a);
                }
                if compact[b as usize] == INVALID_TOKEN {
                    compact[b as usize] = u32::MAX - 1;
                    leftover.push(b);
                }
            });
            leftover.sort_unstable();
            for id in leftover {
                compact[id as usize] = next;
                next += 1;
            }
        } else {
            // Non-ByteLevel (e.g. Gemma SentencePiece-BPE): select the 512 tokens with earliest
            // merge participation into compact IDs 0..512 in O(V) time (`select_nth_unstable`);
            // order past 512 does not affect GeneralStorage hash lookups.
            let mut min_use = vec![u64::MAX; vocab_size];
            merges.for_each(|a, b, rank, prod| {
                if rank > max_rank {
                    max_rank = rank;
                }
                let r = rank as u64;
                for t in [a, b, prod] {
                    let slot = &mut min_use[t as usize];
                    if r < *slot {
                        *slot = r;
                    }
                }
                let pslot = &mut lowest_prod_rank[prod as usize];
                if r < *pslot {
                    *pslot = r;
                }
            });
            let mut active: Vec<u64> = min_use
                .iter()
                .enumerate()
                .filter(|&(_, &r)| r != u64::MAX)
                .map(|(t, &r)| (r << 32) | t as u64)
                .collect();
            drop(min_use);
            let grid_cap = GRID_DIM as usize;
            if active.len() > grid_cap {
                active.select_nth_unstable(grid_cap);
            }
            for packed in active {
                compact[packed as u32 as usize] = next;
                next += 1;
            }
        }

        let num_compact = next as usize;
        let mut unmap = vec![INVALID_TOKEN; num_compact];
        for (ext, &c) in compact.iter().enumerate() {
            if c != INVALID_TOKEN {
                unmap[c as usize] = ext as u32;
            }
        }
        let unmap_offset = compute_unmap_offset(&unmap);

        let mut byte_compact = [INVALID_TOKEN; 256];
        if has_byte_atoms {
            for (b, &id) in byte_to_initial_token.iter().enumerate() {
                if id != INVALID_TOKEN && (id as usize) < vocab_size {
                    byte_compact[b] = compact[id as usize];
                }
            }
        }

        let grid_dim = (num_compact as u32).min(GRID_DIM);
        let initial_token_byte = if has_byte_atoms {
            let mut m = vec![u16::MAX; vocab_size];
            for (b, &id) in byte_to_initial_token.iter().enumerate() {
                if id != INVALID_TOKEN && (id as usize) < vocab_size {
                    m[id as usize] = b as u16;
                }
            }
            Some(m)
        } else {
            None
        };

        let storage = if !byte_fallback
            && let Some(first_rank) =
                try_build_rank_codes(merges, &compact, &lowest_prod_rank, num_compact, max_rank)
        {
            drop(lowest_prod_rank);
            MergeStorage::RankCoded(build_rank_coded_storage(
                merges,
                &compact,
                first_rank,
                grid_dim,
                initial_token_byte.as_deref(),
            ))
        } else {
            drop(lowest_prod_rank);
            MergeStorage::General(build_general_storage(
                merges,
                &compact,
                num_compact,
                grid_dim,
                initial_token_byte.as_deref(),
            ))
        };

        Self {
            merge_count,
            compact_id: compact.into_boxed_slice(),
            unmap: unmap.into_boxed_slice(),
            unmap_offset,
            byte_compact,
            storage,
        }
    }

    #[inline(always)]
    pub(super) fn is_empty(&self) -> bool {
        self.merge_count == 0
    }

    #[inline(always)]
    pub(super) fn len(&self) -> usize {
        self.merge_count
    }

    #[inline(always)]
    pub(super) fn storage(&self) -> &MergeStorage {
        &self.storage
    }

    #[inline(always)]
    pub(super) fn byte_compact(&self) -> &[u32; 256] {
        &self.byte_compact
    }

    #[inline(always)]
    pub(super) fn compact_id(&self, ext: u32) -> u32 {
        self.compact_id
            .get(ext as usize)
            .copied()
            .unwrap_or(INVALID_TOKEN)
    }

    #[inline(always)]
    pub(super) fn unmap(&self) -> &[u32] {
        &self.unmap
    }

    #[inline(always)]
    pub(super) fn unmap_offset(&self) -> Option<u32> {
        self.unmap_offset
    }

    #[inline(always)]
    pub(super) fn unmap_id(&self, compact: u32) -> u32 {
        if let Some(offset) = self.unmap_offset {
            compact + offset
        } else {
            // SAFETY: callers only pass valid compact IDs produced by this table.
            unsafe { *self.unmap.get_unchecked(compact as usize) }
        }
    }

    /// Look up `(exact_rank, merged_external_id)` for a pair of external token IDs.
    #[inline(always)]
    pub(super) fn get_external(&self, left: u32, right: u32) -> Option<(u32, u32)> {
        let ca = self.compact_id(left);
        let cb = self.compact_id(right);
        if ca == INVALID_TOKEN || cb == INVALID_TOKEN {
            return None;
        }
        match &self.storage {
            MergeStorage::RankCoded(rc) => {
                let code = rc.lookup(ca, cb);
                if code == NO_CODE {
                    None
                } else {
                    let (rank, cp) = rc.decode_rank_and_compact(code);
                    Some((rank, self.unmap_id(cp)))
                }
            }
            MergeStorage::General(g) => {
                let val = g.lookup(ca, cb);
                if val == NO_MERGE_VAL {
                    None
                } else {
                    Some(((val >> 32) as u32, self.unmap_id(val as u32)))
                }
            }
        }
    }

    /// Look up packed `(rank_or_code << 32) | compact_product` for compact IDs
    /// (preserves exact priority ordering for the heap merge loop).
    #[inline(always)]
    pub(super) fn lookup_compact_priority(&self, ca: u32, cb: u32) -> u64 {
        match &self.storage {
            MergeStorage::RankCoded(rc) => {
                let code = rc.lookup(ca, cb);
                if code == NO_CODE {
                    NO_MERGE_VAL
                } else {
                    ((code as u64) << 32) | (code >> RANK_SUB_BITS) as u64
                }
            }
            MergeStorage::General(g) => g.lookup(ca, cb),
        }
    }

    /// Visit every merge as `(left_ext, right_ext, exact_rank, product_ext)`.
    pub(super) fn for_each_external(&self, mut emit: impl FnMut(u32, u32, u32, u32)) {
        match &self.storage {
            MergeStorage::RankCoded(rc) => rc.iter_compact(|ca, cb, rank, cp| {
                emit(
                    self.unmap_id(ca),
                    self.unmap_id(cb),
                    rank,
                    self.unmap_id(cp),
                );
            }),
            MergeStorage::General(g) => g.iter_compact(|ca, cb, rank, cp| {
                emit(
                    self.unmap_id(ca),
                    self.unmap_id(cb),
                    rank,
                    self.unmap_id(cp),
                );
            }),
        }
    }
}

impl PartialEq for CompactMergeTable {
    fn eq(&self, other: &Self) -> bool {
        if self.merge_count != other.merge_count {
            return false;
        }
        let mut equal = true;
        self.for_each_external(|l, r, rank, prod| {
            if equal && other.get_external(l, r) != Some((rank, prod)) {
                equal = false;
            }
        });
        equal
    }
}

fn compute_unmap_offset(unmap: &[u32]) -> Option<u32> {
    let &first = unmap.first()?;
    unmap
        .iter()
        .enumerate()
        .all(|(i, &ext)| first.checked_add(i as u32) == Some(ext))
        .then_some(first)
}

/// Checks whether `code = (compact_product << 7) | (rank - first_rank[product])`
/// is strictly order-equivalent to `rank` across all merges.
/// Returns `Some(first_rank_by_compact_id)` when valid.
fn try_build_rank_codes(
    merges: impl MergeSource,
    compact: &[u32],
    lowest_prod_rank: &[u64],
    num_compact: usize,
    max_rank: u32,
) -> Option<Box<[u32]>> {
    let lim = 1u32 << PACKED_ID_BITS;
    if num_compact as u32 >= lim || max_rank == u32::MAX {
        return None;
    }
    let max_sub = 1u32 << RANK_SUB_BITS;
    let mut first_by_compact = vec![u32::MAX; num_compact];
    for (ext, &r) in lowest_prod_rank.iter().enumerate() {
        if r != u64::MAX {
            let cp = compact[ext];
            if cp != INVALID_TOKEN {
                first_by_compact[cp as usize] = r as u32;
            }
        }
    }

    // Fast O(M) dense-rank verification without sorting for real tokenizers (ranks 0..M).
    if (max_rank as usize) < merges.len().saturating_add(1024) && max_rank < 4_000_000 {
        let mut code_by_rank = vec![NO_CODE; max_rank as usize + 1];
        let mut ok = true;
        merges.for_each(|a, b, rank, prod| {
            if !ok {
                return;
            }
            let ca = compact[a as usize];
            let cb = compact[b as usize];
            let cp = compact[prod as usize];
            if ca >= lim || cb >= lim || cp >= lim {
                ok = false;
                return;
            }
            let sub = rank - first_by_compact[cp as usize];
            if sub >= max_sub {
                ok = false;
                return;
            }
            let code = (cp << RANK_SUB_BITS) | sub;
            let slot = &mut code_by_rank[rank as usize];
            if *slot != NO_CODE {
                ok = false; // Duplicate rank -> cannot use strict rank codes.
                return;
            }
            *slot = code;
        });
        if !ok {
            return None;
        }
        let mut prev = None;
        for code in code_by_rank {
            if code != NO_CODE {
                if let Some(p) = prev
                    && p >= code
                {
                    return None;
                }
                prev = Some(code);
            }
        }
        return Some(first_by_compact.into_boxed_slice());
    }

    // Fallback for sparse synthetic ranks.
    let mut by_rank = Vec::with_capacity(merges.len());
    let mut ok = true;
    merges.for_each(|a, b, rank, prod| {
        if !ok {
            return;
        }
        let ca = compact[a as usize];
        let cb = compact[b as usize];
        let cp = compact[prod as usize];
        if ca >= lim || cb >= lim || cp >= lim {
            ok = false;
            return;
        }
        let sub = rank - first_by_compact[cp as usize];
        if sub >= max_sub {
            ok = false;
            return;
        }
        by_rank.push((rank, (cp << RANK_SUB_BITS) | sub));
    });
    if !ok {
        return None;
    }
    by_rank.sort_unstable();
    by_rank
        .windows(2)
        .all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1)
        .then(|| first_by_compact.into_boxed_slice())
}

fn build_rank_coded_storage(
    merges: impl MergeSource,
    compact: &[u32],
    first_rank: Box<[u32]>,
    grid_dim: u32,
    initial_token_byte: Option<&[u16]>,
) -> RankCodedStorage {
    let mut byte_pair_code = if initial_token_byte.is_some() {
        vec![NO_CODE; 65536].into_boxed_slice()
    } else {
        Box::new([])
    };
    let mut code_grid = vec![NO_CODE; (grid_dim as usize) << GRID_BITS].into_boxed_slice();
    let total = merges.len();
    let mut pair_filter = (total >= PAIR_FILTER_MIN_MERGES).then(PairFilter::empty);
    let nb = (total.max(1) * 10).div_ceil(40).max(total.div_ceil(8) + 1);
    let mut buckets = vec![PackedBucket { e: [PAIR_EMPTY; 8] }; nb].into_boxed_slice();
    let mut non_grid_count = 0usize;

    merges.for_each(|a, b, rank, prod| {
        let ca = compact[a as usize];
        let cb = compact[b as usize];
        let cp = compact[prod as usize];
        let code = (cp << RANK_SUB_BITS) | (rank - first_rank[cp as usize]);
        if let Some(init_bytes) = initial_token_byte {
            let lb = init_bytes[a as usize];
            let rb = init_bytes[b as usize];
            if lb != u16::MAX && rb != u16::MAX {
                byte_pair_code[lb as usize * 256 + rb as usize] = code;
            }
        }
        if (ca | cb) < grid_dim {
            code_grid[((ca as usize) << GRID_BITS) | cb as usize] = code;
        } else {
            non_grid_count += 1;
            let key = RankCodedStorage::packed_key(ca, cb);
            if let Some(pf) = pair_filter.as_mut() {
                pf.insert(key);
            }
            let entry = (key << PACKED_CODE_BITS) | code as u64;
            let mut b = bucket_home(key, nb);
            'place: loop {
                for slot in &mut buckets[b].e {
                    if *slot == PAIR_EMPTY {
                        *slot = entry;
                        break 'place;
                    }
                }
                b += 1;
                if b == nb {
                    b = 0;
                }
            }
        }
    });
    if non_grid_count < PAIR_FILTER_MIN_MERGES {
        pair_filter = None;
    }

    RankCodedStorage {
        grid_dim,
        byte_pair_code,
        code_grid,
        pair_filter,
        buckets,
        first_rank,
    }
}

fn build_general_storage(
    merges: impl MergeSource,
    compact: &[u32],
    num_compact: usize,
    grid_dim: u32,
    initial_token_byte: Option<&[u16]>,
) -> GeneralStorage {
    let mut byte_pair_initial = if initial_token_byte.is_some() {
        vec![NO_MERGE_VAL; 65536].into_boxed_slice()
    } else {
        Box::new([])
    };
    let mut top_index = vec![GRID_EMPTY; (grid_dim as usize) << GRID_BITS].into_boxed_slice();
    let mut top_values = Vec::new();
    let total = merges.len();
    let use_compact_lines = num_compact < (1 << COMPACT_21_BITS);
    let mut pair_filter =
        (use_compact_lines && total >= PAIR_FILTER_MIN_MERGES).then(PairFilter::empty);
    let nb = if use_compact_lines {
        (total.max(1) * 10).div_ceil(32).max(total.div_ceil(5) + 1)
    } else {
        0
    };
    let mut lines = if use_compact_lines {
        vec![
            PairLine {
                kp: [PAIR_EMPTY; 5],
                rank: [0; 5],
                _pad: 0,
            };
            nb
        ]
        .into_boxed_slice()
    } else {
        Box::new([])
    };
    let mut wide_map = if use_compact_lines {
        HashMap::new()
    } else {
        HashMap::with_capacity(total)
    };
    let mut overflow_count = 0usize;

    merges.for_each(|a, b, rank, prod| {
        let ca = compact[a as usize];
        let cb = compact[b as usize];
        let cp = compact[prod as usize];
        let val = ((rank as u64) << 32) | cp as u64;
        if let Some(init_bytes) = initial_token_byte {
            let lb = init_bytes[a as usize];
            let rb = init_bytes[b as usize];
            if lb != u16::MAX && rb != u16::MAX {
                byte_pair_initial[lb as usize * 256 + rb as usize] = val;
            }
        }
        if (ca | cb) < grid_dim {
            let idx = ((ca as usize) << GRID_BITS) | cb as usize;
            if top_values.len() < GRID_SPILL as usize {
                top_index[idx] = top_values.len() as u16;
                top_values.push(val);
                return;
            }
            top_index[idx] = GRID_SPILL;
        }
        overflow_count += 1;
        if use_compact_lines {
            let key = GeneralStorage::pair_key_21(ca, cb);
            if let Some(pf) = pair_filter.as_mut() {
                pf.insert(key);
            }
            let kp = (key << COMPACT_21_BITS) | cp as u64;
            let mut b = bucket_home(key, nb);
            'place: loop {
                let line = &mut lines[b];
                for i in 0..5 {
                    if line.kp[i] == PAIR_EMPTY {
                        line.kp[i] = kp;
                        line.rank[i] = rank;
                        break 'place;
                    }
                }
                b += 1;
                if b == nb {
                    b = 0;
                }
            }
        } else {
            wide_map.insert(((ca as u64) << 32) | cb as u64, (rank, cp));
        }
    });

    if overflow_count < PAIR_FILTER_MIN_MERGES {
        pair_filter = None;
    }
    let table = if overflow_count == 0 {
        GeneralPairTable::Empty
    } else if use_compact_lines {
        GeneralPairTable::Compact(lines)
    } else {
        GeneralPairTable::Wide(wide_map)
    };

    GeneralStorage {
        grid_dim,
        byte_pair_initial,
        top_index,
        top_values: top_values.into_boxed_slice(),
        pair_filter,
        table,
    }
}

/// Branch-free 8-wide unsigned minimum over `keys[..len]` rounded up to 8 lanes.
/// Callers ensure trailing lanes past `len` are `u32::MAX`.
#[inline(always)]
pub(super) fn min_key_u32<const N: usize>(keys: &[u32; N], len: usize) -> u32 {
    const { assert!(N.is_multiple_of(8)) };
    let lim = (len + 7) & !7;
    let mut acc = [u32::MAX; 8];
    for chunk in keys[..lim].as_chunks::<8>().0 {
        for j in 0..8 {
            acc[j] = acc[j].min(chunk[j]);
        }
    }
    let mut best = acc[0];
    for &a in &acc[1..] {
        best = best.min(a);
    }
    best
}

/// Branch-free 4-wide unsigned minimum over `keys[..len]` rounded up to 4 lanes.
/// Callers ensure trailing lanes past `len` are `u64::MAX`.
#[inline(always)]
pub(super) fn min_key_u64<const N: usize>(keys: &[u64; N], len: usize) -> u64 {
    const { assert!(N.is_multiple_of(4)) };
    let lim = (len + 3) & !3;
    let mut acc = [u64::MAX; 4];
    for chunk in keys[..lim].as_chunks::<4>().0 {
        for j in 0..4 {
            acc[j] = acc[j].min(chunk[j]);
        }
    }
    acc[0].min(acc[1]).min(acc[2]).min(acc[3])
}

mod snapshot;

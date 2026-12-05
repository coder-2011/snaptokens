use std::{
    cell::RefCell,
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    fmt,
    hash::BuildHasherDefault,
    mem::MaybeUninit,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use bincode::{Decode, Encode};
use dary_heap::QuaternaryHeap;
use serde::Deserialize;
use serde_json::Value;

use super::Result;
use crate::pre_tokenizers::{BYTE_TO_CHAR, FusedPieceSink};
use crate::unchecked_vec::UncheckedVec;
use huge_page_buf::{HugePageBuf, Zeroable};
use merges::{
    CompactMergeTable, GeneralStorage, MergeStorage, NO_CODE, NO_MERGE_VAL, RANK_SUB_BITS,
    RankCodedStorage, SMALL_KEY_BITS, SMALL_KEY_MASK, SMALL_MERGE_MAX, min_key_u32, min_key_u64,
};

type TokenId = u32;
type ParsedMergeMap = HashMap<(u32, u32), (u32, u32)>;
type Vocab = HashMap<String, u32>;

const INVALID_TOKEN: u32 = u32::MAX;
const FUSED_CACHE_PROBED_SEED_LIMIT: usize = 160 * 1024;

const EMPTY_KEY: u64 = u64::MAX;
const NO_MERGE_CANDIDATE: u64 = u64::MAX;

const BYTE_TO_UTF8: [[u8; 2]; 256] = build_byte_to_utf8();
const BYTE_TO_UTF8_LEN: [u8; 256] = build_byte_to_utf8_len();

const fn build_byte_to_utf8() -> [[u8; 2]; 256] {
    let mut table = [[0u8; 2]; 256];
    let mut i = 0;
    while i < 256 {
        let cp = BYTE_TO_CHAR[i] as u32;
        if cp < 0x80 {
            table[i] = [cp as u8, 0];
        } else {
            table[i] = [(0xC0 | (cp >> 6)) as u8, (0x80 | (cp & 0x3F)) as u8];
        }
        i += 1;
    }
    table
}

const fn build_byte_to_utf8_len() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let cp = BYTE_TO_CHAR[i] as u32;
        table[i] = if cp < 0x80 { 1 } else { 2 };
        i += 1;
    }
    table
}

/// Bigram bridgeability table for vocab-aware safe splitting.
///
/// For each of 256×256 possible byte pairs, records whether that pair
/// can be covered by any vocabulary token. Used to identify split points
/// that cannot be crossed by BPE merges.
#[derive(Clone, PartialEq)]
pub struct BigramBridgeTable {
    bridgeable: Box<[u64; 1024]>,
}

impl BigramBridgeTable {
    /// Check if a byte pair can be bridged by some vocab token.
    #[inline(always)]
    pub fn is_bridgeable(&self, prev: u8, cur: u8) -> bool {
        let pair = prev as usize * 256 + cur as usize;
        self.bridgeable[pair / 64] & (1u64 << (pair % 64)) != 0
    }

    fn insert(&mut self, prev: u8, cur: u8) {
        let pair = prev as usize * 256 + cur as usize;
        self.bridgeable[pair / 64] |= 1u64 << (pair % 64);
    }
}

fn build_bigram_bridge_table(id_to_token: &[&str], byte_fallback: bool) -> BigramBridgeTable {
    let mut table = BigramBridgeTable {
        bridgeable: Box::new([0; 1024]),
    };

    for token_str in id_to_token {
        let bytes = token_str.as_bytes();
        for window in bytes.windows(2) {
            table.insert(window[0], window[1]);
        }

        // Fallback markers encode bytes, so record the byte adjacencies of merged fallback tokens.
        if byte_fallback && memchr::memchr(b'<', bytes).is_some() {
            let mut previous = None;
            let mut remaining = bytes;
            while !remaining.is_empty() {
                let (byte, width) = parse_byte_fallback_prefix(remaining)
                    .map_or((remaining[0], 1), |byte| (byte, 6));
                if let Some(previous) = previous {
                    table.insert(previous, byte);
                }
                previous = Some(byte);
                remaining = &remaining[width..];
            }
        }
    }

    table
}

fn parse_byte_fallback_prefix(bytes: &[u8]) -> Option<u8> {
    if bytes.len() < 6 || &bytes[..3] != b"<0x" || bytes[5] != b'>' {
        return None;
    }
    let digits = std::str::from_utf8(&bytes[3..5]).ok()?;
    u8::from_str_radix(digits, 16).ok()
}

#[cfg(test)]
#[inline(always)]
fn pack_pair(t1: u32, t2: u32) -> u64 {
    (t1 as u64) << 32 | t2 as u64
}

#[inline(always)]
fn fx_hash(key: u64) -> u64 {
    key.wrapping_mul(0x517cc1b727220a95)
}

// A single multiply leaves the low bits depending only on the right token; index from the high bits.
fn pair_slot(key: u64, mask: usize) -> usize {
    (fx_hash(key) >> 32) as usize & mask
}

#[inline(always)]
fn fx_hash_bytes(bytes: &[u8], mut state: u64) -> u64 {
    let (words, tail) = bytes.as_chunks::<8>();
    for &bytes in words {
        // Vocabulary hashes are persisted in .st files and must survive byte-order changes.
        let word = u64::from_le_bytes(bytes);
        state = state.wrapping_add(word).wrapping_mul(0x517cc1b727220a95);
    }
    let (pairs, remainder) = tail.as_chunks::<2>();
    const K: u64 = 0x517cc1b727220a95;
    for &[first, second] in pairs {
        // Two serial steps equal (state + first) * K² + second * K modulo 2⁶⁴.
        state = state
            .wrapping_add(first as u64)
            .wrapping_mul(K.wrapping_mul(K))
            .wrapping_add((second as u64).wrapping_mul(K));
    }
    for &byte in remainder {
        state = state
            .wrapping_add(byte as u64)
            .wrapping_mul(0x517cc1b727220a95);
    }
    state
}

/// Empty VocabLookup slot. Real token hashes of 0 are remapped to 1 so probing
/// can stop at the first empty bucket.
const EMPTY_VOCAB_HASH: u64 = 0;

/// Hash vocabulary bytes with the same Fx mix used by the token caches.
// Fx multiplies leave low bits weakly mixed, so fold the high half in before masking.
fn vocab_slot(hash: u64, mask: usize) -> usize {
    (hash ^ (hash >> 32)) as usize & mask
}

fn vocab_hash(bytes: &[u8]) -> u64 {
    let hash = fx_hash_bytes(bytes, 0);
    if hash == EMPTY_VOCAB_HASH { 1 } else { hash }
}

/// Packed UTF-8 vocabulary: one byte buffer plus prefix offsets.
#[derive(Clone)]
struct PackedVocabulary {
    bytes: Vec<u8>,
    offsets: Vec<u32>,
}

impl PackedVocabulary {
    /// Copy the vocabulary into the packed snapshot layout in token ID order.
    fn from_strings(tokens: &[&str]) -> Result<Self> {
        let mut bytes = Vec::new();
        let mut offsets = Vec::with_capacity(tokens.len() + 1);
        offsets.push(0);
        for token in tokens {
            bytes.extend_from_slice(token.as_bytes());
            let offset =
                u32::try_from(bytes.len()).map_err(|_| "vocabulary arena exceeds u32 offsets")?;
            offsets.push(offset);
        }
        Ok(Self { bytes, offsets })
    }

    /// Accept a `.st` arena after checking monotonic offsets and UTF-8 spans.
    fn from_parts(bytes: Vec<u8>, offsets: Vec<u32>, bmp_char_token: &mut [u32]) -> Result<Self> {
        if offsets.len() < 2 || offsets[0] != 0 {
            return Err("invalid .st vocabulary offsets".into());
        }
        let last = *offsets.last().unwrap() as usize;
        if last != bytes.len() {
            return Err("invalid .st vocabulary arena length".into());
        }
        // Validating the concatenation suffices if no offset splits a scalar.
        let text = std::str::from_utf8(&bytes).map_err(|_| "invalid .st vocabulary utf-8")?;
        let mut start = 0;
        for (id, &end) in offsets[1..].iter().enumerate() {
            let end = end as usize;
            let token = bytes.get(start..end).ok_or("invalid .st vocabulary span")?;
            if !text.is_char_boundary(end) {
                return Err("invalid .st vocabulary utf-8".into());
            }
            start = end;
            // At scalar boundaries, the lead byte and span length identify exactly
            // the single-scalar BMP tokens (excluding, e.g., "ab" and "éa").
            let cp = match *token {
                [a] => a as usize,
                [a, b] if a >= 0xc2 => ((a as usize & 0x1f) << 6) | (b as usize & 0x3f),
                [a, b, c] if a >= 0xe0 => {
                    ((a as usize & 0x0f) << 12) | ((b as usize & 0x3f) << 6) | (c as usize & 0x3f)
                }
                _ => continue,
            };
            bmp_char_token[cp] = id as TokenId;
        }
        Ok(Self { bytes, offsets })
    }

    fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    fn get(&self, id: u32) -> Option<&str> {
        let id = id as usize;
        let start = *self.offsets.get(id)? as usize;
        let end = *self.offsets.get(id + 1)? as usize;
        std::str::from_utf8(self.bytes.get(start..end)?).ok()
    }

    /// Returns a token's bytes; construction already validated every span as UTF-8.
    fn get_bytes(&self, id: u32) -> Option<&[u8]> {
        let id = id as usize;
        let start = *self.offsets.get(id)? as usize;
        let end = *self.offsets.get(id + 1)? as usize;
        self.bytes.get(start..end)
    }

    fn bytes_at(&self, id: usize) -> &[u8] {
        let start = self.offsets[id] as usize;
        let end = self.offsets[id + 1] as usize;
        &self.bytes[start..end]
    }

    fn len_at(&self, id: usize) -> usize {
        (self.offsets[id + 1] - self.offsets[id]) as usize
    }
}

/// Open-addressed token-to-id table over arena slices. Slots store the cached
/// hash and id; probes compare arena bytes and never clone keys.
#[derive(Clone)]
struct VocabLookup {
    mask: usize,
    hashes: UncheckedVec<u64>,
    ids: UncheckedVec<u32>,
}

impl VocabLookup {
    /// Build a power-of-two linear-probe table from already-packed spans.
    fn from_arena(arena: &PackedVocabulary) -> Result<Self> {
        if arena.len() == 0 {
            return Err("cannot build VocabLookup with empty vocabulary".into());
        }
        let capacity = arena
            .len()
            .checked_mul(2)
            .and_then(usize::checked_next_power_of_two)
            .ok_or("vocabulary lookup capacity overflow")?;
        let mask = capacity - 1;
        let mut hashes = vec![EMPTY_VOCAB_HASH; capacity];
        let mut ids = vec![0; capacity];
        for id in 0..arena.len() {
            let bytes = arena.bytes_at(id);
            let hash = vocab_hash(bytes);
            let mut idx = vocab_slot(hash, mask);
            loop {
                if hashes[idx] == EMPTY_VOCAB_HASH {
                    hashes[idx] = hash;
                    ids[idx] = id as u32;
                    break;
                }
                if hashes[idx] == hash && arena.bytes_at(ids[idx] as usize) == bytes {
                    return Err("duplicate token text in vocabulary".into());
                }
                idx = (idx + 1) & mask;
            }
        }
        Ok(Self {
            mask,
            hashes: hashes.into(),
            ids: ids.into(),
        })
    }

    /// Scatter persisted occupied slots and prove every probe chain plus hash.
    fn from_cached_slots(
        arena: &PackedVocabulary,
        capacity: u32,
        slots: &[u32],
        stored_hashes: &[u64],
        stored_ids: &[u32],
    ) -> Result<Self> {
        if slots.len() != stored_hashes.len() || stored_hashes.len() != stored_ids.len() {
            return Err("invalid .st vocabulary lookup length".into());
        }
        if slots.len() != arena.len() {
            return Err("invalid .st vocabulary lookup occupancy".into());
        }
        let expected_capacity = arena
            .len()
            .checked_mul(2)
            .and_then(usize::checked_next_power_of_two)
            .ok_or("vocabulary lookup capacity overflow")?;
        if capacity as usize != expected_capacity {
            return Err("invalid .st vocabulary lookup capacity".into());
        }
        let capacity = capacity as usize;
        let mask = capacity - 1;
        let mut hashes = vec![EMPTY_VOCAB_HASH; capacity];
        // Reuse the destination as scratch to check hashes in arena order. With
        // exactly one entry per token, duplicate IDs leave some ID with the empty
        // hash, which cannot match vocab_hash. This also proves full coverage.
        let by_id = &mut hashes[..arena.len()];
        for (&hash, &id) in stored_hashes.iter().zip(stored_ids) {
            *by_id
                .get_mut(id as usize)
                .ok_or("invalid .st vocabulary lookup slot")? = hash;
        }
        let matches = |(id, hash): (usize, &mut u64)| {
            std::mem::replace(hash, EMPTY_VOCAB_HASH) == vocab_hash(arena.bytes_at(id))
        };
        let serial = |by_id: &mut [u64]| by_id.iter_mut().enumerate().all(matches);
        let workers = if by_id.len() >= 16_384 {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(8).min(by_id.len() / 8192))
        } else {
            1
        };
        let valid = if workers > 1 {
            use rayon::prelude::*;
            // A loader may fork after this returns. Never initialize a persistent
            // thread pool here that child processes would inherit without workers.
            rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build_scoped(
                    |thread| thread.run(),
                    |pool| {
                        pool.install(|| {
                            by_id
                                .par_iter_mut()
                                .enumerate()
                                .with_min_len(2048)
                                .all(matches)
                        })
                    },
                )
                .unwrap_or_else(|_| serial(by_id))
        } else {
            serial(by_id)
        };
        if !valid {
            return Err("invalid .st vocabulary lookup slot".into());
        }

        let mut ids = vec![0u32; capacity];
        for ((&slot, &hash), &id) in slots.iter().zip(stored_hashes).zip(stored_ids) {
            let index = slot as usize;
            if index >= capacity || hashes[index] != EMPTY_VOCAB_HASH {
                return Err("invalid .st vocabulary lookup slot".into());
            }
            hashes[index] = hash;
            ids[index] = id;
        }

        let first_empty = hashes
            .iter()
            .position(|&hash| hash == EMPTY_VOCAB_HASH)
            .ok_or("vocabulary lookup has no empty slot")?;
        let mut cluster_start = 1;
        for step in 1..capacity {
            let hash = hashes[(first_empty + step) & mask];
            if hash == EMPTY_VOCAB_HASH {
                cluster_start = step + 1;
                continue;
            }
            let home = vocab_slot(hash, mask);
            let relative_home = home.wrapping_add(capacity).wrapping_sub(first_empty) & mask;
            if relative_home < cluster_start || relative_home > step {
                return Err("invalid .st vocabulary lookup probe chain".into());
            }
        }

        Ok(Self {
            mask,
            hashes: hashes.into(),
            ids: ids.into(),
        })
    }

    fn get(&self, arena: &PackedVocabulary, query: &[u8]) -> Option<u32> {
        if self.hashes.is_empty() {
            return None;
        }
        let hash = vocab_hash(query);
        let mut idx = vocab_slot(hash, self.mask);
        loop {
            // SAFETY: constructors validate equal power-of-two lengths; every probe is masked.
            let slot_hash = unsafe { *self.hashes.get_unchecked(idx) };
            if slot_hash == EMPTY_VOCAB_HASH {
                return None;
            }
            if slot_hash == hash {
                let id = unsafe { *self.ids.get_unchecked(idx) };
                if arena.bytes_at(id as usize) == query {
                    return Some(id);
                }
            }
            idx = (idx + 1) & self.mask;
        }
    }
}

#[derive(Default)]
struct FxStrHasher(u64);

impl std::hash::Hasher for FxStrHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.0 = fx_hash_bytes(bytes, self.0);
    }
}

type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxStrHasher>>;

const PROBED_CACHE_BITS: usize = 18;
const PROBED_CACHE_SIZE: usize = 1 << PROBED_CACHE_BITS;
const EMPTY_SHORT_KEY: u128 = 0;
const DIRECT_CACHE_BITS: u32 = 17;
const DIRECT_CACHE_SIZE: usize = 1 << DIRECT_CACHE_BITS;
const PARALLEL_DIRECT_CACHE_BITS: u32 = 19;
const PARALLEL_DIRECT_CACHE_SIZE: usize = 1 << PARALLEL_DIRECT_CACHE_BITS;
const FUSED_PIECE_BATCH: usize = 256;
const FUSED_PIECE_CAPACITY: usize = FUSED_PIECE_BATCH + 64;

#[inline(always)]
fn pack_short_key(key: &str) -> Option<u128> {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 15 {
        return None;
    }
    let mut packed = (bytes.len() as u128) << 120;
    for (shift, &byte) in bytes.iter().enumerate() {
        packed |= (byte as u128) << (shift * 8);
    }
    Some(packed)
}

#[inline(always)]
const fn short_key_masks(len: usize) -> (u64, u64) {
    let bits = (len * 8) as u32;
    let low = if len < 8 {
        u64::MAX >> (64u32.wrapping_sub(bits) & 63)
    } else {
        u64::MAX
    };
    let high = if len > 8 {
        u64::MAX >> (128u32.wrapping_sub(bits) & 63)
    } else {
        0
    };
    (low, high)
}

#[inline(always)]
fn pack_short_range(input: &str, start: usize, end: usize) -> u128 {
    let len = end - start;
    debug_assert_ne!(len, 0);
    if len > 15 {
        return EMPTY_SHORT_KEY;
    }
    if start + 16 <= input.len() {
        return unsafe { pack_short_range_inbounds(input, start, len) };
    }
    pack_short_range_tail(input, start, end)
}

// Pack a short range after its caller proves sixteen readable bytes at `start`.
#[inline(always)]
unsafe fn pack_short_range_inbounds(input: &str, start: usize, len: usize) -> u128 {
    debug_assert!((1..=15).contains(&len));
    debug_assert!(start + 16 <= input.len());
    #[cfg(target_arch = "aarch64")]
    unsafe {
        use core::arch::aarch64::*;

        const LANES: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let raw = vld1q_u8(input.as_ptr().add(start));
        let live = vcltq_u8(vld1q_u8(LANES.as_ptr()), vdupq_n_u8(len as u8));
        let packed = vsetq_lane_u8::<15>(len as u8, vandq_u8(raw, live));
        let words = vreinterpretq_u64_u8(packed);
        let low = vgetq_lane_u64::<0>(words);
        let high = vgetq_lane_u64::<1>(words);
        (low as u128) | (high as u128) << 64
    }
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use core::arch::x86_64::*;

        const LANES: [i8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let raw = _mm_loadu_si128(input.as_ptr().add(start).cast());
        let indices = _mm_loadu_si128(LANES.as_ptr().cast());
        let live = _mm_cmpgt_epi8(_mm_set1_epi8(len as i8), indices);
        let tag = _mm_slli_si128::<15>(_mm_cvtsi64_si128(len as i64));
        let packed = _mm_or_si128(_mm_and_si128(raw, live), tag);
        let low = _mm_cvtsi128_si64(packed) as u64;
        let high = _mm_cvtsi128_si64(_mm_srli_si128::<8>(packed)) as u64;
        (low as u128) | (high as u128) << 64
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        let word = unsafe { (input.as_ptr().add(start) as *const u128).read_unaligned() };
        let (low_mask, high_mask) = short_key_masks(len);
        let low = (word as u64) & low_mask;
        let high = ((word >> 64) as u64) & high_mask;
        (low as u128) | (high as u128) << 64 | (len as u128) << 120
    }
}

#[cold]
#[inline(never)]
fn pack_short_range_tail(input: &str, start: usize, end: usize) -> u128 {
    let len = end - start;
    if input.len() >= 16 {
        let window_start = input.len() - 16;
        let word = unsafe { (input.as_ptr().add(window_start) as *const u128).read_unaligned() };
        let shift = (start - window_start) * 8;
        let word = word >> shift;
        let (low_mask, high_mask) = short_key_masks(len);
        let low = (word as u64) & low_mask;
        let high = ((word >> 64) as u64) & high_mask;
        return (low as u128) | (high as u128) << 64 | (len as u128) << 120;
    }
    pack_short_key(&input[start..end]).unwrap_or(EMPTY_SHORT_KEY)
}

#[inline(always)]
fn packed_key_hash(key: u128) -> u64 {
    #[cfg(all(target_arch = "aarch64", target_feature = "crc"))]
    {
        use core::arch::aarch64::__crc32d;

        let crc = unsafe { __crc32d(__crc32d(0, key as u64), (key >> 64) as u64) };
        crc as u64
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "crc")))]
    {
        let low = key as u64;
        let high = (key >> 64) as u64;
        let mut hash = (low ^ high.rotate_right(25)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        hash ^= hash >> 32;
        hash
    }
}

#[inline(always)]
fn direct_cache_index(key: u128, mask: usize) -> usize {
    packed_key_hash(key) as usize & mask
}

#[inline(always)]
fn probed_cache_index(key: u128) -> usize {
    packed_key_hash(key) as usize & (PROBED_CACHE_SIZE - 1)
}

// Level 1 (fastest): direct-mapped — the key hashes to exactly one slot with no
// probing and no eviction policy. a colliding insert overwrites the value.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct DirectCacheSlot {
    key: [u64; 2],
    packed_head_value: u64,
    tail_value: u64,
}

const _: () = assert!(std::mem::size_of::<DirectCacheSlot>() == 32);

// SAFETY: plain integers; the zero key is EMPTY_SHORT_KEY, which no lookup matches.
unsafe impl Zeroable for DirectCacheSlot {}

#[inline(always)]
fn append_direct_value(out: &mut Vec<u32>, packed_head_value: u64, tail_value: u64) {
    let len = (packed_head_value as u8) as usize;
    debug_assert!(out.capacity() - out.len() >= 4);
    debug_assert!(len <= 4);
    let ids =
        ((packed_head_value >> 8) & 0x00ff_ffff) | (packed_head_value & 0xffff_ffff_0000_0000);
    let start = out.len();
    unsafe {
        (out.as_mut_ptr().add(start) as *mut u64).write_unaligned(ids);
        (out.as_mut_ptr().add(start + 2) as *mut u64).write_unaligned(tail_value);
        out.set_len(start + len);
    }
}

#[inline(always)]
fn append_inline_value(out: &mut Vec<u32>, ids: &[u32; 2], len: usize) {
    debug_assert!(len <= 2 && out.capacity() - out.len() >= 2);
    let start = out.len();
    unsafe {
        std::ptr::copy_nonoverlapping(ids.as_ptr(), out.as_mut_ptr().add(start), 2);
        out.set_len(start + len);
    }
}

// Level 2: open-addressed with linear probing, so a lookup may walk several slots.
// Catches results displaced from or too wide for the direct cache. Up to two IDs
// live inline; longer results spill into the ID pool.
#[derive(Clone, Copy)]
#[repr(C)]
struct ProbedCacheSlot {
    key: [u64; 2],
    value: u64,
}

const _: () = assert!(std::mem::size_of::<ProbedCacheSlot>() == 24);

// SAFETY: plain integers; the zero key marks a vacant slot.
unsafe impl Zeroable for ProbedCacheSlot {}

const PROBED_CACHE_MAX_LOAD: usize = PROBED_CACHE_SIZE * 3 / 4;
const PROBED_CACHE_MAX_POOL: usize = 64 * 1024 * 1024;

// No model has this ID (see next_bpe_id), so a cache carrying it has never been bound.
const UNBOUND_BPE_ID: usize = 0;

struct FlatCache {
    bpe_id: usize,
    // Level 1: direct-mapped, no probing; answers nearly every lookup in one slot read.
    direct_cache: HugePageBuf<DirectCacheSlot>,
    direct_mask: usize,
    // Level 2: linear probing; cleared wholesale at 3/4 load rather than tracking recency.
    probed_cache: HugePageBuf<ProbedCacheSlot>,
    // Spill space for probed results longer than two IDs, referenced as (offset, len).
    pool: UncheckedVec<u32>,
    // Level 3 (slowest local tier): ordinary hash map for pieces over 15 bytes.
    long_map: FxHashMap<Box<str>, (u32, u16)>,
    count: usize,
}

impl FlatCache {
    fn new() -> Self {
        Self::with_direct_size(DIRECT_CACHE_SIZE)
    }

    fn new_parallel() -> Self {
        Self::with_direct_size(PARALLEL_DIRECT_CACHE_SIZE)
    }

    fn with_direct_size(direct_size: usize) -> Self {
        debug_assert!(direct_size.is_power_of_two());
        // Zeroed tables are empty tables, and stay untouched until a lookup or insert reaches them.
        Self {
            bpe_id: UNBOUND_BPE_ID,
            direct_cache: HugePageBuf::zeroed(direct_size),
            direct_mask: direct_size - 1,
            probed_cache: HugePageBuf::zeroed(PROBED_CACHE_SIZE),
            pool: Vec::with_capacity(256 * 1024).into(),
            long_map: FxHashMap::default(),
            count: 0,
        }
    }

    #[inline(always)]
    fn direct_index(&self, key: u128) -> usize {
        direct_cache_index(key, self.direct_mask)
    }

    // Hands the cache to another model. Only models insert, and only after binding, so a
    // never-bound cache is still its empty zeroed allocation and skips the clearing pass.
    fn bind(&mut self, bpe_id: usize) {
        if std::mem::replace(&mut self.bpe_id, bpe_id) == UNBOUND_BPE_ID {
            debug_assert!(self.count == 0 && self.pool.is_empty() && self.long_map.is_empty());
            return;
        }
        self.clear();
    }

    fn clear(&mut self) {
        self.direct_cache.fill(DirectCacheSlot::default());
        self.clear_probed();
    }

    fn clear_probed(&mut self) {
        for slot in self.probed_cache.iter_mut() {
            slot.key = [0; 2];
        }
        self.pool.clear();
        self.long_map.clear();
        self.count = 0;
    }

    #[inline(always)]
    fn prefetch_direct<T>(&self, slot: *const T) {
        #[cfg(target_arch = "aarch64")]
        unsafe {
            core::arch::asm!(
                "prfm pldl1keep, [{ptr}]",
                ptr = in(reg) slot,
                options(readonly, nostack, preserves_flags)
            );
        }
        #[cfg(target_arch = "x86_64")]
        unsafe {
            use core::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};

            _mm_prefetch(slot.cast(), _MM_HINT_T0);
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        let _ = slot;
    }

    #[inline(always)]
    fn get(&mut self, key: &str, out: &mut Vec<u32>) -> bool {
        let packed = pack_short_key(key).unwrap_or(EMPTY_SHORT_KEY);
        out.reserve(4);
        self.get_piece(key, packed, out)
    }

    #[inline(always)]
    fn get_piece(&mut self, key: &str, packed: u128, out: &mut Vec<u32>) -> bool {
        if packed != EMPTY_SHORT_KEY {
            return self.get_packed(packed, out);
        }
        let Some(&(offset, len)) = self.long_map.get(key) else {
            return false;
        };
        let start = offset as usize;
        out.extend_from_slice(unsafe { self.pool.get_unchecked(start..start + len as usize) });
        true
    }

    #[inline(always)]
    fn get_packed(&mut self, packed: u128, out: &mut Vec<u32>) -> bool {
        self.get_direct_packed(packed, out) || self.get_packed_probed(packed, out)
    }

    #[inline(always)]
    fn get_direct_packed(&self, packed: u128, out: &mut Vec<u32>) -> bool {
        let Some((packed_head_value, tail_value)) = self.direct_packed_value(packed) else {
            return false;
        };
        append_direct_value(out, packed_head_value, tail_value);
        true
    }

    #[inline(always)]
    fn direct_packed_value(&self, packed: u128) -> Option<(u64, u64)> {
        if packed == EMPTY_SHORT_KEY {
            return None;
        }
        let index = self.direct_index(packed);
        let slot = unsafe { self.direct_cache.as_ptr().add(index) };
        let key = [packed as u64, (packed >> 64) as u64];
        let (packed_head_value, tail_value, found) = self.direct_packed_value_at(key, slot);
        found.then_some((packed_head_value, tail_value))
    }

    #[inline(always)]
    fn direct_packed_value_at(
        &self,
        key: [u64; 2],
        slot: *const DirectCacheSlot,
    ) -> (u64, u64, bool) {
        debug_assert_ne!(key, [0; 2]);
        let slot = unsafe { &*slot };
        (slot.packed_head_value, slot.tail_value, slot.key == key)
    }

    #[inline(always)]
    fn get_packed_probed(&mut self, packed: u128, out: &mut Vec<u32>) -> bool {
        let mut idx = probed_cache_index(packed);
        let key = [packed as u64, (packed >> 64) as u64];
        loop {
            let slot = unsafe { *self.probed_cache.get_unchecked(idx) };
            if slot.key == key {
                let output_start = out.len();
                let tag = (slot.value & 3) as usize;
                let len = if tag <= 2 {
                    // Tags 0..=2 store the length and two non-overlapping 31-bit IDs.
                    let ids = [
                        ((slot.value >> 2) & 0x7fff_ffff) as u32,
                        (slot.value >> 33) as u32,
                    ];
                    append_inline_value(out, &ids, tag);
                    tag
                } else {
                    let len = (slot.value >> 2) as u16 as usize;
                    let start = (slot.value >> 18) as usize;
                    let end = start + len;
                    // The pooled tag is published only after this exact range is appended.
                    out.extend_from_slice(unsafe { self.pool.get_unchecked(start..end) });
                    len
                };
                if len <= 4 {
                    self.insert_direct(packed, &out[output_start..]);
                }
                return true;
            }
            if slot.key == [0; 2] {
                return false;
            }
            idx = (idx + 1) & (PROBED_CACHE_SIZE - 1);
        }
    }

    #[inline(always)]
    fn insert(&mut self, key: &str, ids: &[u32]) {
        let packed = pack_short_key(key).unwrap_or(EMPTY_SHORT_KEY);
        self.insert_piece(key, packed, ids);
    }

    #[inline(always)]
    fn insert_piece(&mut self, key: &str, packed: u128, ids: &[u32]) {
        if packed != EMPTY_SHORT_KEY {
            self.insert_packed(packed, ids);
            return;
        }
        if self.pool.len() >= PROBED_CACHE_MAX_POOL {
            return;
        }
        let Ok(offset) = u32::try_from(self.pool.len()) else {
            return;
        };
        let Ok(len) = u16::try_from(ids.len()) else {
            return;
        };
        self.pool.extend_from_slice(ids);
        self.long_map.insert(key.into(), (offset, len));
    }

    #[inline(always)]
    fn insert_packed(&mut self, packed: u128, ids: &[u32]) {
        if self.insert_packed_probed(packed, ids) {
            self.insert_direct(packed, ids);
        }
    }

    fn insert_packed_probed(&mut self, packed: u128, ids: &[u32]) -> bool {
        if packed == EMPTY_SHORT_KEY {
            return false;
        }
        let Ok(len) = u16::try_from(ids.len()) else {
            return false;
        };
        if self.count >= PROBED_CACHE_MAX_LOAD || self.pool.len() >= PROBED_CACHE_MAX_POOL {
            self.clear_probed();
        }
        let mut idx = probed_cache_index(packed);
        let key = [packed as u64, (packed >> 64) as u64];
        loop {
            let slot = unsafe { *self.probed_cache.get_unchecked(idx) };
            if slot.key == [0; 2] {
                let Some(value) = self.store_value(ids, len) else {
                    return false;
                };
                self.count += 1;
                let slot = unsafe { self.probed_cache.get_unchecked_mut(idx) };
                slot.key = key;
                slot.value = value;
                return true;
            }
            if slot.key == key {
                let Some(value) = self.store_value(ids, len) else {
                    return false;
                };
                let slot = unsafe { self.probed_cache.get_unchecked_mut(idx) };
                slot.value = value;
                return true;
            }
            idx = (idx + 1) & (PROBED_CACHE_SIZE - 1);
        }
    }

    #[inline(always)]
    fn store_value(&mut self, ids: &[u32], len: u16) -> Option<u64> {
        let first = ids.first().copied().unwrap_or(0);
        let second = ids.get(1).copied().unwrap_or(0);
        if len <= 2 && (first | second) < 1 << 31 {
            return Some(len as u64 | (first as u64) << 2 | (second as u64) << 33);
        }
        // Tag 3 stores a u16 length and u32 pool offset; unrepresentable offsets must skip caching.
        let offset = u32::try_from(self.pool.len()).ok()?;
        self.pool.extend_from_slice(ids);
        Some(3 | (len as u64) << 2 | (offset as u64) << 18)
    }

    #[inline(always)]
    fn insert_direct(&mut self, key: u128, ids: &[u32]) {
        if !(1..=4).contains(&ids.len()) || ids[0] >= 1 << 24 {
            return;
        }
        let second = ids.get(1).copied().unwrap_or(0);
        let third = ids.get(2).copied().unwrap_or(0);
        let fourth = ids.get(3).copied().unwrap_or(0);
        let packed_head_value = ids.len() as u64 | (ids[0] as u64) << 8 | (second as u64) << 32;
        let tail_value = third as u64 | (fourth as u64) << 32;
        let slot = DirectCacheSlot {
            key: [key as u64, (key >> 64) as u64],
            packed_head_value,
            tail_value,
        };
        let index = self.direct_index(key);
        // SAFETY: direct_index masks into the fixed power-of-two direct cache.
        unsafe { *self.direct_cache.get_unchecked_mut(index) = slot };
    }
}

thread_local! {
    static TL_BPE_CACHE: RefCell<FlatCache> = RefCell::new(FlatCache::new());
    static TL_FUSED_CACHE: RefCell<FlatCache> = RefCell::new(FlatCache::new());
    static TL_FUSED_PARALLEL_CACHE: RefCell<FlatCache> = RefCell::new(FlatCache::new_parallel());
}

#[derive(Clone, Copy)]
struct FusedPiece {
    slot: *const DirectCacheSlot,
    key: [u64; 2],
}

const _: () = assert!(std::mem::size_of::<FusedPiece>() == 24);

/// One normalizer step that rewrites a single ASCII byte as one character, such as
/// SentencePiece's `Replace(" " -> "▁")`. Every other character is left unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CharReplace {
    pub(crate) from: u8,
    pub(crate) to: char,
}

/// How a stream turns a raw piece into model text when its cache lookup misses.
#[derive(Clone, Copy)]
pub(crate) enum PieceText {
    /// GPT-2 ByteLevel: every raw byte becomes one byte-level character.
    ByteLevel,
    /// Character-level BPE over the raw piece after an optional [`CharReplace`].
    Replaced(Option<CharReplace>),
}

// Batches scanner pieces to prefetch direct-cache slots before probing them; queued keys own the input bytes.
pub(crate) struct EncodeStream<'a> {
    model: &'a Bpe,
    cache: &'a mut FlatCache,
    out: &'a mut Vec<u32>,
    text: PieceText,
    error: Option<String>,
    // Only the prefix before `pending_len` is initialized and read.
    pending: &'a mut [MaybeUninit<FusedPiece>; FUSED_PIECE_CAPACITY],
    pending_len: usize,
}

impl EncodeStream<'_> {
    #[inline(always)]
    pub(crate) fn push_id(&mut self, id: u32) {
        self.flush();
        if self.error.is_none() {
            self.out.push(id);
        }
    }

    #[inline(always)]
    pub(crate) fn flush_pending(&mut self) {
        self.flush();
    }

    #[inline(always)]
    pub(crate) fn output_len(&mut self) -> std::result::Result<usize, crate::Error> {
        self.flush_pending();
        self.error
            .take()
            .map_or(Ok(self.out.len()), |error| Err(crate::Error::Model(error)))
    }

    #[inline(always)]
    pub(crate) unsafe fn push(&mut self, input: &str, start: usize, end: usize) {
        if self.pending_len >= FUSED_PIECE_BATCH {
            self.flush();
            if self.error.is_some() {
                return;
            }
        }
        let len = end - start;
        if len > 15 {
            self.push_long(input, start, end);
            return;
        }
        let direct_cache = self.cache.direct_cache.as_ptr();
        let pending = unsafe {
            self.pending
                .as_mut_ptr()
                .add(self.pending_len)
                .cast::<FusedPiece>()
        };
        unsafe { self.push_short::<false>(input, start, end, direct_cache, pending) };
        self.pending_len += 1;
    }

    #[inline(always)]
    unsafe fn push_short<const INBOUNDS: bool>(
        &mut self,
        input: &str,
        start: usize,
        end: usize,
        direct_cache: *const DirectCacheSlot,
        pending: *mut FusedPiece,
    ) {
        let len = end - start;
        debug_assert!(len <= 15);
        let packed = if INBOUNDS {
            unsafe { pack_short_range_inbounds(input, start, len) }
        } else {
            pack_short_range(input, start, end)
        };
        let index = self.cache.direct_index(packed);
        // The fixed-size direct-cache allocation stays live for this stream.
        let slot = unsafe { direct_cache.add(index) };
        unsafe {
            pending.write(FusedPiece {
                slot,
                key: [packed as u64, (packed >> 64) as u64],
            })
        };
        self.cache.prefetch_direct(slot);
    }

    #[cold]
    #[inline(never)]
    fn push_long(&mut self, input: &str, start: usize, end: usize) {
        self.flush();
        if self.error.is_none()
            && let Err(current) = self.model.append_stream_miss(
                self.text,
                self.cache,
                input,
                start..end,
                EMPTY_SHORT_KEY,
                self.out,
            )
        {
            self.error = Some(current);
        }
    }

    #[inline(never)]
    fn flush(&mut self) {
        let count = std::mem::take(&mut self.pending_len);
        if count == 0 || self.error.is_some() {
            return;
        }
        let out = &mut *self.out;
        out.reserve(4 * count);
        let mut destination = unsafe { out.as_mut_ptr().add(out.len()) };
        let pending = unsafe {
            std::slice::from_raw_parts(self.pending.as_ptr().cast::<FusedPiece>(), count)
        };
        for (index, &piece) in pending.iter().enumerate() {
            let (packed_head_value, tail_value, found) =
                self.cache.direct_packed_value_at(piece.key, piece.slot);
            let ids = ((packed_head_value >> 8) & 0x00ff_ffff)
                | (packed_head_value & 0xffff_ffff_0000_0000);
            // SAFETY: initial/miss reserves leave four writable lanes per piece; miss stores remain past the cursor.
            unsafe {
                (destination as *mut u64).write_unaligned(ids);
                (destination.add(2) as *mut u64).write_unaligned(tail_value);
                destination = destination.add(if found {
                    packed_head_value as u8 as usize
                } else {
                    0
                });
            }
            if found {
                continue;
            }

            unsafe { out.set_len(destination.offset_from(out.as_ptr()) as usize) };
            let packed = piece.key[0] as u128 | (piece.key[1] as u128) << 64;
            let result = if self.cache.get_packed_probed(packed, out) {
                Ok(())
            } else {
                let bytes = packed.to_le_bytes();
                let len = (piece.key[1] >> 56) as usize;
                // SAFETY: the packed key came from one exact UTF-8 scanner range.
                let input = unsafe { std::str::from_utf8_unchecked(&bytes[..len]) };
                self.model
                    .append_stream_miss(self.text, self.cache, input, 0..len, packed, out)
            };
            if let Err(current) = result {
                self.error = Some(current);
                return;
            }
            out.reserve(4 * (count - index - 1));
            destination = unsafe { out.as_mut_ptr().add(out.len()) };
        }
        unsafe { out.set_len(destination.offset_from(out.as_ptr()) as usize) };
    }
}

impl FusedPieceSink for EncodeStream<'_> {
    #[inline(always)]
    unsafe fn push_piece(&mut self, input: &str, start: usize, end: usize) {
        unsafe { self.push(input, start, end) };
    }

    #[inline(always)]
    unsafe fn push_mask(&mut self, input: &str, mask_base: usize, start: &mut usize, mask: u64) {
        let inbounds = input.len().saturating_sub(mask_base) >= 78;
        let first_end = mask_base + mask.trailing_zeros() as usize;
        // Smearing boundaries by 1..=15 bits proves every internal gap fits a short key.
        let mut nearby = mask << 1;
        nearby |= nearby << 1;
        nearby |= nearby << 2;
        nearby |= nearby << 4;
        nearby |= nearby << 7;
        let all_short = first_end - *start <= 15 && mask & (mask - 1) & !nearby == 0;
        if all_short && inbounds {
            unsafe { self.push_mask_ranges::<true, true>(input, mask_base, start, mask) };
        } else if all_short {
            unsafe { self.push_mask_ranges::<false, true>(input, mask_base, start, mask) };
        } else if inbounds {
            unsafe { self.push_mask_ranges::<true, false>(input, mask_base, start, mask) };
        } else {
            unsafe { self.push_mask_ranges::<false, false>(input, mask_base, start, mask) };
        }
    }
}

impl EncodeStream<'_> {
    #[inline(always)]
    unsafe fn push_mask_ranges<const INBOUNDS: bool, const ALL_SHORT: bool>(
        &mut self,
        input: &str,
        mask_base: usize,
        start: &mut usize,
        mut mask: u64,
    ) {
        // One u64 mask adds at most 64 ranges, which fit in the batch's slack.
        if self.pending_len >= FUSED_PIECE_BATCH {
            self.flush();
        }
        // Misses never resize the fixed-size direct-cache allocation.
        let direct_cache = self.cache.direct_cache.as_ptr();
        let pending_base = self.pending.as_mut_ptr().cast::<FusedPiece>();
        let mut pending = unsafe { pending_base.add(self.pending_len) };
        while mask != 0 {
            let end = mask_base + mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if !ALL_SHORT && end - *start > 15 {
                self.pending_len = unsafe { pending.offset_from(pending_base) as usize };
                self.push_long(input, *start, end);
                pending = pending_base;
            } else {
                unsafe { self.push_short::<INBOUNDS>(input, *start, end, direct_cache, pending) };
                pending = unsafe { pending.add(1) };
            }
            *start = end;
        }
        self.pending_len = unsafe { pending.offset_from(pending_base) as usize };
    }
}

const CACHE_SHARDS: usize = 64;
const CROSS_THREAD_MAX_PER_SHARD: usize = 16 * 1024;

// Level 4 (slowest, but process-wide): the only tier shared between threads. A piece
// computed anywhere is published here so other threads skip the merge loop; probed
// only after every thread-local tier misses. Sharded 64 ways to spread lock traffic.
struct CrossThreadCache {
    shards: UncheckedVec<Mutex<FxHashMap<String, Vec<u32>>>>,
}

impl CrossThreadCache {
    fn new() -> Self {
        Self {
            shards: (0..CACHE_SHARDS)
                .map(|_| Mutex::new(FxHashMap::default()))
                .collect::<Vec<_>>()
                .into(),
        }
    }

    #[inline]
    fn shard_index(key: &str) -> usize {
        let bytes = key.as_bytes();
        let mut h: u64 = bytes.len() as u64;
        for &b in &bytes[..bytes.len().min(8)] {
            h = h.wrapping_add(b as u64).wrapping_mul(0x9E3779B97F4A7C15);
        }
        h as usize & (CACHE_SHARDS - 1)
    }

    #[inline]
    fn get_into(&self, key: &str, out: &mut Vec<u32>) -> bool {
        // SAFETY: shard_index masks into the CACHE_SHARDS entries allocated by new().
        let shard = unsafe { self.shards.get_unchecked(Self::shard_index(key)) }
            .lock()
            .unwrap();
        if let Some(ids) = shard.get(key) {
            out.extend_from_slice(ids);
            true
        } else {
            false
        }
    }

    fn insert(&self, key: String, value: Vec<u32>) {
        // SAFETY: shard_index masks into the CACHE_SHARDS entries allocated by new().
        let mut shard = unsafe { self.shards.get_unchecked(Self::shard_index(&key)) }
            .lock()
            .unwrap();
        if shard.len() >= CROSS_THREAD_MAX_PER_SHARD {
            shard.clear();
        }
        shard.insert(key, value);
    }
}

#[derive(Deserialize)]
struct RawBpe {
    #[serde(rename = "type", default, deserialize_with = "deserialize_present")]
    model_type: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present")]
    vocab: Option<Vocab>,
    #[serde(default, deserialize_with = "deserialize_present")]
    merges: Option<Vec<Value>>,
    #[serde(default)]
    byte_fallback: bool,
    #[serde(default)]
    ignore_merges: bool,
}

// Distinguish an omitted optional JSON field from a present invalid `null` value.
fn deserialize_present<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Clone, Encode, Decode, PartialEq)]
struct ExactTokenTrie {
    nodes: Vec<ExactTokenTrieNode>,
    incoming_bytes: Vec<u8>,
}

#[derive(Clone, Encode, Decode, PartialEq)]
struct ExactTokenTrieNode {
    first_child: u32,
    edge_count: u16,
    token: TokenId,
}

#[derive(Clone, PartialEq)]
enum ExactTokenMatcher {
    Direct(Vec<bool>),
    Trie(ExactTokenTrie),
}

static BPE_ID_COUNTER: AtomicUsize = AtomicUsize::new(1);

impl ExactTokenTrie {
    fn validate_with<'a>(
        self,
        vocab_size: usize,
        is_orphan: &[bool],
        token_bytes: impl Fn(usize) -> &'a [u8],
    ) -> Result<Self> {
        if self.nodes.is_empty()
            || vocab_size == 0
            || vocab_size != is_orphan.len()
            || self.nodes[0].token != INVALID_TOKEN
        {
            return Err("invalid .st exact-token trie root".into());
        }

        if self.incoming_bytes.len() != self.nodes.len() - 1 {
            return Err("exact-token trie incoming-byte count is invalid".into());
        }

        let mut parent_counts = vec![0u8; self.nodes.len()];
        for (node_index, node) in self.nodes.iter().enumerate() {
            if node.edge_count == 0 {
                if node.first_child != 0 {
                    return Err("leaf exact-token trie node has a child range".into());
                }
                continue;
            }
            let first = node.first_child as usize;
            let end = first
                .checked_add(node.edge_count as usize)
                .ok_or("exact-token trie child range overflow")?;
            if first == 0 || first <= node_index || end > self.nodes.len() {
                return Err("exact-token trie has an invalid child range".into());
            }
            let bytes = self
                .incoming_bytes
                .get(first - 1..end - 1)
                .ok_or("exact-token trie child bytes are out of bounds")?;
            if bytes.windows(2).any(|pair| pair[0] >= pair[1]) {
                return Err("exact-token trie child bytes are not strictly ordered".into());
            }
            for parent_count in &mut parent_counts[first..end] {
                *parent_count = parent_count
                    .checked_add(1)
                    .ok_or("exact-token trie node has multiple parents")?;
            }
        }
        if parent_counts[0] != 0 || parent_counts[1..].iter().any(|&count| count != 1) {
            return Err("exact-token trie is not one rooted tree".into());
        }

        enum Visit {
            Enter(u32),
            Exit(bool),
        }

        let mut seen_tokens = vec![false; vocab_size];
        let mut path = Vec::new();
        let mut visits = vec![Visit::Enter(0)];
        while let Some(visit) = visits.pop() {
            match visit {
                Visit::Enter(node) => {
                    let node_index = node as usize;
                    let pushed = node_index != 0;
                    if pushed {
                        path.push(self.incoming_bytes[node_index - 1]);
                    }
                    let node = &self.nodes[node_index];
                    if node.token != INVALID_TOKEN {
                        let token = node.token as usize;
                        if token >= vocab_size
                            || is_orphan[token]
                            || seen_tokens[token]
                            || token_bytes(token) != path
                        {
                            return Err(
                                "exact-token trie terminal does not match vocabulary".into()
                            );
                        }
                        seen_tokens[token] = true;
                    }

                    visits.push(Visit::Exit(pushed));
                    let first = node.first_child as usize;
                    let end = first + node.edge_count as usize;
                    for child in (first..end).rev() {
                        visits.push(Visit::Enter(child as u32));
                    }
                }
                Visit::Exit(pushed) => {
                    if pushed {
                        path.pop();
                    }
                }
            }
        }
        if seen_tokens
            .iter()
            .zip(is_orphan)
            .any(|(&seen, &orphan)| seen == orphan)
        {
            return Err("exact-token trie does not cover canonical vocabulary".into());
        }
        Ok(self)
    }

    fn next_match(&self, input: &str) -> Option<TokenId> {
        let mut node = 0usize;
        let mut matched = None;
        for &byte in input.as_bytes() {
            let current = &self.nodes[node];
            let first = current.first_child as usize;
            let end = first + current.edge_count as usize;
            if current.edge_count == 0 {
                break;
            }
            let child_offset = if current.edge_count <= 4 {
                self.incoming_bytes[first - 1..end - 1]
                    .iter()
                    .position(|&candidate| candidate == byte)
            } else {
                self.incoming_bytes[first - 1..end - 1]
                    .binary_search(&byte)
                    .ok()
            };
            let Some(child_offset) = child_offset else {
                break;
            };
            node = first + child_offset;
            let token = self.nodes[node].token;
            if token != INVALID_TOKEN {
                matched = Some(token);
            }
        }
        matched
    }
}

impl ExactTokenMatcher {
    // Return a legal match; the caller still proves that it covers the whole input.
    fn next_match(
        &self,
        input: &str,
        lookup: &VocabLookup,
        arena: &PackedVocabulary,
    ) -> Option<TokenId> {
        match self {
            Self::Direct(is_orphan) => {
                let token = lookup.get(arena, input.as_bytes())?;
                (!is_orphan[token as usize]).then_some(token)
            }
            Self::Trie(trie) => trie.next_match(input),
        }
    }
}

#[inline]
fn next_bpe_id() -> usize {
    let id = BPE_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    if id == 0 {
        BPE_ID_COUNTER.fetch_add(1, Ordering::Relaxed)
    } else {
        id
    }
}

// `key = (rank << 32) | pos`; the scratch candidate array validates stale entries and supplies `new_id`.
#[derive(Clone, Copy, Eq)]
#[repr(C)]
struct MergeEntry {
    key: u64,
}

impl MergeEntry {
    #[inline(always)]
    fn new(rank: u32, pos: u32) -> Self {
        Self {
            key: (rank as u64) << 32 | pos as u64,
        }
    }

    #[inline(always)]
    fn pos(&self) -> u32 {
        self.key as u32
    }

    #[inline(always)]
    fn rank(&self) -> u32 {
        (self.key >> 32) as u32
    }
}

impl PartialEq for MergeEntry {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Ord for MergeEntry {
    #[inline(always)]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key.cmp(&other.key)
    }
}

impl PartialOrd for MergeEntry {
    #[inline(always)]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Copy)]
struct MergeSymbol {
    c: u32,
    prev: i32,
    next: i32,
}

#[derive(Default)]
struct MergeScratch {
    symbols: UncheckedVec<MergeSymbol>,
    // Packed `(rank << 32) | new_id` for each symbol's current outgoing pair, or `NO_MERGE_CANDIDATE`.
    merge_candidates: UncheckedVec<u64>,
    heap: BinaryHeap<Reverse<MergeEntry>>,
    heap_buf: Vec<Reverse<MergeEntry>>,
}

#[derive(Default)]
struct EncodedMergeScratch {
    symbols: UncheckedVec<MergeSymbol>,
    // Packed `(rank << 32) | new_id` for each symbol's current outgoing pair, or `NO_MERGE_CANDIDATE`.
    merge_candidates: UncheckedVec<u64>,
    heap: QuaternaryHeap<Reverse<MergeEntry>>,
}

impl EncodedMergeScratch {
    #[inline(always)]
    fn push_encoded_symbol(&mut self, token: TokenId) {
        let index = self.symbols.len() as i32;
        if let Some(previous) = self.symbols.last_mut() {
            previous.next = index;
        }
        self.symbols.push(MergeSymbol {
            c: token,
            prev: index - 1,
            next: -1,
        });
    }
}

macro_rules! run_merge_loop_body {
    ($bpe:ident, $scratch:ident, $out:ident) => {{
        let symbols = &mut $scratch.symbols;
        let candidates = &mut $scratch.merge_candidates;
        let heap = &mut $scratch.heap;
        debug_assert_eq!(symbols.len(), candidates.len());

        // SAFETY: heap positions and nonnegative links originate in this fixed-length symbol
        // vector (`symbols.len() == candidates.len()`); merges only relink existing positions.
        while let Some(Reverse(entry)) = heap.pop() {
            let pos = entry.pos() as usize;
            let candidate = unsafe { *candidates.get_unchecked(pos) };
            let new_id = candidate as u32;
            if new_id == INVALID_TOKEN || (candidate >> 32) as u32 != entry.rank() {
                continue;
            }

            let sym = unsafe { *symbols.get_unchecked(pos) };
            let next_idx = sym.next;
            if next_idx < 0 {
                continue;
            }
            let next_idx = next_idx as usize;
            let next_sym = unsafe { *symbols.get_unchecked(next_idx) };

            unsafe {
                let slot = symbols.get_unchecked_mut(pos);
                slot.c = new_id;
                slot.next = next_sym.next;
            }
            if next_sym.next >= 0 {
                unsafe { symbols.get_unchecked_mut(next_sym.next as usize) }.prev = pos as i32;
            }
            unsafe {
                symbols.get_unchecked_mut(next_idx).c = INVALID_TOKEN;
                *candidates.get_unchecked_mut(next_idx) = NO_MERGE_CANDIDATE;
            }

            if sym.prev >= 0 {
                let prev_idx = sym.prev as usize;
                let prev_c = unsafe { *symbols.get_unchecked(prev_idx) }.c;
                let merged = $bpe.merges.lookup_compact_priority(prev_c, new_id);
                if merged != NO_MERGE_VAL {
                    unsafe {
                        *candidates.get_unchecked_mut(prev_idx) = merged;
                    }
                    heap.push(Reverse(MergeEntry::new(
                        (merged >> 32) as u32,
                        sym.prev as u32,
                    )));
                } else {
                    unsafe {
                        *candidates.get_unchecked_mut(prev_idx) = NO_MERGE_CANDIDATE;
                    }
                }
            }
            let new_next = next_sym.next;
            if new_next >= 0 {
                let next_c = unsafe { *symbols.get_unchecked(new_next as usize) }.c;
                let merged = $bpe.merges.lookup_compact_priority(new_id, next_c);
                if merged != NO_MERGE_VAL {
                    unsafe {
                        *candidates.get_unchecked_mut(pos) = merged;
                    }
                    heap.push(Reverse(MergeEntry::new((merged >> 32) as u32, pos as u32)));
                } else {
                    unsafe {
                        *candidates.get_unchecked_mut(pos) = NO_MERGE_CANDIDATE;
                    }
                }
            } else {
                unsafe {
                    *candidates.get_unchecked_mut(pos) = NO_MERGE_CANDIDATE;
                }
            }
        }

        let mut index = 0_i32;
        while index >= 0 {
            let symbol = unsafe { *symbols.get_unchecked(index as usize) };
            $out.push($bpe.merges.unmap_id(symbol.c));
            index = symbol.next;
        }
    }};
}

thread_local! {
    static TL_MERGE_SCRATCH: RefCell<MergeScratch> = RefCell::new(MergeScratch::default());
    static TL_ENCODED_MERGE_SCRATCH: RefCell<EncodedMergeScratch> =
        RefCell::new(EncodedMergeScratch::default());
}

/// A fully parsed BPE vocabulary, merge graph, and encode-time caches.
#[derive(Deserialize)]
#[serde(try_from = "RawBpe")]
pub struct Bpe {
    #[serde(skip)]
    id: usize,
    matcher: ExactTokenMatcher,
    unmerge_map: Vec<(TokenId, TokenId)>,
    // Lengths below 255 are inline; 255 requests the exact vocabulary string length.
    token_lens: UncheckedVec<u8>,
    cross_thread_cache: CrossThreadCache,
    fused_cross_thread_cache: CrossThreadCache,
    packed_vocabulary: PackedVocabulary,
    vocab_lookup: VocabLookup,
    bmp_char_token: Box<[u32]>,
    byte_to_initial_token: [u32; 256],
    byte_fallback_token_ids: [u32; 256],
    single_char_token: [u32; 128],
    merges: CompactMergeTable,
    ranked_merges: bool,
    fused_cache_seeds: Vec<(u128, u32)>,
    ignore_merges: bool,
    byte_fallback: bool,
    /// Byte-pair coverage used to find BPE-safe input split boundaries.
    pub bigram_bridge_table: BigramBridgeTable,
}

impl TryFrom<RawBpe> for Bpe {
    type Error = String;

    fn try_from(raw: RawBpe) -> Result<Self> {
        let RawBpe {
            model_type,
            vocab,
            merges,
            byte_fallback,
            ignore_merges,
        } = raw;
        let (vocab, merges) = match model_type.as_deref() {
            Some("BPE") => (vocab.unwrap_or_default(), merges.unwrap_or_default()),
            Some(model_type) => return Err(format!("unsupported model type: {model_type}")),
            None => match (vocab, merges) {
                (Some(vocab), Some(merges)) => (vocab, merges),
                _ => return Err("legacy BPE model requires vocab and merges".into()),
            },
        };
        let merge_map = parse_merges(&vocab, &merges)?;
        drop(merges);
        Self::build(&vocab, merge_map, byte_fallback, ignore_merges)
    }
}

enum Decomposition {
    Pair(TokenId, TokenId, TokenId),
    CharsNotInVocab,
    Stuck,
}

const DECOMPOSITION_STACK_CAPACITY: usize = 16;

fn record_bmp_char(table: &mut [TokenId], token: &str, id: TokenId) {
    // With valid UTF-8, a scalar's leading byte determines its exact length.
    let index = match token.as_bytes() {
        [byte] => *byte as usize,
        [0xc2..=0xdf, _] | [0xe0..=0xef, _, _] => token.chars().next().unwrap() as usize,
        _ => return,
    };
    table[index] = id;
}

fn decomposition_initial_token(ch: char, vocab: &Vocab, bmp_char_token: &[u32]) -> Option<TokenId> {
    if (ch as u32) < 0x10000 {
        let token = bmp_char_token[ch as usize];
        (token != INVALID_TOKEN).then_some(token)
    } else {
        let mut buf = [0u8; 4];
        vocab.get(ch.encode_utf8(&mut buf)).copied()
    }
}

fn reduce_decomposition_tokens(
    tokens: &mut [TokenId],
    merges: &CompactMergeTable,
) -> Decomposition {
    let mut len = tokens.len();
    if len < 2 {
        return Decomposition::CharsNotInVocab;
    }
    for token in tokens.iter_mut() {
        let compact = merges.compact_id(*token);
        if compact == INVALID_TOKEN {
            return Decomposition::Stuck;
        }
        *token = compact;
    }

    loop {
        let mut best_rank = u32::MAX;
        let mut best_pos = usize::MAX;
        let mut best_new = 0;
        for i in 0..len - 1 {
            let val = merges.lookup_compact_priority(tokens[i], tokens[i + 1]);
            if val != NO_MERGE_VAL {
                let rank = (val >> 32) as u32;
                if best_pos == usize::MAX || rank < best_rank {
                    best_rank = rank;
                    best_pos = i;
                    best_new = val as u32;
                }
            }
        }
        if best_pos == usize::MAX {
            return Decomposition::Stuck;
        }
        if len == 2 {
            return Decomposition::Pair(
                merges.unmap_id(tokens[0]),
                merges.unmap_id(tokens[1]),
                merges.unmap_id(best_new),
            );
        }
        tokens[best_pos] = best_new;
        // Drop the merged right symbol; the new token stays at `best_pos`.
        tokens.copy_within(best_pos + 2..len, best_pos + 1);
        len -= 1;
    }
}

fn encoding_decomposition_heap(
    text: &str,
    vocab: &Vocab,
    merges: &CompactMergeTable,
    bmp_char_token: &[u32],
) -> Decomposition {
    let mut tokens = Vec::new();
    for ch in text.chars() {
        let Some(token) = decomposition_initial_token(ch, vocab, bmp_char_token) else {
            return Decomposition::CharsNotInVocab;
        };
        tokens.push(token);
    }
    reduce_decomposition_tokens(&mut tokens, merges)
}

fn encoding_decomposition(
    text: &str,
    vocab: &Vocab,
    merges: &CompactMergeTable,
    bmp_char_token: &[u32],
) -> Decomposition {
    let mut tokens = [INVALID_TOKEN; DECOMPOSITION_STACK_CAPACITY];
    let mut len = 0;
    for ch in text.chars() {
        if len == tokens.len() {
            return encoding_decomposition_heap(text, vocab, merges, bmp_char_token);
        }
        let Some(token) = decomposition_initial_token(ch, vocab, bmp_char_token) else {
            return Decomposition::CharsNotInVocab;
        };
        tokens[len] = token;
        len += 1;
    }
    reduce_decomposition_tokens(&mut tokens[..len], merges)
}

fn parse_merges(vocab: &Vocab, merges: &[Value]) -> Result<ParsedMergeMap> {
    let mut merge_map = ParsedMergeMap::with_capacity(merges.len());
    let mut merged = String::new();
    for (rank, entry) in merges.iter().enumerate() {
        let (left, right) = parse_merge_entry(entry)?;
        let &left_id = vocab
            .get(left)
            .ok_or_else(|| format!("merge token not in vocab: {left:?}"))?;
        let &right_id = vocab
            .get(right)
            .ok_or_else(|| format!("merge token not in vocab: {right:?}"))?;
        merged.clear();
        merged.push_str(left);
        merged.push_str(right);
        let &merged_id = vocab
            .get(merged.as_str())
            .ok_or_else(|| format!("merged token not in vocab: {merged:?}"))?;
        merge_map.insert((left_id, right_id), (rank as u32, merged_id));
    }
    Ok(merge_map)
}

fn parse_merge_entry(entry: &Value) -> Result<(&str, &str)> {
    match entry {
        Value::String(s) => {
            let (left, right) = s
                .split_once(' ')
                .ok_or_else(|| format!("invalid merge entry (no space): {s:?}"))?;
            Ok((left, right))
        }
        Value::Array(arr) if arr.len() == 2 => {
            let left = arr[0]
                .as_str()
                .ok_or_else(|| format!("merge element not a string: {:?}", arr[0]))?;
            let right = arr[1]
                .as_str()
                .ok_or_else(|| format!("merge element not a string: {:?}", arr[1]))?;
            Ok((left, right))
        }
        _ => Err(format!("unrecognized merge entry format: {entry:?}")),
    }
}

impl Bpe {
    /// Return bridge pairs when BPE merge resolution determines every output.
    pub fn bigram_bridge_table(&self) -> Option<&BigramBridgeTable> {
        // `ignore_merges` permits direct vocabulary matches unconstrained by merge reachability.
        (!self.ignore_merges).then_some(&self.bigram_bridge_table)
    }

    /// Build a BPE model whose output is determined by its merge graph.
    pub fn new(vocab: &Vocab, merge_map: ParsedMergeMap) -> Result<Self> {
        if vocab.is_empty() {
            return Err("cannot build Bpe with empty vocabulary".into());
        }
        let vocab_size = vocab.len();
        if merge_map.iter().any(|(&(left, right), &(_, merged))| {
            left as usize >= vocab_size
                || right as usize >= vocab_size
                || merged as usize >= vocab_size
        }) {
            return Err("merge token id exceeds vocabulary size".into());
        }
        Self::build(vocab, merge_map, false, false)
    }

    fn build(
        vocab: &Vocab,
        merge_map: ParsedMergeMap,
        byte_fallback: bool,
        ignore_merges: bool,
    ) -> Result<Self> {
        if vocab.is_empty() {
            return Err("cannot build Bpe with empty vocabulary".into());
        }

        let mut bmp_char_token = vec![INVALID_TOKEN; 0x10000].into_boxed_slice();
        let id_to_token = {
            // IDs must be a permutation of `0..vocab.len()` before unchecked encode-time indexing.
            let mut ordered_tokens = vec![None; vocab.len()];
            for (text, &token) in vocab {
                let slot = ordered_tokens.get_mut(token as usize).ok_or_else(|| {
                    format!("non-contiguous tokens - token id {token} exceeds vocabulary size")
                })?;
                if slot.replace(text.as_str()).is_some() {
                    return Err(format!("duplicate token id {token}"));
                }
                record_bmp_char(&mut bmp_char_token, text, token);
            }
            ordered_tokens
                .into_iter()
                .enumerate()
                .map(|(token, text)| {
                    text.ok_or_else(|| format!("non-contiguous tokens - token {token} is missing"))
                })
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let max_token =
            u32::try_from(id_to_token.len() - 1).map_err(|_| "vocabulary exceeds u32 token IDs")?;
        let vocab_size = id_to_token.len();
        let mut byte_to_initial_token = [INVALID_TOKEN; 256];
        for byte_val in 0u16..256 {
            let ch = BYTE_TO_CHAR[byte_val as usize];
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            if let Some(&id) = vocab.get(s) {
                byte_to_initial_token[byte_val as usize] = id;
            }
        }
        let rank_offset = merge_map
            .values()
            .find_map(|&(rank, id)| (rank == 0).then_some(id));
        let ranked_merges = rank_offset.is_some_and(|offset| {
            merge_map
                .values()
                .all(|&(rank, id)| rank.checked_add(offset) == Some(id))
        });
        let merges = CompactMergeTable::from_parsed(
            &merge_map,
            vocab_size,
            &byte_to_initial_token,
            byte_fallback,
        );
        drop(merge_map);

        let (unmerge_map, mut is_orphan) = {
            let mut unmerge_map = (0..=max_token).map(|t| (t, t)).collect::<Vec<_>>();
            let mut is_orphan = vec![false; (max_token + 1) as usize];
            for (tid, text) in id_to_token.iter().enumerate() {
                if text.chars().nth(1).is_none() {
                    continue;
                }
                let token = tid as TokenId;
                match encoding_decomposition(text, vocab, &merges, &bmp_char_token) {
                    // A whole-spelling shortcut is valid only if the final merge produces this exact token ID.
                    Decomposition::Pair(left, right, merged) if merged == token => {
                        unmerge_map[tid] = (left, right);
                    }
                    Decomposition::Pair(..) | Decomposition::Stuck => {
                        is_orphan[tid] = true;
                    }
                    Decomposition::CharsNotInVocab => {}
                }
            }
            (unmerge_map, is_orphan)
        };
        if byte_fallback && !ignore_merges {
            for (id, text) in id_to_token.iter().enumerate() {
                let token = id as TokenId;
                if text.chars().nth(1).is_some() && unmerge_map[id] == (token, token) {
                    // Fallback initials can be absent from the character vocabulary; identity alone is not a merge proof.
                    is_orphan[id] = true;
                }
            }
        }
        if ignore_merges {
            // Exact whole-piece lookup must include tokens the merge graph cannot construct.
            is_orphan.fill(false);
        }

        let mut byte_fallback_token_ids = [INVALID_TOKEN; 256];
        if byte_fallback {
            for byte_val in 0u16..256 {
                let token = format!("<0x{byte_val:02X}>");
                if let Some(&id) = vocab.get(token.as_str()) {
                    byte_fallback_token_ids[byte_val as usize] = id;
                }
            }
        }

        let token_lens = id_to_token
            .iter()
            .enumerate()
            .map(|(token, text)| {
                u16::try_from(text.len())
                    .map(|len| len.min(u8::MAX as u16) as u8)
                    .map_err(|_| format!("token {token} length {} exceeds u16::MAX", text.len()))
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut single_char_token = [INVALID_TOKEN; 128];
        single_char_token.copy_from_slice(&bmp_char_token[..128]);

        let fused_cache_seeds = if byte_fallback {
            Vec::new()
        } else {
            let mut inverse = [u16::MAX; 324];
            for (byte, &ch) in BYTE_TO_CHAR.iter().enumerate() {
                inverse[ch as usize] = byte as u16;
            }
            id_to_token
                .iter()
                .enumerate()
                .filter_map(|(id, token)| {
                    if !ignore_merges && is_orphan[id] {
                        return None;
                    }
                    let mut bytes = [0u8; 15];
                    let mut len = 0;
                    for ch in token.chars() {
                        let byte = inverse.get(ch as usize).copied().unwrap_or(u16::MAX);
                        if byte == u16::MAX || len == bytes.len() {
                            return None;
                        }
                        bytes[len] = byte as u8;
                        len += 1;
                    }
                    let text = std::str::from_utf8(&bytes[..len]).ok()?;
                    pack_short_key(text).map(|key| (key, id as u32))
                })
                .collect()
        };

        let matcher = ExactTokenMatcher::Direct(is_orphan);

        let bigram_bridge_table = build_bigram_bridge_table(&id_to_token, byte_fallback);
        let packed_vocabulary = PackedVocabulary::from_strings(&id_to_token)?;
        let vocab_lookup = VocabLookup::from_arena(&packed_vocabulary)?;
        Ok(Self {
            id: next_bpe_id(),
            matcher,
            unmerge_map,
            token_lens: token_lens.into(),
            cross_thread_cache: CrossThreadCache::new(),
            fused_cross_thread_cache: CrossThreadCache::new(),
            packed_vocabulary,
            vocab_lookup,
            bmp_char_token,
            byte_to_initial_token,
            byte_fallback_token_ids,
            single_char_token,
            merges,
            ranked_merges,
            fused_cache_seeds,
            ignore_merges,
            byte_fallback,
            bigram_bridge_table,
        })
    }

    /// Return whether a token boundary is compatible with the canonical merge graph.
    pub fn is_compatible_token_pair(&self, mut t1: TokenId, mut t2: TokenId) -> bool {
        if t1 == INVALID_TOKEN {
            return false;
        }

        let mut limit = u32::MAX;
        loop {
            if let Some((_rank, t)) = self.merges.get_external(t1, t2)
                && t < limit
            {
                return false;
            }

            if t1 > t2 {
                limit = t1;
                t1 = self.unmerge_map[t1 as usize].1;
                if t1 == limit {
                    limit = t2 + 1;
                    t2 = self.unmerge_map[t2 as usize].0;
                    if t2 + 1 == limit {
                        return true;
                    }
                }
            } else {
                limit = t2 + 1;
                t2 = self.unmerge_map[t2 as usize].0;
                if t2 + 1 == limit {
                    limit = t1;
                    t1 = self.unmerge_map[t1 as usize].1;
                    if t1 == limit {
                        return true;
                    }
                }
            }
        }
    }

    fn next_match(&self, input: &str) -> Option<TokenId> {
        self.matcher
            .next_match(input, &self.vocab_lookup, &self.packed_vocabulary)
    }

    fn token_length_matches(&self, token: TokenId, len: usize) -> bool {
        // SAFETY: callers pass matcher IDs validated against this vocabulary during construction.
        let compact = unsafe { *self.token_lens.get_unchecked(token as usize) };
        if compact == u8::MAX {
            self.packed_vocabulary.len_at(token as usize) == len
        } else {
            compact as usize == len
        }
    }

    #[inline(always)]
    pub(crate) fn append_bpe_ids(&self, input: &str, out: &mut Vec<u32>) -> Result<()> {
        if input.is_empty() {
            return Ok(());
        }

        if let Some(token) = self.next_match(input)
            && self.token_length_matches(token, input.len())
        {
            out.push(token);
            return Ok(());
        }

        let bpe_id = self.id;
        let hit = TL_BPE_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            if c.bpe_id != bpe_id {
                return false;
            }
            c.get(input, out)
        });
        if hit {
            return Ok(());
        }

        let start = out.len();
        if self.cross_thread_cache.get_into(input, out) {
            TL_BPE_CACHE.with(|c| {
                let mut c = c.borrow_mut();
                if c.bpe_id != bpe_id {
                    c.bind(bpe_id);
                }
                c.insert(input, &out[start..]);
            });
            return Ok(());
        }

        self.merge_all_encoded_into(input, out)?;

        let ids = &out[start..];
        TL_BPE_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            if c.bpe_id != bpe_id {
                c.bind(bpe_id);
            }
            c.insert(input, ids);
        });
        self.cross_thread_cache
            .insert(input.to_string(), ids.to_vec());

        Ok(())
    }

    pub(crate) fn validate_input(&self, input: &str) -> Result<()> {
        if input.is_empty()
            || self
                .next_match(input)
                .is_some_and(|token| self.token_length_matches(token, input.len()))
        {
            return Ok(());
        }
        self.for_each_initial_token(input, |_| {})
    }

    #[cold]
    #[inline(never)]
    fn emit_byte_fallback_bytes(
        &self,
        ch: char,
        bytes: &[u8],
        emit: &mut dyn FnMut(TokenId),
    ) -> Result<()> {
        if !self.byte_fallback {
            return Err(format!("character {ch:?} not in vocabulary"));
        }

        for &byte in bytes {
            let id = self.byte_fallback_token_ids[byte as usize];
            if id == INVALID_TOKEN {
                return Err(format!(
                    "byte fallback token <0x{byte:02X}> not in vocabulary"
                ));
            }
            emit(id);
        }
        Ok(())
    }

    #[inline(always)]
    fn emit_initial_char_tokens(&self, ch: char, mut emit: impl FnMut(TokenId)) -> Result<()> {
        let code = ch as u32;
        if code < 0x80 {
            let id = self.single_char_token[code as usize];
            if id != INVALID_TOKEN {
                emit(id);
                return Ok(());
            }
        } else if code < 0x10000 {
            let id = self.bmp_char_token[code as usize];
            if id != INVALID_TOKEN {
                emit(id);
                return Ok(());
            }
        } else {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            if let Some(id) = self.vocab_lookup.get(&self.packed_vocabulary, s.as_bytes()) {
                emit(id);
                return Ok(());
            }
            return self.emit_byte_fallback_bytes(ch, s.as_bytes(), &mut emit);
        }

        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        self.emit_byte_fallback_bytes(ch, s.as_bytes(), &mut emit)
    }

    fn for_each_initial_token(&self, input: &str, mut emit: impl FnMut(TokenId)) -> Result<()> {
        for ch in input.chars() {
            self.emit_initial_char_tokens(ch, &mut emit)?;
        }
        Ok(())
    }

    #[inline]
    fn emit_compact_chain(&self, ids: &[u32], next: &[u8], n: usize, out: &mut Vec<u32>) {
        let mut i = 0usize;
        if let Some(offset) = self.merges.unmap_offset() {
            while i < n {
                out.push(ids[i] + offset);
                i = next[i] as usize;
            }
            return;
        }
        let unmap = self.merges.unmap();
        while i < n {
            // SAFETY: compact IDs in `ids` originate from `self.merges`.
            out.push(unsafe { *unmap.get_unchecked(ids[i] as usize) });
            i = next[i] as usize;
        }
    }

    #[inline]
    fn merge_initial_encoded_short(&self, initial: &[TokenId], out: &mut Vec<u32>) {
        match initial.len() {
            0 => {}
            1 => out.push(initial[0]),
            2..=16 => self.merge_encoded_runs::<16>(initial, out),
            17..=32 => self.merge_encoded_runs::<32>(initial, out),
            _ => self.merge_encoded_runs::<SMALL_MERGE_MAX>(initial, out),
        }
    }

    #[inline]
    fn merge_encoded_runs<const N: usize>(&self, initial: &[TokenId], out: &mut Vec<u32>) {
        let mut run = [0u32; N];
        let mut k = 0usize;
        for &ext in initial {
            let c = self.merges.compact_id(ext);
            if c == INVALID_TOKEN {
                self.flush_compact_run::<N>(&mut run, k, out);
                k = 0;
                out.push(ext);
            } else {
                run[k] = c;
                k += 1;
            }
        }
        self.flush_compact_run::<N>(&mut run, k, out);
    }

    #[inline]
    fn flush_compact_run<const N: usize>(&self, run: &mut [u32; N], k: usize, out: &mut Vec<u32>) {
        match k {
            0 => {}
            1 => out.push(self.merges.unmap_id(run[0])),
            2 => match self.merges.storage() {
                MergeStorage::RankCoded(rc) => {
                    let code = rc.lookup(run[0], run[1]);
                    if code == NO_CODE {
                        out.push(self.merges.unmap_id(run[0]));
                        out.push(self.merges.unmap_id(run[1]));
                    } else {
                        out.push(self.merges.unmap_id(code >> RANK_SUB_BITS));
                    }
                }
                MergeStorage::General(g) => {
                    let val = g.lookup(run[0], run[1]);
                    if val == NO_MERGE_VAL {
                        out.push(self.merges.unmap_id(run[0]));
                        out.push(self.merges.unmap_id(run[1]));
                    } else {
                        out.push(self.merges.unmap_id(val as u32));
                    }
                }
            },
            _ => match self.merges.storage() {
                MergeStorage::RankCoded(rc) => {
                    if k <= 16 && N > 16 {
                        let mut small = [0u32; 16];
                        small[..k].copy_from_slice(&run[..k]);
                        self.merge_compact_codes::<16>(rc, &mut small, k, out);
                    } else {
                        self.merge_compact_codes::<N>(rc, run, k, out);
                    }
                }
                MergeStorage::General(g) => {
                    if k <= 16 && N > 16 {
                        let mut small = [0u32; 16];
                        small[..k].copy_from_slice(&run[..k]);
                        self.merge_compact_general::<16>(g, &mut small, k, out);
                    } else {
                        self.merge_compact_general::<N>(g, run, k, out);
                    }
                }
            },
        }
    }

    #[inline]
    fn merge_compact_codes<const N: usize>(
        &self,
        rc: &RankCodedStorage,
        ids: &mut [u32; N],
        n: usize,
        out: &mut Vec<u32>,
    ) {
        let mut next = [0u8; N];
        let mut prev = [0u8; N];
        for i in 0..n {
            next[i] = (i + 1) as u8;
            prev[i] = (i as u8).wrapping_sub(1);
        }
        if N <= 16 {
            let mut codes = [NO_CODE; N];
            for i in 0..n - 1 {
                codes[i] = rc.lookup(ids[i], ids[i + 1]);
            }
            loop {
                let mut best = NO_CODE;
                let mut i = 0usize;
                for (j, &c) in codes[..n - 1].iter().enumerate() {
                    if c < best {
                        best = c;
                        i = j;
                    }
                }
                if best == NO_CODE {
                    break;
                }
                let product = best >> RANK_SUB_BITS;
                let dead = next[i] as usize;
                let new_right = next[dead] as usize;
                let left = prev[i] as usize;
                if new_right < n {
                    rc.prefetch(product, ids[new_right]);
                }
                if left < n {
                    rc.prefetch(ids[left], product);
                }
                ids[i] = product;
                next[i] = new_right as u8;
                codes[dead] = NO_CODE;
                codes[i] = if new_right < n {
                    prev[new_right] = i as u8;
                    rc.lookup(product, ids[new_right])
                } else {
                    NO_CODE
                };
                if left < n {
                    codes[left] = rc.lookup(ids[left], product);
                }
            }
        } else {
            let mut keys = [u32::MAX; N];
            for i in 0..n - 1 {
                let c = rc.lookup(ids[i], ids[i + 1]);
                if c != NO_CODE {
                    keys[i] = (c << SMALL_KEY_BITS) | i as u32;
                }
            }
            let mut best = min_key_u32(&keys, n - 1);
            while best != u32::MAX {
                let i = (best & SMALL_KEY_MASK) as usize;
                let product = best >> (SMALL_KEY_BITS + RANK_SUB_BITS);
                let dead = next[i] as usize;
                let new_right = next[dead] as usize;
                let left = prev[i] as usize;
                if new_right < n {
                    rc.prefetch(product, ids[new_right]);
                }
                if left < n {
                    rc.prefetch(ids[left], product);
                }
                ids[i] = product;
                next[i] = new_right as u8;
                keys[dead] = u32::MAX;
                keys[i] = u32::MAX;
                if left < n {
                    keys[left] = u32::MAX;
                }
                let others = min_key_u32(&keys, n - 1);
                let ki = if new_right < n {
                    prev[new_right] = i as u8;
                    let c = rc.lookup(product, ids[new_right]);
                    if c == NO_CODE {
                        u32::MAX
                    } else {
                        (c << SMALL_KEY_BITS) | i as u32
                    }
                } else {
                    u32::MAX
                };
                keys[i] = ki;
                let mut kl = u32::MAX;
                if left < n {
                    let c = rc.lookup(ids[left], product);
                    if c != NO_CODE {
                        kl = (c << SMALL_KEY_BITS) | left as u32;
                    }
                    keys[left] = kl;
                }
                best = others.min(ki).min(kl);
            }
        }
        self.emit_compact_chain(ids, &next, n, out);
    }

    #[inline]
    fn merge_compact_general<const N: usize>(
        &self,
        g: &GeneralStorage,
        ids: &mut [u32; N],
        n: usize,
        out: &mut Vec<u32>,
    ) {
        let mut next = [0u8; N];
        let mut prev = [0u8; N];
        // Pack `(rank << 32) | pos`: `pos < N <= 128 < u32::MAX`, so `u64::MAX` stays disjoint even for `rank == u32::MAX`.
        let mut keys = [u64::MAX; N];
        let mut merged = [0u32; N];
        for i in 0..n {
            next[i] = (i + 1) as u8;
            prev[i] = (i as u8).wrapping_sub(1);
        }
        for i in 0..n - 1 {
            let val = g.lookup(ids[i], ids[i + 1]);
            if val != NO_MERGE_VAL {
                keys[i] = (val & 0xffff_ffff_0000_0000) | i as u64;
                merged[i] = val as u32;
            }
        }
        if N <= 16 {
            loop {
                let mut best_key = u64::MAX;
                for &k in &keys[..n - 1] {
                    best_key = best_key.min(k);
                }
                if best_key == u64::MAX {
                    break;
                }
                let best = best_key as u32 as usize;
                let product = merged[best];
                let dead = next[best] as usize;
                let right = next[dead] as usize;
                let left = prev[best] as usize;
                if right < n {
                    g.prefetch(product, ids[right]);
                }
                if left < n {
                    g.prefetch(ids[left], product);
                }
                ids[best] = product;
                next[best] = right as u8;
                keys[dead] = u64::MAX;
                if right < n {
                    prev[right] = best as u8;
                    let val = g.lookup(product, ids[right]);
                    if val != NO_MERGE_VAL {
                        keys[best] = (val & 0xffff_ffff_0000_0000) | best as u64;
                        merged[best] = val as u32;
                    } else {
                        keys[best] = u64::MAX;
                    }
                } else {
                    keys[best] = u64::MAX;
                }
                if left < n {
                    let val = g.lookup(ids[left], product);
                    if val != NO_MERGE_VAL {
                        keys[left] = (val & 0xffff_ffff_0000_0000) | left as u64;
                        merged[left] = val as u32;
                    } else {
                        keys[left] = u64::MAX;
                    }
                }
            }
        } else {
            let mut best_key = min_key_u64(&keys, n - 1);
            while best_key != u64::MAX {
                let best = best_key as u32 as usize;
                let product = merged[best];
                let dead = next[best] as usize;
                let right = next[dead] as usize;
                let left = prev[best] as usize;
                if right < n {
                    g.prefetch(product, ids[right]);
                }
                if left < n {
                    g.prefetch(ids[left], product);
                }
                ids[best] = product;
                next[best] = right as u8;
                keys[dead] = u64::MAX;
                keys[best] = u64::MAX;
                if left < n {
                    keys[left] = u64::MAX;
                }
                let others = min_key_u64(&keys, n - 1);
                let mut kb = u64::MAX;
                if right < n {
                    prev[right] = best as u8;
                    let val = g.lookup(product, ids[right]);
                    if val != NO_MERGE_VAL {
                        kb = (val & 0xffff_ffff_0000_0000) | best as u64;
                        merged[best] = val as u32;
                    }
                }
                keys[best] = kb;
                let mut kl = u64::MAX;
                if left < n {
                    let val = g.lookup(ids[left], product);
                    if val != NO_MERGE_VAL {
                        kl = (val & 0xffff_ffff_0000_0000) | left as u64;
                        merged[left] = val as u32;
                    }
                    keys[left] = kl;
                }
                best_key = others.min(kb).min(kl);
            }
        }
        self.emit_compact_chain(ids, &next, n, out);
    }

    fn merge_all_encoded_into(&self, input: &str, out: &mut Vec<u32>) -> Result<()> {
        if input.is_empty() {
            return Ok(());
        }
        if self.merges.is_empty() {
            return self.for_each_initial_token(input, |id| out.push(id));
        }

        // Each UTF-8 char emits at most its byte length in tokens (1 on vocab hit, 1..=4 on
        // byte fallback), so `<= 32` bytes always fits in the 32-token stack path.
        if input.len() <= 32 {
            let mut initial = [0u32; 32];
            let mut len = 0usize;
            self.for_each_initial_token(input, |id| {
                // SAFETY: total emitted tokens <= input.len() <= 32 == initial.len().
                unsafe { *initial.get_unchecked_mut(len) = id };
                len += 1;
            })?;
            self.merge_initial_encoded_short(&initial[..len], out);
            return Ok(());
        }

        // Pieces up to 512 bytes can still yield <= 128 initial tokens (e.g. CJK or Gemma prose).
        let mut spill_buf = [0u32; SMALL_MERGE_MAX + 4];
        let mut spill_len = 0usize;
        let mut rest = input;
        if input.len() <= SMALL_MERGE_MAX * 4 {
            for (offset, ch) in input.char_indices() {
                self.emit_initial_char_tokens(ch, |id| {
                    // SAFETY: loop breaks once `spill_len > SMALL_MERGE_MAX` and one char emits
                    // at most 4 tokens, so `spill_len < SMALL_MERGE_MAX + 4 == spill_buf.len()`.
                    unsafe { *spill_buf.get_unchecked_mut(spill_len) = id };
                    spill_len += 1;
                })?;
                if spill_len > SMALL_MERGE_MAX {
                    rest = &input[offset + ch.len_utf8()..];
                    break;
                }
            }
            if spill_len <= SMALL_MERGE_MAX {
                self.merge_initial_encoded_short(&spill_buf[..spill_len], out);
                return Ok(());
            }
        }

        TL_ENCODED_MERGE_SCRATCH.with(|s| {
            let mut scratch = s.borrow_mut();
            scratch.symbols.clear();
            let mut push_ext = |ext: TokenId, scratch: &mut EncodedMergeScratch| {
                let c = self.merges.compact_id(ext);
                if c == INVALID_TOKEN {
                    self.flush_encoded_heap_run(scratch, out);
                    out.push(ext);
                } else {
                    scratch.push_encoded_symbol(c);
                }
            };
            for &id in &spill_buf[..spill_len] {
                push_ext(id, &mut scratch);
            }
            self.for_each_initial_token(rest, |id| push_ext(id, &mut scratch))?;
            self.flush_encoded_heap_run(&mut scratch, out);
            Ok(())
        })
    }

    fn flush_encoded_heap_run(&self, scratch: &mut EncodedMergeScratch, out: &mut Vec<u32>) {
        let n = scratch.symbols.len();
        if n == 0 {
            return;
        }
        if n == 1 {
            out.push(self.merges.unmap_id(scratch.symbols[0].c));
            scratch.symbols.clear();
            return;
        }
        scratch.merge_candidates.clear();
        scratch.heap.clear();
        self.init_merge_heap(scratch, n);
        self.run_encoded_merge_loop(scratch, out);
        scratch.symbols.clear();
    }

    fn merge_all_raw_into(&self, raw_input: &str, out: &mut Vec<u32>) -> Result<()> {
        if raw_input.is_empty() {
            return Ok(());
        }
        let bytes = raw_input.as_bytes();
        if self.merges.is_empty() {
            for &byte in bytes {
                let id = self.byte_to_initial_token[byte as usize];
                if id == INVALID_TOKEN {
                    return Err(format!("byte 0x{byte:02x} has no token in vocabulary"));
                }
                out.push(id);
            }
            return Ok(());
        }
        if !self.byte_fallback {
            let n = bytes.len();
            if n == 1 {
                let id = self.byte_to_initial_token[bytes[0] as usize];
                if id == INVALID_TOKEN {
                    return Err(format!(
                        "byte 0x{:02x} has no token in vocabulary",
                        bytes[0]
                    ));
                }
                out.push(id);
                return Ok(());
            }
            if n <= 16 {
                return self.merge_short_raw_into::<16>(bytes, out);
            }
            if n <= 32 {
                return self.merge_short_raw_into::<32>(bytes, out);
            }
            if n <= SMALL_MERGE_MAX {
                return self.merge_short_raw_into::<SMALL_MERGE_MAX>(bytes, out);
            }
        }
        self.merge_raw_heap_into(bytes, out)
    }

    #[inline]
    fn merge_short_raw_into<const N: usize>(&self, bytes: &[u8], out: &mut Vec<u32>) -> Result<()> {
        let n = bytes.len();
        debug_assert!((2..=N).contains(&n));
        let byte_compact = self.merges.byte_compact();
        let mut ids = [0u32; N];
        for (i, &byte) in bytes.iter().enumerate() {
            let c = byte_compact[byte as usize];
            if c == INVALID_TOKEN {
                return Err(format!("byte 0x{byte:02x} has no token in vocabulary"));
            }
            ids[i] = c;
        }
        match self.merges.storage() {
            MergeStorage::RankCoded(rc) => {
                self.merge_short_raw_codes::<N>(rc, &mut ids, bytes, out)
            }
            MergeStorage::General(g) => self.merge_short_raw_general::<N>(g, &mut ids, bytes, out),
        }
        Ok(())
    }

    #[inline]
    fn merge_short_raw_codes<const N: usize>(
        &self,
        rc: &RankCodedStorage,
        ids: &mut [u32; N],
        bytes: &[u8],
        out: &mut Vec<u32>,
    ) {
        let n = bytes.len();
        let mut next = [0u8; N];
        let mut prev = [0u8; N];
        for i in 0..n {
            next[i] = (i + 1) as u8;
            prev[i] = (i as u8).wrapping_sub(1);
        }
        if N <= 16 {
            let mut codes = [NO_CODE; N];
            for i in 0..n - 1 {
                codes[i] = rc.byte_pair_code(bytes[i], bytes[i + 1]);
            }
            loop {
                let mut best = NO_CODE;
                let mut i = 0usize;
                for (j, &c) in codes[..n - 1].iter().enumerate() {
                    if c < best {
                        best = c;
                        i = j;
                    }
                }
                if best == NO_CODE {
                    break;
                }
                let product = best >> RANK_SUB_BITS;
                let dead = next[i] as usize;
                let new_right = next[dead] as usize;
                let left = prev[i] as usize;
                if new_right < n {
                    rc.prefetch(product, ids[new_right]);
                }
                if left < n {
                    rc.prefetch(ids[left], product);
                }
                ids[i] = product;
                next[i] = new_right as u8;
                codes[dead] = NO_CODE;
                codes[i] = if new_right < n {
                    prev[new_right] = i as u8;
                    rc.lookup(product, ids[new_right])
                } else {
                    NO_CODE
                };
                if left < n {
                    codes[left] = rc.lookup(ids[left], product);
                }
            }
        } else {
            let mut keys = [u32::MAX; N];
            for i in 0..n - 1 {
                let c = rc.byte_pair_code(bytes[i], bytes[i + 1]);
                if c != NO_CODE {
                    keys[i] = (c << SMALL_KEY_BITS) | i as u32;
                }
            }
            let mut best = min_key_u32(&keys, n - 1);
            while best != u32::MAX {
                let i = (best & SMALL_KEY_MASK) as usize;
                let product = best >> (SMALL_KEY_BITS + RANK_SUB_BITS);
                let dead = next[i] as usize;
                let new_right = next[dead] as usize;
                let left = prev[i] as usize;
                if new_right < n {
                    rc.prefetch(product, ids[new_right]);
                }
                if left < n {
                    rc.prefetch(ids[left], product);
                }
                ids[i] = product;
                next[i] = new_right as u8;
                keys[dead] = u32::MAX;
                keys[i] = u32::MAX;
                if left < n {
                    keys[left] = u32::MAX;
                }
                let others = min_key_u32(&keys, n - 1);
                let ki = if new_right < n {
                    prev[new_right] = i as u8;
                    let c = rc.lookup(product, ids[new_right]);
                    if c == NO_CODE {
                        u32::MAX
                    } else {
                        (c << SMALL_KEY_BITS) | i as u32
                    }
                } else {
                    u32::MAX
                };
                keys[i] = ki;
                let mut kl = u32::MAX;
                if left < n {
                    let c = rc.lookup(ids[left], product);
                    if c != NO_CODE {
                        kl = (c << SMALL_KEY_BITS) | left as u32;
                    }
                    keys[left] = kl;
                }
                best = others.min(ki).min(kl);
            }
        }
        self.emit_compact_chain(ids, &next, n, out);
    }

    #[inline]
    fn merge_short_raw_general<const N: usize>(
        &self,
        g: &GeneralStorage,
        ids: &mut [u32; N],
        bytes: &[u8],
        out: &mut Vec<u32>,
    ) {
        let n = bytes.len();
        let mut next = [0u8; N];
        let mut prev = [0u8; N];
        let mut keys = [u64::MAX; N];
        let mut merged = [0u32; N];
        for i in 0..n {
            next[i] = (i + 1) as u8;
            prev[i] = (i as u8).wrapping_sub(1);
        }
        for i in 0..n - 1 {
            let val = g.byte_pair_initial(bytes[i], bytes[i + 1]);
            if val != NO_MERGE_VAL {
                keys[i] = (val & 0xffff_ffff_0000_0000) | i as u64;
                merged[i] = val as u32;
            }
        }
        if N <= 16 {
            loop {
                let mut best_key = u64::MAX;
                for &k in &keys[..n - 1] {
                    best_key = best_key.min(k);
                }
                if best_key == u64::MAX {
                    break;
                }
                let best = best_key as u32 as usize;
                let product = merged[best];
                let dead = next[best] as usize;
                let right = next[dead] as usize;
                let left = prev[best] as usize;
                if right < n {
                    g.prefetch(product, ids[right]);
                }
                if left < n {
                    g.prefetch(ids[left], product);
                }
                ids[best] = product;
                next[best] = right as u8;
                keys[dead] = u64::MAX;
                if right < n {
                    prev[right] = best as u8;
                    let val = g.lookup(product, ids[right]);
                    if val != NO_MERGE_VAL {
                        keys[best] = (val & 0xffff_ffff_0000_0000) | best as u64;
                        merged[best] = val as u32;
                    } else {
                        keys[best] = u64::MAX;
                    }
                } else {
                    keys[best] = u64::MAX;
                }
                if left < n {
                    let val = g.lookup(ids[left], product);
                    if val != NO_MERGE_VAL {
                        keys[left] = (val & 0xffff_ffff_0000_0000) | left as u64;
                        merged[left] = val as u32;
                    } else {
                        keys[left] = u64::MAX;
                    }
                }
            }
        } else {
            let mut best_key = min_key_u64(&keys, n - 1);
            while best_key != u64::MAX {
                let best = best_key as u32 as usize;
                let product = merged[best];
                let dead = next[best] as usize;
                let right = next[dead] as usize;
                let left = prev[best] as usize;
                if right < n {
                    g.prefetch(product, ids[right]);
                }
                if left < n {
                    g.prefetch(ids[left], product);
                }
                ids[best] = product;
                next[best] = right as u8;
                keys[dead] = u64::MAX;
                keys[best] = u64::MAX;
                if left < n {
                    keys[left] = u64::MAX;
                }
                let others = min_key_u64(&keys, n - 1);
                let mut kb = u64::MAX;
                if right < n {
                    prev[right] = best as u8;
                    let val = g.lookup(product, ids[right]);
                    if val != NO_MERGE_VAL {
                        kb = (val & 0xffff_ffff_0000_0000) | best as u64;
                        merged[best] = val as u32;
                    }
                }
                keys[best] = kb;
                let mut kl = u64::MAX;
                if left < n {
                    let val = g.lookup(ids[left], product);
                    if val != NO_MERGE_VAL {
                        kl = (val & 0xffff_ffff_0000_0000) | left as u64;
                        merged[left] = val as u32;
                    }
                    keys[left] = kl;
                }
                best_key = others.min(kb).min(kl);
            }
        }
        self.emit_compact_chain(ids, &next, n, out);
    }

    fn merge_raw_heap_into(&self, bytes: &[u8], out: &mut Vec<u32>) -> Result<()> {
        TL_MERGE_SCRATCH.with(|s| {
            let mut scratch = s.borrow_mut();
            scratch.symbols.clear();
            scratch.merge_candidates.clear();
            scratch.heap.clear();
            scratch.heap_buf.clear();

            if !self.byte_fallback {
                let byte_compact = self.merges.byte_compact();
                let n = bytes.len();
                scratch.symbols.reserve(n);
                scratch.merge_candidates.reserve(n);
                let mut prev_byte = 0u8;
                for (i, &byte) in bytes.iter().enumerate() {
                    let c = byte_compact[byte as usize];
                    if c == INVALID_TOKEN {
                        return Err(format!("byte 0x{byte:02x} has no token in vocabulary"));
                    }
                    scratch.symbols.push(MergeSymbol {
                        c,
                        prev: if i == 0 { -1 } else { (i - 1) as i32 },
                        next: if i == n - 1 { -1 } else { (i + 1) as i32 },
                    });
                    if i > 0 {
                        let candidate = match self.merges.storage() {
                            MergeStorage::RankCoded(rc) => {
                                let code = rc.byte_pair_code(prev_byte, byte);
                                if code == NO_CODE {
                                    NO_MERGE_CANDIDATE
                                } else {
                                    ((code as u64) << 32) | (code >> RANK_SUB_BITS) as u64
                                }
                            }
                            MergeStorage::General(g) => g.byte_pair_initial(prev_byte, byte),
                        };
                        scratch.merge_candidates.push(candidate);
                        if candidate != NO_MERGE_CANDIDATE {
                            scratch.heap_buf.push(Reverse(MergeEntry::new(
                                (candidate >> 32) as u32,
                                (i - 1) as u32,
                            )));
                        }
                    }
                    prev_byte = byte;
                }
                if n == 1 {
                    out.push(self.merges.unmap_id(scratch.symbols[0].c));
                    return Ok(());
                }
                scratch.merge_candidates.push(NO_MERGE_CANDIDATE);
                let mut tmp = std::mem::take(&mut scratch.heap_buf);
                scratch.heap.extend(tmp.drain(..));
                scratch.heap_buf = tmp;
                self.run_merge_loop(&mut scratch, out);
                return Ok(());
            }

            // `byte_fallback` raw path: split at any initial token without a compact ID.
            let flush_raw_run = |scratch: &mut MergeScratch, out: &mut Vec<u32>| {
                let n = scratch.symbols.len();
                if n == 0 {
                    return;
                }
                if n == 1 {
                    out.push(self.merges.unmap_id(scratch.symbols[0].c));
                    scratch.symbols.clear();
                    return;
                }
                scratch.merge_candidates.clear();
                scratch.merge_candidates.reserve(n);
                scratch.heap.clear();
                scratch.heap_buf.clear();
                for i in 0..n - 1 {
                    let candidate = self
                        .merges
                        .lookup_compact_priority(scratch.symbols[i].c, scratch.symbols[i + 1].c);
                    scratch.merge_candidates.push(candidate);
                    if candidate != NO_MERGE_CANDIDATE {
                        scratch
                            .heap_buf
                            .push(Reverse(MergeEntry::new((candidate >> 32) as u32, i as u32)));
                    }
                }
                scratch.merge_candidates.push(NO_MERGE_CANDIDATE);
                let mut tmp = std::mem::take(&mut scratch.heap_buf);
                scratch.heap.extend(tmp.drain(..));
                scratch.heap_buf = tmp;
                self.run_merge_loop(scratch, out);
                scratch.symbols.clear();
            };

            for &byte in bytes {
                let ext = self.byte_to_initial_token[byte as usize];
                if ext == INVALID_TOKEN {
                    return Err(format!("byte 0x{byte:02x} has no token in vocabulary"));
                }
                let c = self.merges.compact_id(ext);
                if c == INVALID_TOKEN {
                    flush_raw_run(&mut scratch, out);
                    out.push(ext);
                } else {
                    let index = scratch.symbols.len() as i32;
                    if let Some(previous) = scratch.symbols.last_mut() {
                        previous.next = index;
                    }
                    scratch.symbols.push(MergeSymbol {
                        c,
                        prev: index - 1,
                        next: -1,
                    });
                }
            }
            flush_raw_run(&mut scratch, out);
            Ok(())
        })
    }

    #[inline(always)]
    fn init_merge_heap(&self, scratch: &mut EncodedMergeScratch, n: usize) {
        let symbols = &scratch.symbols;
        let candidates = &mut scratch.merge_candidates;
        candidates.clear();
        candidates.reserve(n);
        scratch.heap.extend((0..n - 1).filter_map(|i| {
            // SAFETY: `i + 1 < n == symbols.len()`.
            let left = unsafe { symbols.get_unchecked(i) }.c;
            let right = unsafe { symbols.get_unchecked(i + 1) }.c;
            let candidate = self.merges.lookup_compact_priority(left, right);
            candidates.push(candidate);
            (candidate != NO_MERGE_CANDIDATE)
                .then(|| Reverse(MergeEntry::new((candidate >> 32) as u32, i as u32)))
        }));
        candidates.push(NO_MERGE_CANDIDATE);
    }

    #[inline(always)]
    fn run_merge_loop(&self, scratch: &mut MergeScratch, out: &mut Vec<u32>) {
        run_merge_loop_body!(self, scratch, out);
    }

    #[inline(always)]
    fn run_encoded_merge_loop(&self, scratch: &mut EncodedMergeScratch, out: &mut Vec<u32>) {
        run_merge_loop_body!(self, scratch, out);
    }

    #[inline]
    fn lookup_ignore_merges_byte_level(&self, text: &str) -> Option<TokenId> {
        let bytes = text.as_bytes();
        if bytes.len() <= 32 {
            let mut buf = [0u8; 64];
            let mut len = 0usize;
            let base = buf.as_mut_ptr();
            for &byte in bytes {
                let utf8 = BYTE_TO_UTF8[byte as usize];
                // SAFETY: `bytes.len() <= 32` and each byte advances `len` by 1 or 2,
                // so the 2-byte write at `len` stays within `len + 2 <= 64 == buf.len()`.
                unsafe {
                    std::ptr::copy_nonoverlapping(utf8.as_ptr(), base.add(len), 2);
                }
                len += BYTE_TO_UTF8_LEN[byte as usize] as usize;
            }
            return self.vocab_lookup.get(&self.packed_vocabulary, &buf[..len]);
        }

        let mut encoded = String::with_capacity(bytes.len() * 2);
        for &byte in bytes {
            encoded.push(BYTE_TO_CHAR[byte as usize]);
        }
        self.vocab_lookup
            .get(&self.packed_vocabulary, encoded.as_bytes())
    }

    #[cfg(test)]
    #[inline(always)]
    fn append_raw_bpe_ids(&self, raw_input: &str, out: &mut Vec<u32>) -> Result<()> {
        if raw_input.is_empty() {
            return Ok(());
        }

        let bpe_id = self.id;
        let hit = TL_FUSED_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            if c.bpe_id != bpe_id {
                self.prepare_fused_cache(&mut c);
            }
            c.get(raw_input, out)
        });
        if hit {
            return Ok(());
        }

        let start = out.len();
        if self.fused_cross_thread_cache.get_into(raw_input, out) {
            TL_FUSED_CACHE.with(|c| {
                let mut c = c.borrow_mut();
                if c.bpe_id != bpe_id {
                    self.prepare_fused_cache(&mut c);
                }
                c.insert(raw_input, &out[start..]);
            });
            return Ok(());
        }

        if self.ignore_merges
            && let Some(id) = self.lookup_ignore_merges_byte_level(raw_input)
        {
            out.push(id);
            return Ok(());
        }

        self.merge_all_raw_into(raw_input, out)?;

        let ids = &out[start..];
        TL_FUSED_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            if c.bpe_id != bpe_id {
                self.prepare_fused_cache(&mut c);
            }
            c.insert(raw_input, ids);
        });
        self.fused_cross_thread_cache
            .insert(raw_input.to_string(), ids.to_vec());

        Ok(())
    }

    pub(crate) fn append_scanned_bpe_ids(
        &self,
        input: &str,
        out: &mut Vec<u32>,
        use_parallel_cache: bool,
        scan: impl FnOnce(&mut EncodeStream<'_>) -> std::result::Result<(), crate::Error>,
    ) -> std::result::Result<(), crate::Error> {
        self.append_scanned_ids(
            input.len(),
            out,
            use_parallel_cache,
            PieceText::ByteLevel,
            scan,
        )
    }

    /// Streams raw pieces of `input_len` input bytes whose misses `text` resolves.
    pub(crate) fn append_scanned_ids(
        &self,
        input_len: usize,
        out: &mut Vec<u32>,
        use_parallel_cache: bool,
        text: PieceText,
        scan: impl FnOnce(&mut EncodeStream<'_>) -> std::result::Result<(), crate::Error>,
    ) -> std::result::Result<(), crate::Error> {
        // A sizing hint only: every flush reserves the four lanes per piece it writes. Short
        // inputs get that flush slack up front, so their one flush does not regrow the buffer.
        let flush_lanes = input_len.min(4 * FUSED_PIECE_CAPACITY);
        out.reserve(crate::output_capacity(input_len).max(flush_lanes));

        if use_parallel_cache {
            return TL_FUSED_PARALLEL_CACHE
                .with(|cache| self.append_scanned_bpe_ids_with_cache(out, cache, text, scan));
        }

        TL_FUSED_CACHE.with(|cache| self.append_scanned_bpe_ids_with_cache(out, cache, text, scan))
    }

    fn append_scanned_bpe_ids_with_cache(
        &self,
        out: &mut Vec<u32>,
        cache: &RefCell<FlatCache>,
        text: PieceText,
        scan: impl FnOnce(&mut EncodeStream<'_>) -> std::result::Result<(), crate::Error>,
    ) -> std::result::Result<(), crate::Error> {
        let mut cache = cache.borrow_mut();
        match text {
            PieceText::ByteLevel => {
                if cache.bpe_id != self.id {
                    self.prepare_fused_cache(&mut cache);
                }
            }
            PieceText::Replaced(replace) => {
                let cache_id = self
                    .replaced_cache_id(replace)
                    .ok_or_else(|| crate::Error::Model("model ID exceeds cache key".into()))?;
                // Raw-piece keys need no ByteLevel seeds; binding clears entries for other keys.
                if cache.bpe_id != cache_id {
                    cache.bind(cache_id);
                }
            }
        }

        let mut pending = MaybeUninit::<[MaybeUninit<FusedPiece>; FUSED_PIECE_CAPACITY]>::uninit();
        let pending = unsafe { &mut *pending.as_mut_ptr() };
        let mut stream = EncodeStream {
            model: self,
            cache: &mut cache,
            out,
            text,
            error: None,
            pending,
            pending_len: 0,
        };
        let result = scan(&mut stream);
        // Queued pieces own their bytes, even if a failed scan dropped its input buffer.
        if stream.pending_len != 0 {
            stream.flush();
        }
        // Pre-tokenization finishes before modeling in the generic path, so scanner errors take precedence.
        result?;
        stream
            .error
            .map_or(Ok(()), |error| Err(crate::Error::Model(error)))
    }

    #[inline(always)]
    fn append_cached_piece_bpe_ids(
        &self,
        cache: &mut FlatCache,
        input: &str,
        range: std::ops::Range<usize>,
        packed: u128,
        out: &mut Vec<u32>,
        use_cross_thread_cache: bool,
    ) -> Result<()> {
        if range.is_empty() {
            return Ok(());
        }
        if cache.get_direct_packed(packed, out) {
            return Ok(());
        }

        self.append_piece_bpe_ids_cache_miss(
            cache,
            input,
            range,
            packed,
            out,
            use_cross_thread_cache,
        )
    }

    #[cold]
    #[inline(never)]
    fn append_piece_bpe_ids_cache_miss(
        &self,
        cache: &mut FlatCache,
        input: &str,
        range: std::ops::Range<usize>,
        packed: u128,
        out: &mut Vec<u32>,
        use_cross_thread_cache: bool,
    ) -> Result<()> {
        if packed != EMPTY_SHORT_KEY && cache.get_packed_probed(packed, out) {
            return Ok(());
        }
        self.append_uncached_piece_bpe_ids(cache, input, range, packed, out, use_cross_thread_cache)
    }

    #[cold]
    #[inline(never)]
    fn append_uncached_piece_bpe_ids(
        &self,
        cache: &mut FlatCache,
        input: &str,
        range: std::ops::Range<usize>,
        packed: u128,
        out: &mut Vec<u32>,
        use_cross_thread_cache: bool,
    ) -> Result<()> {
        let text = &input[range];
        if packed == EMPTY_SHORT_KEY && cache.get_piece(text, packed, out) {
            return Ok(());
        }

        let start = out.len();
        if use_cross_thread_cache && self.fused_cross_thread_cache.get_into(text, out) {
            cache.insert_piece(text, packed, &out[start..]);
            return Ok(());
        }

        if self.ignore_merges
            && let Some(id) = self.lookup_ignore_merges_byte_level(text)
        {
            out.push(id);
            cache.insert_piece(text, packed, &out[start..]);
            return Ok(());
        }

        self.merge_all_raw_into(text, out)?;
        cache.insert_piece(text, packed, &out[start..]);
        if use_cross_thread_cache {
            self.fused_cross_thread_cache
                .insert(text.to_string(), out[start..].to_vec());
        }
        Ok(())
    }

    // Raw-piece results depend on the replacement as well as the model, so each pair binds
    // its own cache ID. The top bit keeps them disjoint from the counter IDs ByteLevel uses.
    pub(crate) fn replaced_cache_id(&self, replace: Option<CharReplace>) -> Option<usize> {
        let id = u64::from(u32::try_from(self.id).ok()?);
        let replace = match replace {
            Some(CharReplace { from, to }) if from.is_ascii() => {
                1 << 28 | u64::from(from) << 21 | u64::from(to)
            }
            Some(_) => return None,
            None => 0,
        };
        usize::try_from(1 << 63 | replace << 32 | id).ok()
    }

    #[inline(always)]
    fn append_stream_miss(
        &self,
        text: PieceText,
        cache: &mut FlatCache,
        input: &str,
        range: std::ops::Range<usize>,
        packed: u128,
        out: &mut Vec<u32>,
    ) -> Result<()> {
        match text {
            PieceText::ByteLevel => {
                self.append_uncached_piece_bpe_ids(cache, input, range, packed, out, false)
            }
            PieceText::Replaced(replace) => {
                self.append_uncached_replaced_piece_ids(cache, &input[range], packed, out, replace)
            }
        }
    }

    // Caches under the raw piece: replacing one ASCII byte is a function of the raw bytes,
    // so a raw key determines the model text and its IDs without normalizing hits.
    #[cold]
    #[inline(never)]
    fn append_uncached_replaced_piece_ids(
        &self,
        cache: &mut FlatCache,
        raw: &str,
        packed: u128,
        out: &mut Vec<u32>,
        replace: Option<CharReplace>,
    ) -> Result<()> {
        if packed == EMPTY_SHORT_KEY && cache.get_piece(raw, packed, out) {
            return Ok(());
        }
        let start = out.len();
        match replace {
            Some(CharReplace { from, to }) if raw.as_bytes().contains(&from) => {
                if raw.len() <= 15 {
                    let mut buffer = [0u8; 15 * 4];
                    let mut len = 0;
                    for &byte in raw.as_bytes() {
                        if byte == from {
                            len += to.encode_utf8(&mut buffer[len..]).len();
                        } else {
                            buffer[len] = byte;
                            len += 1;
                        }
                    }
                    // SAFETY: replacing ASCII bytes with whole characters keeps UTF-8 valid.
                    let text = unsafe { std::str::from_utf8_unchecked(&buffer[..len]) };
                    self.append_model_piece_ids(text, out)?;
                } else {
                    let mut to_utf8 = [0u8; 4];
                    let text = raw.replace(char::from(from), to.encode_utf8(&mut to_utf8));
                    self.append_model_piece_ids(&text, out)?;
                }
            }
            _ => self.append_model_piece_ids(raw, out)?,
        }
        cache.insert_piece(raw, packed, &out[start..]);
        Ok(())
    }

    // The uncached result of `append_bpe_ids`: an exact vocabulary token, else merges.
    fn append_model_piece_ids(&self, text: &str, out: &mut Vec<u32>) -> Result<()> {
        if let Some(token) = self.next_match(text)
            && self.token_length_matches(token, text.len())
        {
            out.push(token);
            return Ok(());
        }
        self.merge_all_encoded_into(text, out)
    }

    fn prepare_fused_cache(&self, cache: &mut FlatCache) {
        let parallel = cache.direct_cache.len() == PARALLEL_DIRECT_CACHE_SIZE;
        cache.bind(self.id);
        // Seeds land in random slots of tables far larger than the CPU caches, so each pass
        // prefetches the slot of a seed it reaches a few iterations later.
        const AHEAD: usize = 32;
        let seeds = &self.fused_cache_seeds;
        let ahead = |index: usize| index.checked_sub(AHEAD).map(|index| seeds[index].0);
        for (index, &(key, id)) in seeds.iter().enumerate().rev() {
            if let Some(next) = ahead(index) {
                cache.prefetch_direct(
                    cache
                        .direct_cache
                        .as_ptr()
                        .wrapping_add(cache.direct_index(next)),
                );
            }
            cache.insert_direct(key, &[id]);
        }
        let prefetch_probed = |cache: &FlatCache, index: usize| {
            if let Some(next) = ahead(index) {
                cache.prefetch_direct(
                    cache
                        .probed_cache
                        .as_ptr()
                        .wrapping_add(probed_cache_index(next)),
                );
            }
        };
        if parallel {
            for (index, &(key, id)) in seeds.iter().enumerate().rev() {
                prefetch_probed(cache, index);
                // SAFETY: direct_index masks into the fixed power-of-two direct cache.
                let slot = unsafe { cache.direct_cache.get_unchecked(cache.direct_index(key)) };
                if slot.key != [key as u64, (key >> 64) as u64] {
                    cache.insert_packed_probed(key, &[id]);
                }
            }
        } else {
            for (index, &(key, id)) in seeds.iter().enumerate().rev() {
                prefetch_probed(cache, index);
                if id as usize >= FUSED_CACHE_PROBED_SEED_LIMIT {
                    continue;
                }
                cache.insert_packed_probed(key, &[id]);
            }
        }
    }

    pub(crate) fn append_split_bpe_ids(
        &self,
        buffer: &str,
        splits: &[crate::pre_tokenized::Split],
        out: &mut Vec<u32>,
    ) -> Result<()> {
        out.reserve(buffer.len().saturating_add(splits.len()).saturating_add(3));
        let bpe_id = self.id;
        TL_FUSED_CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            if cache.bpe_id != bpe_id {
                self.prepare_fused_cache(&mut cache);
            }

            for split in splits {
                if let Some(id) = split.token_id {
                    out.push(id);
                } else if !split.range.is_empty() {
                    let packed = pack_short_range(buffer, split.range.start, split.range.end);
                    self.append_cached_piece_bpe_ids(
                        &mut cache,
                        buffer,
                        split.range.clone(),
                        packed,
                        out,
                        true,
                    )?;
                }
            }
            Ok(())
        })
    }

    /// Returns the vocabulary text for an ID.
    pub fn id_to_token(&self, id: u32) -> Option<&str> {
        self.packed_vocabulary.get(id)
    }

    /// Returns the UTF-8 bytes of a vocabulary token without revalidating them.
    pub(crate) fn id_to_token_bytes(&self, id: u32) -> Option<&[u8]> {
        self.packed_vocabulary.get_bytes(id)
    }

    /// Returns the vocabulary ID for exact token text.
    pub fn token_to_id(&self, token: &str) -> Option<u32> {
        self.vocab_lookup
            .get(&self.packed_vocabulary, token.as_bytes())
    }

    /// Returns the number of entries in the model vocabulary.
    pub fn vocab_size(&self) -> usize {
        self.packed_vocabulary.len()
    }
}

impl Clone for Bpe {
    fn clone(&self) -> Self {
        Self {
            // Cache entries depend only on the immutable tables copied below, so the clone
            // shares the ID and reuses thread-local caches its original already filled.
            id: self.id,
            matcher: self.matcher.clone(),
            unmerge_map: self.unmerge_map.clone(),
            token_lens: self.token_lens.clone(),
            cross_thread_cache: CrossThreadCache::new(),
            fused_cross_thread_cache: CrossThreadCache::new(),
            packed_vocabulary: self.packed_vocabulary.clone(),
            vocab_lookup: self.vocab_lookup.clone(),
            bmp_char_token: self.bmp_char_token.clone(),
            byte_to_initial_token: self.byte_to_initial_token,
            byte_fallback_token_ids: self.byte_fallback_token_ids,
            single_char_token: self.single_char_token,
            merges: self.merges.clone(),
            ranked_merges: self.ranked_merges,
            fused_cache_seeds: self.fused_cache_seeds.clone(),
            ignore_merges: self.ignore_merges,
            byte_fallback: self.byte_fallback,
            bigram_bridge_table: self.bigram_bridge_table.clone(),
        }
    }
}

impl fmt::Debug for Bpe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bpe")
            .field("vocab_size", &self.token_lens.len())
            .field("merges", &self.merges.len())
            .finish()
    }
}

impl PartialEq for Bpe {
    fn eq(&self, other: &Self) -> bool {
        self.matcher == other.matcher
            && self.merges == other.merges
            && self.unmerge_map == other.unmerge_map
            // Equal compact-length sentinels can hide different original token lengths.
            && (0..self.packed_vocabulary.len())
                .map(|id| self.packed_vocabulary.len_at(id))
                .eq((0..other.packed_vocabulary.len()).map(|id| other.packed_vocabulary.len_at(id)))
            && self.ignore_merges == other.ignore_merges
            && self.byte_fallback == other.byte_fallback
    }
}

mod encode;
mod huge_page_buf;
mod merges;
mod snapshot;

pub(crate) use snapshot::NativeBpeTables;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_structs::ModelConfig;
    use crate::{Tokenizer, TruncationDirection};
    use serde_json::json;

    fn ids(bpe: &Bpe, input: &str) -> Result<Vec<u32>> {
        let mut out = Vec::new();
        bpe.append_bpe_ids(input, &mut out)?;
        Ok(out)
    }

    #[test]
    fn packed_vocabulary_byte_lookup_preserves_bounds_and_validation() {
        let tokens = ["", "é", "Ġ", "last"];
        let arena = PackedVocabulary::from_strings(&tokens).unwrap();
        for (id, token) in tokens.iter().enumerate() {
            assert_eq!(arena.get_bytes(id as u32), Some(token.as_bytes()));
            assert_eq!(
                arena.get_bytes(id as u32),
                arena.get(id as u32).map(str::as_bytes)
            );
        }
        for id in [tokens.len() as u32, u32::MAX] {
            assert_eq!(arena.get_bytes(id), None);
            assert_eq!(arena.get(id), None);
        }
        for (bytes, offsets) in [
            (vec![0xff], vec![0, 1]),
            ("é".as_bytes().to_vec(), vec![0, 1, 2]),
            (b"ab".to_vec(), vec![0, 3, 2]),
            (b"ab".to_vec(), vec![0, 2, 1, 2]),
        ] {
            let mut bmp = vec![INVALID_TOKEN; 0x10000];
            assert!(PackedVocabulary::from_parts(bytes, offsets, &mut bmp).is_err());
        }
    }

    #[test]
    fn vocab_lookup_probes_arena_slices_without_string_keys() {
        let tokens = ["a", "ab", "é", ""];
        let arena = PackedVocabulary::from_strings(&tokens).unwrap();
        let lookup = VocabLookup::from_arena(&arena).unwrap();
        assert_eq!(lookup.get(&arena, b"ab"), Some(1));
        assert_eq!(lookup.get(&arena, "é".as_bytes()), Some(2));
        assert_eq!(lookup.get(&arena, b""), Some(3));
        assert_eq!(lookup.get(&arena, b"missing"), None);

        let mut slots = Vec::new();
        let mut hashes = Vec::new();
        let mut ids = Vec::new();
        for (slot, (&hash, &id)) in lookup.hashes.iter().zip(lookup.ids.iter()).enumerate() {
            if hash != EMPTY_VOCAB_HASH {
                slots.push(slot as u32);
                hashes.push(hash);
                ids.push(id);
            }
        }
        let restored = VocabLookup::from_cached_slots(
            &arena,
            lookup.hashes.len() as u32,
            &slots,
            &hashes,
            &ids,
        )
        .unwrap();
        assert_eq!(restored.get(&arena, b"a"), Some(0));
        assert!(
            VocabLookup::from_arena(&PackedVocabulary::from_strings(&["dup", "dup"]).unwrap())
                .is_err()
        );
        let mut empty_hashes = hashes.clone();
        empty_hashes[0] = EMPTY_VOCAB_HASH;
        assert!(
            VocabLookup::from_cached_slots(
                &arena,
                lookup.hashes.len() as u32,
                &slots,
                &empty_hashes,
                &ids,
            )
            .is_err()
        );
    }

    #[test]
    fn empty_input() {
        let bpe = test_bpe();
        assert_eq!(ids(&bpe, "").unwrap(), Vec::<u32>::new());
        let mut raw = Vec::new();
        bpe.append_raw_bpe_ids("", &mut raw).unwrap();
        assert!(raw.is_empty());
    }

    #[test]
    fn packed_bridge_table_preserves_every_pair() {
        let vocabulary = ["aé中", "<0xFF><0x00>z"];
        for fallback in [false, true] {
            let table = build_bigram_bridge_table(&vocabulary, fallback);
            assert_eq!(std::mem::size_of_val(&*table.bridgeable), 8192);
            let mut expected = [false; 65536];
            for token in &vocabulary {
                for pair in token.as_bytes().windows(2) {
                    expected[pair[0] as usize * 256 + pair[1] as usize] = true;
                }
            }
            if fallback {
                expected[255 * 256] = true;
                expected[b'z' as usize] = true;
            }
            for prev in 0u16..256 {
                for cur in 0u16..256 {
                    assert_eq!(
                        table.is_bridgeable(prev as u8, cur as u8),
                        expected[prev as usize * 256 + cur as usize],
                    );
                }
            }
        }
        let mut table = BigramBridgeTable {
            bridgeable: Box::new([0; 1024]),
        };
        for pair in (0..65536).step_by(2) {
            table.insert((pair / 256) as u8, pair as u8);
        }
        for pair in 0..65536 {
            assert_eq!(
                table.is_bridgeable((pair / 256) as u8, pair as u8),
                pair % 2 == 0
            );
        }
    }

    #[test]
    fn compact_token_lengths_preserve_long_matches() {
        let lengths = [1usize, 254, 255, 256, u16::MAX as usize];
        let vocab: Vocab = lengths
            .iter()
            .enumerate()
            .map(|(id, &len)| ("a".repeat(len), id as u32))
            .collect();
        let bpe = Bpe::build(&vocab, HashMap::new(), false, true).unwrap();
        assert_eq!(bpe.token_lens.as_slice(), [1, 254, 255, 255, 255]);
        for (id, &len) in lengths.iter().enumerate() {
            assert!(bpe.token_length_matches(id as u32, len));
            assert!(!bpe.token_length_matches(id as u32, len - 1));
            assert!(!bpe.token_length_matches(id as u32, len + 1));
            assert_eq!(ids(&bpe, &"a".repeat(len)).unwrap(), [id as u32]);
        }
        let oversized = HashMap::from([("a".repeat(65536), 0)]);
        assert!(
            Bpe::build(&oversized, HashMap::new(), false, true)
                .unwrap_err()
                .contains("exceeds u16::MAX")
        );
    }

    pub(super) fn test_bpe() -> Bpe {
        let vocab: Vocab = [
            ("a", 0),
            ("b", 1),
            ("c", 2),
            ("d", 3),
            ("ab", 4),
            ("cd", 5),
            ("abcd", 6),
        ]
        .into_iter()
        .map(|(s, id)| (s.to_string(), id))
        .collect();

        let merges: Vec<Value> = vec![
            Value::String("a b".into()),
            Value::String("c d".into()),
            Value::String("ab cd".into()),
        ];

        let merge_map = parse_merges(&vocab, &merges).unwrap();
        Bpe::new(&vocab, merge_map).unwrap()
    }

    #[test]
    fn mismatched_final_merge_is_not_an_exact_token() {
        let vocab: Vocab = [("a", 0), ("b", 1), ("ab", 2)]
            .into_iter()
            .map(|(text, token)| (text.to_string(), token))
            .collect();
        let merge_map = HashMap::from([((0, 1), (0, 0))]);
        let bpe = Bpe::build(&vocab, merge_map, false, false).unwrap();

        assert_eq!(bpe.next_match("ab"), None);
    }

    #[test]
    fn multi_merge_tokens_are_exact_tokens_and_fused_seeds() {
        // `abc` needs two merges; `bcd` is reachable only through `b c` and `bc d`.
        let vocab: Vocab = [
            ("a", 0),
            ("b", 1),
            ("c", 2),
            ("d", 3),
            ("ab", 4),
            ("abc", 5),
            ("bc", 6),
            ("bcd", 7),
        ]
        .into_iter()
        .map(|(text, token)| (text.to_string(), token))
        .collect();
        let merge_map = HashMap::from([
            ((0, 1), (0, 4)),
            ((4, 2), (1, 5)),
            ((1, 2), (2, 6)),
            ((6, 3), (3, 7)),
        ]);
        let bpe = Bpe::build(&vocab, merge_map, false, false).unwrap();

        for (text, token) in [("abc", 5), ("bcd", 7)] {
            assert_eq!(bpe.next_match(text), Some(token));
            assert_eq!(ids(&bpe, text).unwrap(), vec![token]);
            let key = pack_short_key(text).unwrap();
            assert!(bpe.fused_cache_seeds.contains(&(key, token)));
        }
    }

    #[test]
    fn cache_preserves_direct_and_long_map_values() {
        let mut cache = FlatCache::new();
        let short = "four-token-hit";
        let short_ids = [1, 2, 3, 4];
        let packed = pack_short_key(short).unwrap();
        cache.insert(short, &short_ids);
        let direct_index = cache.direct_index(packed);
        cache.direct_cache[direct_index] = DirectCacheSlot::default();

        let mut out = Vec::new();
        assert!(cache.get(short, &mut out));
        assert_eq!(out, short_ids);
        out.clear();
        assert!(cache.get(short, &mut out));
        assert_eq!(out, short_ids);

        let long_piece = "a fused cache key longer than fifteen bytes";
        let long_ids = [5, 6, 7];
        cache.insert(long_piece, &long_ids);
        out.clear();
        assert!(cache.get(long_piece, &mut out));
        assert_eq!(out, long_ids);

        cache.clear();
        out.clear();
        assert!(!cache.get(short, &mut out));
        assert!(!cache.get(long_piece, &mut out));
    }

    #[test]
    fn fresh_cache_is_empty_and_only_a_rebind_clears() {
        let mut cache = FlatCache::new();
        let mut out = Vec::new();
        for key in [
            "a",
            "four-token-hit",
            "a fused cache key longer than fifteen bytes",
        ] {
            assert!(!cache.get(key, &mut out));
        }
        assert!(cache.direct_cache.iter().all(|slot| slot.key == [0; 2]));
        assert!(cache.probed_cache.iter().all(|slot| slot.key == [0; 2]));

        cache.bind(7);
        cache.insert("kept", &[1, 2]);
        assert!(cache.get("kept", &mut out));
        cache.bind(8);
        assert_eq!(cache.bpe_id, 8);
        assert!(!cache.get("kept", &mut out));
        assert_eq!(out, [1, 2]);
    }

    #[test]
    fn clone_keeps_thread_local_caches_warm() {
        let bpe = test_bpe();
        let clone = bpe.clone();
        assert_eq!(clone.id, bpe.id);
        let marker = "cache marker";
        let marked = |cache: &'static std::thread::LocalKey<RefCell<FlatCache>>| {
            cache.with(|cache| cache.borrow_mut().get(marker, &mut Vec::new()))
        };

        // A marker no model would insert survives only if the clone does not rebind the cache.
        assert_eq!(ids(&bpe, "abab").unwrap(), [4, 4]);
        TL_BPE_CACHE.with(|cache| cache.borrow_mut().insert(marker, &[9]));
        assert_eq!(ids(&clone, "abab").unwrap(), [4, 4]);
        assert_eq!(ids(&clone, "cdcd").unwrap(), [5, 5]);
        assert!(marked(&TL_BPE_CACHE));

        let mut out = Vec::new();
        bpe.append_raw_bpe_ids("abab", &mut out).unwrap();
        TL_FUSED_CACHE.with(|cache| cache.borrow_mut().insert(marker, &[9]));
        clone.append_raw_bpe_ids("cdcd", &mut out).unwrap();
        clone
            .append_scanned_bpe_ids("abab", &mut out, false, |stream| {
                unsafe { stream.push("abab", 0, 4) };
                Ok(())
            })
            .unwrap();
        assert_eq!(out, [4, 4, 5, 5, 4, 4]);
        assert!(marked(&TL_FUSED_CACHE));

        // A separately built model, even with equal tables, still takes the caches over.
        let other = test_bpe();
        assert_ne!(other.id, bpe.id);
        assert_eq!(ids(&other, "abab").unwrap(), [4, 4]);
        other.append_raw_bpe_ids("abab", &mut out).unwrap();
        assert!(!marked(&TL_BPE_CACHE) && !marked(&TL_FUSED_CACHE));
    }

    // Every byte is its own token and nothing merges: one ID per input byte, three times
    // the output a large input is sized for.
    fn byte_token_tokenizer(split: bool) -> Tokenizer {
        let vocab: serde_json::Map<String, Value> = (0..=255u8)
            .map(|byte| (BYTE_TO_CHAR[byte as usize].to_string(), json!(byte)))
            .collect();
        let byte_level = json!({"type":"ByteLevel", "add_prefix_space":false, "use_regex":!split});
        let pre_tokenizer = if split {
            json!({"type":"Sequence", "pretokenizers":[
                {"type":"Split", "pattern":{"Regex":"\\s+|\\S+"},
                 "behavior":"Isolated", "invert":false},
                byte_level
            ]})
        } else {
            byte_level
        };
        Tokenizer::from_json(json!({
            "model":{"type":"BPE", "vocab":vocab, "merges":[]},
            "pre_tokenizer":pre_tokenizer
        }))
        .unwrap()
    }

    #[test]
    fn token_dense_output_outgrows_its_size_hint() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut noise = String::new();
        while noise.len() < 70_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let palette = [
                'a', 'Z', '7', '!', ' ', ' ', '\n', 'é', '中', '😀', '\u{301}',
            ];
            noise.push(palette[(state >> 32) as usize % palette.len()]);
            if state.is_multiple_of(97) {
                noise.push_str("an-unbroken-piece-longer-than-fifteen-bytes");
            }
        }
        let mut inputs = vec![noise];
        for len in [1usize, 2, 5, 255, 256, 257, 1_000, 20_000, 70_000] {
            inputs.push("a1!".repeat(len.div_ceil(3)));
            inputs.push("a b\n".repeat(len.div_ceil(4)));
        }
        let expected = |input: &str| input.bytes().map(u32::from).collect::<Vec<_>>();

        for split in [false, true] {
            let tokenizer = byte_token_tokenizer(split);
            for input in &inputs {
                for parallel_cache in [false, true] {
                    let ids = tokenizer.try_encode_fused_bpe(input, parallel_cache);
                    assert_eq!(ids.unwrap(), Some(expected(input)));
                }
            }
            let (ids, lengths) = tokenizer.encode_batch_ragged(&inputs, false).unwrap();
            assert_eq!(lengths, inputs.iter().map(String::len).collect::<Vec<_>>());
            assert_eq!(ids, expected(&inputs.concat()));
            let (ids, lengths) = tokenizer.encode_batch_ragged(&inputs[..1], false).unwrap();
            assert_eq!(
                (ids, lengths),
                (expected(&inputs[0]), vec![inputs[0].len()])
            );
        }
    }

    #[test]
    fn scanned_pieces_reserve_their_own_output() {
        let tokenizer = byte_token_tokenizer(false);
        let bpe = tokenizer.model().bpe().unwrap();
        let input = "a1!b2?c3.".repeat(700);
        for parallel_cache in [false, true] {
            // No size hint and no capacity: each flush must make room for its four-lane writes.
            // Pieces of two to five bytes first miss mid-batch, then hit as four-lane values.
            let mut out = Vec::new();
            bpe.append_scanned_bpe_ids("", &mut out, parallel_cache, |stream| {
                let mut start = 0;
                for width in [1, 1, 2, 1, 4, 3, 1, 5, 1, 1].into_iter().cycle() {
                    let end = (start + width).min(input.len());
                    unsafe { stream.push(&input, start, end) };
                    start = end;
                    if start == input.len() {
                        break;
                    }
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(out, input.bytes().map(u32::from).collect::<Vec<_>>());
        }
    }

    #[test]
    fn probed_cache_packed_values_preserve_boundaries() {
        let mut cache = FlatCache::new();
        let key = pack_short_key("dtype-boundary").unwrap();
        let values = [
            vec![],
            vec![0],
            vec![(1 << 31) - 1, (1 << 31) - 1],
            vec![1 << 31],
            vec![0, u32::MAX],
            vec![u32::MAX, 0],
            vec![0, 1, u32::MAX],
            vec![0, 1, 2, 3],
            vec![0, 1, 2, 3, 4],
            vec![u32::MAX; u16::MAX as usize],
            vec![u32::MAX],
        ];
        for ids in values {
            assert!(cache.insert_packed_probed(key, &ids));
            let mut out = Vec::with_capacity(4);
            out.push(123);
            assert!(cache.get_packed_probed(key, &mut out));
            assert_eq!(&out[1..], ids);
            assert_eq!(cache.count, 1);
        }
        assert!(!cache.insert_packed_probed(key, &vec![0; u16::MAX as usize + 1]));
        cache.clear_probed();
        let mut out = Vec::with_capacity(4);
        assert!(!cache.get_packed_probed(key, &mut out));
        assert_eq!(cache.count, 0);
        assert!(cache.pool.is_empty());
    }

    #[test]
    fn probed_cache_packed_keys_resolve_collisions() {
        for high in [false, true] {
            let mut homes = HashMap::new();
            let (first, second) = (1..=PROBED_CACHE_SIZE + 1)
                .find_map(|value| {
                    let key = if high {
                        123 | (value as u128) << 64
                    } else {
                        value as u128 | 123u128 << 64
                    };
                    homes
                        .insert(probed_cache_index(key), key)
                        .map(|old| (old, key))
                })
                .unwrap();
            let mut cache = FlatCache::new();
            assert!(cache.insert_packed_probed(first, &[7, 8]));
            assert!(cache.insert_packed_probed(second, &[u32::MAX]));
            for (key, expected) in [(first, vec![7, 8]), (second, vec![u32::MAX])] {
                let mut out = Vec::with_capacity(4);
                assert!(cache.get_packed_probed(key, &mut out));
                assert_eq!(out, expected);
            }
            assert_eq!(cache.count, 2);
        }
    }

    #[test]
    fn rejects_out_of_range_merge_token_ids() {
        let vocab: Vocab = [("a".to_string(), 0), ("b".to_string(), 1)]
            .into_iter()
            .collect();

        for (left, right, merged) in [(2, 1, 0), (0, 2, 0), (0, 1, 2)] {
            let merge_map = HashMap::from([((left, right), (0, merged))]);
            assert_eq!(
                Bpe::new(&vocab, merge_map).unwrap_err(),
                "merge token id exceeds vocabulary size"
            );
        }
    }

    #[test]
    fn merges_preserve_rank_order_and_cached_results() {
        let bpe = test_bpe();
        for (text, expected) in [
            ("", vec![]),
            ("a", vec![0]),
            ("d", vec![3]),
            ("ab", vec![4]),
            ("cd", vec![5]),
            ("abcd", vec![6]),
            ("abc", vec![4, 2]),
            ("abab", vec![4, 4]),
        ] {
            for _ in 0..2 {
                assert_eq!(ids(&bpe, text).unwrap(), expected, "{text:?}");
            }
        }
    }

    #[test]
    fn string_and_array_merge_formats_encode_identically() {
        for merges in [serde_json::json!(["a b"]), serde_json::json!([["a", "b"]])] {
            let config: ModelConfig = serde_json::from_value(serde_json::json!({
                "type":"BPE", "vocab":{"a":0,"b":1,"ab":2}, "merges":merges,
            }))
            .unwrap();
            let ModelConfig::Bpe(bpe) = config else {
                panic!("expected a BPE model");
            };
            assert_eq!(ids(&bpe, "ab").unwrap(), [2]);
        }
    }

    #[test]
    fn byte_hash_keeps_little_endian_words_and_byte_tail() {
        let mix = |state: u64, word: u64| state.wrapping_add(word).wrapping_mul(0x517cc1b727220a95);
        let first = mix(17, 0x6867_6665_6463_6261);
        let second = mix(first, 0x706f_6e6d_6c6b_6a69);
        assert_eq!(fx_hash_bytes(b"", 17), 17);
        assert_eq!(fx_hash_bytes(b"abc", 17), mix(mix(mix(17, 97), 98), 99));
        assert_eq!(fx_hash_bytes(b"abcdefgh", 17), first);
        assert_eq!(fx_hash_bytes(b"abcdefghi", 17), mix(first, b'i' as u64));
        assert_eq!(fx_hash_bytes(b"abcdefghijklmnop", 17), second);
        assert_eq!(
            fx_hash_bytes(b"abcdefghijklmnopq", 17),
            mix(second, b'q' as u64)
        );
        let bytes: Vec<_> = (0..136).map(|i| (i * 131 + 19) as u8).collect();
        for start in 0..8 {
            for len in 0..=128 {
                let input = &bytes[start..start + len];
                for initial in [0, 17, u64::MAX, 0x0123_4567_89ab_cdef] {
                    let mut expected = initial;
                    let (words, tail) = input.as_chunks::<8>();
                    for &word in words {
                        expected = mix(expected, u64::from_le_bytes(word));
                    }
                    for &byte in tail {
                        expected = mix(expected, byte as u64);
                    }
                    assert_eq!(fx_hash_bytes(input, initial), expected);
                }
            }
        }
    }

    #[test]
    fn merge_entry_equality_matches_heap_priority() {
        assert_eq!(std::mem::size_of::<MergeEntry>(), 8);
        let first = MergeEntry::new(7, 3);
        let stale = MergeEntry::new(7, 3);
        let later = MergeEntry::new(7, 4);
        assert!(first == stale);
        assert_eq!(first.cmp(&stale), std::cmp::Ordering::Equal);
        assert!(first < later);
        assert!(first != later);
    }

    fn merge_all_encoded_heap_into(bpe: &Bpe, input: &str, out: &mut Vec<u32>) -> Result<()> {
        if input.is_empty() {
            return Ok(());
        }
        let mut scratch = EncodedMergeScratch::default();
        bpe.for_each_initial_token(input, |ext| {
            let c = bpe.merges.compact_id(ext);
            if c == INVALID_TOKEN {
                bpe.flush_encoded_heap_run(&mut scratch, out);
                out.push(ext);
            } else {
                scratch.push_encoded_symbol(c);
            }
        })?;
        bpe.flush_encoded_heap_run(&mut scratch, out);
        Ok(())
    }

    #[test]
    fn heap_merges_preserve_stale_neighbors_rank_holes_and_shared_results() {
        let model = json!({
            "type": "BPE",
            "vocab": {"a":0,"b":1,"c":2,"d":3,"ab":4,"bc":5,"abc":6,"cd":7,"abcd":8,"bd":9,"aa":10},
            "merges": [["a","b"],["b","c"],["a","b"],["ab","c"],["a","bc"],["c","d"],["ab","cd"],["abc","d"],["b","d"],["a","a"]]
        });
        let original: Bpe = serde_json::from_value(model.clone()).unwrap();
        let restored = NativeBpeTables::from_model(&original)
            .unwrap()
            .into_model()
            .unwrap();
        let reference = tokenizers::Tokenizer::from_bytes(
            serde_json::to_vec(&json!({"model": model})).unwrap(),
        )
        .unwrap();
        for bpe in [&original, &original.clone(), &restored] {
            for len in [0, 1, 2, 3, 15, 16, 31, 32, 33, 127, 1024] {
                for seed in 0..16u64 {
                    let mut state = seed + 1;
                    let input: String = (0..len)
                        .map(|_| {
                            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                            b"abcd"[(state >> 32) as usize % 4] as char
                        })
                        .collect();
                    let expected = reference.encode(input.as_str(), false).unwrap();
                    let mut encoded = Vec::new();
                    bpe.merge_all_encoded_into(&input, &mut encoded).unwrap();
                    assert_eq!(encoded, expected.get_ids(), "encoded len={len} seed={seed}");
                    let mut raw = Vec::new();
                    bpe.merge_all_raw_into(&input, &mut raw).unwrap();
                    assert_eq!(raw, expected.get_ids(), "raw len={len} seed={seed}");
                }
            }
        }
    }

    #[test]
    fn heap_rank_sentinel_does_not_reactivate_removed_symbols() {
        let vocab = [("a", 0), ("b", 1), ("c", 2), ("ab", 3), ("bc", 4)]
            .into_iter()
            .map(|(text, id)| (text.to_owned(), id))
            .collect();
        for (rules, unit, unit_expected) in [
            (
                HashMap::from([((0, 1), (0, 3)), ((1, 2), (u32::MAX, 4))]),
                "abc",
                vec![3, 2],
            ),
            (
                HashMap::from([((0, 1), (u32::MAX, 3)), ((1, 2), (0, 4))]),
                "abc",
                vec![0, 4],
            ),
            (HashMap::from([((0, 1), (u32::MAX, 3))]), "ab", vec![3]),
        ] {
            let bpe = Bpe::new(&vocab, rules).unwrap();
            for repeats in [1usize, 6, 18] {
                let input = unit.repeat(repeats);
                let expected: Vec<u32> = std::iter::repeat_n(&unit_expected, repeats)
                    .flatten()
                    .copied()
                    .collect();

                let mut encoded = Vec::new();
                bpe.merge_all_encoded_into(&input, &mut encoded).unwrap();
                assert_eq!(encoded, expected, "encoded repeats={repeats}");

                let mut heap = Vec::new();
                merge_all_encoded_heap_into(&bpe, &input, &mut heap).unwrap();
                assert_eq!(heap, expected, "heap repeats={repeats}");

                // Raw heap path (len >= 32) also preserves `rank == u32::MAX` candidates.
                if input.len() >= 32 {
                    let mut raw = Vec::new();
                    bpe.merge_all_raw_into(&input, &mut raw).unwrap();
                    assert_eq!(raw, expected, "raw repeats={repeats}");
                }
            }
        }
    }

    #[test]
    fn heap_rank_ties_resolve_the_current_pair_after_neighbors_change() {
        let vocab = [
            ("a", 0),
            ("b", 1),
            ("c", 2),
            ("d", 3),
            ("ab", 4),
            ("bc", 5),
            ("abc", 6),
            ("abcd", 7),
        ]
        .into_iter()
        .map(|(text, id)| (text.to_owned(), id))
        .collect();
        let rules = HashMap::from([
            ((0, 1), (1, 4)),
            ((1, 2), (0, 5)),
            ((0, 5), (1, 6)),
            ((6, 3), (1, 7)),
        ]);
        let bpe = Bpe::new(&vocab, rules).unwrap();
        // The queued a+b entry has the same rank and position as the new a+bc pair.
        for repeats in [1usize, 4, 9] {
            let input = "abcd".repeat(repeats);
            for model in [&bpe, &bpe.clone()] {
                let mut encoded = Vec::new();
                model.merge_all_encoded_into(&input, &mut encoded).unwrap();
                assert_eq!(encoded, vec![7; repeats], "encoded repeats={repeats}");
                let mut heap = Vec::new();
                merge_all_encoded_heap_into(model, &input, &mut heap).unwrap();
                assert_eq!(heap, encoded, "heap repeats={repeats}");
                let mut raw = Vec::new();
                model.merge_all_raw_into(&input, &mut raw).unwrap();
                assert_eq!(raw, encoded, "raw repeats={repeats}");
            }
        }
    }

    #[test]
    fn merge_short_encoded_matches_heap_across_lengths_and_utf8() {
        // Covers ASCII, BMP (`▁`, `中`), non-BMP (`😀` in vocab), and byte-fallback (`é`, `🚀`).
        let mut vocab: Vocab = [
            ("a", 0),
            ("b", 1),
            ("▁", 2),
            ("中", 3),
            ("😀", 4),
            ("▁a", 5),
            ("ab", 6),
            ("▁ab", 7),
            ("中中", 8),
            ("😀a", 9),
            ("bb", 10),
        ]
        .into_iter()
        .map(|(s, id)| (s.to_owned(), id))
        .collect();
        let mut next_id = vocab.len() as u32;
        for byte in 0u8..=255 {
            vocab.insert(format!("<0x{byte:02X}>"), next_id);
            next_id += 1;
        }
        let c3 = vocab["<0xC3>"];
        let a9 = vocab["<0xA9>"];
        let f0 = vocab["<0xF0>"];
        let c3_a9 = next_id;
        vocab.insert("<0xC3><0xA9>".to_owned(), c3_a9);
        next_id += 1;
        let a9_f0 = next_id;
        vocab.insert("<0xA9><0xF0>".to_owned(), a9_f0);

        let rules = HashMap::from([
            ((2, 0), (0, 5)),       // ▁ + a -> ▁a
            ((0, 1), (1, 6)),       // a + b -> ab
            ((5, 1), (2, 7)),       // ▁a + b -> ▁ab
            ((3, 3), (3, 8)),       // 中 + 中 -> 中中 (tests leftmost tie breaking on 中中中)
            ((4, 0), (3, 9)),       // 😀 + a -> 😀a (shares rank 3 with 中+中)
            ((1, 1), (4, 10)),      // b + b -> bb
            ((c3, a9), (5, c3_a9)), // byte fallback pair
            ((a9, f0), (2, a9_f0)), // cross-char byte fallback merge
        ]);
        let bpe = Bpe::build(&vocab, rules, true, false).unwrap();
        let alphabet = ['a', 'b', '▁', '中', '😀', 'é', '🚀'];

        for len in 0..=64 {
            for seed in 0..8u64 {
                let mut state = seed.wrapping_mul(131) ^ (len as u64 + 17);
                let input: String = (0..len)
                    .map(|_| {
                        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                        alphabet[(state >> 32) as usize % alphabet.len()]
                    })
                    .collect();

                let mut fast = Vec::new();
                bpe.merge_all_encoded_into(&input, &mut fast).unwrap();
                let mut heap = Vec::new();
                merge_all_encoded_heap_into(&bpe, &input, &mut heap).unwrap();
                assert_eq!(fast, heap, "len={len} seed={seed} input={input:?}");

                // Directly exercise `<16>`, `<32>`, and `<128>` stack specialisations.
                let mut initial = Vec::new();
                bpe.for_each_initial_token(&input, |id| initial.push(id))
                    .unwrap();
                if (2..=16).contains(&initial.len()) {
                    let mut short16 = Vec::new();
                    bpe.merge_encoded_runs::<16>(&initial, &mut short16);
                    assert_eq!(short16, heap, "short16 len={len} seed={seed}");
                }
                if (2..=32).contains(&initial.len()) {
                    let mut short32 = Vec::new();
                    bpe.merge_encoded_runs::<32>(&initial, &mut short32);
                    assert_eq!(short32, heap, "short32 len={len} seed={seed}");
                }
                if (2..=SMALL_MERGE_MAX).contains(&initial.len()) {
                    let mut short128 = Vec::new();
                    bpe.merge_encoded_runs::<SMALL_MERGE_MAX>(&initial, &mut short128);
                    assert_eq!(short128, heap, "short128 len={len} seed={seed}");
                }
            }
        }

        // Explicitly cover stack/spill boundaries (32, 128, 129+ tokens).
        for char_count in [11, 20, 31, 32, 33, 42, 127, 128, 129, 140] {
            let cjk = "中".repeat(char_count);
            assert!(cjk.len() >= 33);
            let mut fast = Vec::new();
            bpe.merge_all_encoded_into(&cjk, &mut fast).unwrap();
            let mut heap = Vec::new();
            merge_all_encoded_heap_into(&bpe, &cjk, &mut heap).unwrap();
            assert_eq!(fast, heap, "cjk count={char_count}");
        }
    }

    #[test]
    fn compact_merge_table_grid_filter_and_buckets_match_reference() {
        // Build a synthetic vocabulary > 1024 tokens with > 1500 non-grid merges so
        // the 512x512 dense grid, 128 KiB PairFilter, and cache-line hash buckets
        // are all exercised for both RankCoded and General (non-topological) layouts.
        for general in [false, true] {
            let mut vocab: Vocab = (0u8..=255)
                .map(|b| (BYTE_TO_CHAR[b as usize].to_string(), b as u32))
                .collect();
            let mut merges: Vec<(u32, u32, u32, u32)> = Vec::new();
            let mut next_id = 256u32;
            let mut rank = 0u32;
            // Create 600 merged tokens (compact ids 256..856, straddling the 512 grid edge).
            let mut pool = Vec::new();
            for a in 0..30u32 {
                for b in 0..20u32 {
                    let text = format!(
                        "{}{}",
                        BYTE_TO_CHAR[b'a' as usize + (a % 26) as usize],
                        BYTE_TO_CHAR[b'A' as usize + (b % 20) as usize]
                    );
                    if let Some(&existing) = vocab.get(&text) {
                        pool.push(existing);
                        continue;
                    }
                    let id = next_id;
                    next_id += 1;
                    vocab.insert(text, id);
                    let la = b'a' as u32 + (a % 26);
                    let rb = b'A' as u32 + (b % 20);
                    merges.push((la, rb, rank, id));
                    rank += 1;
                    pool.push(id);
                }
            }
            // Add > 1200 non-grid merges combining high-id tokens to trigger PairFilter + buckets.
            let mut parsed = ParsedMergeMap::new();
            for &(l, r, rk, p) in &merges {
                parsed.insert((l, r), (rk, p));
            }
            let high_tokens: Vec<u32> = pool.iter().copied().rev().take(60).collect();
            for (i, &l) in high_tokens.iter().enumerate() {
                for &r in high_tokens.iter().take(25) {
                    if parsed.contains_key(&(l, r)) {
                        continue;
                    }
                    let id = next_id;
                    next_id += 1;
                    vocab.insert(format!("t{i}_{l}_{r}"), id);
                    // For `general`, invert one rank to force GeneralStorage (`PairLine`).
                    let rk = if general && rank == 1000 { 0 } else { rank };
                    parsed.insert((l, r), (rk, id));
                    rank += 1;
                }
            }
            let bpe = Bpe::build(&vocab, parsed.clone(), false, false).unwrap();
            let restored = NativeBpeTables::from_model(&bpe)
                .unwrap()
                .into_model()
                .unwrap();
            assert_eq!(bpe, restored);
            for model in [&bpe, &restored] {
                assert_eq!(model.merges.len(), parsed.len());
                for (&(l, r), &(rk, p)) in &parsed {
                    assert_eq!(model.merges.get_external(l, r), Some((rk, p)));
                }
                // Check non-merging pairs inside and outside the grid.
                for &(l, r) in &[(0u32, 0u32), (next_id - 1, next_id - 2), (500, 600)] {
                    assert_eq!(
                        model.merges.get_external(l, r),
                        parsed.get(&(l, r)).copied()
                    );
                }
            }
        }
    }

    #[test]
    fn ignore_merges_stack_and_heap_byte_level_lookup_match() {
        // Verify compile-time BYTE_TO_UTF8 matches BYTE_TO_CHAR for all 256 byte values.
        for byte in 0u8..=255 {
            let mut expected = [0u8; 4];
            let expected = BYTE_TO_CHAR[byte as usize].encode_utf8(&mut expected);
            let len = BYTE_TO_UTF8_LEN[byte as usize] as usize;
            assert_eq!(
                &BYTE_TO_UTF8[byte as usize][..len],
                expected.as_bytes(),
                "byte=0x{byte:02x}"
            );
        }

        let encode_ref = |text: &str| -> String {
            let mut encoded = String::with_capacity(text.len() * 2);
            for &byte in text.as_bytes() {
                encoded.push(BYTE_TO_CHAR[byte as usize]);
            }
            encoded
        };

        // Build vocab containing all 256 byte-level single chars plus target pieces across len 0..=64.
        let mut vocab = serde_json::Map::new();
        let mut next_id = 0u32;
        for byte in 0u8..=255 {
            vocab.insert(BYTE_TO_CHAR[byte as usize].to_string(), json!(next_id));
            next_id += 1;
        }

        let samples: Vec<String> = [
            "".to_owned(),
            " ".to_owned(),
            "a".to_owned(),
            " hello".to_owned(),
            "\t\n\r ".to_owned(),
            " ".repeat(31),
            " ".repeat(32), // Max stack input (32 bytes -> 64 UTF-8 bytes in buf)
            " ".repeat(33), // First heap fallback input
            "a".repeat(32),
            "a".repeat(33),
            "é".repeat(16),              // 32 UTF-8 bytes -> 64 byte-level UTF-8 bytes
            "é".repeat(17),              // 34 UTF-8 bytes -> heap path
            "中".repeat(10),             // 30 UTF-8 bytes
            "中".repeat(11),             // 33 UTF-8 bytes
            "🚀".repeat(8),              // 32 UTF-8 bytes -> 64 byte-level UTF-8 bytes
            "🚀".repeat(9),              // 36 UTF-8 bytes -> heap path
            " café 世界 🚀\n".repeat(4), // 64 bytes mixed ASCII + whitespace + 2/3/4-byte UTF-8
        ]
        .into_iter()
        .collect();

        let mut expected_ids = Vec::new();
        for sample in &samples {
            if sample.len() > 1 {
                let encoded = encode_ref(sample);
                let id = if let Some(existing) = vocab.get(&encoded).and_then(Value::as_u64) {
                    existing as u32
                } else {
                    let id = next_id;
                    vocab.insert(encoded, json!(id));
                    next_id += 1;
                    id
                };
                expected_ids.push((sample.as_str(), Some(id)));
            }
        }

        let tokenizer = Tokenizer::from_json(json!({
            "normalizer": null,
            "pre_tokenizer": {
                "type": "ByteLevel",
                "add_prefix_space": false,
                "trim_offsets": true,
                "use_regex": false
            },
            "model": {
                "type": "BPE",
                "vocab": vocab,
                "merges": [],
                "ignore_merges": true
            },
            "post_processor": null,
            "decoder": null
        }))
        .unwrap();

        let crate::models::Model::Bpe(bpe) = tokenizer.model() else {
            panic!("expected a BPE model");
        };

        // Differential check: lookup_ignore_merges_byte_level vs reference String encoding.
        for sample in &samples {
            let ref_encoded = encode_ref(sample);
            let ref_id = bpe
                .vocab_lookup
                .get(&bpe.packed_vocabulary, ref_encoded.as_bytes());
            assert_eq!(
                bpe.lookup_ignore_merges_byte_level(sample),
                ref_id,
                "sample={sample:?} len={}",
                sample.len()
            );
        }
        for miss in [
            "missing",
            &"x".repeat(32),
            &"x".repeat(33),
            &" ".repeat(30),
            "émissing🚀",
        ] {
            assert_eq!(bpe.lookup_ignore_merges_byte_level(miss), None);
        }

        // End-to-end fused path (`append_uncached_piece_bpe_ids`) + `append_raw_bpe_ids`.
        for (sample, expected) in expected_ids {
            let expected_id = expected.unwrap();
            assert_eq!(
                tokenizer.encode(sample, false).unwrap(),
                vec![expected_id],
                "tokenizer.encode sample={sample:?} len={}",
                sample.len()
            );
            let mut raw = Vec::new();
            bpe.append_raw_bpe_ids(sample, &mut raw).unwrap();
            assert_eq!(
                raw,
                vec![expected_id],
                "append_raw_bpe_ids sample={sample:?}"
            );
        }
    }

    #[test]
    fn byte_fallback_merge_crosses_unicode_boundary() {
        let tokenizer = Tokenizer::from_json(json!({
            "normalizer": null,
            "pre_tokenizer": null,
            "model": {
                "type": "BPE",
                "vocab": {
                    "<unk>": 0,
                    "<0xC3>": 1,
                    "<0xA9>": 2,
                    "<0xAA>": 3,
                    "<0xA9><0xC3>": 4
                },
                "merges": [["<0xA9>", "<0xC3>"]],
                "unk_token": "<unk>",
                "byte_fallback": true
            },
            "post_processor": null,
            "decoder": null
        }))
        .unwrap();

        assert_eq!(tokenizer.encode("éê", false).unwrap(), vec![1, 4, 3]);
        for limit in 0..=4 {
            let full = [1, 4, 3];
            assert_eq!(
                tokenizer
                    .encode_with_limit("éê", limit, TruncationDirection::Right)
                    .unwrap(),
                (full[..limit.min(3)].to_vec(), limit < 3)
            );
            assert_eq!(
                tokenizer
                    .encode_with_limit("éê", limit, TruncationDirection::Left)
                    .unwrap(),
                (full[3usize.saturating_sub(limit)..].to_vec(), limit < 3)
            );
        }
    }

    #[test]
    fn ignore_merges_preserves_piece_semantics() {
        let tokenizer = |ignore_merges| {
            Tokenizer::from_json(json!({
                "normalizer": null,
                "pre_tokenizer": null,
                "model": {
                    "type": "BPE",
                    "vocab": {"a": 0, "b": 1, "c": 2, "d": 3, "ab": 4, "abc": 5},
                    "merges": [],
                    "ignore_merges": ignore_merges
                },
                "post_processor": null,
                "decoder": null
            }))
            .unwrap()
        };

        let merged = tokenizer(false);
        assert_eq!(merged.encode("ab", false).unwrap(), vec![0, 1]);

        let ignored = tokenizer(true);
        assert_eq!(ignored.encode("abc", false).unwrap(), vec![5]);
        assert_eq!(ignored.encode("abd", false).unwrap(), vec![0, 1, 3]);
    }
}

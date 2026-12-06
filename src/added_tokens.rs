use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use daachorse::{DoubleArrayAhoCorasick, DoubleArrayAhoCorasickBuilder};
use icu_properties::{
    CodePointMapData, CodePointSetData,
    props::{Alphabetic, GeneralCategory, JoinControl},
};

use crate::{json_structs::AddedTokenConfig, normalizers::Normalizer, unchecked_vec::UncheckedVec};

const TRIE_NO_NODE: u32 = u32::MAX;
const TRIE_NO_VALUE: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct TrieNode {
    value: u32,
    // Child index directly when `edge_len == 1`; start offset in `edges` otherwise.
    edge_start: u32,
    edge_len: u16,
    only_byte: u8,
}

struct PrefixTrie {
    root: [u32; 256],
    nodes: Vec<TrieNode>,
    edges: Vec<(u8, u32)>,
}

impl PrefixTrie {
    fn build(patterns: &[(String, u32)]) -> Result<Self, String> {
        let mut sorted: Vec<(&[u8], u32)> = Vec::with_capacity(patterns.len());
        for (content, id) in patterns {
            if content.is_empty() {
                return Err("error building added-tokens matcher: empty pattern".to_string());
            }
            sorted.push((content.as_bytes(), *id));
        }
        sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for pair in sorted.windows(2) {
            if pair[0].0 == pair[1].0 {
                return Err("error building added-tokens matcher: duplicate pattern".to_string());
            }
        }

        let mut root = [TRIE_NO_NODE; 256];
        let mut nodes = Vec::with_capacity(sorted.len());
        let mut edges = Vec::new();
        let mut stack: Vec<(u32, usize, usize, usize)> = Vec::new();

        let mut i = 0;
        while i < sorted.len() {
            let b0 = sorted[i].0[0];
            let group_start = i;
            i += 1;
            while i < sorted.len() && sorted[i].0[0] == b0 {
                i += 1;
            }
            let node_idx = nodes.len() as u32;
            root[b0 as usize] = node_idx;
            nodes.push(TrieNode {
                value: TRIE_NO_VALUE,
                edge_start: 0,
                edge_len: 0,
                only_byte: 0,
            });
            stack.push((node_idx, group_start, i, 1));
        }

        let mut child_groups: Vec<(u8, usize, usize)> = Vec::new();
        while let Some((node_idx, mut lo, hi, depth)) = stack.pop() {
            if sorted[lo].0.len() == depth {
                nodes[node_idx as usize].value = sorted[lo].1;
                lo += 1;
            }
            if lo >= hi {
                continue;
            }
            child_groups.clear();
            let mut cursor = lo;
            while cursor < hi {
                let byte = sorted[cursor].0[depth];
                let start = cursor;
                cursor += 1;
                while cursor < hi && sorted[cursor].0[depth] == byte {
                    cursor += 1;
                }
                child_groups.push((byte, start, cursor));
            }
            if child_groups.len() == 1 {
                let (byte, start, end) = child_groups[0];
                let child_idx = nodes.len() as u32;
                nodes.push(TrieNode {
                    value: TRIE_NO_VALUE,
                    edge_start: 0,
                    edge_len: 0,
                    only_byte: 0,
                });
                let node = &mut nodes[node_idx as usize];
                node.edge_start = child_idx;
                node.edge_len = 1;
                node.only_byte = byte;
                stack.push((child_idx, start, end, depth + 1));
            } else {
                let edge_start = edges.len() as u32;
                let edge_len = child_groups.len() as u16;
                for &(byte, start, end) in &child_groups {
                    let child_idx = nodes.len() as u32;
                    nodes.push(TrieNode {
                        value: TRIE_NO_VALUE,
                        edge_start: 0,
                        edge_len: 0,
                        only_byte: 0,
                    });
                    edges.push((byte, child_idx));
                    stack.push((child_idx, start, end, depth + 1));
                }
                let node = &mut nodes[node_idx as usize];
                node.edge_start = edge_start;
                node.edge_len = edge_len;
            }
        }

        Ok(Self { root, nodes, edges })
    }

    #[inline(always)]
    fn longest_prefix_match(&self, bytes: &[u8]) -> Option<(usize, u32)> {
        let &first = bytes.first()?;
        let mut node_idx = self.root[first as usize];
        if node_idx == TRIE_NO_NODE {
            return None;
        }
        let mut best: Option<(usize, u32)> = None;
        let mut depth = 1usize;
        loop {
            // SAFETY: every non-sentinel index in `root` and `edges` points inside `nodes`.
            let node = unsafe { *self.nodes.get_unchecked(node_idx as usize) };
            if node.value != TRIE_NO_VALUE {
                best = Some((depth, node.value));
            }
            if depth >= bytes.len() || node.edge_len == 0 {
                return best;
            }
            let next_byte = unsafe { *bytes.get_unchecked(depth) };
            node_idx = if node.edge_len == 1 {
                if next_byte == node.only_byte {
                    node.edge_start
                } else {
                    return best;
                }
            } else {
                let start = node.edge_start as usize;
                let end = start + node.edge_len as usize;
                // SAFETY: `edge_start..edge_start + edge_len` was allocated inside `edges`.
                let slice = unsafe { self.edges.get_unchecked(start..end) };
                if slice.len() <= 8 {
                    let mut found = TRIE_NO_NODE;
                    for &(b, child) in slice {
                        if b == next_byte {
                            found = child;
                            break;
                        }
                    }
                    if found == TRIE_NO_NODE {
                        return best;
                    }
                    found
                } else {
                    match slice.binary_search_by_key(&next_byte, |&(b, _)| b) {
                        Ok(idx) => unsafe { slice.get_unchecked(idx).1 },
                        Err(_) => return best,
                    }
                }
            };
            depth += 1;
        }
    }
}

enum MatcherEngine {
    Prefix(Box<PrefixTrie>),
    Daac(DoubleArrayAhoCorasick<u32>),
}

const ADDED_SIMD_SCALAR: u8 = 0;
#[cfg(target_arch = "x86_64")]
const ADDED_SIMD_AVX2: u8 = 1;

#[inline]
fn detect_added_simd_tier() -> u8 {
    // Use 256-bit AVX2 rather than 512-bit ZMM to avoid AVX-512 turbo downclocking
    // on downstream scalar BPE merges.
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("bmi1")
        {
            return ADDED_SIMD_AVX2;
        }
    }
    ADDED_SIMD_SCALAR
}

struct AddedTokenMatcher {
    engine: MatcherEngine,
    start_bytes: Vec<u8>,
    start_bytes_padded: [u8; MAX_PREFILTER_START_BYTES],
    simd_tier: u8,
    // `start_set[byte]` is true when some token starts with `byte`.
    start_set: [bool; 256],
    shared_prefix: Option<[u8; 2]>,
    max_token_len: usize,
}

impl AddedTokenMatcher {
    fn new(patterns: Vec<(String, u32)>) -> Result<Option<Self>, String> {
        if patterns.is_empty() {
            return Ok(None);
        }

        let mut start_set = [false; 256];
        let mut shared_prefix = None;
        let mut max_token_len = 0;
        for (index, (content, _)) in patterns.iter().enumerate() {
            let bytes = content.as_bytes();
            if let Some(&byte) = bytes.first() {
                start_set[byte as usize] = true;
            }
            let prefix = bytes.get(..2).map(|bytes| [bytes[0], bytes[1]]);
            if index == 0 {
                shared_prefix = prefix;
            } else if shared_prefix != prefix {
                shared_prefix = None;
            }
            max_token_len = max_token_len.max(content.len());
        }
        let start_bytes: Vec<u8> = start_set
            .iter()
            .enumerate()
            .filter(|&(_, present)| *present)
            .map(|(byte, _)| byte as u8)
            .collect();
        let mut start_bytes_padded = [0u8; MAX_PREFILTER_START_BYTES];
        if let Some(&first) = start_bytes.first() {
            start_bytes_padded.fill(first);
            let copy_len = start_bytes.len().min(MAX_PREFILTER_START_BYTES);
            start_bytes_padded[..copy_len].copy_from_slice(&start_bytes[..copy_len]);
        }
        let engine = if start_bytes.len() <= MAX_PREFILTER_START_BYTES {
            MatcherEngine::Prefix(Box::new(PrefixTrie::build(&patterns)?))
        } else {
            let daac = DoubleArrayAhoCorasickBuilder::new()
                .match_kind(daachorse::MatchKind::LeftmostLongest)
                .build_with_values(patterns.iter().map(|(content, id)| (content.as_str(), *id)))
                .map_err(|error| format!("error building added-tokens DAAC: {error}"))?;
            MatcherEngine::Daac(daac)
        };
        Ok(Some(Self {
            engine,
            start_bytes,
            start_bytes_padded,
            simd_tier: detect_added_simd_tier(),
            start_set,
            shared_prefix,
            max_token_len,
        }))
    }

    #[inline(always)]
    fn longest_prefix_match(&self, input: &str, pos: usize) -> Option<(usize, u32)> {
        match &self.engine {
            MatcherEngine::Prefix(trie) => trie.longest_prefix_match(&input.as_bytes()[pos..]),
            MatcherEngine::Daac(daac) => {
                let window_end = input.ceil_char_boundary(pos.saturating_add(self.max_token_len));
                daac.leftmost_find_iter(&input[pos..window_end])
                    .next()
                    .filter(|m| m.start() == 0)
                    .map(|m| (m.end(), m.value()))
            }
        }
    }

    #[inline]
    fn find_next_prefix_match(
        &self,
        bytes: &[u8],
        start: usize,
        trie: &PrefixTrie,
    ) -> Option<(usize, usize, u32)> {
        if start >= bytes.len() {
            return None;
        }
        let tail = &bytes[start..];
        match self.start_bytes.as_slice() {
            [first] => {
                for rel in memchr::memchr_iter(*first, tail) {
                    let pos = start + rel;
                    if let Some((len, id)) = trie.longest_prefix_match(&bytes[pos..]) {
                        return Some((pos, len, id));
                    }
                }
                None
            }
            [first, second] => {
                for rel in memchr::memchr2_iter(*first, *second, tail) {
                    let pos = start + rel;
                    if let Some((len, id)) = trie.longest_prefix_match(&bytes[pos..]) {
                        return Some((pos, len, id));
                    }
                }
                None
            }
            [first, second, third] => {
                for rel in memchr::memchr3_iter(*first, *second, *third, tail) {
                    let pos = start + rel;
                    if let Some((len, id)) = trie.longest_prefix_match(&bytes[pos..]) {
                        return Some((pos, len, id));
                    }
                }
                None
            }
            _ => {
                debug_assert!(self.start_bytes.len() <= MAX_PREFILTER_START_BYTES);
                find_next_match_in_set8(
                    bytes,
                    start,
                    self.start_bytes_padded,
                    self.start_bytes.len(),
                    self.simd_tier,
                    &self.start_set,
                    trie,
                )
            }
        }
    }

    #[inline]
    fn has_candidate(&self, input: &str) -> bool {
        let bytes = input.as_bytes();
        if let Some(prefix) = self.shared_prefix {
            return memchr::memchr_iter(prefix[0], bytes)
                .any(|index| bytes.get(index + 1) == Some(&prefix[1]));
        }
        let MatcherEngine::Prefix(trie) = &self.engine else {
            return true;
        };
        match self.start_bytes.as_slice() {
            [first] => memchr::memchr_iter(*first, bytes)
                .any(|pos| trie.longest_prefix_match(&bytes[pos..]).is_some()),
            [first, second] => memchr::memchr2_iter(*first, *second, bytes)
                .any(|pos| trie.longest_prefix_match(&bytes[pos..]).is_some()),
            [first, second, third] => memchr::memchr3_iter(*first, *second, *third, bytes)
                .any(|pos| trie.longest_prefix_match(&bytes[pos..]).is_some()),
            _ => true,
        }
    }
}

#[inline]
fn find_next_match_in_set8(
    bytes: &[u8],
    start: usize,
    set: [u8; MAX_PREFILTER_START_BYTES],
    count: usize,
    simd_tier: u8,
    table: &[bool; 256],
    trie: &PrefixTrie,
) -> Option<(usize, usize, u32)> {
    #[cfg(target_arch = "x86_64")]
    {
        if simd_tier == ADDED_SIMD_AVX2 {
            return match count {
                0..=4 => unsafe { find_next_match_avx2::<4>(bytes, start, set, table, trie) },
                5 => unsafe { find_next_match_avx2::<5>(bytes, start, set, table, trie) },
                _ => unsafe { find_next_match_avx2::<8>(bytes, start, set, table, trie) },
            };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        let _ = simd_tier;
        return match count {
            0..=4 => unsafe { find_next_match_neon::<4>(bytes, start, set, table, trie) },
            5 => unsafe { find_next_match_neon::<5>(bytes, start, set, table, trie) },
            _ => unsafe { find_next_match_neon::<8>(bytes, start, set, table, trie) },
        };
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (set, count, simd_tier);
        for pos in start..bytes.len() {
            if table[bytes[pos] as usize]
                && let Some((len, id)) = trie.longest_prefix_match(&bytes[pos..])
            {
                return Some((pos, len, id));
            }
        }
        None
    }
}

// Leaf SIMD scanner: false-positive prefix rejections stay purely in GPRs without spilling YMMs.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1")]
unsafe fn find_next_match_avx2<const N: usize>(
    bytes: &[u8],
    start: usize,
    set: [u8; MAX_PREFILTER_START_BYTES],
    table: &[bool; 256],
    trie: &PrefixTrie,
) -> Option<(usize, usize, u32)> {
    use std::arch::x86_64::*;

    let b0 = _mm256_set1_epi8(set[0] as i8);
    let b1 = _mm256_set1_epi8(set[1] as i8);
    let b2 = _mm256_set1_epi8(set[2] as i8);
    let b3 = _mm256_set1_epi8(set[3] as i8);
    let b4 = _mm256_set1_epi8(set[4] as i8);
    let b5 = _mm256_set1_epi8(set[5] as i8);
    let b6 = _mm256_set1_epi8(set[6] as i8);
    let b7 = _mm256_set1_epi8(set[7] as i8);

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut offset = start;
    while offset + 32 <= len {
        let v = unsafe { _mm256_loadu_si256(ptr.add(offset).cast()) };
        let mut eq = _mm256_or_si256(
            _mm256_or_si256(_mm256_cmpeq_epi8(v, b0), _mm256_cmpeq_epi8(v, b1)),
            _mm256_or_si256(_mm256_cmpeq_epi8(v, b2), _mm256_cmpeq_epi8(v, b3)),
        );
        if N >= 5 {
            eq = _mm256_or_si256(eq, _mm256_cmpeq_epi8(v, b4));
        }
        if N > 5 {
            let eq2 = _mm256_or_si256(
                _mm256_or_si256(_mm256_cmpeq_epi8(v, b5), _mm256_cmpeq_epi8(v, b6)),
                _mm256_cmpeq_epi8(v, b7),
            );
            eq = _mm256_or_si256(eq, eq2);
        }
        let mut mask = _mm256_movemask_epi8(eq) as u32;
        while mask != 0 {
            let pos = offset + mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if let Some((match_len, id)) = trie.longest_prefix_match(&bytes[pos..]) {
                return Some((pos, match_len, id));
            }
        }
        offset += 32;
    }
    for pos in offset..len {
        if table[bytes[pos] as usize]
            && let Some((match_len, id)) = trie.longest_prefix_match(&bytes[pos..])
        {
            return Some((pos, match_len, id));
        }
    }
    None
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn find_next_match_neon<const N: usize>(
    bytes: &[u8],
    start: usize,
    set: [u8; MAX_PREFILTER_START_BYTES],
    table: &[bool; 256],
    trie: &PrefixTrie,
) -> Option<(usize, usize, u32)> {
    use std::arch::aarch64::*;

    unsafe {
        let b0 = vdupq_n_u8(set[0]);
        let b1 = vdupq_n_u8(set[1]);
        let b2 = vdupq_n_u8(set[2]);
        let b3 = vdupq_n_u8(set[3]);
        let b4 = vdupq_n_u8(set[4]);
        let b5 = vdupq_n_u8(set[5]);
        let b6 = vdupq_n_u8(set[6]);
        let b7 = vdupq_n_u8(set[7]);

        let len = bytes.len();
        let ptr = bytes.as_ptr();
        let mut offset = start;
        while offset + 16 <= len {
            let v = vld1q_u8(ptr.add(offset));
            let mut eq = vorrq_u8(
                vorrq_u8(vceqq_u8(v, b0), vceqq_u8(v, b1)),
                vorrq_u8(vceqq_u8(v, b2), vceqq_u8(v, b3)),
            );
            if N >= 5 {
                eq = vorrq_u8(eq, vceqq_u8(v, b4));
            }
            if N > 5 {
                let eq2 = vorrq_u8(vorrq_u8(vceqq_u8(v, b5), vceqq_u8(v, b6)), vceqq_u8(v, b7));
                eq = vorrq_u8(eq, eq2);
            }
            if vmaxvq_u8(eq) != 0 {
                for rel in 0..16 {
                    let pos = offset + rel;
                    if table[*ptr.add(pos) as usize]
                        && let Some((match_len, id)) = trie.longest_prefix_match(&bytes[pos..])
                    {
                        return Some((pos, match_len, id));
                    }
                }
            }
            offset += 16;
        }
        for pos in offset..len {
            if table[bytes[pos] as usize]
                && let Some((match_len, id)) = trie.longest_prefix_match(&bytes[pos..])
            {
                return Some((pos, match_len, id));
            }
        }
        None
    }
}

#[derive(Clone, Copy, Default)]
struct AddedTokenFlags(u8);

impl AddedTokenFlags {
    const SINGLE_WORD: u8 = 1;
    const LSTRIP: u8 = 2;
    const RSTRIP: u8 = 4;
    const SPECIAL: u8 = 8;
    // Marks configured entries, whose behavioral flags may all be unset.
    const ADDED: u8 = 16;

    fn from_config(config: &AddedTokenConfig) -> Self {
        Self(
            Self::ADDED
                | u8::from(config.single_word)
                | (u8::from(config.lstrip) << 1)
                | (u8::from(config.rstrip) << 2)
                | (u8::from(config.special) << 3),
        )
    }

    fn contains(self, flag: u8) -> bool {
        self.0 & flag != 0
    }
}

/// Most distinct start bytes whose candidates are probed one by one instead of scanned.
const MAX_PREFILTER_START_BYTES: usize = 8;

/// Added tokens declared outside the model vocabulary.
pub struct AddedTokens {
    non_normalized: Option<AddedTokenMatcher>,
    normalized: Option<AddedTokenMatcher>,
    normalized_patterns: Vec<(Arc<str>, u32)>,
    // Content-map and matcher IDs are bounded by this max_id + 1 table. Public arbitrary IDs use get().
    flags: UncheckedVec<AddedTokenFlags>,
    id_to_content: HashMap<u32, Arc<str>>,
    content_to_id: HashMap<Arc<str>, u32>,
    // Smallest configured ID: ordinary vocabulary IDs below it are rejected without loads.
    min_id: u32,
    // Contents indexed by `id - min_id` when the configured IDs span a small range.
    dense_contents: Option<Box<[Option<Arc<str>>]>>,
}

/// Largest configured-ID span stored as a dense content table.
const DENSE_CONTENT_SPAN: u32 = 4096;

/// Result of resolving an ID against the added-token table while decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddedLookup<'a> {
    /// The ID is a special added token omitted by `skip_special_tokens`.
    Skip,
    /// The ID is an added token with this text.
    Token(&'a str),
    /// The ID is not an added token; the model vocabulary decides.
    Absent,
}

/// One item emitted while splitting text around added tokens.
#[derive(Debug, PartialEq, Eq)]
pub enum Segment<'a> {
    /// An added token ID that bypasses model encoding.
    Token(u32),
    /// Text that remains available for ordinary tokenization.
    Text(&'a str),
}

/// Metadata for one added token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddedTokenInfo<'a> {
    /// The token ID.
    pub id: u32,
    /// The configured token text.
    pub content: &'a str,
    /// Whether the token is marked special in the tokenizer configuration.
    pub special: bool,
}

impl AddedTokens {
    /// Builds an added-token table from tokenizer JSON configuration.
    pub fn from_configs(configs: &[AddedTokenConfig]) -> Result<Option<Self>, String> {
        Self::from_configs_with_normalizer(configs, None)
    }

    pub(crate) fn from_configs_with_normalizer(
        configs: &[AddedTokenConfig],
        normalizer: Option<&Normalizer>,
    ) -> Result<Option<Self>, String> {
        if configs.is_empty() {
            return Ok(None);
        }

        let max_id = configs.iter().map(|c| c.id).max().unwrap_or(0);
        let min_id = configs.iter().map(|c| c.id).min().unwrap_or(0);
        const MAX_REASONABLE_ID: u32 = 16 * 1024 * 1024;
        if max_id > MAX_REASONABLE_ID {
            return Err(format!(
                "added token ID {max_id} exceeds maximum supported ID {MAX_REASONABLE_ID}"
            ));
        }
        let mut flags = vec![AddedTokenFlags::default(); (max_id + 1) as usize];
        let mut id_to_content = HashMap::with_capacity(configs.len());
        let mut content_to_id = HashMap::with_capacity(configs.len());
        let mut non_normalized_patterns = Vec::new();
        let mut normalized_patterns = Vec::new();

        for config in configs {
            flags[config.id as usize] = AddedTokenFlags::from_config(config);
            let content: Arc<str> = Arc::from(config.content.as_str());
            id_to_content.insert(config.id, Arc::clone(&content));
            content_to_id.insert(Arc::clone(&content), config.id);

            if config.normalized {
                normalized_patterns.push((content, config.id));
            } else {
                non_normalized_patterns.push((config.content.clone(), config.id));
            }
        }

        let dense_contents = (max_id - min_id < DENSE_CONTENT_SPAN).then(|| {
            (min_id..=max_id)
                .map(|id| id_to_content.get(&id).cloned())
                .collect()
        });
        let mut added_tokens = Self {
            non_normalized: AddedTokenMatcher::new(non_normalized_patterns)?,
            normalized: None,
            normalized_patterns,
            flags: flags.into(),
            id_to_content,
            content_to_id,
            min_id,
            dense_contents,
        };
        added_tokens.set_normalizer(normalizer)?;
        Ok(Some(added_tokens))
    }

    pub(crate) fn set_normalizer(&mut self, normalizer: Option<&Normalizer>) -> Result<(), String> {
        let patterns = self
            .normalized_patterns
            .iter()
            .map(|(content, id)| {
                let normalized = normalizer.map_or_else(
                    || content.to_string(),
                    |normalizer| normalizer.normalize(content).into_owned(),
                );
                (normalized, *id)
            })
            .collect();
        self.normalized = AddedTokenMatcher::new(patterns)?;
        Ok(())
    }

    /// Returns the configured text for an added-token ID.
    pub fn id_to_token(&self, id: u32) -> Option<&str> {
        match self.decode_lookup(id, false) {
            AddedLookup::Token(content) => Some(content),
            AddedLookup::Skip | AddedLookup::Absent => None,
        }
    }

    /// Resolves an ID for decoding with one flag load, skipping special tokens on request.
    #[inline]
    pub fn decode_lookup(&self, id: u32, skip_special: bool) -> AddedLookup<'_> {
        if id < self.min_id {
            return AddedLookup::Absent;
        }
        let Some(&flags) = self.flags.get(id as usize) else {
            return AddedLookup::Absent;
        };
        if !flags.contains(AddedTokenFlags::ADDED) {
            return AddedLookup::Absent;
        }
        if skip_special && flags.contains(AddedTokenFlags::SPECIAL) {
            return AddedLookup::Skip;
        }
        let content = match &self.dense_contents {
            Some(dense) => dense
                .get((id - self.min_id) as usize)
                .and_then(Option::as_ref),
            None => self.id_to_content.get(&id),
        };
        content.map_or(AddedLookup::Absent, |content| AddedLookup::Token(content))
    }

    /// One past the largest configured added-token ID.
    pub(crate) fn id_end(&self) -> usize {
        self.flags.len()
    }

    /// Returns the ID of an added token with exactly this text.
    pub fn token_to_id(&self, token: &str) -> Option<u32> {
        self.content_to_id.get(token).copied()
    }

    /// Returns whether an added-token ID is marked special.
    pub fn is_special(&self, id: u32) -> bool {
        self.flags
            .get(id as usize)
            .is_some_and(|flags| flags.contains(AddedTokenFlags::SPECIAL))
    }

    /// Returns the number of configured added tokens.
    pub fn len(&self) -> usize {
        self.id_to_content.len()
    }

    /// Returns whether no added tokens are configured.
    pub fn is_empty(&self) -> bool {
        self.id_to_content.is_empty()
    }

    /// The iteration order is unspecified. Callers that need a stable order
    /// should sort by `id` themselves.
    pub fn iter(&self) -> impl Iterator<Item = AddedTokenInfo<'_>> {
        self.id_to_content
            .iter()
            .map(|(&id, content)| AddedTokenInfo {
                id,
                content,
                special: unsafe { *self.flags.get_unchecked(id as usize) }
                    .contains(AddedTokenFlags::SPECIAL),
            })
    }

    /// Splits text into added-token IDs and ordinary text spans.
    pub fn split<'a>(&self, input: &'a str) -> Vec<Segment<'a>> {
        let raw_segments = self.split_non_normalized(input);
        if self.normalized.is_none() {
            return raw_segments;
        }

        let mut segments = Vec::with_capacity(raw_segments.len());
        for segment in raw_segments {
            match segment {
                Segment::Token(id) => segments.push(Segment::Token(id)),
                Segment::Text(text) => segments.extend(self.split_normalized(text)),
            }
        }
        segments
    }

    pub(crate) fn split_non_normalized<'a>(&self, input: &'a str) -> Vec<Segment<'a>> {
        self.split_with(input, self.non_normalized.as_ref())
    }

    pub(crate) fn split_normalized<'a>(&self, input: &'a str) -> Vec<Segment<'a>> {
        self.split_with(input, self.normalized.as_ref())
    }

    pub(crate) fn has_normalized(&self) -> bool {
        self.normalized.is_some()
    }

    pub(crate) fn has_candidate(&self, input: &str) -> bool {
        self.non_normalized
            .as_ref()
            .is_some_and(|matcher| matcher.has_candidate(input))
            || self.has_candidate_normalized(input)
    }

    pub(crate) fn has_candidate_normalized(&self, input: &str) -> bool {
        self.normalized
            .as_ref()
            .is_some_and(|matcher| matcher.has_candidate(input))
    }

    pub(crate) fn has_match_non_normalized(&self, input: &str) -> bool {
        self.has_match_with(input, self.non_normalized.as_ref())
    }

    pub(crate) fn has_match_normalized(&self, input: &str) -> bool {
        self.has_match_with(input, self.normalized.as_ref())
    }

    // Checks whether splitting `input` at a forced `L | W` cut preserves added-token
    // matching, `single_word` boundaries, `lstrip`, and `rstrip` identically to scanning
    // the whole input. Only inspects `[cut - max_token_len ..= cut]`.
    pub(crate) fn is_safe_forced_cut(
        &self,
        input: &str,
        cut: usize,
        check_non_normalized: bool,
        check_normalized: bool,
    ) -> bool {
        debug_assert!(cut > 0 && cut < input.len());
        debug_assert!(input.as_bytes()[cut - 1].is_ascii_alphabetic());
        debug_assert!(matches!(
            input.as_bytes()[cut],
            b' ' | b'\t' | b'\n' | b'\r'
        ));
        let non_norm_ok = !check_non_normalized
            || self
                .non_normalized
                .as_ref()
                .is_none_or(|matcher| self.matcher_allows_forced_cut(input, cut, matcher));
        non_norm_ok
            && (!check_normalized
                || self
                    .normalized
                    .as_ref()
                    .is_none_or(|matcher| self.matcher_allows_forced_cut(input, cut, matcher)))
    }

    fn matcher_allows_forced_cut(
        &self,
        input: &str,
        cut: usize,
        matcher: &AddedTokenMatcher,
    ) -> bool {
        let bytes = input.as_bytes();
        let win_start = cut.saturating_sub(matcher.max_token_len);
        for pos in win_start..=cut {
            if !input.is_char_boundary(pos) || !matcher.start_set[bytes[pos] as usize] {
                continue;
            }
            let Some((match_len, id)) = matcher.longest_prefix_match(input, pos) else {
                continue;
            };
            let match_end = pos + match_len;
            let flags = unsafe { *self.flags.get_unchecked(id as usize) };
            if pos < cut {
                if match_end > cut || (match_end == cut && flags.contains(AddedTokenFlags::RSTRIP))
                {
                    return false;
                }
            } else if flags.contains(AddedTokenFlags::SINGLE_WORD) {
                return false;
            }
        }
        true
    }

    fn has_match_with(&self, input: &str, matcher: Option<&AddedTokenMatcher>) -> bool {
        let Some(matcher) = matcher else {
            return false;
        };
        if !matcher.has_candidate(input) {
            return false;
        }
        match &matcher.engine {
            MatcherEngine::Prefix(trie) => {
                let bytes = input.as_bytes();
                let mut cursor = 0;
                while let Some((pos, match_len, id)) =
                    matcher.find_next_prefix_match(bytes, cursor, trie)
                {
                    let match_end = pos + match_len;
                    cursor = match_end;
                    if self.is_single_word_match(input, id, pos, match_end) {
                        return true;
                    }
                }
                false
            }
            MatcherEngine::Daac(daac) => daac
                .leftmost_find_iter(input)
                .any(|m| self.is_single_word_match(input, m.value(), m.start(), m.end())),
        }
    }

    fn split_with<'a>(
        &self,
        input: &'a str,
        matcher: Option<&AddedTokenMatcher>,
    ) -> Vec<Segment<'a>> {
        let mut segments = Vec::new();
        self.for_each_segment_with(input, matcher, |segment| segments.push(segment));
        segments
    }

    /// Emits [`Self::split_non_normalized`]'s segments in order without collecting them.
    pub(crate) fn for_each_non_normalized_segment<'a>(
        &self,
        input: &'a str,
        emit: impl FnMut(Segment<'a>),
    ) {
        self.for_each_segment_with(input, self.non_normalized.as_ref(), emit);
    }

    fn for_each_segment_with<'a>(
        &self,
        input: &'a str,
        matcher: Option<&AddedTokenMatcher>,
        mut emit: impl FnMut(Segment<'a>),
    ) {
        let Some(matcher) = matcher else {
            if !input.is_empty() {
                emit(Segment::Text(input));
            }
            return;
        };

        match &matcher.engine {
            MatcherEngine::Prefix(trie) => self.split_prefilter(input, matcher, trie, emit),
            MatcherEngine::Daac(daac) => self.split_full_scan(input, daac, emit),
        }
    }

    fn split_prefilter<'a>(
        &self,
        input: &'a str,
        matcher: &AddedTokenMatcher,
        trie: &PrefixTrie,
        mut emit: impl FnMut(Segment<'a>),
    ) {
        let bytes = input.as_bytes();
        let mut cursor = 0;
        let mut prev_end = 0;

        while let Some((pos, match_len, id)) = matcher.find_next_prefix_match(bytes, cursor, trie) {
            let match_end = pos + match_len;
            cursor = match_end;
            if self.is_single_word_match(input, id, pos, match_end) {
                let (start, end) = self.strip_bounds(input, id, pos, match_end, prev_end);
                if start > prev_end {
                    emit(Segment::Text(&input[prev_end..start]));
                }
                emit(Segment::Token(id));
                prev_end = end;
            }
        }

        if prev_end < input.len() {
            emit(Segment::Text(&input[prev_end..]));
        }
    }

    fn is_single_word_match(&self, input: &str, id: u32, start: usize, end: usize) -> bool {
        if !unsafe { *self.flags.get_unchecked(id as usize) }.contains(AddedTokenFlags::SINGLE_WORD)
        {
            return true;
        }

        let starts_at_boundary = input[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !is_word_character(ch));
        let ends_at_boundary = input[end..]
            .chars()
            .next()
            .is_none_or(|ch| !is_word_character(ch));
        starts_at_boundary && ends_at_boundary
    }

    fn strip_bounds(
        &self,
        input: &str,
        id: u32,
        mut start: usize,
        mut end: usize,
        floor: usize,
    ) -> (usize, usize) {
        let flags = unsafe { *self.flags.get_unchecked(id as usize) };
        if flags.contains(AddedTokenFlags::LSTRIP) {
            start = start.max(floor);
            start = floor + input[floor..start].trim_end().len();
        }
        if flags.contains(AddedTokenFlags::RSTRIP) {
            end = input.len() - input[end..].trim_start().len();
        }
        (start, end)
    }

    fn split_full_scan<'a>(
        &self,
        input: &'a str,
        daac: &DoubleArrayAhoCorasick<u32>,
        mut emit: impl FnMut(Segment<'a>),
    ) {
        let mut prev_end = 0;

        for m in daac.leftmost_find_iter(input) {
            if !self.is_single_word_match(input, m.value(), m.start(), m.end()) {
                continue;
            }
            let (start, end) = self.strip_bounds(input, m.value(), m.start(), m.end(), prev_end);
            if start > prev_end {
                emit(Segment::Text(&input[prev_end..start]));
            }
            emit(Segment::Token(m.value()));
            prev_end = end;
        }

        if prev_end < input.len() {
            emit(Segment::Text(&input[prev_end..]));
        }
    }
}

fn is_word_character(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_ascii_alphanumeric() || ch == '_';
    }
    if CodePointSetData::new::<Alphabetic>().contains(ch)
        || CodePointSetData::new::<JoinControl>().contains(ch)
    {
        return true;
    }

    matches!(
        CodePointMapData::<GeneralCategory>::new().get(ch),
        GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
            | GeneralCategory::DecimalNumber
            | GeneralCategory::ConnectorPunctuation
    )
}

impl fmt::Debug for AddedTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddedTokens")
            .field("count", &self.id_to_content.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tokenizer;
    use crate::TruncationDirection;
    use crate::pre_tokenizers::tokenizer_config;
    use Segment::{Text, Token};
    use serde_json::json;

    fn make_config(id: u32, content: &str) -> AddedTokenConfig {
        AddedTokenConfig {
            id,
            content: content.to_string(),
            single_word: false,
            lstrip: false,
            rstrip: false,
            normalized: false,
            special: false,
        }
    }

    #[test]
    fn splits_preserve_text_and_added_token_boundaries() {
        let configs = [make_config(1, "<a>"), make_config(2, "<b>")];
        let added = AddedTokens::from_configs(&configs).unwrap().unwrap();
        for (input, expected) in [
            ("", vec![]),
            ("hello world", vec![Text("hello world")]),
            ("<a>", vec![Token(1)]),
            ("<a>hello", vec![Token(1), Text("hello")]),
            ("hello<a>", vec![Text("hello"), Token(1)]),
            (
                "hello<a>world",
                vec![Text("hello"), Token(1), Text("world")],
            ),
            (
                "prefix <a> suffix",
                vec![Text("prefix "), Token(1), Text(" suffix")],
            ),
            (
                "x<a>y<b>z",
                vec![Text("x"), Token(1), Text("y"), Token(2), Text("z")],
            ),
            ("<a><b>", vec![Token(1), Token(2)]),
            ("<a><a><a>", vec![Token(1), Token(1), Token(1)]),
        ] {
            assert_eq!(added.split(input), expected, "{input:?}");
        }
        assert!(AddedTokens::from_configs(&[]).unwrap().is_none());
    }

    #[test]
    fn shared_prefixes_choose_the_longest_token() {
        let configs = [
            make_config(1, "<"),
            make_config(2, "<file>"),
            make_config(3, "<filename>"),
        ];
        let added = AddedTokens::from_configs(&configs).unwrap().unwrap();
        assert_eq!(
            added.split("x<filename>y<file>z<"),
            [
                Text("x"),
                Token(3),
                Text("y"),
                Token(2),
                Text("z"),
                Token(1)
            ]
        );
    }

    #[test]
    fn unicode_and_distinct_start_bytes_match() {
        for spellings in [
            ["▁", "Ġ", "日本語", "🌍"],
            ["<bos>", "[SEP]", "{pad}", "|mask|"],
        ] {
            let configs: Vec<_> = spellings
                .iter()
                .enumerate()
                .map(|(id, text)| make_config(id as u32, text))
                .collect();
            for count in 1..=configs.len() {
                let added = AddedTokens::from_configs(&configs[..count])
                    .unwrap()
                    .unwrap();
                for (id, text) in spellings[..count].iter().enumerate() {
                    let input = format!("hello {text} world");
                    assert_eq!(
                        added.split(&input),
                        [Text("hello "), Token(id as u32), Text(" world")]
                    );
                    assert_eq!(added.token_to_id(text), Some(id as u32));
                }
                let expected: Vec<_> = (0..count).map(|id| Token(id as u32)).collect();
                assert_eq!(added.split(&spellings[..count].concat()), expected);
            }
        }
    }

    #[test]
    fn vocabulary_access_preserves_ids_and_special_flags() {
        let mut special = make_config(10, "<bos>");
        special.special = true;
        let configs = [special, make_config(11, "<eos>"), make_config(12, "<pad>")];
        let added = AddedTokens::from_configs(&configs).unwrap().unwrap();
        assert_eq!(added.len(), configs.len());
        assert!(!added.is_empty());
        for config in &configs {
            assert_eq!(added.token_to_id(&config.content), Some(config.id));
            assert_eq!(added.id_to_token(config.id), Some(config.content.as_str()));
            assert_eq!(added.is_special(config.id), config.special);
        }
        assert_eq!(added.token_to_id("<unknown>"), None);
        assert_eq!(added.id_to_token(99), None);
        assert!(!added.is_special(99));
        let mut entries: Vec<_> = added.iter().collect();
        entries.sort_by_key(|entry| entry.id);
        let expected: Vec<_> = configs
            .iter()
            .map(|config| AddedTokenInfo {
                id: config.id,
                content: &config.content,
                special: config.special,
            })
            .collect();
        assert_eq!(entries, expected);
    }

    #[test]
    fn decode_lookup_matches_flags_and_contents_for_dense_and_sparse_ids() {
        let mut previous = make_config(17, "old");
        previous.special = true;
        let mut special = make_config(20, "<s>");
        special.special = true;
        for sparse_id in [21, 65_535] {
            let configs = [
                make_config(16, "first"),
                previous.clone(),
                make_config(17, "plain"),
                special.clone(),
                make_config(sparse_id, "last"),
            ];
            let added = AddedTokens::from_configs(&configs).unwrap().unwrap();
            assert_eq!(added.dense_contents.is_some(), sparse_id == 21);
            let expected = |id: u32| match id {
                16 => Some(("first", false)),
                17 => Some(("plain", false)),
                20 => Some(("<s>", true)),
                id if id == sparse_id => Some(("last", false)),
                _ => None,
            };
            for id in [
                0,
                1,
                15,
                16,
                17,
                18,
                19,
                20,
                21,
                22,
                65_534,
                65_535,
                65_536,
                u32::MAX,
            ] {
                assert_eq!(added.id_to_token(id), expected(id).map(|(text, _)| text));
                assert_eq!(added.is_special(id), expected(id).is_some_and(|(_, s)| s));
                for skip in [false, true] {
                    let lookup = match expected(id) {
                        None => AddedLookup::Absent,
                        Some((_, true)) if skip => AddedLookup::Skip,
                        Some((text, _)) => AddedLookup::Token(text),
                    };
                    assert_eq!(added.decode_lookup(id, skip), lookup, "id={id} skip={skip}");
                }
            }
            assert_eq!(added.split(" old "), [Text(" "), Token(17), Text(" ")]);
        }
    }

    #[test]
    fn single_word_respects_ascii_and_unicode_boundaries() {
        let mut mask = make_config(1, "<mask>");
        mask.single_word = true;
        let input = "<mask>, <mask>- ◌̰<mask> A<mask> <mask>";
        let expected = vec![
            Segment::Token(1),
            Segment::Text(", "),
            Segment::Token(1),
            Segment::Text("- ◌̰<mask> A<mask> "),
            Segment::Token(1),
        ];

        let prefiltered = AddedTokens::from_configs(&[mask.clone()]).unwrap().unwrap();
        assert_eq!(prefiltered.split(input), expected);

        let full_scan = AddedTokens::from_configs(&[
            mask,
            make_config(2, "[unused]"),
            make_config(3, "{unused}"),
            make_config(4, "|unused|"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(full_scan.split(input), expected);
    }

    fn make_strip_config(id: u32, content: &str, lstrip: bool, rstrip: bool) -> AddedTokenConfig {
        AddedTokenConfig {
            id,
            content: content.to_string(),
            single_word: false,
            lstrip,
            rstrip,
            normalized: false,
            special: true,
        }
    }

    #[test]
    fn stripping_absorbs_only_the_requested_whitespace() {
        for (left, right, input, expected) in [
            (
                true,
                false,
                "ab   <s>cd",
                vec![Text("ab"), Token(1), Text("cd")],
            ),
            (
                false,
                true,
                "ab<s>   cd",
                vec![Text("ab"), Token(1), Text("cd")],
            ),
            (
                true,
                true,
                "ab \t <s> \n cd",
                vec![Text("ab"), Token(1), Text("cd")],
            ),
            (
                false,
                false,
                "ab <s> cd",
                vec![Text("ab "), Token(1), Text(" cd")],
            ),
        ] {
            let added = AddedTokens::from_configs(&[make_strip_config(1, "<s>", left, right)])
                .unwrap()
                .unwrap();
            assert_eq!(added.split(input), expected, "left={left}, right={right}");
        }
    }

    #[test]
    fn adjacent_strip_tokens_share_whitespace() {
        let configs = vec![
            make_strip_config(1, "<|im_end|>", true, true),
            make_strip_config(2, "<|im_start|>", true, true),
        ];
        let at = AddedTokens::from_configs(&configs).unwrap().unwrap();
        assert_eq!(
            at.split("hi<|im_end|>\n<|im_start|>user"),
            vec![
                Segment::Text("hi"),
                Segment::Token(1),
                Segment::Token(2),
                Segment::Text("user"),
            ]
        );
    }

    #[test]
    fn lstrip_bounded_by_previous_token() {
        let configs = vec![
            make_strip_config(1, "<a>", false, false),
            make_strip_config(2, "<b>", true, false),
        ];
        let at = AddedTokens::from_configs(&configs).unwrap().unwrap();
        assert_eq!(
            at.split("<a><b>"),
            vec![Segment::Token(1), Segment::Token(2)]
        );
    }

    #[test]
    fn strip_via_full_scan_path() {
        let configs = vec![
            make_strip_config(1, "<bos>", false, true),
            make_config(2, "[SEP]"),
            make_config(3, "{pad}"),
            make_config(4, "|mask|"),
        ];
        let at = AddedTokens::from_configs(&configs).unwrap().unwrap();
        assert_eq!(
            at.split("<bos>   x"),
            vec![Segment::Token(1), Segment::Text("x")]
        );
    }

    #[test]
    fn prefiltered_split_matches_full_scan_on_markup() {
        let prefilter_configs = vec![
            make_config(1, "]~b]"),
            make_config(2, "[e~["),
            make_config(3, "<think>"),
            make_config(4, "]"),
        ];
        let prefiltered = AddedTokens::from_configs(&prefilter_configs)
            .unwrap()
            .unwrap();
        let mut byte_set_configs = prefilter_configs;
        byte_set_configs.push(make_config(5, "{unused}"));
        let byte_set = AddedTokens::from_configs(&byte_set_configs)
            .unwrap()
            .unwrap();
        let mut full_scan_configs = byte_set_configs;
        for id in 6..=10 {
            // Distinct unmatched start bytes push the set past the prefilter limit.
            full_scan_configs.push(make_config(id, &format!("{}x", char::from(id as u8))));
        }
        let full_scan = AddedTokens::from_configs(&full_scan_configs)
            .unwrap()
            .unwrap();

        for input in [
            "[[a]] [e~ [e~[ <thin <think> ]~b ]~b]]",
            "<<think>[[",
            "[",
            "x]",
            "<",
        ] {
            assert_eq!(
                prefiltered.split(input),
                full_scan.split(input),
                "{input:?}"
            );
            assert_eq!(byte_set.split(input), full_scan.split(input), "{input:?}");
            let mut streamed = Vec::new();
            byte_set.for_each_non_normalized_segment(input, |segment| streamed.push(segment));
            assert_eq!(streamed, full_scan.split(input), "{input:?}");
        }
    }

    #[test]
    fn has_match_matches_split_in_both_paths() {
        let mut sw = make_config(1, "tok");
        sw.single_word = true;
        let mut norm = make_config(2, "<norm>");
        norm.normalized = true;
        let prefilter_configs = vec![sw, norm, make_config(3, "<think>")];
        let prefiltered = AddedTokens::from_configs(&prefilter_configs)
            .unwrap()
            .unwrap();
        let mut byte_set_configs = prefilter_configs;
        byte_set_configs.push(make_config(4, "[unused]"));
        byte_set_configs.push(make_config(5, "{unused}"));
        let byte_set = AddedTokens::from_configs(&byte_set_configs)
            .unwrap()
            .unwrap();
        let mut full_scan_configs = byte_set_configs;
        for id in 6..=10 {
            full_scan_configs.push(make_config(id, &format!("{}x", char::from(id as u8))));
        }
        let full_scan = AddedTokens::from_configs(&full_scan_configs)
            .unwrap()
            .unwrap();

        for input in [
            "",
            "<p><span>[[no match]]</span></p>",
            "atoka tokb",
            "atoka tok ",
            "<thin <think>",
            "<norm>",
            "atoka <norm>",
        ] {
            for at in [&prefiltered, &byte_set, &full_scan] {
                let expect_non_norm = at
                    .split_non_normalized(input)
                    .iter()
                    .any(|s| matches!(s, Segment::Token(_)));
                let expect_norm = at
                    .split_normalized(input)
                    .iter()
                    .any(|s| matches!(s, Segment::Token(_)));
                assert_eq!(
                    at.has_match_non_normalized(input),
                    expect_non_norm,
                    "non_norm {input:?}"
                );
                assert_eq!(
                    at.has_match_normalized(input),
                    expect_norm,
                    "norm {input:?}"
                );
            }
        }
    }

    #[test]
    fn is_safe_forced_cut_blocks_unsafe_boundaries_and_allows_safe_cuts() {
        let mut rstrip_tok = make_config(1, "endr");
        rstrip_tok.rstrip = true;
        let mut lstrip_tok = make_config(2, "<ls>");
        lstrip_tok.lstrip = true;
        let mut sw_space = make_config(3, " sw");
        sw_space.single_word = true;
        let configs = vec![
            rstrip_tok,
            lstrip_tok,
            sw_space,
            make_config(4, "endplain"),
            make_config(5, "span cut"),
            make_config(6, "語a "),
            make_config(7, "abcdefgh"),
            make_config(8, "efgh "),
            make_config(9, " ok"),
        ];
        let at = AddedTokens::from_configs(&configs).unwrap().unwrap();

        // Spanning cut (ASCII and multibyte UTF-8): unsafe
        assert!(!at.is_safe_forced_cut("xx span cut yy", 7, true, true));
        assert!(!at.is_safe_forced_cut("日本語a next", "日本語a".len(), true, true));
        // Adversarial overlapping match where "abcdefgh" could shadow "efgh " in a naive window: unsafe
        assert!(!at.is_safe_forced_cut("abcdefgh next", 8, true, true));
        // Ending at cut with rstrip=true: unsafe; with rstrip=false: safe
        assert!(!at.is_safe_forced_cut("xx endr next", 7, true, true));
        assert!(at.is_safe_forced_cut("xx endplain next", 11, true, true));
        // Starting at cut with single_word=true: unsafe; with single_word=false: safe
        assert!(!at.is_safe_forced_cut("word sw next", 4, true, true));
        assert!(at.is_safe_forced_cut("word ok next", 4, true, true));
        // lstrip after cut cannot cross non-whitespace ASCII letter: safe
        assert!(at.is_safe_forced_cut("word   <ls> next", 4, true, true));
        // Safe cut preserves split concatenation identically
        for (input, cut) in [
            ("xx endplain next", 11),
            ("word ok next", 4),
            ("word   <ls> next", 4),
        ] {
            let mut combined = at.split(&input[..cut]);
            combined.extend(at.split(&input[cut..]));
            assert_eq!(combined, at.split(input), "{input:?} at {cut}");
        }
    }

    #[test]
    fn strip_overlap_matches_huggingface_in_both_paths() {
        let prefilter_configs = vec![
            make_strip_config(1, "<a>", false, true),
            make_strip_config(2, " X", true, false),
            make_config(3, "[d]"),
        ];
        let prefiltered = AddedTokens::from_configs(&prefilter_configs)
            .unwrap()
            .unwrap();

        let mut full_scan_configs = prefilter_configs;
        full_scan_configs.push(make_config(4, "{e}"));
        let full_scan = AddedTokens::from_configs(&full_scan_configs)
            .unwrap()
            .unwrap();

        let expected = vec![Segment::Token(1), Segment::Token(2)];
        assert_eq!(prefiltered.split("<a> X"), expected);
        assert_eq!(full_scan.split("<a> X"), expected);
    }

    #[test]
    fn vocabulary_and_decode_accessors_preserve_added_tokens() {
        let tokenizer = Tokenizer::from_json(json!({
            "model": {"type": "BPE", "vocab": {"a":0, "b":1}, "merges":[]},
            "added_tokens": [
                {"id":2, "content":"<special>", "special":true},
                {"id":3, "content":"<plain>", "special":false}
            ],
            "decoder": {"type":"Fuse"}
        }))
        .unwrap();
        assert_eq!(tokenizer.vocab_size(), 4);
        for (id, text) in [(0, "a"), (1, "b"), (2, "<special>"), (3, "<plain>")] {
            assert_eq!(tokenizer.id_to_token(id), Some(text));
            assert_eq!(tokenizer.token_to_id(text), Some(id));
        }
        let added = tokenizer.added_tokens().unwrap();
        assert_eq!(added.token_to_id("<plain>"), Some(3));
        assert_eq!(added.id_to_token(3), Some("<plain>"));
        assert!(tokenizer.is_special_token(2));
        assert!(!tokenizer.is_special_token(3));
        assert_eq!(tokenizer.decode(&[u32::MAX], false).unwrap(), "");
        assert_eq!(
            tokenizer.decode(&[0, u32::MAX, 2, 1], false).unwrap(),
            "a<special>b"
        );
        assert_eq!(tokenizer.decode(&[0, u32::MAX, 2, 1], true).unwrap(), "ab");
        assert_eq!(
            tokenizer.decode_batch(&[&[], &[0, 1], &[2]], true).unwrap(),
            ["", "ab", ""]
        );
        assert_eq!(
            tokenizer
                .decode_tokens(vec!["a".into(), "b".into()])
                .unwrap(),
            "ab"
        );
    }

    #[test]
    fn limited_encoding_preserves_normalized_added_token_boundaries() {
        for fused in [false, true] {
            let config = tokenizer_config(fused, true, json!({"type": "NFC"}));
            let ours = Tokenizer::from_json(config.clone()).unwrap();
            let reference =
                tokenizers::Tokenizer::from_bytes(serde_json::to_vec(&config).unwrap()).unwrap();
            let inputs = ["", "a", "héllo e\u{301}! [e\u{301}?] 世界", "a\n b\n "];
            for direction in [TruncationDirection::Left, TruncationDirection::Right] {
                for limit in [0, 1, 2, 5, 100] {
                    let batch = ours
                        .encode_batch_with_limit(&inputs, limit, direction)
                        .unwrap();
                    for (input, actual) in inputs.iter().zip(batch) {
                        let full = reference.encode(*input, false).unwrap().get_ids().to_vec();
                        let ids = match direction {
                            TruncationDirection::Left => {
                                full[full.len().saturating_sub(limit)..].to_vec()
                            }
                            TruncationDirection::Right => full[..limit.min(full.len())].to_vec(),
                        };
                        assert_eq!(actual, (ids, full.len() > limit));
                        assert_eq!(
                            ours.encode_with_limit(input, limit, direction).unwrap(),
                            actual
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn simd_prefilter_and_prefix_trie_match_daac_across_seams() {
        // 6 distinct start bytes including NUL (0x00) to exercise SIMD tail masking,
        // overlapping prefix chains (\n, \n\n, \n\n\n), multibyte UTF-8, and >8-branch '<' node.
        let mut configs = vec![
            make_config(1, "\0z"),
            make_config(2, "\t"),
            make_config(3, "\n"),
            make_config(4, "\n\n"),
            make_config(5, "\n\n\n"),
            make_config(6, "[multimodal]"),
            make_config(7, "▁▁"),
        ];
        for (i, ch) in "abcdefghijk".chars().enumerate() {
            configs.push(make_config(10 + i as u32, &format!("<{ch}tok>")));
        }
        let prefiltered = AddedTokens::from_configs(&configs).unwrap().unwrap();
        let daac = DoubleArrayAhoCorasickBuilder::new()
            .match_kind(daachorse::MatchKind::LeftmostLongest)
            .build_with_values(configs.iter().map(|c| (c.content.as_str(), c.id)))
            .unwrap();

        for pad in [0, 1, 15, 16, 31, 32, 62, 63, 64, 65, 127, 128] {
            let input = format!(
                "{}\n<ref>[[<btok>\n\n\n\0x\0z[multimodal]▁a▁▁\t<ztok>{}",
                "x".repeat(pad),
                "y".repeat(pad % 19)
            );
            let actual = prefiltered.split(&input);
            let mut expected = Vec::new();
            prefiltered.split_full_scan(&input, &daac, |seg| expected.push(seg));
            assert_eq!(actual, expected, "pad={pad}");
            assert_eq!(
                prefiltered.has_match_non_normalized(&input),
                expected.iter().any(|s| matches!(s, Segment::Token(_)))
            );
        }
        assert!(AddedTokens::from_configs(&[make_config(1, "")]).is_err());
        assert!(
            AddedTokens::from_configs(&[make_config(1, "<a>"), make_config(2, "<a>")]).is_err()
        );
    }
}

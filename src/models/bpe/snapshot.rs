use bincode::Decode;
#[cfg(test)]
use bincode::Encode;

mod flat;

use super::{
    BigramBridgeTable, Bpe, CompactMergeTable, CrossThreadCache, EMPTY_KEY, EMPTY_VOCAB_HASH,
    ExactTokenMatcher, ExactTokenTrie, INVALID_TOKEN, PackedVocabulary, Result, VocabLookup,
    next_bpe_id, pair_slot,
};

#[cfg(test)]
use super::{TokenId, pack_pair};

// Persist encode tables in wire order; only this module can interpret unchecked fields.
#[derive(Decode)]
#[cfg_attr(test, derive(Encode))]
pub(crate) struct NativeBpeTables {
    token_bytes: Vec<u8>,
    token_offsets: Vec<u32>,
    unmerge_map: Vec<(u32, u32)>,
    is_orphan: Vec<u8>,
    byte_to_initial_token: Vec<u32>,
    byte_fallback_token_ids: Vec<u32>,
    ranked_capacity: u32,
    ranked_slots: Vec<u32>,
    ranked_keys: Vec<u64>,
    ranked_values: Vec<u64>,
    ranked_merges: bool,
    fused_cache_seeds: Vec<(u128, u32)>,
    merge_adj_offsets: Vec<u32>,
    merge_adj_keys: Vec<u64>,
    merge_adj_new_ids: Vec<u32>,
    ignore_merges: bool,
    byte_fallback: bool,
    bridgeable: Vec<u64>,
    exact_token_trie: Option<ExactTokenTrie>,
    lookup_capacity: u32,
    lookup_slots: Vec<u32>,
    lookup_hashes: Vec<u64>,
    lookup_ids: Vec<u32>,
}

impl NativeBpeTables {
    #[cfg(test)]
    pub(crate) fn from_model(model: &Bpe) -> Result<Self> {
        let is_orphan = match &model.matcher {
            ExactTokenMatcher::Direct(flags) => flags.iter().map(|&flag| u8::from(flag)).collect(),
            ExactTokenMatcher::Trie(_) => (0..model.packed_vocabulary.len())
                .map(|token| {
                    let id = token as TokenId;
                    let text = model.packed_vocabulary.get(id).unwrap();
                    u8::from(
                        model.unmerge_map[token] == (id, id) && model.next_match(text) != Some(id),
                    )
                })
                .collect(),
        };
        let exact_token_trie = match &model.matcher {
            ExactTokenMatcher::Trie(trie) => Some(trie.clone()),
            ExactTokenMatcher::Direct(_) => None,
        };

        let vocab_size = model.packed_vocabulary.len();
        let merges = model.merges.len();
        let ranked_capacity = if merges == 0 {
            0
        } else {
            merges
                .checked_mul(2)
                .and_then(usize::checked_next_power_of_two)
                .ok_or("`.st` ranked table capacity overflow")?
        };
        let mut ranked_full_keys = vec![EMPTY_KEY; ranked_capacity];
        let mut ranked_full_values = vec![0u64; ranked_capacity];
        let mut adj_counts = vec![0u32; vocab_size];
        if ranked_capacity != 0 {
            let mask = ranked_capacity - 1;
            model.merges.for_each_external(|left, right, rank, prod| {
                adj_counts[left as usize] += 1;
                let key = pack_pair(left, right);
                let mut idx = pair_slot(key, mask);
                loop {
                    if ranked_full_keys[idx] == EMPTY_KEY {
                        ranked_full_keys[idx] = key;
                        ranked_full_values[idx] = ((rank as u64) << 32) | prod as u64;
                        break;
                    }
                    idx = (idx + 1) & mask;
                }
            });
        }
        let mut ranked_slots = Vec::with_capacity(merges);
        let mut ranked_keys = Vec::with_capacity(merges);
        let mut ranked_values = Vec::with_capacity(merges);
        for (slot, (&key, &value)) in ranked_full_keys
            .iter()
            .zip(ranked_full_values.iter())
            .enumerate()
        {
            if key != EMPTY_KEY {
                ranked_slots.push(slot as u32);
                ranked_keys.push(key);
                ranked_values.push(value);
            }
        }
        drop((ranked_full_keys, ranked_full_values));

        let mut merge_adj_offsets = Vec::with_capacity(vocab_size + 1);
        merge_adj_offsets.push(0u32);
        let mut running = 0u32;
        for &c in &adj_counts {
            running += c;
            merge_adj_offsets.push(running);
        }
        let mut adj_rows = vec![(0u64, 0u32); running as usize];
        let mut write_pos = merge_adj_offsets[..vocab_size].to_vec();
        model.merges.for_each_external(|left, right, rank, prod| {
            let idx = write_pos[left as usize] as usize;
            adj_rows[idx] = (((right as u64) << 32) | rank as u64, prod);
            write_pos[left as usize] += 1;
        });
        for i in 0..vocab_size {
            let start = merge_adj_offsets[i] as usize;
            let end = merge_adj_offsets[i + 1] as usize;
            adj_rows[start..end].sort_unstable_by_key(|&(key, _)| key);
        }
        let (merge_adj_keys, merge_adj_new_ids): (Vec<_>, Vec<_>) = adj_rows.into_iter().unzip();

        let tokens = model.packed_vocabulary.len();
        let mut lookup_slots = Vec::with_capacity(tokens);
        let mut lookup_hashes = Vec::with_capacity(tokens);
        let mut lookup_ids = Vec::with_capacity(tokens);
        for (slot, (&hash, &id)) in model
            .vocab_lookup
            .hashes
            .iter()
            .zip(model.vocab_lookup.ids.iter())
            .enumerate()
        {
            if hash != EMPTY_VOCAB_HASH {
                lookup_slots.push(slot as u32);
                lookup_hashes.push(hash);
                lookup_ids.push(id);
            }
        }

        Ok(NativeBpeTables {
            token_bytes: model.packed_vocabulary.bytes.clone(),
            token_offsets: model.packed_vocabulary.offsets.clone(),
            unmerge_map: model.unmerge_map.clone(),
            is_orphan,
            byte_to_initial_token: model.byte_to_initial_token.to_vec(),
            byte_fallback_token_ids: model.byte_fallback_token_ids.to_vec(),
            ranked_capacity: u32::try_from(ranked_capacity)
                .map_err(|_| "`.st` ranked table exceeds u32 capacity")?,
            ranked_slots,
            ranked_keys,
            ranked_values,
            ranked_merges: model.ranked_merges,
            fused_cache_seeds: model.fused_cache_seeds.clone(),
            merge_adj_offsets,
            merge_adj_keys,
            merge_adj_new_ids,
            ignore_merges: model.ignore_merges,
            byte_fallback: model.byte_fallback,
            bridgeable: model.bigram_bridge_table.bridgeable.to_vec(),
            exact_token_trie,
            lookup_capacity: u32::try_from(model.vocab_lookup.hashes.len())
                .map_err(|_| "`.st` vocabulary lookup exceeds u32 capacity")?,
            lookup_slots,
            lookup_hashes,
            lookup_ids,
        })
    }

    pub(crate) fn into_model(self) -> Result<Bpe> {
        let NativeBpeTables {
            token_bytes,
            token_offsets,
            unmerge_map,
            is_orphan,
            byte_to_initial_token,
            byte_fallback_token_ids,
            ranked_capacity,
            ranked_slots,
            ranked_keys,
            ranked_values,
            ranked_merges,
            fused_cache_seeds,
            merge_adj_offsets,
            merge_adj_keys,
            merge_adj_new_ids,
            ignore_merges,
            byte_fallback,
            bridgeable,
            exact_token_trie,
            lookup_capacity,
            lookup_slots,
            lookup_hashes,
            lookup_ids,
        } = self;

        let mut bmp_char_token = vec![INVALID_TOKEN; 0x10000].into_boxed_slice();
        let packed_vocabulary =
            PackedVocabulary::from_parts(token_bytes, token_offsets, &mut bmp_char_token)?;
        let vocab_size = packed_vocabulary.len();
        if vocab_size == 0 || vocab_size > u32::MAX as usize {
            return Err("invalid .st vocabulary size".into());
        }
        if unmerge_map.len() != vocab_size || is_orphan.len() != vocab_size {
            return Err("invalid .st per-token table length".into());
        }
        if byte_to_initial_token.len() != 256 || byte_fallback_token_ids.len() != 256 {
            return Err("invalid .st byte-table length".into());
        }
        if bridgeable.len() != 1024 {
            return Err("invalid .st bridge table length".into());
        }
        if merge_adj_offsets.len() != vocab_size + 1
            || merge_adj_offsets.first().copied() != Some(0)
            || merge_adj_offsets.last().copied() != Some(merge_adj_keys.len() as u32)
            || merge_adj_keys.len() != merge_adj_new_ids.len()
            || merge_adj_offsets.windows(2).any(|pair| pair[0] > pair[1])
        {
            return Err("invalid .st merge-adjacency table".into());
        }
        for bounds in merge_adj_offsets.windows(2) {
            let row = &merge_adj_keys[bounds[0] as usize..bounds[1] as usize];
            if row
                .iter()
                .any(|&key| (key >> 32) as usize >= vocab_size || key as u32 == u32::MAX)
                || row.windows(2).any(|pair| pair[0] >> 32 >= pair[1] >> 32)
            {
                return Err("invalid .st merge-adjacency row".into());
            }
        }
        for &id in &merge_adj_new_ids {
            if id as usize >= vocab_size {
                return Err("out-of-range .st adjacency token".into());
            }
        }
        drop((merge_adj_offsets, merge_adj_keys, merge_adj_new_ids));

        let expected_ranked_capacity = if ranked_keys.is_empty() {
            0
        } else {
            ranked_keys
                .len()
                .checked_mul(2)
                .and_then(usize::checked_next_power_of_two)
                .ok_or("ranked .st table capacity overflow")?
        };
        if ranked_slots.len() != ranked_keys.len()
            || ranked_keys.len() != ranked_values.len()
            || ranked_capacity as usize != expected_ranked_capacity
        {
            return Err("invalid .st ranked merge table".into());
        }
        let mut ranked_full_keys = vec![EMPTY_KEY; ranked_capacity as usize];
        for (slot, &key) in ranked_slots.into_iter().zip(&ranked_keys) {
            let index = slot as usize;
            if index >= ranked_full_keys.len()
                || ranked_full_keys[index] != EMPTY_KEY
                || key == EMPTY_KEY
            {
                return Err("invalid .st ranked merge slot".into());
            }
            ranked_full_keys[index] = key;
        }
        if ranked_capacity != 0 && !ranked_full_keys.contains(&EMPTY_KEY) {
            return Err("invalid .st ranked merge table".into());
        }
        // An in-range slot is reachable only if its home lies in the same probe cluster.
        if let Some(first_empty) = ranked_full_keys.iter().position(|&key| key == EMPTY_KEY) {
            let capacity = ranked_full_keys.len();
            let mask = capacity - 1;
            let mut cluster_start = 1;
            for step in 1..capacity {
                let key = ranked_full_keys[(first_empty + step) & mask];
                if key == EMPTY_KEY {
                    cluster_start = step + 1;
                    continue;
                }
                let home = pair_slot(key, mask);
                let relative_home = home.wrapping_add(capacity).wrapping_sub(first_empty) & mask;
                if relative_home < cluster_start || relative_home > step {
                    return Err("invalid .st ranked merge probe chain".into());
                }
            }
        }
        drop(ranked_full_keys);

        let vocab_lookup = VocabLookup::from_cached_slots(
            &packed_vocabulary,
            lookup_capacity,
            &lookup_slots,
            &lookup_hashes,
            &lookup_ids,
        )?;
        drop((lookup_slots, lookup_hashes, lookup_ids));

        let is_orphan: Vec<bool> = is_orphan.into_iter().map(|flag| flag != 0).collect();
        for &(left, right) in &unmerge_map {
            if left as usize >= vocab_size || right as usize >= vocab_size {
                return Err("out-of-range .st decomposition token".into());
            }
        }
        for &id in byte_to_initial_token
            .iter()
            .chain(byte_fallback_token_ids.iter())
        {
            if id != INVALID_TOKEN && id as usize >= vocab_size {
                return Err("out-of-range .st character token".into());
            }
        }

        let mut byte_to_initial = [INVALID_TOKEN; 256];
        byte_to_initial.copy_from_slice(&byte_to_initial_token);
        for (&key, &payload) in ranked_keys.iter().zip(&ranked_values) {
            let left = (key >> 32) as u32;
            let right = key as u32;
            let merged = payload as u32;
            if left as usize >= vocab_size
                || right as usize >= vocab_size
                || merged as usize >= vocab_size
            {
                return Err("out-of-range .st ranked merge token".into());
            }
        }
        let merges = CompactMergeTable::from_packed_pairs(
            &ranked_keys,
            &ranked_values,
            vocab_size,
            &byte_to_initial,
            byte_fallback,
        );
        drop((ranked_keys, ranked_values));
        for &(_, id) in &fused_cache_seeds {
            if id as usize >= vocab_size {
                return Err("out-of-range .st fused-cache seed".into());
            }
        }

        finish_model(ModelParts {
            unmerge_map,
            is_orphan,
            byte_to_initial_token: byte_to_initial,
            byte_fallback_token_ids: byte_fallback_token_ids.try_into().unwrap(),
            ranked_merges,
            fused_cache_seeds,
            ignore_merges,
            byte_fallback,
            bridgeable,
            exact_token_trie,
            bmp_char_token,
            packed_vocabulary,
            vocab_lookup,
            merges,
        })
    }
}

struct ModelParts {
    unmerge_map: Vec<(u32, u32)>,
    is_orphan: Vec<bool>,
    byte_to_initial_token: [u32; 256],
    byte_fallback_token_ids: [u32; 256],
    ranked_merges: bool,
    fused_cache_seeds: Vec<(u128, u32)>,
    ignore_merges: bool,
    byte_fallback: bool,
    bridgeable: Vec<u64>,
    exact_token_trie: Option<ExactTokenTrie>,
    bmp_char_token: Box<[u32]>,
    packed_vocabulary: PackedVocabulary,
    vocab_lookup: VocabLookup,
    merges: CompactMergeTable,
}

fn finish_model(parts: ModelParts) -> Result<Bpe> {
    let ModelParts {
        unmerge_map,
        is_orphan,
        byte_to_initial_token,
        byte_fallback_token_ids,
        ranked_merges,
        fused_cache_seeds,
        ignore_merges,
        byte_fallback,
        bridgeable,
        exact_token_trie,
        bmp_char_token,
        packed_vocabulary,
        vocab_lookup,
        merges,
    } = parts;
    let vocab_size = packed_vocabulary.len();
    let matcher = if let Some(trie) = exact_token_trie {
        ExactTokenMatcher::Trie(trie.validate_with(vocab_size, &is_orphan, |token| {
            packed_vocabulary.bytes_at(token)
        })?)
    } else {
        ExactTokenMatcher::Direct(is_orphan)
    };

    let mut single_char = [INVALID_TOKEN; 128];
    single_char.copy_from_slice(&bmp_char_token[..128]);
    let token_lens = (0..vocab_size)
        .map(|token| {
            let len = packed_vocabulary.len_at(token);
            u16::try_from(len)
                .map(|len| len.min(u8::MAX as u16) as u8)
                .map_err(|_| format!("token {token} length {len} exceeds u16::MAX"))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let bridgeable: [u64; 1024] = bridgeable
        .try_into()
        .map_err(|_| "invalid .st bridge table")?;
    Ok(Bpe {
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
        single_char_token: single_char,
        merges,
        ranked_merges,
        fused_cache_seeds,
        ignore_merges,
        byte_fallback,
        bigram_bridge_table: BigramBridgeTable {
            bridgeable: Box::new(bridgeable),
        },
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    use super::super::tests::test_bpe;

    #[test]
    fn packed_arena_requires_utf8_and_scalar_boundaries() {
        let mut bmp = vec![INVALID_TOKEN; 0x10000];
        for ch in ["é", "▁", "🦀"] {
            for split in 1..ch.len() as u32 {
                let offsets = vec![0, split, ch.len() as u32];
                let result =
                    PackedVocabulary::from_parts(ch.as_bytes().to_vec(), offsets, &mut bmp);
                assert_eq!(
                    result.err().as_deref(),
                    Some("invalid .st vocabulary utf-8")
                );
            }
        }
        for pos in 0..3 {
            let mut bytes = b"abc".to_vec();
            bytes[pos] = 0xff;
            let result = PackedVocabulary::from_parts(bytes, vec![0, 1, 2, 3], &mut bmp);
            assert_eq!(
                result.err().as_deref(),
                Some("invalid .st vocabulary utf-8")
            );
        }
    }

    #[test]
    fn packed_arena_records_every_bmp_scalar_and_no_partial_tokens() {
        let mut expected = vec![INVALID_TOKEN; 0x10000];
        let mut text = String::new();
        let mut offsets = vec![0];
        for (id, ch) in (0..=0xffff).filter_map(char::from_u32).enumerate() {
            expected[ch as usize] = id as u32;
            text.push(ch);
            offsets.push(text.len() as u32);
        }
        // None of these may overwrite any entry, including at offset == bytes.len().
        for token in ["ab", "abc", "éa", "aé", "🦀", ""] {
            text.push_str(token);
            offsets.push(text.len() as u32);
        }
        let mut bmp = vec![INVALID_TOKEN; 0x10000];
        PackedVocabulary::from_parts(text.into_bytes(), offsets, &mut bmp).unwrap();
        assert_eq!(bmp, expected);
    }

    #[test]
    fn cached_lookup_checks_every_large_arena_hash_and_id() {
        let tokens: Vec<_> = (0..16_384).map(|i| i.to_string()).collect();
        let tokens: Vec<_> = tokens.iter().map(String::as_str).collect();
        let arena = PackedVocabulary::from_strings(&tokens).unwrap();
        let original = VocabLookup::from_arena(&arena).unwrap();
        let mut slots = Vec::new();
        let mut hashes = Vec::new();
        let mut ids = Vec::new();
        for (slot, (&hash, &id)) in original
            .hashes
            .iter()
            .zip(original.ids.iter())
            .enumerate()
            .rev()
        {
            if hash != EMPTY_VOCAB_HASH {
                slots.push(slot as u32);
                hashes.push(hash);
                ids.push(id);
            }
        }
        let restore = |hashes: &[u64], ids: &[u32]| {
            VocabLookup::from_cached_slots(
                &arena,
                original.hashes.len() as u32,
                &slots,
                hashes,
                ids,
            )
        };
        let restored = restore(&hashes, &ids).unwrap();
        assert_eq!(original.hashes.as_slice(), restored.hashes.as_slice());
        assert_eq!(original.ids.as_slice(), restored.ids.as_slice());
        // Changing a high bit leaves the home slot unchanged at this capacity.
        *hashes.last_mut().unwrap() ^= 1 << 63;
        assert!(restore(&hashes, &ids).is_err());
        *hashes.last_mut().unwrap() ^= 1 << 63;
        ids[0] = ids[1];
        assert!(restore(&hashes, &ids).is_err());
        ids[0] = u32::MAX;
        assert!(restore(&hashes, &ids).is_err());
    }

    #[test]
    fn bmp_tables_only_contain_whole_bmp_tokens() {
        let model: Bpe = serde_json::from_value(serde_json::json!({
            "vocab": {"\0":0,"é":1,"中":2,"\u{ffff}":3,"😀":4,"éa":5,"aé":6,"ab":7,"éé":8,"":9},
            "merges": []
        }))
        .unwrap();
        let snapshot = NativeBpeTables::from_model(&model)
            .unwrap()
            .into_model()
            .unwrap();
        for bpe in [&model, &snapshot] {
            let present: Vec<_> = bpe
                .bmp_char_token
                .iter()
                .copied()
                .enumerate()
                .filter(|&(_, id)| id != INVALID_TOKEN)
                .collect();
            assert_eq!(
                present,
                [(0, 0), ('é' as usize, 1), ('中' as usize, 2), (0xffff, 3)]
            );
        }
        let mut malformed = NativeBpeTables::from_model(&model).unwrap();
        let supplementary = malformed.token_offsets[4] as usize;
        malformed.token_bytes[supplementary] = 0xff;
        assert_eq!(
            malformed.into_model().unwrap_err(),
            "invalid .st vocabulary utf-8"
        );
    }

    #[test]
    fn merge_shortcuts_match_ranks_and_token_ids() {
        for (ranked, fallback) in [(true, false), (false, false), (true, true)] {
            let mut vocab: super::super::Vocab = super::super::BYTE_TO_CHAR
                .iter()
                .enumerate()
                .map(|(byte, ch)| (ch.to_string(), byte as u32))
                .collect();
            let (ab, cd) = if ranked { (256, 257) } else { (257, 256) };
            vocab.insert("ab".into(), ab);
            vocab.insert("cd".into(), cd);
            let model: Bpe = serde_json::from_value(serde_json::json!({
                "vocab": vocab, "merges":[["a", "b"], ["c", "d"]], "byte_fallback": fallback
            }))
            .unwrap();
            let restored = NativeBpeTables::from_model(&model)
                .unwrap()
                .into_model()
                .unwrap();
            for bpe in [&model, &restored] {
                for (left, right, rank, id) in [(b'a', b'b', 0, ab), (b'c', b'd', 1, cd)] {
                    let left_id = bpe.byte_to_initial_token[left as usize];
                    let right_id = bpe.byte_to_initial_token[right as usize];
                    assert_eq!(bpe.merges.get_external(left_id, right_id), Some((rank, id)));
                    let mut out = Vec::new();
                    bpe.merge_all_encoded_into(
                        std::str::from_utf8(&[left, right]).unwrap(),
                        &mut out,
                    )
                    .unwrap();
                    assert_eq!(out, vec![id]);
                }
            }
        }
    }

    #[test]
    fn native_snapshot_bounds_lookup_allocations_by_occupancy() {
        let mut tables = NativeBpeTables::from_model(&test_bpe()).unwrap();
        tables.ranked_capacity = 1 << 31;
        assert!(tables.into_model().is_err());
        let mut tables = NativeBpeTables::from_model(&test_bpe()).unwrap();
        tables.lookup_capacity = 1 << 31;
        assert!(tables.into_model().is_err());
    }

    #[test]
    fn native_snapshot_rejects_unreachable_ranked_slot() {
        let mut tables = NativeBpeTables::from_model(&test_bpe()).unwrap();
        let old = tables.ranked_slots[0];
        let empty = (1..tables.ranked_capacity)
            .map(|step| (old + step) & (tables.ranked_capacity - 1))
            .find(|slot| !tables.ranked_slots.contains(slot))
            .unwrap();
        tables.ranked_slots[0] = empty;
        assert!(tables.into_model().is_err());
    }

    #[test]
    fn native_snapshot_rejects_invalid_adjacency_rows() {
        let original: Bpe = serde_json::from_value(serde_json::json!({
            "vocab": {"a": 0, "b": 1, "c": 2, "ab": 3, "ac": 4},
            "merges": [["a", "b"], ["a", "c"]]
        }))
        .unwrap();
        let restored = NativeBpeTables::from_model(&original)
            .unwrap()
            .into_model()
            .unwrap();
        assert_eq!(restored.merges.get_external(0, 1), Some((0, 3)));
        assert_eq!(restored.merges.get_external(0, 2), Some((1, 4)));

        for (case, keys) in [
            ("unsorted", [pack_pair(2, 1), pack_pair(1, 0)]),
            ("duplicate neighbor", [pack_pair(1, 0), pack_pair(1, 1)]),
            ("out-of-range neighbor", [pack_pair(1, 0), pack_pair(5, 1)]),
            ("invalid rank", [pack_pair(1, 0), pack_pair(2, u32::MAX)]),
        ] {
            let mut tables = NativeBpeTables::from_model(&original).unwrap();
            tables.merge_adj_keys = keys.to_vec();
            assert_eq!(
                tables.into_model().unwrap_err(),
                "invalid .st merge-adjacency row",
                "{case}"
            );
        }
    }

    #[test]
    fn snapshot_restores_persisted_exact_token_trie() {
        use super::super::ExactTokenTrieNode;
        let original: Bpe = serde_json::from_value(serde_json::json!({
            "vocab": {"a": 0, "b": 1, "ab": 2}, "merges": [["a", "b"]]
        }))
        .unwrap();
        let mut snapshot = NativeBpeTables::from_model(&original).unwrap();
        snapshot.exact_token_trie = Some(ExactTokenTrie {
            nodes: vec![
                ExactTokenTrieNode {
                    first_child: 1,
                    edge_count: 2,
                    token: INVALID_TOKEN,
                },
                ExactTokenTrieNode {
                    first_child: 3,
                    edge_count: 1,
                    token: 0,
                },
                ExactTokenTrieNode {
                    first_child: 0,
                    edge_count: 0,
                    token: 1,
                },
                ExactTokenTrieNode {
                    first_child: 0,
                    edge_count: 0,
                    token: 2,
                },
            ],
            incoming_bytes: b"abb".to_vec(),
        });
        let bytes = bincode::encode_to_vec(&snapshot, bincode::config::standard()).unwrap();
        let (snapshot, _): (NativeBpeTables, _) =
            bincode::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        let restored = snapshot.into_model().unwrap();
        for input in ["", "a", "b", "ab", "aba", "abab"] {
            let mut expected = Vec::new();
            let mut actual = Vec::new();
            original.append_bpe_ids(input, &mut expected).unwrap();
            restored.append_bpe_ids(input, &mut actual).unwrap();
            assert_eq!(actual, expected);
        }
    }
}

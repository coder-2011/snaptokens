use std::io::{Read, Write};

use crate::{
    Error,
    st::flat::{FlatReader, FlatWriter, SlotMask},
};

use super::{
    Bpe, CompactMergeTable, EMPTY_VOCAB_HASH, ExactTokenMatcher, ExactTokenTrie, INVALID_TOKEN,
    ModelParts, PackedVocabulary, VocabLookup, finish_model,
};
use crate::models::bpe::{ExactTokenTrieNode, Result as ModelResult, vocab_hash, vocab_slot};

impl Bpe {
    pub(crate) fn write_flat(&self, out: &mut FlatWriter<impl Write>) -> Result<(), Error> {
        let trie = match &self.matcher {
            ExactTokenMatcher::Trie(trie) => Some(trie),
            ExactTokenMatcher::Direct(_) => None,
        };
        let flags = u32::from(self.ranked_merges)
            | (u32::from(self.ignore_merges) << 1)
            | (u32::from(self.byte_fallback) << 2)
            | (u32::from(trie.is_some()) << 3);
        out.word(flags)?;
        out.bytes(&self.packed_vocabulary.bytes)?;
        out.array(
            self.packed_vocabulary
                .offsets
                .iter()
                .map(|n| n.to_le_bytes()),
        )?;
        out.array(self.unmerge_map.iter().map(|&(left, right)| {
            let mut pair = [0; 8];
            pair[..4].copy_from_slice(&left.to_le_bytes());
            pair[4..].copy_from_slice(&right.to_le_bytes());
            pair
        }))?;
        let orphan: Vec<u8> = match &self.matcher {
            ExactTokenMatcher::Direct(flags) => flags.iter().map(|&flag| u8::from(flag)).collect(),
            ExactTokenMatcher::Trie(_) => (0..self.vocab_size())
                .map(|id| {
                    let id = id as u32;
                    let text = self.packed_vocabulary.get(id).unwrap();
                    u8::from(
                        self.unmerge_map[id as usize] == (id, id)
                            && self.next_match(text) != Some(id),
                    )
                })
                .collect(),
        };
        out.bytes(&orphan)?;
        out.array(self.byte_to_initial_token.iter().map(|n| n.to_le_bytes()))?;
        out.array(self.byte_fallback_token_ids.iter().map(|n| n.to_le_bytes()))?;
        out.array(self.fused_cache_seeds.iter().map(|&(key, id)| {
            let mut seed = [0; 20];
            seed[..16].copy_from_slice(&key.to_le_bytes());
            seed[16..].copy_from_slice(&id.to_le_bytes());
            seed
        }))?;
        out.array(
            self.bigram_bridge_table
                .bridgeable
                .iter()
                .map(|n| n.to_le_bytes()),
        )?;
        if let Some(trie) = trie {
            out.array(trie.nodes.iter().map(|node| {
                let mut row = [0; 10];
                row[..4].copy_from_slice(&node.first_child.to_le_bytes());
                row[4..6].copy_from_slice(&node.edge_count.to_le_bytes());
                row[6..].copy_from_slice(&node.token.to_le_bytes());
                row
            }))?;
            out.bytes(&trie.incoming_bytes)?;
        }
        let hashes = self.vocab_lookup.hashes.as_slice();
        let ids = self.vocab_lookup.ids.as_slice();
        let slots = hashes
            .iter()
            .enumerate()
            .filter_map(|(slot, &hash)| (hash != EMPTY_VOCAB_HASH).then_some(slot as u32))
            .collect::<Vec<_>>();
        let capacity = u32::try_from(hashes.len()).map_err(|_| malformed("lookup capacity"))?;
        SlotMask::write(out, capacity, &slots)?;
        out.array(slots.iter().map(|&i| hashes[i as usize].to_le_bytes()))?;
        out.array(slots.iter().map(|&i| ids[i as usize].to_le_bytes()))?;
        self.merges.write_flat(out)
    }

    pub(crate) fn read_flat(input: &mut FlatReader<impl Read>) -> Result<Self, Error> {
        let flags = input.word()?;
        if flags & !0xf != 0 {
            return Err(malformed("flags"));
        }
        let byte_fallback = flags & 4 != 0;
        let token_bytes = input.bytes()?;
        let token_offsets = input.array(|n| u32::from_le_bytes(*n))?;
        let unmerge_map = input.array(|p: &[u8; 8]| {
            (
                u32::from_le_bytes(p[..4].try_into().unwrap()),
                u32::from_le_bytes(p[4..].try_into().unwrap()),
            )
        })?;
        let is_orphan = input.bytes()?;
        let byte_to_initial_token: [u32; 256] = input
            .array(|n| u32::from_le_bytes(*n))?
            .try_into()
            .map_err(|_| malformed("byte table length"))?;
        let byte_fallback_token_ids: [u32; 256] = input
            .array(|n| u32::from_le_bytes(*n))?
            .try_into()
            .map_err(|_| malformed("byte fallback table length"))?;
        let vocab_size = token_offsets.len().saturating_sub(1);
        if vocab_size == 0
            || unmerge_map.len() != vocab_size
            || is_orphan.len() != vocab_size
            || is_orphan.iter().any(|&flag| flag > 1)
        {
            return Err(malformed("per-token table length or orphan flag"));
        }
        for &id in byte_to_initial_token.iter().chain(&byte_fallback_token_ids) {
            if id != INVALID_TOKEN && id as usize >= vocab_size {
                return Err(malformed("byte table token"));
            }
        }
        let fused_cache_seeds = input.array(|s: &[u8; 20]| {
            (
                u128::from_le_bytes(s[..16].try_into().unwrap()),
                u32::from_le_bytes(s[16..].try_into().unwrap()),
            )
        })?;
        for &(key, id) in &fused_cache_seeds {
            let len = (key >> 120) as u32;
            if id as usize >= vocab_size
                || byte_fallback
                || !(1..=15).contains(&len)
                || (key & (u128::MAX >> 8)) >> (len * 8) != 0
            {
                return Err(malformed("fused cache seed"));
            }
        }
        let bridgeable = input.array(|n| u64::from_le_bytes(*n))?;
        let exact_token_trie = if flags & 8 != 0 {
            Some(ExactTokenTrie {
                nodes: input.array(|n: &[u8; 10]| ExactTokenTrieNode {
                    first_child: u32::from_le_bytes(n[..4].try_into().unwrap()),
                    edge_count: u16::from_le_bytes(n[4..6].try_into().unwrap()),
                    token: u32::from_le_bytes(n[6..].try_into().unwrap()),
                })?,
                incoming_bytes: input.bytes()?,
            })
        } else {
            None
        };
        let lookup_slots = SlotMask::read(input)?;
        let lookup_hashes =
            input.slotted_array(&lookup_slots, EMPTY_VOCAB_HASH, |n| u64::from_le_bytes(*n))?;
        let lookup_ids = input.slotted_array(&lookup_slots, 0, |n| u32::from_le_bytes(*n))?;
        let mut pending = Some(VocabInput {
            token_bytes,
            token_offsets,
            lookup_hashes,
            lookup_ids,
        });
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        // The vocabulary and merge sections are independently validated. On
        // a small or thread-constrained load they stay on the caller thread.
        let (merges, vocab) = std::thread::scope(|scope| {
            let worker = if cpus > 1 && vocab_size >= 16_384 {
                std::thread::Builder::new()
                    .spawn_scoped(scope, || {
                        validate_vocab(
                            pending.take().unwrap(),
                            &unmerge_map,
                            cpus.saturating_sub(2).max(1),
                        )
                    })
                    .ok()
            } else {
                None
            };
            let merges = CompactMergeTable::read_flat(
                input,
                vocab_size,
                &byte_to_initial_token,
                byte_fallback,
            );
            let vocab = worker.map(|worker| worker.join().unwrap());
            (merges, vocab)
        });
        let merges = merges?;
        let (packed_vocabulary, bmp_char_token, vocab_lookup) = match vocab {
            Some(result) => result?,
            None => validate_vocab(pending.take().unwrap(), &unmerge_map, cpus)?,
        };
        finish_model(ModelParts {
            unmerge_map,
            is_orphan: is_orphan.into_iter().map(|flag| flag != 0).collect(),
            byte_to_initial_token,
            byte_fallback_token_ids,
            ranked_merges: flags & 1 != 0,
            fused_cache_seeds,
            ignore_merges: flags & 2 != 0,
            byte_fallback,
            bridgeable,
            exact_token_trie,
            bmp_char_token,
            packed_vocabulary,
            vocab_lookup,
            merges,
        })
        .map_err(Error::Model)
    }
}

struct VocabInput {
    token_bytes: Vec<u8>,
    token_offsets: Vec<u32>,
    lookup_hashes: Vec<u64>,
    lookup_ids: Vec<u32>,
}

type CheckedVocab = (PackedVocabulary, Box<[u32]>, VocabLookup);

fn validate_vocab(
    vocab: VocabInput,
    unmerge_map: &[(u32, u32)],
    cpus: usize,
) -> Result<CheckedVocab, Error> {
    let VocabInput {
        token_bytes,
        token_offsets,
        lookup_hashes,
        lookup_ids,
    } = vocab;
    let mut bmp_char_token = vec![INVALID_TOKEN; 0x10000].into_boxed_slice();
    let packed_vocabulary =
        PackedVocabulary::from_parts(token_bytes, token_offsets, &mut bmp_char_token)
            .map_err(Error::Model)?;
    let vocab_size = packed_vocabulary.len();
    for (id, &(left, right)) in unmerge_map.iter().enumerate() {
        let (left, right) = (left as usize, right as usize);
        if left >= vocab_size || right >= vocab_size {
            return Err(malformed("decomposition token"));
        }
        if (left, right) != (id, id) {
            let len = packed_vocabulary.len_at(id);
            if packed_vocabulary.len_at(left) >= len || packed_vocabulary.len_at(right) >= len {
                return Err(malformed("non-decreasing token decomposition"));
            }
        }
    }
    let vocab_lookup =
        VocabLookup::from_flat_slots(&packed_vocabulary, lookup_hashes, lookup_ids, cpus)
            .map_err(Error::Model)?;
    Ok((packed_vocabulary, bmp_char_token, vocab_lookup))
}

fn malformed(part: &str) -> Error {
    Error::St(format!("invalid flat BPE {part}"))
}

impl VocabLookup {
    pub(super) fn from_flat_slots(
        arena: &PackedVocabulary,
        hashes: Vec<u64>,
        ids: Vec<u32>,
        cpus: usize,
    ) -> ModelResult<Self> {
        let capacity = arena
            .len()
            .checked_mul(2)
            .and_then(usize::checked_next_power_of_two)
            .ok_or("vocabulary lookup capacity overflow")?;
        if hashes.len() != capacity || ids.len() != capacity {
            return Err("invalid .st vocabulary lookup capacity".into());
        }
        let first_empty = hashes
            .iter()
            .position(|&hash| hash == EMPTY_VOCAB_HASH)
            .ok_or("vocabulary lookup has no empty slot")?;
        let mask = capacity - 1;
        let mut by_id = vec![EMPTY_VOCAB_HASH; arena.len()];
        let mut cluster_start = 0;
        let mut occupancy = 0;
        for (step, (&hash, &id)) in hashes[first_empty..]
            .iter()
            .zip(&ids[first_empty..])
            .chain(hashes[..first_empty].iter().zip(&ids[..first_empty]))
            .enumerate()
        {
            if hash == EMPTY_VOCAB_HASH {
                if id != 0 {
                    return Err("nonzero .st empty vocabulary lookup slot".into());
                }
                cluster_start = step + 1;
                continue;
            }
            let home = vocab_slot(hash, mask).wrapping_sub(first_empty) & mask;
            if home < cluster_start || home > step {
                return Err("invalid .st vocabulary lookup probe chain".into());
            }
            *by_id
                .get_mut(id as usize)
                .ok_or("invalid .st vocabulary lookup token")? = hash;
            occupancy += 1;
        }
        if occupancy != arena.len() {
            return Err("invalid .st vocabulary lookup occupancy".into());
        }
        // Each ID must occur once: with exact occupancy and nonzero expected
        // hashes, any duplicate necessarily leaves a missing (zero) ID.
        let matches = |(id, &hash): (usize, &u64)| hash == vocab_hash(arena.bytes_at(id));
        let workers = cpus.min(8).min(by_id.len() / 8192);
        let serial = || by_id.iter().enumerate().all(matches);
        let valid = if workers > 1 {
            use rayon::prelude::*;
            // Do not populate a persistent pool in a process that may fork.
            rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build_scoped(
                    |thread| thread.run(),
                    |pool| {
                        pool.install(|| {
                            by_id.par_iter().enumerate().with_min_len(2048).all(matches)
                        })
                    },
                )
                .unwrap_or_else(|_| serial())
        } else {
            serial()
        };
        if !valid {
            return Err("invalid .st vocabulary lookup hash".into());
        }
        Ok(Self {
            mask,
            hashes: hashes.into(),
            ids: ids.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_vocab_lookup_rejects_hash_and_id_corruption() {
        let arena = PackedVocabulary::from_strings(&["a", "ab", "é", "💡"]).unwrap();
        let lookup = VocabLookup::from_arena(&arena).unwrap();
        let hashes = lookup.hashes.to_vec();
        let ids = lookup.ids.to_vec();
        VocabLookup::from_flat_slots(&arena, hashes.clone(), ids.clone(), 1).unwrap();

        let occupied = hashes
            .iter()
            .position(|&hash| hash != EMPTY_VOCAB_HASH)
            .unwrap();
        let empty = hashes
            .iter()
            .position(|&hash| hash == EMPTY_VOCAB_HASH)
            .unwrap();
        let mut wrong_hashes = hashes.clone();
        // This changes the hash without changing its home in this small table.
        wrong_hashes[occupied] ^= 1 << 63;
        assert!(VocabLookup::from_flat_slots(&arena, wrong_hashes, ids.clone(), 1).is_err());
        let mut wrong_ids = ids.clone();
        wrong_ids[occupied] = u32::MAX;
        assert!(VocabLookup::from_flat_slots(&arena, hashes.clone(), wrong_ids, 1).is_err());
        let mut wrong_ids = ids;
        wrong_ids[empty] = 1;
        assert!(VocabLookup::from_flat_slots(&arena, hashes, wrong_ids, 1).is_err());
    }
}

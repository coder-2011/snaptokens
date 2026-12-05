//! Streaming wire form of the live merge tables. Padding and empty bucket slots
//! are implicit. No native layout or externally mutable memory is borrowed.
use std::{
    collections::HashSet,
    io::{Read, Write},
};

use crate::{
    Error,
    st::flat::{FlatReader, FlatWriter, SlotMask},
};

use super::*;

const RANK_CODED: u32 = 0;
const GENERAL_EMPTY: u32 = 1;
const GENERAL_COMPACT: u32 = 2;
const GENERAL_WIDE: u32 = 3;

impl CompactMergeTable {
    pub(in crate::models::bpe) fn write_flat(
        &self,
        out: &mut FlatWriter<impl Write>,
    ) -> Result<(), Error> {
        out.word(u32::try_from(self.merge_count).map_err(|_| invalid("merge count"))?)?;
        out.array(self.compact_id.iter().map(|word| word.to_le_bytes()))?;
        out.array(self.unmap.iter().map(|word| word.to_le_bytes()))?;
        match &self.storage {
            MergeStorage::RankCoded(storage) => {
                out.word(RANK_CODED)?;
                out.array(storage.first_rank.iter().map(|word| word.to_le_bytes()))?;
                write_grid(out, &storage.code_grid, NO_CODE, u32::to_le_bytes)?;
                write_filter(out, storage.pair_filter.as_ref())?;
                let lengths = storage
                    .buckets
                    .iter()
                    .map(|row| row_len(&row.e))
                    .collect::<Vec<_>>();
                out.bytes(&lengths)?;
                out.counted_array(
                    occupancy(&lengths),
                    storage.buckets.iter().zip(lengths).flat_map(|(row, n)| {
                        row.e[..n as usize].iter().map(|word| word.to_le_bytes())
                    }),
                )?;
            }
            MergeStorage::General(storage) => {
                let tag = match storage.table {
                    GeneralPairTable::Empty => GENERAL_EMPTY,
                    GeneralPairTable::Compact(_) => GENERAL_COMPACT,
                    GeneralPairTable::Wide(_) => GENERAL_WIDE,
                };
                out.word(tag)?;
                write_grid(out, &storage.top_index, GRID_EMPTY, u16::to_le_bytes)?;
                out.array(storage.top_values.iter().map(|word| word.to_le_bytes()))?;
                match &storage.table {
                    GeneralPairTable::Empty => {}
                    GeneralPairTable::Compact(lines) => {
                        write_filter(out, storage.pair_filter.as_ref())?;
                        let lengths = lines.iter().map(|row| row_len(&row.kp)).collect::<Vec<_>>();
                        out.bytes(&lengths)?;
                        out.counted_array(
                            occupancy(&lengths),
                            lines.iter().zip(lengths).flat_map(|(row, n)| {
                                (0..n as usize).map(move |i| {
                                    let mut bytes = [0; 12];
                                    bytes[..8].copy_from_slice(&row.kp[i].to_le_bytes());
                                    bytes[8..].copy_from_slice(&row.rank[i].to_le_bytes());
                                    bytes
                                })
                            }),
                        )?;
                    }
                    GeneralPairTable::Wide(map) => {
                        // Preserve the large-vocabulary fallback. Only this rare
                        // representation requires building its standard HashMap.
                        out.counted_array(
                            map.len(),
                            map.iter().map(|(&key, &(rank, id))| {
                                let mut bytes = [0; 16];
                                bytes[..8].copy_from_slice(&key.to_le_bytes());
                                bytes[8..12].copy_from_slice(&rank.to_le_bytes());
                                bytes[12..].copy_from_slice(&id.to_le_bytes());
                                bytes
                            }),
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(in crate::models::bpe) fn read_flat(
        input: &mut FlatReader<impl Read>,
        vocab_size: usize,
        initial: &[u32; 256],
        byte_fallback: bool,
    ) -> Result<Self, Error> {
        let merge_count = input.word()? as usize;
        let compact_id = input
            .array(|word| u32::from_le_bytes(*word))?
            .into_boxed_slice();
        let unmap = input
            .array(|word| u32::from_le_bytes(*word))?
            .into_boxed_slice();
        if compact_id.len() != vocab_size
            || unmap.len() > vocab_size
            || unmap
                .iter()
                .enumerate()
                .any(|(i, &id)| compact_id.get(id as usize) != Some(&(i as u32)))
            || compact_id
                .iter()
                .enumerate()
                .any(|(i, &id)| id != INVALID_TOKEN && unmap.get(id as usize) != Some(&(i as u32)))
        {
            return Err(invalid("token ID maps"));
        }
        let unmap_offset = compute_unmap_offset(&unmap);
        let has_bytes = !byte_fallback && initial.iter().any(|&id| id != INVALID_TOKEN);
        let mut byte_compact = [INVALID_TOKEN; 256];
        let mut atom_bytes = vec![u16::MAX; if has_bytes { unmap.len() } else { 0 }];
        if has_bytes {
            for (byte, &id) in initial.iter().enumerate() {
                if id != INVALID_TOKEN {
                    let compact = compact_id
                        .get(id as usize)
                        .copied()
                        .filter(|&id| id != INVALID_TOKEN)
                        .ok_or_else(|| invalid("missing byte atom"))?;
                    byte_compact[byte] = compact;
                    atom_bytes[compact as usize] = byte as u16;
                }
            }
        }
        let grid_dim = if merge_count == 0 {
            0
        } else {
            (unmap.len() as u32).min(GRID_DIM)
        };
        let context = TableContext {
            merge_count,
            vocabulary: unmap.len(),
            grid_dim,
            atom_bytes: &atom_bytes,
            has_bytes,
        };
        let tag = input.word()?;
        let storage = match tag {
            RANK_CODED
                if !byte_fallback && merge_count != 0 && unmap.len() < (1 << PACKED_ID_BITS) =>
            {
                MergeStorage::RankCoded(read_rank_coded(input, &context)?)
            }
            GENERAL_EMPTY | GENERAL_COMPACT | GENERAL_WIDE => {
                MergeStorage::General(read_general(input, &context, tag)?)
            }
            _ => return Err(invalid("storage tag")),
        };
        Ok(Self {
            merge_count,
            compact_id,
            unmap,
            unmap_offset,
            byte_compact,
            storage,
        })
    }
}

struct TableContext<'a> {
    merge_count: usize,
    vocabulary: usize,
    grid_dim: u32,
    atom_bytes: &'a [u16],
    has_bytes: bool,
}

impl TableContext<'_> {
    fn grid_len(&self) -> usize {
        (self.grid_dim as usize) << GRID_BITS
    }

    fn valid_product(&self, id: u32) -> bool {
        (id as usize) < self.vocabulary
    }

    fn byte_slot(&self, a: u32, b: u32) -> Option<usize> {
        if !self.has_bytes {
            return None;
        }
        let a = self.atom_bytes[a as usize];
        let b = self.atom_bytes[b as usize];
        (a != u16::MAX && b != u16::MAX).then_some(a as usize * 256 + b as usize)
    }
}

fn read_rank_coded(
    input: &mut FlatReader<impl Read>,
    ctx: &TableContext<'_>,
) -> Result<RankCodedStorage, Error> {
    let first_rank = input
        .array(|word| u32::from_le_bytes(*word))?
        .into_boxed_slice();
    let mask = SlotMask::read_shaped(input, ctx.grid_len())?;
    let code_grid = input
        .slotted_array(&mask, NO_CODE, |word| u32::from_le_bytes(*word))?
        .into_boxed_slice();
    if first_rank.len() != ctx.vocabulary || code_grid.len() != ctx.grid_len() {
        return Err(invalid("rank grid length"));
    }
    let pair_filter = read_filter(input)?;
    let lengths = input.bytes()?;
    let bucket_count = ctx
        .merge_count
        .max(1)
        .div_ceil(4)
        .max(ctx.merge_count.div_ceil(8) + 1);
    validate_lengths(&lengths, bucket_count, 8, ctx.merge_count)?;
    let buckets = input
        .packed_rows(
            &lengths,
            PackedBucket { e: [PAIR_EMPTY; 8] },
            |bucket, i, word| {
                bucket.e[i] = u64::from_le_bytes(*word);
            },
        )?
        .into_boxed_slice();
    verify_filter_len(&pair_filter, &lengths)?;
    let byte_pair_code = with_probe_validation(
        &lengths,
        || validate_probes(&lengths, 8, |i, j| buckets[i].e[j] >> PACKED_CODE_BITS),
        || {
            let mut byte_pair_code = vec![NO_CODE; if ctx.has_bytes { 65536 } else { 0 }];
            let mut subs = vec![0u128; ctx.vocabulary];
            let mut count = 0;
            let mut check = |a: u32, b: u32, code: u32| -> Result<(), Error> {
                let product = code >> RANK_SUB_BITS;
                if !ctx.valid_product(a)
                    || !ctx.valid_product(b)
                    || !ctx.valid_product(product)
                    || code as u64 > PACKED_CODE_MASK
                {
                    return Err(invalid("rank code or pair IDs"));
                }
                let sub = code & ((1 << RANK_SUB_BITS) - 1);
                let bit = 1u128 << sub;
                let seen = &mut subs[product as usize];
                if *seen & bit != 0 {
                    return Err(invalid("duplicate rank code"));
                }
                *seen |= bit;
                if let Some(i) = ctx.byte_slot(a, b) {
                    byte_pair_code[i] = code;
                }
                count += 1;
                Ok(())
            };
            for (i, &code) in code_grid.iter().enumerate() {
                if code != NO_CODE {
                    let (a, b) = grid_pair(i);
                    if (a | b) >= ctx.grid_dim {
                        return Err(invalid("rank grid column"));
                    }
                    check(a, b, code)?;
                }
            }
            for (row, &n) in buckets.iter().zip(&lengths) {
                for &entry in &row.e[..n as usize] {
                    let key = entry >> PACKED_CODE_BITS;
                    let (a, b) = pair_ids(key, PACKED_ID_BITS);
                    if (a | b) < ctx.grid_dim
                        || pair_filter.as_ref().is_some_and(|f| !f.may_merge(key))
                    {
                        return Err(invalid("rank bucket key or pair filter"));
                    }
                    check(a, b, (entry & PACKED_CODE_MASK) as u32)?;
                }
            }
            if count != ctx.merge_count {
                return Err(invalid("rank merge count"));
            }
            let mut prev = None;
            for (&mask, &first) in subs.iter().zip(first_rank.iter()) {
                if mask == 0 {
                    continue;
                }
                if mask & 1 == 0 || prev.is_some_and(|last| last >= first) {
                    return Err(invalid("non-monotone rank code"));
                }
                prev = Some(
                    first
                        .checked_add(127 - mask.leading_zeros())
                        .ok_or_else(|| invalid("rank overflow"))?,
                );
            }
            Ok(byte_pair_code.into_boxed_slice())
        },
    )?;
    Ok(RankCodedStorage {
        grid_dim: ctx.grid_dim,
        byte_pair_code,
        code_grid,
        pair_filter,
        buckets,
        first_rank,
    })
}

fn read_general(
    input: &mut FlatReader<impl Read>,
    ctx: &TableContext<'_>,
    tag: u32,
) -> Result<GeneralStorage, Error> {
    let mask = SlotMask::read_shaped(input, ctx.grid_len())?;
    let top_index = input
        .slotted_array(&mask, GRID_EMPTY, |word| u16::from_le_bytes(*word))?
        .into_boxed_slice();
    let top_values = input
        .array(|word| u64::from_le_bytes(*word))?
        .into_boxed_slice();
    if top_index.len() != ctx.grid_len()
        || top_values.len() > GRID_SPILL as usize
        || top_values.len() > ctx.merge_count
    {
        return Err(invalid("general grid lengths"));
    }
    let mut byte_pair_initial = vec![NO_MERGE_VAL; if ctx.has_bytes { 65536 } else { 0 }];
    let mut check = |a, b, val: u64| -> Result<(), Error> {
        if !ctx.valid_product(a) || !ctx.valid_product(b) || !ctx.valid_product(val as u32) {
            return Err(invalid("general pair IDs"));
        }
        if let Some(i) = ctx.byte_slot(a, b) {
            byte_pair_initial[i] = val;
        }
        Ok(())
    };
    let mut seen = vec![false; top_values.len()];
    let mut spills = 0usize;
    for (i, &index) in top_index.iter().enumerate() {
        if index == GRID_EMPTY {
            continue;
        }
        let (a, b) = grid_pair(i);
        if (a | b) >= ctx.grid_dim {
            return Err(invalid("general grid column"));
        }
        if index == GRID_SPILL {
            spills += 1;
            continue;
        }
        let Some(used) = seen.get_mut(index as usize) else {
            return Err(invalid("general grid index"));
        };
        if std::mem::replace(used, true) {
            return Err(invalid("duplicate general grid index"));
        }
        check(a, b, top_values[index as usize])?;
    }
    if seen.contains(&false) {
        return Err(invalid("unused general grid values"));
    }
    let expected = ctx.merge_count - top_values.len();
    let mut actual_spills = 0;
    let mut check_overflow = |a, b, value| -> Result<(), Error> {
        if (a | b) < ctx.grid_dim {
            if top_index[(a as usize) << GRID_BITS | b as usize] != GRID_SPILL {
                return Err(invalid("general grid spill index"));
            }
            actual_spills += 1;
        }
        check(a, b, value)
    };
    let (pair_filter, table) = match tag {
        GENERAL_EMPTY if expected == 0 => (None, GeneralPairTable::Empty),
        GENERAL_COMPACT if expected != 0 && ctx.vocabulary < (1 << COMPACT_21_BITS) => {
            let pair_filter = read_filter(input)?;
            let lengths = input.bytes()?;
            // 10 * ceil division / 32 without overflowing on 32-bit readers.
            let nb = ((ctx.merge_count as u64 * 10).div_ceil(32) as usize)
                .max(ctx.merge_count.div_ceil(5) + 1);
            validate_lengths(&lengths, nb, 5, expected)?;
            if occupancy(&lengths) != expected {
                return Err(invalid("compact general merge count"));
            }
            verify_filter_len(&pair_filter, &lengths)?;
            let lines = input
                .packed_rows(
                    &lengths,
                    PairLine {
                        kp: [PAIR_EMPTY; 5],
                        rank: [0; 5],
                        _pad: 0,
                    },
                    |row, i, bytes: &[u8; 12]| {
                        row.kp[i] = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                        row.rank[i] = u32::from_le_bytes(bytes[8..].try_into().unwrap());
                    },
                )?
                .into_boxed_slice();
            with_probe_validation(
                &lengths,
                || validate_probes(&lengths, 5, |i, j| lines[i].kp[j] >> COMPACT_21_BITS),
                || {
                    for (row, &n) in lines.iter().zip(&lengths) {
                        for j in 0..n as usize {
                            let kp = row.kp[j];
                            let key = kp >> COMPACT_21_BITS;
                            let (a, b) = pair_ids(key, COMPACT_21_BITS);
                            if pair_filter.as_ref().is_some_and(|f| !f.may_merge(key)) {
                                return Err(invalid("general pair filter"));
                            }
                            check_overflow(
                                a,
                                b,
                                (row.rank[j] as u64) << 32 | (kp & COMPACT_21_MASK),
                            )?;
                        }
                    }
                    Ok(())
                },
            )?;
            (pair_filter, GeneralPairTable::Compact(lines))
        }
        GENERAL_WIDE if expected != 0 && ctx.vocabulary >= (1 << COMPACT_21_BITS) => {
            let values = input.array(|bytes: &[u8; 16]| {
                (
                    u64::from_le_bytes(bytes[..8].try_into().unwrap()),
                    u64::from_le_bytes(bytes[8..].try_into().unwrap()),
                )
            })?;
            if values.len() != expected {
                return Err(invalid("wide merge count"));
            }
            let mut map = HashMap::with_capacity(values.len());
            for (key, le_value) in values {
                let rank = le_value as u32;
                let product = (le_value >> 32) as u32;
                check_overflow(
                    (key >> 32) as u32,
                    key as u32,
                    (rank as u64) << 32 | product as u64,
                )?;
                if map.insert(key, (rank, product)).is_some() {
                    return Err(invalid("duplicate wide merge key"));
                }
            }
            (None, GeneralPairTable::Wide(map))
        }
        _ => return Err(invalid("general table tag or merge count")),
    };
    if actual_spills != spills {
        return Err(invalid("unmatched general grid spills"));
    }
    Ok(GeneralStorage {
        grid_dim: ctx.grid_dim,
        byte_pair_initial: byte_pair_initial.into_boxed_slice(),
        top_index,
        top_values,
        pair_filter,
        table,
    })
}

fn write_grid<T: Copy + Eq, const N: usize>(
    out: &mut FlatWriter<impl Write>,
    grid: &[T],
    empty: T,
    encode: impl Fn(T) -> [u8; N],
) -> Result<(), Error> {
    let used = grid
        .iter()
        .enumerate()
        .filter_map(|(i, &value)| (value != empty).then_some(i as u32))
        .collect::<Vec<_>>();
    SlotMask::write(out, grid.len() as u32, &used)?;
    out.array(used.into_iter().map(|i| encode(grid[i as usize])))
}

fn read_filter(input: &mut FlatReader<impl Read>) -> Result<Option<PairFilter>, Error> {
    let bits = input.array(|word| u64::from_le_bytes(*word))?;
    if bits.is_empty() {
        return Ok(None);
    }
    if bits.len() != 1 << (PAIR_FILTER_BITS - 6) {
        return Err(invalid("pair filter length"));
    }
    Ok(Some(PairFilter {
        bits: bits.into_boxed_slice(),
    }))
}

fn write_filter(
    out: &mut FlatWriter<impl Write>,
    filter: Option<&PairFilter>,
) -> Result<(), Error> {
    out.array(
        filter
            .map_or(&[][..], |f| f.bits.as_ref())
            .iter()
            .map(|word| word.to_le_bytes()),
    )
}

fn verify_filter_len(filter: &Option<PairFilter>, lengths: &[u8]) -> Result<(), Error> {
    if filter.is_some() != (occupancy(lengths) >= PAIR_FILTER_MIN_MERGES) {
        return Err(invalid("pair filter occupancy"));
    }
    Ok(())
}

fn validate_lengths(
    lengths: &[u8],
    buckets: usize,
    capacity: u8,
    max_count: usize,
) -> Result<(), Error> {
    if lengths.len() != buckets
        || !lengths.iter().any(|&n| n < capacity)
        || lengths.iter().any(|&n| n > capacity)
        || occupancy(lengths) > max_count
    {
        return Err(invalid("bucket lengths"));
    }
    Ok(())
}

// Probe placement and typed payload verification are independent once the
// owned columns have passed their length checks. Avoid a worker on small tables.
fn with_probe_validation<T>(
    lengths: &[u8],
    probe: impl FnOnce() -> Result<(), Error> + Send,
    verify: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    if lengths.len() < 24_000 || std::thread::available_parallelism().map_or(1, usize::from) < 3 {
        let result = verify()?;
        probe()?;
        return Ok(result);
    }
    let mut pending = Some(probe);
    let (result, checked) = std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .spawn_scoped(scope, || pending.take().unwrap()())
            .ok();
        let result = verify();
        let checked = worker.map(|worker| worker.join().unwrap());
        (result, checked)
    });
    let result = result?;
    match checked {
        Some(result) => result?,
        None => pending.take().unwrap()()?,
    }
    Ok(result)
}

fn validate_probes(
    lengths: &[u8],
    width: u8,
    key: impl Fn(usize, usize) -> u64,
) -> Result<(), Error> {
    let nb = lengths.len();
    let mut budget = occupancy(lengths).saturating_mul(32);
    for (bucket, &n) in lengths.iter().enumerate() {
        for pos in 0..n as usize {
            let entry = key(bucket, pos);
            let mut probe = bucket_home(entry, nb);
            loop {
                let end = if probe == bucket {
                    pos
                } else {
                    lengths[probe] as usize
                };
                let Some(left) = budget.checked_sub(end.max(1)) else {
                    return validate_long_probes(lengths, width, key);
                };
                budget = left;
                if (0..end).any(|j| key(probe, j) == entry) {
                    return Err(invalid("duplicate merge key"));
                }
                if probe == bucket {
                    break;
                }
                if lengths[probe] < width {
                    return Err(invalid("unreachable merge key"));
                }
                probe = if probe + 1 == nb { 0 } else { probe + 1 };
            }
        }
    }
    Ok(())
}

// Keep worst-case verification linear for hostile clusters, without adding a
// scratch hash table to the common path. Validate home reachability in one
// circular scan from the first non-full bucket.
fn validate_long_probes(
    lengths: &[u8],
    width: u8,
    key: impl Fn(usize, usize) -> u64,
) -> Result<(), Error> {
    let first = lengths
        .iter()
        .position(|&n| n < width)
        .ok_or_else(|| invalid("full bucket table"))?;
    let nb = lengths.len();
    let mut seen = HashSet::with_capacity(occupancy(lengths));
    let mut start = 0;
    for step in 1..=nb {
        let bucket = (first + step) % nb;
        for pos in 0..lengths[bucket] as usize {
            let entry = key(bucket, pos);
            let home = (bucket_home(entry, nb) + nb - (first + 1) % nb) % nb;
            let offset = step - 1;
            if home < start || home > offset || !seen.insert(entry) {
                return Err(invalid("bucket probe chain or duplicate key"));
            }
        }
        if lengths[bucket] < width {
            start = step;
        }
    }
    Ok(())
}

fn row_len(keys: &[u64]) -> u8 {
    keys.iter()
        .position(|&key| key == PAIR_EMPTY)
        .unwrap_or(keys.len()) as u8
}
fn occupancy(lengths: &[u8]) -> usize {
    lengths.iter().map(|&n| n as usize).sum()
}
fn grid_pair(i: usize) -> (u32, u32) {
    ((i as u32) >> GRID_BITS, i as u32 & (GRID_DIM - 1))
}
fn pair_ids(key: u64, bits: u32) -> (u32, u32) {
    ((key >> bits) as u32, (key & ((1 << bits) - 1)) as u32)
}
fn invalid(part: &str) -> Error {
    Error::St(format!("invalid flat compact merge {part}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(
        table: &CompactMergeTable,
        vocab: usize,
        fallback: bool,
        initial: &[u32; 256],
    ) -> Result<CompactMergeTable, Error> {
        let mut bytes = Vec::new();
        let mut writer = FlatWriter::new(&mut bytes);
        table.write_flat(&mut writer)?;
        let (len, hash) = writer.finish()?;
        let mut reader = FlatReader::new(bytes.as_slice(), len);
        let decoded = CompactMergeTable::read_flat(&mut reader, vocab, initial, fallback)?;
        reader.finish(hash.as_bytes())?;
        Ok(decoded)
    }

    #[test]
    fn both_native_merge_variants_are_lossless() {
        const VOCAB: usize = 768;
        let pairs: Vec<_> = (0..3072u32)
            .map(|rank| ((rank % 768, rank / 768 + 9), (rank, rank % 768)))
            .collect();
        let map: ParsedMergeMap = pairs.iter().copied().collect();
        let initial = std::array::from_fn(|byte| byte as u32);
        for fallback in [false, true] {
            let map = if fallback {
                map.clone()
            } else {
                // Give every produced token a consecutive four-rank run so
                // compact product+subrank codes are strictly order preserving.
                pairs
                    .iter()
                    .enumerate()
                    .map(|(i, &(key, _))| {
                        let id = key.0;
                        (key, (id * 4 + i as u32 / 768, id))
                    })
                    .collect()
            };
            let table = CompactMergeTable::from_parsed(&map, VOCAB, &initial, fallback);
            assert_eq!(
                matches!(table.storage, MergeStorage::RankCoded(_)),
                !fallback
            );
            let decoded = roundtrip(&table, VOCAB, fallback, &initial).unwrap();
            assert_eq!(decoded.len(), map.len());
            for (&(a, b), &value) in &map {
                assert_eq!(decoded.get_external(a, b), Some(value));
            }
        }
    }

    #[test]
    fn malformed_compact_ids_and_filter_fail_even_with_valid_checksum() {
        const VOCAB: usize = 1024;
        let map: ParsedMergeMap = (0..8192u32)
            .map(|rank| {
                let id = rank % VOCAB as u32;
                ((id, rank / VOCAB as u32 + 9), (rank, id))
            })
            .collect();
        let mut table = CompactMergeTable::from_parsed(&map, VOCAB, &[INVALID_TOKEN; 256], true);
        let MergeStorage::General(storage) = &mut table.storage else {
            panic!("general expected");
        };
        let filter = storage.pair_filter.as_mut().unwrap();
        filter.bits.fill(0);
        assert!(
            roundtrip(&table, VOCAB, true, &[INVALID_TOKEN; 256])
                .err()
                .unwrap()
                .to_string()
                .contains("filter")
        );
        table.compact_id[0] = u32::MAX;
        assert!(
            roundtrip(&table, VOCAB, true, &[INVALID_TOKEN; 256])
                .err()
                .unwrap()
                .to_string()
                .contains("ID maps")
        );
    }

    #[test]
    fn both_probe_validators_reject_duplicate_and_unreachable_keys() {
        let homes: [Vec<_>; 3] = std::array::from_fn(|b| {
            (0..128u64)
                .filter(|&key| bucket_home(key, 3) == b)
                .collect()
        });
        let keys = [[homes[0][0], homes[0][1]], [homes[0][2], 0], [0, 0]];
        let lengths = [2, 1, 0];
        assert!(validate_probes(&lengths, 2, |b, i| keys[b][i]).is_ok());
        assert!(validate_long_probes(&lengths, 2, |b, i| keys[b][i]).is_ok());
        for bad in [homes[0][0], homes[2][0]] {
            let mut keys = keys;
            keys[1][0] = bad;
            assert!(validate_probes(&lengths, 2, |b, i| keys[b][i]).is_err());
            assert!(validate_long_probes(&lengths, 2, |b, i| keys[b][i]).is_err());
        }
    }
}

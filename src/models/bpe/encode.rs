use std::{borrow::Cow, ops::Range};

use rayon::prelude::*;

use super::{BigramBridgeTable, Bpe, CharReplace, EncodeStream, PieceText};
use crate::{
    Error, Normalizer, Tokenizer,
    added_tokens::{AddedTokens, Segment},
    pre_tokenized::{self, PreTokenizedString, Split as PtSplit},
    pre_tokenizers::{
        ByteLevel, FusedPieceSink, FusedSplits, PreTokenizer, forced_piece_end_ranges_with,
    },
};

type FusedRaggedEncode = Option<(Vec<u32>, Vec<usize>)>;

impl Tokenizer {
    fn fused_byte_level(&self) -> Option<(&Bpe, Option<FusedSplits<'_>>, &ByteLevel)> {
        let bpe = self.model.bpe()?;
        let (splits, byte_level) = self
            .pre_tokenizer
            .as_ref()
            .and_then(PreTokenizer::fused_byte_level)?;
        Some((bpe, splits, byte_level))
    }

    pub(crate) fn try_encode_fused_bpe(
        &self,
        input: &str,
        use_parallel_cache: bool,
    ) -> Result<Option<Vec<u32>>, Error> {
        let Some(fused_byte_level) = self.fused_byte_level() else {
            return self.try_encode_fused_replaced(input, use_parallel_cache);
        };
        const SINGLE_DOC_BYTES_PER_PART: usize = 64 * 1024;
        if input.len() >= SINGLE_DOC_BYTES_PER_PART * 2
            && pre_tokenized::inner_parallelism_enabled()
            && let Some(ids) = self.try_encode_partitioned(fused_byte_level, input)?
        {
            return Ok(Some(ids));
        }
        match fused_byte_level {
            (bpe, None, byte_level) if self.normalizer.is_none() => {
                let mut ids = Vec::with_capacity(crate::output_capacity(input.len()));
                self.encode_fused_byte_level_into(
                    bpe,
                    input,
                    byte_level,
                    &mut ids,
                    use_parallel_cache,
                )?;
                Ok(Some(ids))
            }
            (bpe, Some(splits), _) => {
                let mut ids = Vec::new();
                self.encode_fused_split_into(bpe, input, splits, &mut ids, use_parallel_cache)?;
                Ok(Some(ids))
            }
            _ => Ok(None),
        }
    }

    pub(crate) fn encode_fused_bpe_pre_tokenized(
        &self,
        pts: &mut PreTokenizedString,
    ) -> Result<Option<Vec<u32>>, Error> {
        let mut ids = Vec::new();
        if self.encode_fused_bpe_pre_tokenized_into(pts, &mut ids)? {
            return Ok(Some(ids));
        }
        Ok(None)
    }

    pub(crate) fn encode_fused_bpe_pre_tokenized_into(
        &self,
        pts: &mut PreTokenizedString,
        out: &mut Vec<u32>,
    ) -> Result<bool, Error> {
        let Some((bpe, _, byte_level)) = self.fused_byte_level() else {
            return Ok(false);
        };
        byte_level.pre_tokenize_fused(pts);
        pts.tokenize_batched_into(
            |buf, splits, out| bpe.append_split_bpe_ids(buf, splits, out),
            out,
        )
        .map_err(Error::Model)?;
        Ok(true)
    }

    pub(crate) fn apply_vocab_splits(&self, pts: &mut PreTokenizedString) {
        if self.needs_vocab_splitting
            && let Some(table) = self.model.bpe().and_then(Bpe::bigram_bridge_table)
        {
            split_on_unbridgeable_bigrams(pts, table);
        }
    }

    pub(crate) fn try_encode_fused_bpe_ragged<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        add_special_tokens: bool,
    ) -> Result<FusedRaggedEncode, Error> {
        let Some((prefix, suffix)) = self.simple_single_wrap(add_special_tokens) else {
            return Ok(None);
        };
        let prefix = prefix.as_ref();
        let suffix = suffix.as_ref();
        let Some(fused_byte_level) = self.fused_byte_level() else {
            return self.try_encode_fused_replaced_ragged(inputs, prefix, suffix);
        };
        if inputs.is_empty() {
            return Ok(Some((Vec::new(), Vec::new())));
        }
        let total_bytes = inputs
            .iter()
            .map(|input| input.as_ref().len())
            .sum::<usize>();
        const SINGLE_DOC_BYTES_PER_PART: usize = 64 * 1024;
        if let [input] = inputs
            && total_bytes >= SINGLE_DOC_BYTES_PER_PART * 2
            && pre_tokenized::inner_parallelism_enabled()
            && let Some(ids) = self.try_encode_partitioned_wrapped(
                fused_byte_level,
                input.as_ref(),
                prefix,
                suffix,
            )?
        {
            let length = ids.len();
            return Ok(Some((ids, vec![length])));
        }
        let parallel_bytes = crate::parallel_batch_bytes();
        match fused_byte_level {
            (bpe, Some(splits), _) => self
                .encode_fused_split_ragged(
                    bpe,
                    inputs,
                    splits,
                    total_bytes,
                    parallel_bytes,
                    prefix,
                    suffix,
                )
                .map(Some),
            (bpe, None, byte_level) if self.normalizer.is_none() => {
                let workers = inputs.len().min(rayon::current_num_threads());
                if workers < 2 || total_bytes <= parallel_bytes {
                    self.encode_fused_ragged_serial(
                        bpe,
                        inputs,
                        byte_level,
                        total_bytes,
                        prefix,
                        suffix,
                    )
                    .map(Some)
                } else {
                    self.encode_fused_ragged_parallel(
                        bpe,
                        inputs,
                        byte_level,
                        total_bytes,
                        workers,
                        prefix,
                        suffix,
                    )
                    .map(Some)
                }
            }
            _ => Ok(None),
        }
    }

    // Splits one large document at pre-token boundaries that are exact cuts, then encodes the
    // parts on the pool. Forced `L | W` cuts validate only tiny boundary windows against added
    // tokens so workers handle added tokens and NFC normalization in parallel in a single pass.
    fn try_encode_partitioned(
        &self,
        fused_byte_level: (&Bpe, Option<FusedSplits<'_>>, &ByteLevel),
        input: &str,
    ) -> Result<Option<Vec<u32>>, Error> {
        self.try_encode_partitioned_wrapped(fused_byte_level, input, &[], &[])
    }

    fn try_encode_partitioned_wrapped(
        &self,
        (bpe, splits, byte_level): (&Bpe, Option<FusedSplits<'_>>, &ByteLevel),
        input: &str,
        prefix: &[u32],
        suffix: &[u32],
    ) -> Result<Option<Vec<u32>>, Error> {
        const SINGLE_DOC_BYTES_PER_PART: usize = 64 * 1024;
        let parts = (input.len() / SINGLE_DOC_BYTES_PER_PART)
            .min(rayon::current_num_threads())
            .min(crate::WIDE_BATCH_TASKS);
        if parts < 2 {
            return Ok(None);
        }
        match splits {
            Some(splits) if splits.can_partition() => {
                let noop_norm = is_noop_normalizer(self.normalizer.as_ref());
                let worker_nfc = matches!(&self.normalizer, Some(Normalizer::Nfc(_)))
                    && !self
                        .added_tokens
                        .as_ref()
                        .is_some_and(AddedTokens::has_normalized);
                if (noop_norm || worker_nfc)
                    && let Some(ranges) = forced_piece_end_ranges_with(input, parts, |cut| {
                        self.is_safe_forced_cut(input, cut, true, noop_norm)
                    })
                {
                    return encode_partitions(
                        bpe,
                        input,
                        ranges,
                        prefix,
                        suffix,
                        |part, stream| self.stream_fused_split(part, splits, stream),
                    )
                    .map(Some);
                }

                if self
                    .added_tokens
                    .as_ref()
                    .is_some_and(|added_tokens| added_tokens.has_match_non_normalized(input))
                {
                    return Ok(None);
                }
                let normalized = self
                    .normalizer
                    .as_ref()
                    .map_or(Cow::Borrowed(input), |normalizer| {
                        normalizer.normalize(input)
                    });
                let normalized = normalized.as_ref();
                if !(noop_norm || worker_nfc)
                    && let Some(ranges) = forced_piece_end_ranges_with(normalized, parts, |cut| {
                        self.is_safe_forced_cut(normalized, cut, false, true)
                    })
                {
                    return encode_partitions(
                        bpe,
                        normalized,
                        ranges,
                        prefix,
                        suffix,
                        |part, stream| self.stream_fused_split_normalized(part, splits, stream),
                    )
                    .map(Some);
                }
                if self
                    .added_tokens
                    .as_ref()
                    .is_some_and(|added_tokens| added_tokens.has_match_normalized(normalized))
                {
                    return Ok(None);
                }
                let ranges = splits.partition_ranges(normalized, parts)?;
                if ranges.len() < 2 {
                    return Ok(None);
                }
                encode_partitions(bpe, normalized, ranges, prefix, suffix, |part, stream| {
                    Ok(splits.stream_into(part, stream)?)
                })
                .map(Some)
            }
            None if self.normalizer.is_none() && byte_level.use_regex() => {
                if let Some(ranges) = forced_piece_end_ranges_with(input, parts, |cut| {
                    self.is_safe_forced_cut(input, cut, true, true)
                }) {
                    return encode_partitions(
                        bpe,
                        input,
                        ranges,
                        prefix,
                        suffix,
                        |part, stream| {
                            self.stream_fused_byte_level(part, byte_level, stream);
                            Ok(())
                        },
                    )
                    .map(Some);
                }
                if self.added_tokens.as_ref().is_some_and(|added_tokens| {
                    added_tokens.has_match_non_normalized(input)
                        || added_tokens.has_match_normalized(input)
                }) {
                    return Ok(None);
                }
                let Some(ranges) = byte_level.partition_ranges(input, parts) else {
                    return Ok(None);
                };
                if ranges.len() < 2 {
                    return Ok(None);
                }
                encode_partitions(bpe, input, ranges, prefix, suffix, |part, stream| {
                    byte_level.stream_fused(part, stream);
                    Ok(())
                })
                .map(Some)
            }
            _ => Ok(None),
        }
    }

    // SentencePiece-style BPE such as Gemma: `Replace(" " -> "▁")` or no normalizer, and no
    // pre-tokenizer or a literal Split that can never match the replaced text. Such a model sees
    // each added-token-free span whole, so its pieces are the spans cut at unbridgeable bigrams.
    fn fused_replaced(&self) -> Option<FusedReplaced<'_>> {
        let bpe = self.model.bpe()?;
        let table = bpe.bigram_bridge_table()?;
        let replace = match &self.normalizer {
            None => None,
            Some(Normalizer::Replace(replace)) => {
                let (needle, content) = replace.literal_parts()?;
                let &[from] = needle.as_bytes() else {
                    return None;
                };
                let mut chars = content.chars();
                let (Some(to), None) = (chars.next(), chars.next()) else {
                    return None;
                };
                if to == char::from(from) {
                    return None;
                }
                Some(CharReplace { from, to })
            }
            Some(_) => return None,
        };
        match &self.pre_tokenizer {
            None => {}
            // Normalized text no longer contains the replaced byte, so such a literal never matches.
            Some(PreTokenizer::Split(split)) => {
                let literal = split.non_inverted_literal()?;
                if !replace.is_some_and(|replace| literal.as_bytes().contains(&replace.from)) {
                    return None;
                }
            }
            Some(_) => return None,
        }
        if self
            .added_tokens
            .as_ref()
            .is_some_and(AddedTokens::has_normalized)
        {
            return None;
        }
        bpe.replaced_cache_id(replace)?;
        Some(FusedReplaced {
            bpe,
            table,
            ends: ReplacedEnds::new(replace),
            replace,
        })
    }

    fn try_encode_fused_replaced(
        &self,
        input: &str,
        use_parallel_cache: bool,
    ) -> Result<Option<Vec<u32>>, Error> {
        let Some(fused) = self.fused_replaced() else {
            return Ok(None);
        };
        const SINGLE_DOC_BYTES_PER_PART: usize = 64 * 1024;
        let parts = (input.len() / SINGLE_DOC_BYTES_PER_PART)
            .min(rayon::current_num_threads())
            .min(crate::WIDE_BATCH_TASKS);
        if parts >= 2
            && pre_tokenized::inner_parallelism_enabled()
            && let Some(ranges) = self.replaced_partition_ranges(&fused, input, parts)
        {
            return encode_partitions_with(
                fused.bpe,
                input,
                ranges,
                &[],
                &[],
                PieceText::Replaced(fused.replace),
                |part, stream| {
                    self.stream_fused_replaced(part, &fused, stream);
                    Ok(())
                },
            )
            .map(Some);
        }
        let mut ids = Vec::new();
        fused.bpe.append_scanned_ids(
            input.len(),
            &mut ids,
            use_parallel_cache,
            PieceText::Replaced(fused.replace),
            |stream| {
                self.stream_fused_replaced(input, &fused, stream);
                Ok(())
            },
        )?;
        Ok(Some(ids))
    }

    // A forced `L | W` cut that is also an unbridgeable bigram ends a piece in both the whole
    // text and its parts; the added-token check keeps the segmentation identical.
    fn replaced_partition_ranges(
        &self,
        fused: &FusedReplaced<'_>,
        input: &str,
        parts: usize,
    ) -> Option<Vec<Range<usize>>> {
        let bytes = input.as_bytes();
        forced_piece_end_ranges_with(input, parts, |cut| {
            fused.ends.is_cut(fused.table, bytes[cut - 1], bytes[cut])
                && self.is_safe_forced_cut(input, cut, true, false)
        })
    }

    fn try_encode_fused_replaced_ragged<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        prefix: &[u32],
        suffix: &[u32],
    ) -> Result<FusedRaggedEncode, Error> {
        if inputs.is_empty() {
            return Ok(Some((Vec::new(), Vec::new())));
        }
        if let [input] = inputs {
            return Ok(self
                .try_encode_fused_replaced(input.as_ref(), false)?
                .map(|part_ids| {
                    let ids = if prefix.is_empty() && suffix.is_empty() {
                        part_ids
                    } else {
                        let mut out =
                            Vec::with_capacity(prefix.len() + part_ids.len() + suffix.len());
                        out.extend_from_slice(prefix);
                        out.extend_from_slice(&part_ids);
                        out.extend_from_slice(suffix);
                        out
                    };
                    let length = ids.len();
                    (ids, vec![length])
                }));
        }
        let Some(fused) = self.fused_replaced() else {
            return Ok(None);
        };
        let total_bytes = inputs
            .iter()
            .map(|input| input.as_ref().len())
            .sum::<usize>();
        let use_parallel_cache =
            inputs.len() > 2 && total_bytes >= crate::PARALLEL_CACHE_BATCH_BYTES;
        let encode_chunk = |chunk: &[S]| {
            let chunk_bytes = chunk
                .iter()
                .map(|input| input.as_ref().len())
                .sum::<usize>();
            let mut ids = Vec::new();
            let mut lengths = Vec::with_capacity(chunk.len());
            fused.bpe.append_scanned_ids(
                chunk_bytes,
                &mut ids,
                use_parallel_cache,
                PieceText::Replaced(fused.replace),
                |stream| {
                    let mut start = 0;
                    for input in chunk {
                        for &id in prefix {
                            stream.push_id(id);
                        }
                        self.stream_fused_replaced(input.as_ref(), &fused, stream);
                        for &id in suffix {
                            stream.push_id(id);
                        }
                        let end = stream.output_len()?;
                        lengths.push(end - start);
                        start = end;
                    }
                    Ok(())
                },
            )?;
            Ok::<_, Error>((ids, lengths))
        };

        let parallel_bytes = crate::parallel_batch_bytes();
        if inputs.len() < 2 || total_bytes <= parallel_bytes {
            return encode_chunk(inputs).map(Some);
        }
        let workers = inputs.len().min(rayon::current_num_threads());
        let chunk_size = inputs
            .len()
            .div_ceil(workers * crate::RAGGED_CHUNKS_PER_WORKER);
        let chunks = inputs
            .par_chunks(chunk_size)
            .map(encode_chunk)
            .collect::<Vec<Result<_, Error>>>();
        if let Some(first_err) = chunks.iter().position(Result::is_err) {
            return Err(chunks.into_iter().nth(first_err).unwrap().unwrap_err());
        }
        let token_count = chunks
            .iter()
            .map(|chunk| chunk.as_ref().ok().map_or(0, |(ids, _)| ids.len()))
            .sum();
        let mut ids = Vec::with_capacity(token_count);
        let mut lengths = Vec::with_capacity(inputs.len());
        for chunk in chunks {
            let (chunk_ids, chunk_lengths) = chunk?;
            ids.extend(chunk_ids);
            lengths.extend(chunk_lengths);
        }
        Ok(Some((ids, lengths)))
    }

    fn stream_fused_replaced(
        &self,
        input: &str,
        fused: &FusedReplaced<'_>,
        stream: &mut EncodeStream<'_>,
    ) {
        // The lane has no normalized added tokens, so raw-text matches are the only ones.
        if let Some(added_tokens) = &self.added_tokens
            && added_tokens.has_candidate(input)
        {
            added_tokens.for_each_non_normalized_segment(input, |segment| match segment {
                Segment::Token(id) => stream.push_id(id),
                Segment::Text(text) => {
                    stream_unbridgeable_pieces(text, fused.table, fused.ends, stream)
                }
            });
            return;
        }
        stream_unbridgeable_pieces(input, fused.table, fused.ends, stream);
    }

    fn is_safe_forced_cut(
        &self,
        input: &str,
        cut: usize,
        check_non_normalized: bool,
        check_normalized: bool,
    ) -> bool {
        self.added_tokens.as_ref().is_none_or(|added_tokens| {
            added_tokens.is_safe_forced_cut(input, cut, check_non_normalized, check_normalized)
        })
    }

    fn stream_fused_byte_level(
        &self,
        input: &str,
        byte_level: &ByteLevel,
        stream: &mut EncodeStream<'_>,
    ) {
        if let Some(added_tokens) = &self.added_tokens
            && added_tokens.has_candidate(input)
        {
            for segment in added_tokens.split(input) {
                match segment {
                    Segment::Token(id) => stream.push_id(id),
                    Segment::Text(text) => byte_level.stream_fused(text, stream),
                }
            }
            return;
        }
        byte_level.stream_fused(input, stream);
    }

    fn stream_fused_split(
        &self,
        input: &str,
        splits: FusedSplits<'_>,
        stream: &mut EncodeStream<'_>,
    ) -> Result<(), Error> {
        if !self.can_encode_fused_split(input) {
            let segments = self.segment_input(input);
            return self.for_each_normalized_segment(&segments, |segment| match segment {
                Segment::Token(id) => {
                    stream.push_id(id);
                    Ok(())
                }
                Segment::Text(text) => {
                    splits.stream_into(text, stream)?;
                    // Queued pieces borrow this normalized span until it is flushed.
                    stream.flush_pending();
                    Ok(())
                }
            });
        }
        let normalized = self
            .normalizer
            .as_ref()
            .map_or(Cow::Borrowed(input), |normalizer| {
                normalizer.normalize(input)
            });
        splits.stream_into(normalized.as_ref(), stream)?;
        if matches!(normalized, Cow::Owned(_)) {
            // Queued pieces borrow this owned normalized span until it is flushed.
            stream.flush_pending();
        }
        Ok(())
    }

    fn stream_fused_split_normalized(
        &self,
        input: &str,
        splits: FusedSplits<'_>,
        stream: &mut EncodeStream<'_>,
    ) -> Result<(), Error> {
        if let Some(added_tokens) = &self.added_tokens
            && added_tokens.has_candidate_normalized(input)
        {
            for segment in added_tokens.split_normalized(input) {
                match segment {
                    Segment::Token(id) => stream.push_id(id),
                    Segment::Text(text) => splits.stream_into(text, stream)?,
                }
            }
            return Ok(());
        }
        Ok(splits.stream_into(input, stream)?)
    }

    #[inline(never)]
    fn encode_fused_ragged_serial<S: AsRef<str> + Sync>(
        &self,
        bpe: &Bpe,
        inputs: &[S],
        byte_level: &ByteLevel,
        total_bytes: usize,
        prefix: &[u32],
        suffix: &[u32],
    ) -> Result<(Vec<u32>, Vec<usize>), Error> {
        let mut lengths = vec![0usize; inputs.len()];
        let ids = self.encode_fused_byte_level_chunk(
            bpe,
            inputs,
            &mut lengths,
            byte_level,
            total_bytes,
            false,
            prefix,
            suffix,
        )?;
        Ok((ids, lengths))
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_fused_byte_level_chunk<S: AsRef<str>>(
        &self,
        bpe: &Bpe,
        chunk: &[S],
        chunk_lengths: &mut [usize],
        byte_level: &ByteLevel,
        chunk_bytes: usize,
        use_parallel_cache: bool,
        prefix: &[u32],
        suffix: &[u32],
    ) -> Result<Vec<u32>, Error> {
        let wrap_tokens = (prefix.len() + suffix.len()).saturating_mul(chunk.len());
        let mut ids =
            Vec::with_capacity(crate::output_capacity(chunk_bytes).saturating_add(wrap_tokens));
        if self.added_tokens.as_ref().is_none_or(|added_tokens| {
            chunk
                .iter()
                .all(|input| !added_tokens.has_candidate(input.as_ref()))
        }) {
            bpe.append_scanned_bpe_ids("", &mut ids, use_parallel_cache, |stream| {
                let mut start = 0;
                for (input, length_slot) in chunk.iter().zip(chunk_lengths.iter_mut()) {
                    let input = input.as_ref();
                    for &id in prefix {
                        stream.push_id(id);
                    }
                    if !input.is_empty() {
                        byte_level.stream_fused(input, stream);
                    }
                    for &id in suffix {
                        stream.push_id(id);
                    }
                    let end = stream.output_len()?;
                    *length_slot = end - start;
                    start = end;
                }
                Ok(())
            })?;
            return Ok(ids);
        }
        for (input, length_slot) in chunk.iter().zip(chunk_lengths.iter_mut()) {
            let input = input.as_ref();
            let start = ids.len();
            ids.extend_from_slice(prefix);
            if !input.is_empty() {
                self.encode_fused_byte_level_into(
                    bpe,
                    input,
                    byte_level,
                    &mut ids,
                    use_parallel_cache,
                )?;
            }
            ids.extend_from_slice(suffix);
            *length_slot = ids.len() - start;
        }
        Ok(ids)
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_fused_split_ragged<S: AsRef<str> + Sync>(
        &self,
        bpe: &Bpe,
        inputs: &[S],
        splits: FusedSplits<'_>,
        total_bytes: usize,
        parallel_bytes: usize,
        prefix: &[u32],
        suffix: &[u32],
    ) -> Result<(Vec<u32>, Vec<usize>), Error> {
        let workers = inputs.len().min(rayon::current_num_threads());
        let is_parallel = workers >= 2 && total_bytes > parallel_bytes;
        let use_parallel_cache = is_parallel && total_bytes >= crate::PARALLEL_CACHE_BATCH_BYTES;
        let wrap_per_row = prefix.len() + suffix.len();
        let encode_chunk = |(chunk, chunk_lengths): (&[S], &mut [usize])| {
            let chunk_bytes = chunk
                .iter()
                .map(|input| input.as_ref().len())
                .sum::<usize>();
            let wrap_tokens = wrap_per_row.saturating_mul(chunk.len());
            let capacity = if total_bytes >= crate::COMPACT_RAGGED_OUTPUT_BYTES {
                chunk_bytes.div_ceil(2).saturating_add(16)
            } else {
                chunk_bytes.saturating_add(3)
            }
            .saturating_add(wrap_tokens);
            let mut ids = Vec::with_capacity(capacity);
            if chunk
                .iter()
                .all(|input| self.can_encode_fused_split(input.as_ref()))
            {
                bpe.append_scanned_bpe_ids("", &mut ids, use_parallel_cache, |stream| {
                    let mut start = 0;
                    for (input, length_slot) in chunk.iter().zip(chunk_lengths.iter_mut()) {
                        let input = input.as_ref();
                        for &id in prefix {
                            stream.push_id(id);
                        }
                        if !input.is_empty() {
                            let normalized = self
                                .normalizer
                                .as_ref()
                                .map_or(Cow::Borrowed(input), |normalizer| {
                                    normalizer.normalize(input)
                                });
                            splits.stream_into(normalized.as_ref(), stream)?;
                            if matches!(normalized, Cow::Owned(_)) {
                                stream.flush_pending();
                            }
                        }
                        for &id in suffix {
                            stream.push_id(id);
                        }
                        let end = stream.output_len()?;
                        *length_slot = end - start;
                        start = end;
                    }
                    Ok(())
                })?;
                return Ok(ids);
            }
            for (input, length_slot) in chunk.iter().zip(chunk_lengths.iter_mut()) {
                let input = input.as_ref();
                let start = ids.len();
                ids.extend_from_slice(prefix);
                if !input.is_empty() {
                    self.encode_fused_split_into(bpe, input, splits, &mut ids, use_parallel_cache)?;
                }
                ids.extend_from_slice(suffix);
                *length_slot = ids.len() - start;
            }
            Ok(ids)
        };

        let mut lengths = vec![0usize; inputs.len()];
        if !is_parallel {
            let ids = encode_chunk((inputs, &mut lengths))?;
            return Ok((ids, lengths));
        }

        let chunk_size = inputs
            .len()
            .div_ceil(workers * crate::RAGGED_CHUNKS_PER_WORKER);
        let chunks = inputs
            .par_chunks(chunk_size)
            .zip(lengths.par_chunks_mut(chunk_size))
            .map(encode_chunk)
            .collect::<Vec<_>>();
        crate::merge_ragged_id_chunks(chunks, lengths)
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn encode_fused_ragged_parallel<S: AsRef<str> + Sync>(
        &self,
        bpe: &Bpe,
        inputs: &[S],
        byte_level: &ByteLevel,
        total_bytes: usize,
        workers: usize,
        prefix: &[u32],
        suffix: &[u32],
    ) -> Result<(Vec<u32>, Vec<usize>), Error> {
        let chunk_size = inputs
            .len()
            .div_ceil(workers * crate::RAGGED_CHUNKS_PER_WORKER);
        let use_parallel_cache = total_bytes >= crate::PARALLEL_CACHE_BATCH_BYTES;
        let mut lengths = vec![0usize; inputs.len()];
        let chunks = inputs
            .par_chunks(chunk_size)
            .zip(lengths.par_chunks_mut(chunk_size))
            .map(|(chunk, chunk_lengths)| {
                let chunk_bytes = chunk
                    .iter()
                    .map(|input| input.as_ref().len())
                    .sum::<usize>();
                self.encode_fused_byte_level_chunk(
                    bpe,
                    chunk,
                    chunk_lengths,
                    byte_level,
                    chunk_bytes,
                    use_parallel_cache,
                    prefix,
                    suffix,
                )
            })
            .collect::<Vec<_>>();
        crate::merge_ragged_id_chunks(chunks, lengths)
    }

    fn encode_fused_byte_level_into(
        &self,
        bpe: &Bpe,
        input: &str,
        byte_level: &ByteLevel,
        ids: &mut Vec<u32>,
        use_parallel_cache: bool,
    ) -> Result<(), Error> {
        if let Some(added_tokens) = &self.added_tokens
            && added_tokens.has_candidate(input)
        {
            for segment in added_tokens.split(input) {
                match segment {
                    Segment::Token(id) => ids.push(id),
                    Segment::Text(text) => {
                        bpe.append_scanned_bpe_ids(text, ids, use_parallel_cache, |stream| {
                            byte_level.stream_fused(text, stream);
                            Ok(())
                        })?
                    }
                }
            }
            return Ok(());
        }

        bpe.append_scanned_bpe_ids(input, ids, use_parallel_cache, |stream| {
            byte_level.stream_fused(input, stream);
            Ok(())
        })
    }

    fn encode_fused_split_into(
        &self,
        bpe: &Bpe,
        input: &str,
        splits: FusedSplits<'_>,
        ids: &mut Vec<u32>,
        use_parallel_cache: bool,
    ) -> Result<(), Error> {
        if !self.can_encode_fused_split(input) {
            let segments = self.segment_input(input);
            bpe.append_scanned_bpe_ids(input, ids, use_parallel_cache, |stream| {
                self.for_each_normalized_segment(&segments, |segment| match segment {
                    Segment::Token(id) => {
                        stream.push_id(id);
                        Ok(())
                    }
                    Segment::Text(text) => {
                        splits.stream_into(text, stream)?;
                        // Queued pieces borrow this normalized span until it is flushed.
                        stream.flush_pending();
                        Ok(())
                    }
                })
            })?;
            return Ok(());
        }

        let normalized = self
            .normalizer
            .as_ref()
            .map_or(Cow::Borrowed(input), |normalizer| {
                normalizer.normalize(input)
            });
        let input = normalized.as_ref();
        bpe.append_scanned_bpe_ids(input, ids, use_parallel_cache, |stream| {
            Ok(splits.stream_into(input, stream)?)
        })?;
        Ok(())
    }

    fn can_encode_fused_split(&self, input: &str) -> bool {
        self.added_tokens.as_ref().is_none_or(|added_tokens| {
            // Normalization can introduce a match absent from the original input.
            !(!is_noop_normalizer(self.normalizer.as_ref()) && added_tokens.has_normalized())
                && !added_tokens.has_candidate(input)
        })
    }
}

fn is_noop_normalizer(normalizer: Option<&Normalizer>) -> bool {
    match normalizer {
        None => true,
        Some(Normalizer::Sequence(steps)) => {
            steps.iter().all(|step| is_noop_normalizer(Some(step)))
        }
        Some(_) => false,
    }
}

fn encode_partitions(
    bpe: &Bpe,
    input: &str,
    ranges: Vec<Range<usize>>,
    prefix: &[u32],
    suffix: &[u32],
    scan: impl Fn(&str, &mut EncodeStream<'_>) -> Result<(), Error> + Sync,
) -> Result<Vec<u32>, Error> {
    encode_partitions_with(
        bpe,
        input,
        ranges,
        prefix,
        suffix,
        PieceText::ByteLevel,
        scan,
    )
}

fn encode_partitions_with(
    bpe: &Bpe,
    input: &str,
    ranges: Vec<Range<usize>>,
    prefix: &[u32],
    suffix: &[u32],
    text: PieceText,
    scan: impl Fn(&str, &mut EncodeStream<'_>) -> Result<(), Error> + Sync,
) -> Result<Vec<u32>, Error> {
    let parts = ranges
        .into_par_iter()
        .map(|range| {
            let part = &input[range];
            let mut ids = Vec::with_capacity(crate::output_capacity(part.len()));
            bpe.append_scanned_ids(0, &mut ids, true, text, |stream| scan(part, stream))?;
            Ok(ids)
        })
        .collect::<Vec<Result<Vec<u32>, Error>>>();
    if let Some(first_err) = parts.iter().position(Result::is_err) {
        return Err(parts.into_iter().nth(first_err).unwrap().unwrap_err());
    }
    let total = prefix.len()
        + parts
            .iter()
            .map(|part| part.as_ref().ok().map_or(0, Vec::len))
            .sum::<usize>()
        + suffix.len();
    let mut ids = Vec::with_capacity(total);
    ids.extend_from_slice(prefix);
    for part in parts {
        ids.extend_from_slice(&part?);
    }
    ids.extend_from_slice(suffix);
    Ok(ids)
}

struct FusedReplaced<'a> {
    bpe: &'a Bpe,
    table: &'a BigramBridgeTable,
    ends: ReplacedEnds,
    replace: Option<CharReplace>,
}

/// The first and last normalized bytes of each raw character boundary byte.
#[derive(Clone, Copy)]
struct ReplacedEnds {
    from: u8,
    first: u8,
    last: u8,
}

impl ReplacedEnds {
    fn new(replace: Option<CharReplace>) -> Self {
        // Without a replacement every byte maps to itself.
        let Some(CharReplace { from, to }) = replace else {
            return Self {
                from: 0,
                first: 0,
                last: 0,
            };
        };
        let mut utf8 = [0u8; 4];
        let to = to.encode_utf8(&mut utf8).as_bytes();
        Self {
            from,
            first: to[0],
            last: to[to.len() - 1],
        }
    }

    // Whether normalized text splits before raw byte `cur`. The replacement is one whole
    // character, so its inner bytes are continuations and never end a piece.
    #[inline(always)]
    fn is_cut(self, table: &BigramBridgeTable, prev: u8, cur: u8) -> bool {
        let last = if prev == self.from { self.last } else { prev };
        let first = if cur == self.from { self.first } else { cur };
        ((cur & 0xC0) != 0x80) & !table.is_bridgeable(last, first)
    }
}

// Emits the pieces `split_on_unbridgeable_bigrams` would produce for the normalized text,
// as raw ranges of `text`, building each 64-byte block's piece ends without branches.
fn stream_unbridgeable_pieces(
    text: &str,
    table: &BigramBridgeTable,
    ends: ReplacedEnds,
    sink: &mut impl FusedPieceSink,
) {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return;
    }
    let mut start = 0;
    // Bit `j` of a block's mask marks a piece end at `base + j`, between two bytes.
    let mut base = 1;
    while base + 64 <= bytes.len() {
        let block: &[u8; 65] = bytes[base - 1..base + 64].try_into().unwrap();
        let mut mask = 0u64;
        for j in 0..64 {
            mask |= u64::from(ends.is_cut(table, block[j], block[j + 1])) << j;
        }
        if mask != 0 {
            // SAFETY: every end is a char boundary inside `text`, past the previous end.
            unsafe { sink.push_mask(text, base, &mut start, mask) };
        }
        base += 64;
    }
    let mut mask = 0u64;
    for index in base..bytes.len() {
        mask |= u64::from(ends.is_cut(table, bytes[index - 1], bytes[index])) << (index - base);
    }
    if mask != 0 {
        // SAFETY: as above; the tail block holds fewer than 64 ends.
        unsafe { sink.push_mask(text, base, &mut start, mask) };
    }
    // SAFETY: `start` is a char boundary before the end of the non-empty `text`.
    unsafe { sink.push_piece(text, start, bytes.len()) };
}

fn split_on_unbridgeable_bigrams(pts: &mut PreTokenizedString, bigram_table: &BigramBridgeTable) {
    let bytes = pts.buffer().as_bytes();
    let mut new_splits = Vec::with_capacity(pts.splits().len() * 2);

    for split in pts.splits() {
        if split.token_id.is_some() || split.range.is_empty() {
            new_splits.push(split.clone());
            continue;
        }

        let end = split.range.end;
        let mut start = split.range.start;

        for i in (start + 1)..end {
            let prev = bytes[i - 1];
            let cur = bytes[i];

            if !bigram_table.is_bridgeable(prev, cur) && (cur & 0xC0) != 0x80 {
                new_splits.push(PtSplit {
                    range: start..i,
                    token_id: None,
                });
                start = i;
            }
        }

        new_splits.push(PtSplit {
            range: start..end,
            token_id: None,
        });
    }

    pts.refine_splits(new_splits);
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        CharReplace, FusedPieceSink, PreTokenizedString, ReplacedEnds,
        split_on_unbridgeable_bigrams, stream_unbridgeable_pieces,
    };
    use crate::{Tokenizer, pre_tokenized};

    // Mistral Nemo's pre-tokenizer pattern.
    const NEMO_PATTERN: &str = concat!(
        r"[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]*[\p{Ll}\p{Lm}\p{Lo}\p{M}]+",
        r"|[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]+[\p{Ll}\p{Lm}\p{Lo}\p{M}]*",
        r"|\p{N}| ?[^\s\p{L}\p{N}]+[\r\n/]*|\s*[\r\n]+|\s+(?!\S)|\s+",
    );

    const QWEN_PATTERN: &str = concat!(
        r"(?i:'s|'t|'re|'ve|'m|'ll|'d)|[^\r\n\p{L}\p{N}]?\p{L}+|\p{N}",
        r"| ?[^\s\p{L}\p{N}]+[\r\n]*|\s*[\r\n]+|\s+(?!\S)|\s+",
    );

    fn byte_level_vocab() -> serde_json::Map<String, Value> {
        let mut alphabet: Vec<_> = tokenizers::pre_tokenizers::byte_level::ByteLevel::alphabet()
            .into_iter()
            .collect();
        alphabet.sort_unstable();
        alphabet
            .into_iter()
            .enumerate()
            .map(|(id, character)| (character.to_string(), json!(id)))
            .collect()
    }

    fn build_test_tokenizer(
        pre_tokenizer: Value,
        normalizer: Value,
        added_tokens: Value,
        post_processor: Value,
    ) -> (Tokenizer, tokenizers::Tokenizer) {
        let config = json!({
            "added_tokens": added_tokens,
            "normalizer": normalizer,
            "pre_tokenizer": pre_tokenizer,
            "post_processor": post_processor,
            "model": { "type": "BPE", "vocab": byte_level_vocab(), "merges": [] }
        });
        let ours = Tokenizer::from_json(config.clone()).unwrap();
        let reference =
            tokenizers::Tokenizer::from_bytes(serde_json::to_vec(&config).unwrap()).unwrap();
        (ours, reference)
    }

    #[test]
    fn markup_and_added_tokens_partition_single_documents() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();

        // NFC + normalized=true added token: markup and normalized-added-token doc both partition.
        let mut config =
            crate::pre_tokenizers::tokenizer_config(true, true, json!({ "type": "NFC" }));
        config["pre_tokenizer"]["pretokenizers"][0]["pattern"]["Regex"] = json!(NEMO_PATTERN);
        let ours = Tokenizer::from_json(config.clone()).unwrap();
        let reference =
            tokenizers::Tokenizer::from_bytes(serde_json::to_vec(&config).unwrap()).unwrap();
        let encode_part = |tok: &Tokenizer, document: &str| {
            pool.install(|| tok.try_encode_partitioned(tok.fused_byte_level().unwrap(), document))
                .unwrap()
        };

        // 1 MiB+ markup-heavy document with zero `L | W` pairs and no added token matches
        // still partitions via the piece-end fallback.
        let unit = "<p>[[e\u{301}]] [e\u{301} e\u{301} x</p>\n";
        let markup = unit.repeat((1024usize * 1024).div_ceil(unit.len()));
        assert!(markup.len() >= 1024 * 1024);
        let ids = encode_part(&ours, &markup).expect("1 MiB markup partitions");
        assert_eq!(
            ids,
            reference.encode(markup.as_str(), false).unwrap().get_ids()
        );

        // Zero `L | W` pairs + added token match falls back cleanly and matches HF.
        let with_non_norm = format!("{markup}[e\u{301}?]");
        assert_eq!(encode_part(&ours, &with_non_norm), None);
        assert_eq!(
            ours.encode(&with_non_norm, false).unwrap(),
            reference
                .encode(with_non_norm.as_str(), false)
                .unwrap()
                .get_ids()
        );

        // Markup with `L | W` cuts + normalized=true added token partitions via forced cuts.
        let prose_markup = "<p>[[e\u{301}]] [e\u{301} e\u{301} word </p>\n".repeat(5000);
        let with_norm = format!("{prose_markup}e\u{301}!");
        let ids = encode_part(&ours, &with_norm).expect("normalized added token partitions");
        assert_eq!(
            ids,
            reference
                .encode(with_norm.as_str(), false)
                .unwrap()
                .get_ids()
        );

        // NFC + non-normalized-only added tokens (Qwen3 / MiniMax shape): partitions even WITH added tokens!
        let mut nfc_no_norm =
            crate::pre_tokenizers::tokenizer_config(true, false, json!({ "type": "NFC" }));
        nfc_no_norm["pre_tokenizer"]["pretokenizers"][0]["pattern"]["Regex"] = json!(QWEN_PATTERN);
        let ours_qwen = Tokenizer::from_json(nfc_no_norm.clone()).unwrap();
        let ref_qwen =
            tokenizers::Tokenizer::from_bytes(serde_json::to_vec(&nfc_no_norm).unwrap()).unwrap();
        let doc_with_at = format!(
            "[e\u{301}?]{}[e\u{301}?]{}[e\u{301}?]",
            "<p>cafe\u{301} word </p>\n".repeat(4096),
            "<p>next word </p>\n".repeat(4096),
        );
        let ids = encode_part(&ours_qwen, &doc_with_at)
            .expect("NFC without normalized added tokens partitions with added tokens");
        assert_eq!(
            ids,
            ref_qwen
                .encode(doc_with_at.as_str(), false)
                .unwrap()
                .get_ids()
        );
    }

    #[test]
    fn boundary_added_tokens_match_hugging_face_across_flags_and_normalizers() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let added_tokens = json!([
            {"id": 256, "content": "endr", "single_word": false, "lstrip": false, "rstrip": true, "normalized": false, "special": true},
            {"id": 257, "content": "<ls>", "single_word": false, "lstrip": true, "rstrip": false, "normalized": false, "special": true},
            {"id": 258, "content": " sw", "single_word": true, "lstrip": false, "rstrip": false, "normalized": false, "special": false},
            {"id": 259, "content": "span cut", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": false},
            {"id": 260, "content": "plain", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": false},
            {"id": 261, "content": " ok", "single_word": false, "lstrip": true, "rstrip": true, "normalized": false, "special": false},
            {"id": 262, "content": "abcdefgh", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": false},
            {"id": 263, "content": "efgh ", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": false},
            {"id": 264, "content": "<both>", "single_word": true, "lstrip": true, "rstrip": true, "normalized": false, "special": true},
            {"id": 265, "content": "<norm>", "single_word": false, "lstrip": true, "rstrip": true, "normalized": true, "special": false},
            {"id": 266, "content": "nendr", "single_word": false, "lstrip": false, "rstrip": true, "normalized": true, "special": false},
            {"id": 267, "content": " nsw", "single_word": true, "lstrip": false, "rstrip": false, "normalized": true, "special": false},
        ]);

        let pre_tokenizers = [
            json!({
                "type": "Sequence",
                "pretokenizers": [
                    {"type": "Split", "pattern": {"Regex": NEMO_PATTERN}, "behavior": "Isolated", "invert": false},
                    {"type": "ByteLevel", "add_prefix_space": false, "trim_offsets": false, "use_regex": false}
                ]
            }),
            json!({
                "type": "ByteLevel", "add_prefix_space": false, "trim_offsets": false, "use_regex": true
            }),
        ];

        let probes = [
            "endr   next ",
            "word   <ls> next ",
            "word sw next ",
            "span cut next ",
            "plain next ",
            "word ok   next ",
            "abcdefgh next ",
            "word   <both>   next ",
            "word   <norm>   next ",
            "nendr   next ",
            "word nsw next ",
        ];

        let base = "alpha beta gamma delta ".repeat(6400);
        assert!(base.len() >= 128 * 1024);

        for (pt_idx, pt) in pre_tokenizers.iter().enumerate() {
            let normalizers: Vec<Value> = if pt_idx == 0 {
                vec![
                    Value::Null,
                    json!({"type": "Sequence", "normalizers": []}),
                    json!({"type": "NFC"}),
                ]
            } else {
                vec![Value::Null]
            };

            for normalizer in normalizers {
                let (ours, reference) = build_test_tokenizer(
                    pt.clone(),
                    normalizer.clone(),
                    added_tokens.clone(),
                    Value::Null,
                );
                for probe in probes {
                    for shift in 0..8 {
                        let mut doc = base.clone();
                        // Plant probe right on every 1/4, 2/4, 3/4 partition target!
                        for part in [3usize, 2, 1] {
                            let target = (part * doc.len() / 4).saturating_sub(shift);
                            let at = (target..).find(|&i| doc.is_char_boundary(i)).unwrap();
                            doc.insert_str(at, probe);
                        }
                        let expected = reference.encode(doc.as_str(), false).unwrap();
                        let expected = expected.get_ids();

                        let partitioned = pool
                            .install(|| {
                                ours.try_encode_partitioned(ours.fused_byte_level().unwrap(), &doc)
                            })
                            .unwrap();
                        if normalizer != json!({"type": "NFC"}) {
                            assert!(
                                partitioned.is_some(),
                                "pt={pt_idx} norm={normalizer} probe={probe:?} shift={shift} failed to partition"
                            );
                        }
                        if let Some(ids) = partitioned {
                            assert_eq!(
                                ids, expected,
                                "pt={pt_idx} norm={normalizer} probe={probe:?} shift={shift}"
                            );
                        }
                        let encoded = pool.install(|| ours.encode(&doc, false)).unwrap();
                        assert_eq!(
                            encoded, expected,
                            "encode pt={pt_idx} norm={normalizer} probe={probe:?} shift={shift}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn encode_and_batch_apis_partition_with_and_without_special_tokens() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let added_tokens = json!([
            {"id": 256, "content": "<s>", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
            {"id": 257, "content": "</s>", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
            {"id": 258, "content": "<|turn|>", "single_word": false, "lstrip": true, "rstrip": true, "normalized": false, "special": true},
        ]);
        let pre_tokenizer = json!({
            "type": "Sequence",
            "pretokenizers": [
                {"type": "Split", "pattern": {"Regex": QWEN_PATTERN}, "behavior": "Isolated", "invert": false},
                {"type": "ByteLevel", "add_prefix_space": false, "trim_offsets": false, "use_regex": false}
            ]
        });
        let post_processor = json!({
            "type": "TemplateProcessing",
            "single": [
                {"SpecialToken": {"id": "<s>", "type_id": 0}},
                {"Sequence": {"id": "A", "type_id": 0}},
                {"SpecialToken": {"id": "</s>", "type_id": 0}}
            ],
            "pair": [
                {"SpecialToken": {"id": "<s>", "type_id": 0}},
                {"Sequence": {"id": "A", "type_id": 0}},
                {"SpecialToken": {"id": "</s>", "type_id": 0}},
                {"Sequence": {"id": "B", "type_id": 1}},
                {"SpecialToken": {"id": "</s>", "type_id": 1}}
            ],
            "special_tokens": {
                "<s>": {"id": "<s>", "ids": [256], "tokens": ["<s>"]},
                "</s>": {"id": "</s>", "ids": [257], "tokens": ["</s>"]}
            }
        });
        let (ours, reference) = build_test_tokenizer(
            pre_tokenizer,
            json!({"type": "NFC"}),
            added_tokens,
            post_processor,
        );
        let doc = "hello cafe\u{301} <|turn|> world 12345\n".repeat(4500);
        assert!(doc.len() >= 128 * 1024);

        for add_special_tokens in [false, true] {
            let expected = reference
                .encode(doc.as_str(), add_special_tokens)
                .unwrap()
                .get_ids()
                .to_vec();
            let from_encode = pool
                .install(|| ours.encode(&doc, add_special_tokens))
                .unwrap();
            let from_serial = pool
                .install(|| {
                    pre_tokenized::without_inner_parallelism(|| {
                        ours.encode(&doc, add_special_tokens)
                    })
                })
                .unwrap();
            let from_batch = pool
                .install(|| ours.encode_batch(&[doc.as_str()], add_special_tokens))
                .unwrap();
            let (ragged_ids, ragged_lens) = pool
                .install(|| ours.encode_batch_ragged(&[doc.as_str()], add_special_tokens))
                .unwrap();

            assert_eq!(from_encode, expected, "encode special={add_special_tokens}");
            assert_eq!(from_serial, expected, "serial special={add_special_tokens}");
            assert_eq!(
                from_batch,
                vec![expected.clone()],
                "batch special={add_special_tokens}"
            );
            assert_eq!(ragged_ids, expected, "ragged special={add_special_tokens}");
            assert_eq!(ragged_lens, vec![expected.len()]);
        }
    }

    fn sentencepiece_config(normalizer: Value, pre_tokenizer: Value) -> Value {
        let mut vocab = serde_json::Map::new();
        for token in ["<unk>", "<bos>", "<eos>", "<ls>", "\n"] {
            vocab.insert(token.into(), json!(vocab.len()));
        }
        for byte in 0..=255u8 {
            vocab.insert(format!("<0x{byte:02X}>"), json!(vocab.len()));
        }
        let pieces = [
            "▁",
            "a",
            "b",
            "e",
            "h",
            "t",
            "q",
            "x",
            ".",
            ",",
            "中",
            "🦀",
            "▁t",
            "▁th",
            "▁the",
            "th",
            "he",
            "▁a",
            "ab",
            "▁▁",
            "▁▁▁▁",
            "a.",
            "▁x",
            "xx",
            "xxxx",
            "xxxxxxxx",
            "▁xxxxxxxx",
            "▁xxxxxxxxxxxxxxxx",
        ];
        for piece in pieces {
            vocab.insert(piece.into(), json!(vocab.len()));
        }
        let merges = [
            ("▁", "t"),
            ("▁t", "h"),
            ("▁th", "e"),
            ("t", "h"),
            ("h", "e"),
            ("▁", "a"),
            ("a", "b"),
            ("▁", "▁"),
            ("▁▁", "▁▁"),
            ("a", "."),
            ("▁", "x"),
            ("x", "x"),
            ("xx", "xx"),
            ("xxxx", "xxxx"),
            ("▁", "xxxxxxxx"),
            ("▁xxxxxxxx", "xxxxxxxx"),
        ];
        let merges: Vec<_> = merges
            .iter()
            .filter(|&&(left, right)| {
                [left, right, &format!("{left}{right}")]
                    .iter()
                    .all(|token| vocab.contains_key(*token))
            })
            .map(|(left, right)| format!("{left} {right}"))
            .collect();
        let added = |id: u32, content: &str, special: bool, lstrip: bool| {
            json!({"id": id, "content": content, "single_word": false, "lstrip": lstrip,
                   "rstrip": false, "normalized": false, "special": special})
        };
        let marker_run = vocab["▁▁"].as_u64().unwrap() as u32;
        json!({
            "added_tokens": [
                added(1, "<bos>", true, false),
                added(2, "<eos>", true, false),
                added(3, "<ls>", false, true),
                added(4, "\n", false, false),
                added(marker_run, "▁▁", false, false),
            ],
            "normalizer": normalizer,
            "pre_tokenizer": pre_tokenizer,
            "post_processor": {
                "type": "TemplateProcessing",
                "single": [{"SpecialToken": {"id": "<bos>", "type_id": 0}}, {"Sequence": {"id": "A", "type_id": 0}}],
                "pair": [{"Sequence": {"id": "A", "type_id": 0}}, {"Sequence": {"id": "B", "type_id": 1}}],
                "special_tokens": {"<bos>": {"id": "<bos>", "ids": [1], "tokens": ["<bos>"]}}
            },
            "model": {
                "type": "BPE", "unk_token": "<unk>", "fuse_unk": true, "byte_fallback": true,
                "vocab": vocab, "merges": merges
            }
        })
    }

    #[test]
    fn replaced_sentencepiece_lane_matches_hugging_face() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let replace = json!({"type": "Replace", "pattern": {"String": " "}, "content": "▁"});
        let split = |behavior: &str, invert: bool| json!({"type": "Split", "pattern": {"String": " "}, "behavior": behavior, "invert": invert});
        // (normalizer, pre-tokenizer, whether the fused lane applies)
        let cases = [
            (replace.clone(), split("MergedWithPrevious", false), true),
            (replace.clone(), split("Isolated", false), true),
            (replace.clone(), split("Removed", false), true),
            (replace.clone(), Value::Null, true),
            (Value::Null, Value::Null, true),
            (replace.clone(), split("Removed", true), false),
            (
                replace.clone(),
                json!({"type": "Split", "pattern": {"String": "x"}, "behavior": "Isolated", "invert": false}),
                false,
            ),
            (
                json!({"type": "Replace", "pattern": {"String": " "}, "content": "▁▁"}),
                Value::Null,
                false,
            ),
        ];
        let atoms = [
            "the",
            " the",
            " ",
            "  ",
            "    ",
            "a",
            "b",
            "ab",
            ".",
            ",",
            "a.",
            "x",
            " xxxxxxxxx",
            "xxxxxxxxxxxxxxxxxxxx",
            "中",
            "é",
            "🦀",
            "q",
            "\n",
            "\n\n",
            "\t",
            "▁",
            "▁▁",
            "<eos>",
            "<bos>",
            " <ls>",
            "<ls>",
            "h",
            "e",
            "word ",
            "\u{1}",
        ];
        let mut state = 7u64;
        let mut document = String::new();
        while document.len() < 200 * 1024 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            document.push_str(atoms[(state >> 33) as usize % atoms.len()]);
        }
        let prose = "the ab xx. a. the xxxxxxxx b <ls> q\n".repeat(6000);
        let mut inputs: Vec<String> = [
            "",
            " ",
            "  ",
            "a",
            "the",
            " the the  the",
            "xxxxxxxxxxxxxxxxxxxxxxxxx x",
            "é中🦀 é",
            "\n",
            "<eos>",
            " <ls> ",
            "▁▁ ▁ ▁▁▁",
            "\u{1}\u{7f}",
            "a.b,c the",
        ]
        .map(String::from)
        .into();
        inputs.push(document[..4096].to_string());
        inputs.push(document);
        inputs.push(prose);

        for (normalizer, pre_tokenizer, fused) in cases {
            let config = sentencepiece_config(normalizer, pre_tokenizer);
            let ours = Tokenizer::from_json(config.clone()).unwrap();
            let reference =
                tokenizers::Tokenizer::from_bytes(serde_json::to_vec(&config).unwrap()).unwrap();
            assert_eq!(ours.fused_replaced().is_some(), fused, "{config:?}");
            if let Some(lane) = ours.fused_replaced() {
                // Both large documents take the partitioned lane on a 4-worker pool.
                for document in &inputs[inputs.len() - 2..] {
                    let ranges = ours.replaced_partition_ranges(&lane, document, 3).unwrap();
                    assert_eq!(ranges.len(), 3);
                }
            }
            for special in [false, true] {
                let expected: Vec<Vec<u32>> = inputs
                    .iter()
                    .map(|input| {
                        let encoding = reference.encode(input.as_str(), special).unwrap();
                        encoding.get_ids().to_vec()
                    })
                    .collect();
                for (input, ids) in inputs.iter().zip(&expected) {
                    let prefix: String = input.chars().take(30).collect();
                    for _ in 0..2 {
                        assert_eq!(&ours.encode(input, special).unwrap(), ids, "{prefix:?}");
                        let parallel = pool.install(|| ours.encode(input, special)).unwrap();
                        assert_eq!(&parallel, ids, "partitioned {prefix:?}");
                    }
                }
                let batch = pool
                    .install(|| ours.encode_batch(&inputs, special))
                    .unwrap();
                assert_eq!(batch, expected);
                let (ids, lengths) = ours.encode_batch_ragged(&inputs, special).unwrap();
                assert_eq!(lengths, expected.iter().map(Vec::len).collect::<Vec<_>>());
                assert_eq!(ids, expected.concat());
            }
        }
    }

    #[test]
    fn unbridgeable_stream_matches_split_on_normalized_text() {
        struct Pieces(Vec<String>);
        impl FusedPieceSink for Pieces {
            unsafe fn push_piece(&mut self, input: &str, start: usize, end: usize) {
                assert!(start < end);
                self.0.push(input[start..end].replace(' ', "▁"));
            }
        }

        let config = sentencepiece_config(Value::Null, Value::Null);
        let ours = Tokenizer::from_json(config).unwrap();
        let table = ours.model.bpe().unwrap().bigram_bridge_table().unwrap();
        let replace = Some(CharReplace {
            from: b' ',
            to: '▁',
        });
        for text in [
            "a",
            " ",
            "the  ab. xx中🦀 é▁ ▁▁",
            &"ab the x. ".repeat(40),
            &"x".repeat(200),
        ] {
            let mut pieces = Pieces(Vec::new());
            stream_unbridgeable_pieces(text, table, ReplacedEnds::new(replace), &mut pieces);
            let normalized = text.replace(' ', "▁");
            let mut pts = PreTokenizedString::from_text(&normalized);
            split_on_unbridgeable_bigrams(&mut pts, table);
            let expected: Vec<_> = pts
                .splits()
                .iter()
                .map(|split| pts.split_text(split).to_string())
                .collect();
            assert_eq!(pieces.0, expected, "{text:?}");
        }
    }

    fn unpack_ragged(ids: &[u32], lengths: &[usize]) -> Vec<Vec<u32>> {
        let mut rows = Vec::with_capacity(lengths.len());
        let mut offset = 0;
        for &len in lengths {
            rows.push(ids[offset..offset + len].to_vec());
            offset += len;
        }
        assert_eq!(offset, ids.len());
        rows
    }

    #[test]
    fn fused_ragged_matches_batch_across_sizes_and_special_tokens() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let added_tokens = json!([
            {"id": 256, "content": "<s>", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
            {"id": 257, "content": "</s>", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
            {"id": 258, "content": "<|sep|>", "single_word": false, "lstrip": true, "rstrip": false, "normalized": false, "special": true},
        ]);
        let wrap_pp = json!({
            "type": "TemplateProcessing",
            "single": [
                {"SpecialToken": {"id": "<s>", "type_id": 0}},
                {"Sequence": {"id": "A", "type_id": 0}},
                {"SpecialToken": {"id": "</s>", "type_id": 0}}
            ],
            "pair": [],
            "special_tokens": {
                "<s>": {"id": "<s>", "ids": [256], "tokens": ["<s>"]},
                "</s>": {"id": "</s>", "ids": [257], "tokens": ["</s>"]}
            }
        });
        let seq_pp = json!({
            "type": "Sequence",
            "processors": [
                {"type": "ByteLevel", "add_prefix_space": false, "trim_offsets": false, "use_regex": true},
                wrap_pp
            ]
        });
        let non_wrap_pp = json!({
            "type": "TemplateProcessing",
            "single": [
                {"Sequence": {"id": "A", "type_id": 0}},
                {"Sequence": {"id": "A", "type_id": 0}}
            ],
            "pair": [],
            "special_tokens": {}
        });

        let split_pt = json!({
            "type": "Sequence",
            "pretokenizers": [
                {"type": "Split", "pattern": {"Regex": QWEN_PATTERN}, "behavior": "Isolated", "invert": false},
                {"type": "ByteLevel", "add_prefix_space": false, "trim_offsets": false, "use_regex": false}
            ]
        });
        let byte_level_pt = json!({
            "type": "ByteLevel", "add_prefix_space": false, "trim_offsets": false, "use_regex": true
        });

        let configs = [
            (
                split_pt.clone(),
                json!({"type": "NFC"}),
                added_tokens.clone(),
                wrap_pp.clone(),
            ),
            (byte_level_pt.clone(), Value::Null, json!([]), seq_pp),
            (byte_level_pt, Value::Null, added_tokens.clone(), wrap_pp),
            (split_pt, Value::Null, added_tokens, non_wrap_pp),
        ];

        for (cfg_idx, (pt, norm, added, pp)) in configs.into_iter().enumerate() {
            let (ours, reference) = build_test_tokenizer(pt, norm, added, pp);
            for count in [0usize, 1, 2, 3, 32, 512] {
                let rows: Vec<String> = (0..count)
                    .map(|i| match i % 5 {
                        0 => String::new(),
                        1 => format!("hello cafe\u{301} row {i} with punctuation!"),
                        2 => format!("prefix <|sep|> middle {i} tail 12345"),
                        _ => format!("the quick brown fox jumps over lazy dog {i} ").repeat(12),
                    })
                    .collect();
                for add_special_tokens in [false, true] {
                    let (ids, lengths) = pool
                        .install(|| ours.encode_batch_ragged(&rows, add_special_tokens))
                        .unwrap();
                    let unpacked = unpack_ragged(&ids, &lengths);
                    let batch = pool
                        .install(|| ours.encode_batch(&rows, add_special_tokens))
                        .unwrap();
                    assert_eq!(
                        unpacked, batch,
                        "cfg={cfg_idx} count={count} special={add_special_tokens}"
                    );
                    if cfg_idx != 3 {
                        for (row_idx, (got, input)) in unpacked.iter().zip(&rows).enumerate() {
                            let expected = reference
                                .encode(input.as_str(), add_special_tokens)
                                .unwrap();
                            assert_eq!(
                                got.as_slice(),
                                expected.get_ids(),
                                "hf cfg={cfg_idx} count={count} row={row_idx} special={add_special_tokens}"
                            );
                        }
                    }
                }
            }

            // 2 x 64 KiB parallel path (inputs.len() == 2 with total_bytes > parallel_bytes).
            let big_a = "alpha beta gamma delta 12345\n".repeat(2300);
            let big_b = "omega sigma <|sep|> cafe\u{301} 67890\n".repeat(2100);
            assert!(big_a.len() >= 64 * 1024 && big_b.len() >= 64 * 1024);
            let two_big = [big_a.as_str(), big_b.as_str()];
            for add_special_tokens in [false, true] {
                let (ids, lengths) = pool
                    .install(|| ours.encode_batch_ragged(&two_big, add_special_tokens))
                    .unwrap();
                let batch = pool
                    .install(|| ours.encode_batch(&two_big, add_special_tokens))
                    .unwrap();
                assert_eq!(
                    unpack_ragged(&ids, &lengths),
                    batch,
                    "2x64k cfg={cfg_idx} special={add_special_tokens}"
                );
            }
        }
    }

    #[test]
    fn fused_ragged_preserves_exact_error_ordering() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let tokenizer = Tokenizer::from_json(json!({
            "model": {"type": "BPE", "vocab": {"a": 0, "b": 1, "ab": 2, "<s>": 3, "</s>": 4, "\u{0120}": 5}, "merges": [["a", "b"]]},
            "pre_tokenizer": {"type": "Sequence", "pretokenizers": [
                {"type": "Split", "pattern": {"Regex": r"z|(?i)(a|b|ab)*(?>c)|a"}, "behavior": "Isolated", "invert": false},
                {"type": "ByteLevel", "add_prefix_space": false, "use_regex": false}
            ]},
            "post_processor": {
                "type": "TemplateProcessing",
                "single": [
                    {"SpecialToken": {"id": "<s>", "type_id": 0}},
                    {"Sequence": {"id": "A", "type_id": 0}},
                    {"SpecialToken": {"id": "</s>", "type_id": 0}}
                ],
                "pair": [],
                "special_tokens": {
                    "<s>": {"id": "<s>", "ids": [3], "tokens": ["<s>"]},
                    "</s>": {"id": "</s>", "ids": [4], "tokens": ["</s>"]}
                }
            }
        }))
        .unwrap();

        let regex_err_row = format!("z{}", "ab".repeat(20));
        let model_err_row = "z".to_string();
        let ok_row = "a ".repeat(200);
        tokenizer.encode(&ok_row, false).unwrap();

        for add_special_tokens in [false, true] {
            // Within a single row, pre-tokenizer regex error precedes model error.
            let single_err = tokenizer
                .encode_batch_ragged(&[regex_err_row.as_str()], add_special_tokens)
                .unwrap_err();
            assert!(
                matches!(
                    single_err,
                    crate::Error::PreTokenizer(crate::pre_tokenizers::Error::Regex(_))
                ),
                "single row special={add_special_tokens}: {single_err}"
            );

            // Serial 2-row batch: earlier row's error wins.
            let model_first = tokenizer
                .encode_batch_ragged(
                    &[model_err_row.as_str(), regex_err_row.as_str()],
                    add_special_tokens,
                )
                .unwrap_err();
            assert!(
                matches!(model_first, crate::Error::Model(_)),
                "serial model-first special={add_special_tokens}: {model_first}"
            );

            let regex_first = tokenizer
                .encode_batch_ragged(
                    &[regex_err_row.as_str(), model_err_row.as_str()],
                    add_special_tokens,
                )
                .unwrap_err();
            assert!(
                matches!(
                    regex_first,
                    crate::Error::PreTokenizer(crate::pre_tokenizers::Error::Regex(_))
                ),
                "serial regex-first special={add_special_tokens}: {regex_first}"
            );

            // Parallel 32-row batch (> 8 KiB on 4 threads): earliest failing row still wins!
            let mut par_model_first = vec![ok_row.as_str(); 32];
            par_model_first[3] = model_err_row.as_str();
            par_model_first[25] = regex_err_row.as_str();
            let err = pool
                .install(|| tokenizer.encode_batch_ragged(&par_model_first, add_special_tokens))
                .unwrap_err();
            assert!(
                matches!(err, crate::Error::Model(_)),
                "parallel model-first special={add_special_tokens}: {err}"
            );

            let mut par_regex_first = vec![ok_row.as_str(); 32];
            par_regex_first[3] = regex_err_row.as_str();
            par_regex_first[25] = model_err_row.as_str();
            let err = pool
                .install(|| tokenizer.encode_batch_ragged(&par_regex_first, add_special_tokens))
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    crate::Error::PreTokenizer(crate::pre_tokenizers::Error::Regex(_))
                ),
                "parallel regex-first special={add_special_tokens}: {err}"
            );
        }
    }
}

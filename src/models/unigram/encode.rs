use std::borrow::Cow;

use rayon::prelude::*;

use super::{Unigram, ViterbiScratch};
use crate::{
    Error, Normalizer, Tokenizer,
    added_tokens::{AddedTokens, Segment},
    pre_tokenized::{self, PreTokenizedString},
    pre_tokenizers::{Metaspace, PreTokenizer},
};

impl Tokenizer {
    pub(crate) fn fused_unigram(&self) -> Option<(&Unigram, &Metaspace)> {
        let unigram = self.model.unigram()?;
        let metaspace = self
            .pre_tokenizer
            .as_ref()
            .and_then(PreTokenizer::fused_metaspace)?;
        Some((unigram, metaspace))
    }

    pub(crate) fn try_encode_fused_unigram(
        &self,
        input: &str,
        unigram: &Unigram,
        metaspace: &Metaspace,
    ) -> Result<Option<Vec<u32>>, Error> {
        let mut ids = Vec::new();
        if self.try_encode_fused_unigram_into(input, unigram, metaspace, &mut ids)? {
            return Ok(Some(ids));
        }
        Ok(None)
    }

    pub(crate) fn try_encode_fused_unigram_into(
        &self,
        input: &str,
        unigram: &Unigram,
        metaspace: &Metaspace,
        out: &mut Vec<u32>,
    ) -> Result<bool, Error> {
        if input.len() < pre_tokenized::PARALLEL_INPUT_BYTES
            || !pre_tokenized::inner_parallelism_enabled()
        {
            let segments = self.segment_input(input);
            let mut word = String::new();
            let mut scratch = ViterbiScratch::default();
            out.reserve(crate::output_capacity(input.len()));
            self.for_each_normalized_segment(&segments, |segment| match segment {
                Segment::Token(id) => {
                    out.push(id);
                    Ok(())
                }
                Segment::Text(text) => metaspace.for_each_word_piece(text, &mut word, |piece| {
                    unigram.append_viterbi_ids(piece, out, &mut scratch)
                }),
            })
            .map_err(Error::Model)?;
            return Ok(true);
        }
        if !self
            .added_tokens
            .as_ref()
            .is_some_and(AddedTokens::has_normalized)
            && let Some(anchors) = match &self.normalizer {
                None => Some(&ASCII_WS_ANCHORS),
                Some(normalizer) => normalizer.partition_anchor_table(),
            }
        {
            let segments = self.segment_input(input);
            encode_metaspace_raw_partitions_into(
                unigram,
                metaspace,
                self.normalizer.as_ref(),
                &segments,
                anchors,
                out,
            )
            .map_err(Error::Model)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn encode_fused_unigram_pre_tokenized(
        pts: &mut PreTokenizedString,
        unigram: &Unigram,
        metaspace: &Metaspace,
    ) -> Result<Vec<u32>, Error> {
        let mut ids = Vec::new();
        Self::encode_fused_unigram_pre_tokenized_into(pts, unigram, metaspace, &mut ids)?;
        Ok(ids)
    }

    pub(crate) fn encode_fused_unigram_pre_tokenized_into(
        pts: &mut PreTokenizedString,
        unigram: &Unigram,
        metaspace: &Metaspace,
        out: &mut Vec<u32>,
    ) -> Result<(), Error> {
        if pts.buffer().len() >= pre_tokenized::PARALLEL_INPUT_BYTES
            && pre_tokenized::inner_parallelism_enabled()
        {
            return encode_metaspace_normalized_partitions_into(unigram, metaspace, pts, out)
                .map_err(Error::Model);
        }
        metaspace.pre_tokenize_after_whitespace(pts);
        pts.tokenize_batched_into(
            |buffer, splits, out| unigram.append_split_viterbi_ids(buffer, splits, out),
            out,
        )
        .map_err(Error::Model)
    }
}

const ASCII_WS_ANCHORS: [bool; 128] = {
    let mut table = [false; 128];
    let mut byte = 0;
    while byte < 128 {
        table[byte] = (byte as u8).is_ascii_whitespace();
        byte += 1;
    }
    table
};

const METASPACE_PARTITION_MIN_BYTES: usize = 16 * 1024;
const METASPACE_PARTITION_MAX_BYTES: usize = 128 * 1024;
const METASPACE_PARTITIONS_PER_WORKER: usize = 6;

fn metaspace_partition_target(len: usize) -> usize {
    let workers = pre_tokenized::bpe_pool().current_num_threads();
    (len / (workers * METASPACE_PARTITIONS_PER_WORKER).max(1))
        .clamp(METASPACE_PARTITION_MIN_BYTES, METASPACE_PARTITION_MAX_BYTES)
}

// `is_safe_cut` must guarantee a UTF-8 boundary that does not divide a Metaspace word.
fn push_text_partitions<'a>(
    text: &'a str,
    target: usize,
    mut is_safe_cut: impl FnMut(usize) -> bool,
    partitions: &mut Vec<Segment<'a>>,
) {
    let mut start = 0;
    while text.len() - start > target {
        let mut cut = start + target;
        while cut < text.len() && !is_safe_cut(cut) {
            cut += 1;
        }
        if cut >= text.len() {
            break;
        }
        partitions.push(Segment::Text(&text[start..cut]));
        start = cut;
    }
    if start < text.len() {
        partitions.push(Segment::Text(&text[start..]));
    }
}

// Raw cuts require safe whitespace anchors followed by printable ASCII that normalizes unchanged.
fn encode_metaspace_raw_partitions_into(
    unigram: &Unigram,
    metaspace: &Metaspace,
    normalizer: Option<&Normalizer>,
    segments: &[Segment<'_>],
    anchors: &[bool; 128],
    out: &mut Vec<u32>,
) -> Result<(), String> {
    let total_text: usize = segments
        .iter()
        .map(|segment| match segment {
            Segment::Text(text) => text.len(),
            Segment::Token(_) => 0,
        })
        .sum();
    let target = metaspace_partition_target(total_text);

    let mut partitions = Vec::with_capacity(total_text / target + segments.len() + 1);
    for segment in segments {
        match segment {
            Segment::Token(id) => partitions.push(Segment::Token(*id)),
            Segment::Text(text) => {
                let bytes = text.as_bytes();
                push_text_partitions(
                    text,
                    target,
                    |cut| {
                        bytes[cut - 1] < 0x80
                            && anchors[bytes[cut - 1] as usize]
                            && (0x20..0x7f).contains(&bytes[cut])
                    },
                    &mut partitions,
                );
            }
        }
    }

    encode_metaspace_segment_partitions_into(unigram, metaspace, normalizer, &partitions, out)
}

// Cuts after ASCII whitespace preserve words, whose Metaspace transforms are independent.
fn encode_metaspace_normalized_partitions_into(
    unigram: &Unigram,
    metaspace: &Metaspace,
    pts: &PreTokenizedString,
    out: &mut Vec<u32>,
) -> Result<(), String> {
    let buffer = pts.buffer();
    let target = metaspace_partition_target(buffer.len());

    let mut partitions = Vec::with_capacity(buffer.len() / target + pts.splits().len() + 1);
    for split in pts.splits() {
        if let Some(id) = split.token_id {
            partitions.push(Segment::Token(id));
            continue;
        }
        if split.range.is_empty() {
            continue;
        }
        let text = &buffer[split.range.clone()];
        let bytes = text.as_bytes();
        push_text_partitions(
            text,
            target,
            |cut| bytes[cut - 1].is_ascii_whitespace(),
            &mut partitions,
        );
    }

    encode_metaspace_segment_partitions_into(unigram, metaspace, None, &partitions, out)
}

fn encode_metaspace_segment_partitions_into(
    unigram: &Unigram,
    metaspace: &Metaspace,
    normalizer: Option<&Normalizer>,
    partitions: &[Segment<'_>],
    out: &mut Vec<u32>,
) -> Result<(), String> {
    let chunks = pre_tokenized::bpe_pool().install(|| {
        partitions
            .par_iter()
            .map(|partition| match partition {
                Segment::Token(id) => Ok(vec![*id]),
                Segment::Text(slice) => {
                    let text = match normalizer {
                        Some(normalizer) => normalizer.normalize(slice),
                        None => Cow::Borrowed(*slice),
                    };
                    let mut ids = Vec::with_capacity(crate::output_capacity(text.len()));
                    let mut word_scratch = String::new();
                    let mut viterbi = ViterbiScratch::default();
                    metaspace.for_each_word_piece(&text, &mut word_scratch, |piece| {
                        unigram.append_viterbi_ids(piece, &mut ids, &mut viterbi)
                    })?;
                    Ok(ids)
                }
            })
            .collect::<Result<Vec<Vec<u32>>, String>>()
    })?;

    let total: usize = chunks.iter().map(Vec::len).sum();
    out.reserve(total);
    for chunk in chunks {
        out.extend_from_slice(&chunk);
    }
    Ok(())
}

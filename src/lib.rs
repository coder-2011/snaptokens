#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]

//! Exact, fast tokenization for supported local Hugging Face BPE and Unigram JSON files.
//!
//! [`Tokenizer::load_file`] loads a `tokenizer.json` directly. To create or reuse
//! an optional `.st` snapshot, use [`Tokenizer::load_file_with_st_cache`].
//!
//! ```no_run
//! use snaptokens::Tokenizer;
//!
//! # fn main() -> Result<(), snaptokens::Error> {
//! let tokenizer = Tokenizer::load_file("tokenizer.json")?;
//! let ids = tokenizer.encode("hello", false)?;
//!
//! let cached = Tokenizer::load_file_with_st_cache("tokenizer.json")?;
//! assert_eq!(cached.decode(&ids, false)?, "hello");
//! # Ok(())
//! # }
//! ```

/// Added-token lookup, matching, and metadata.
pub mod added_tokens;
mod decode_stream;
/// Decoder implementations for token strings.
pub mod decoders;
/// Serde representations of supported `tokenizer.json` sections.
pub mod json_structs;
/// Tokenization models.
pub mod models;
/// Text normalizers.
pub mod normalizers;
/// Post-processors that add special tokens to encoded IDs.
pub mod post_processors;
/// The intermediate text-and-split representation used before the model.
pub mod pre_tokenized;
/// Pre-tokenizers that divide text into model inputs.
pub mod pre_tokenizers;
mod st;
mod unchecked_vec;

use std::{
    borrow::Cow,
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use rayon::prelude::*;
use serde_json::Value;

const WIDE_BATCH_TASKS: usize = 4;
const SHORT_BATCH_INPUT_BYTES: usize = 16 * 1024;
const PARALLEL_BATCH_BYTES_PER_THREAD: usize = 2 * 1024;
const PARALLEL_BATCH_MIN_BYTES: usize = 8 * 1024;
const PARALLEL_BATCH_MAX_BYTES: usize = 32 * 1024;
const PARALLEL_CACHE_BATCH_BYTES: usize = 64 * 1024;
const COMPACT_RAGGED_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const RAGGED_CHUNKS_PER_WORKER: usize = 8;
const SHORT_OUTPUT_BYTES: usize = 16 * 1024;
// Smaller batches stay serial: pool dispatch would dominate their work.
const PARALLEL_DECODE_MIN_IDS: usize = 2048;
/// Smallest batch whose per-row post-processing is worth a Rayon fan-out.
const PARALLEL_META_MIN_ROWS: usize = 32;

pub(crate) fn parallel_batch_bytes_for_threads(num_threads: usize) -> usize {
    PARALLEL_BATCH_BYTES_PER_THREAD
        .saturating_mul(num_threads)
        .clamp(PARALLEL_BATCH_MIN_BYTES, PARALLEL_BATCH_MAX_BYTES)
}

pub(crate) fn parallel_batch_bytes() -> usize {
    parallel_batch_bytes_for_threads(rayon::current_num_threads())
}

pub(crate) fn merge_ragged_id_chunks(
    chunks: Vec<Result<Vec<u32>, Error>>,
    lengths: Vec<usize>,
) -> Result<(Vec<u32>, Vec<usize>), Error> {
    if let Some(first_err) = chunks.iter().position(Result::is_err) {
        return Err(chunks.into_iter().nth(first_err).unwrap().unwrap_err());
    }
    if chunks.len() == 1 {
        let ids = chunks.into_iter().next().unwrap()?;
        return Ok((ids, lengths));
    }
    let token_count: usize = chunks
        .iter()
        .map(|chunk| chunk.as_ref().ok().map_or(0, Vec::len))
        .sum();
    let mut ids = Vec::with_capacity(token_count);
    for chunk in chunks {
        ids.extend_from_slice(&chunk?);
    }
    Ok((ids, lengths))
}

fn output_capacity(input_bytes: usize) -> usize {
    if input_bytes <= SHORT_OUTPUT_BYTES {
        return input_bytes.div_ceil(2).saturating_add(16).min(input_bytes);
    }
    input_bytes.div_ceil(3)
}

pub use self::{
    added_tokens::{AddedTokenInfo, AddedTokens},
    decode_stream::{DecodeStream, decode_stream_step},
    json_structs::{
        AddedTokenConfig, DecoderConfig, ModelConfig, NormalizerConfig, PostProcessorConfig,
        PreTokenizerConfig, TokenizerJson,
    },
    models::Model,
    normalizers::{Nfc, Normalizer, Replace},
    post_processors::{PostProcessed, PostProcessor},
    pre_tokenized::TruncationDirection,
    pre_tokenizers::{ByteLevel, PreTokenizer, Split, SplitBehavior},
};

use self::{
    added_tokens::{AddedLookup, Segment},
    decoders::{CompiledDecoder, Decoder},
    pre_tokenized::{PreTokenizedString, Split as PtSplit},
};

/// An error while loading, constructing, encoding, or decoding a tokenizer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Reading a tokenizer JSON file or `.st` snapshot failed.
    #[error("failed to read tokenizer files: {0}")]
    Io(#[from] std::io::Error),

    /// Parsing JSON tokenizer data failed.
    #[error("failed to parse tokenizer files: {0}")]
    Json(#[from] serde_json::Error),

    /// A `.st` snapshot was malformed or did not match its JSON source.
    #[error("invalid .st tokenizer: {0}")]
    St(String),

    /// The file format is recognized but intentionally outside Snaptokens' scope.
    #[error("unsupported tokenizer format: {0}")]
    Unsupported(String),

    /// Constructing or applying a normalizer failed.
    #[error("normalizer error: {0}")]
    Normalizer(#[from] normalizers::Error),

    /// Constructing or applying a pre-tokenizer failed.
    #[error("pre-tokenizer error: {0}")]
    PreTokenizer(#[from] pre_tokenizers::Error),

    /// Constructing or applying a post-processor failed.
    #[error("post-processor error: {0}")]
    PostProcessor(#[from] post_processors::Error),

    /// Constructing or applying a decoder failed.
    #[error("decoder error: {0}")]
    Decoder(#[from] decoders::Error),

    /// The model configuration or tokenization operation was invalid.
    #[error("model error: {0}")]
    Model(String),
}

/// A loaded Hugging Face tokenizer with a supported model and pipeline.
pub struct Tokenizer {
    added_tokens: Option<AddedTokens>,
    normalizer: Option<Normalizer>,
    pre_tokenizer: Option<PreTokenizer>,
    model: Model,
    post_processor: Option<PostProcessor>,
    decoder: Option<Decoder>,
    needs_vocab_splitting: bool,
    // Built on the first decode, so loading and encode-only use pay nothing.
    // Shared with decode streams, which keep stepping without borrowing the tokenizer.
    compiled_decoder: OnceLock<Option<Arc<CompiledDecoder>>>,
    // Kept after the compiled decoder so this stream-only key stays off its hot path.
    decode_identity: u64,
    // Lazily built on the first fused SentencePiece-BPE encode; cleared if normalizer changes.
    replaced_cut_plan: OnceLock<Box<pre_tokenizers::SimdBigramCut>>,
}

/// Selects the loading policy for [`TokenizerJson::load_file_with`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoadMode {
    /// Loads and parses a JSON tokenizer file without reading or writing a cache.
    JsonOnly,
    /// Loads a BPE or Unigram `.st` snapshot, or creates or reuses one for JSON.
    /// A valid snapshot is reused without reading JSON; delete it to pick up JSON changes.
    StCache,
}

impl Tokenizer {
    /// Construct a tokenizer from typed configuration without deserializing its model again.
    pub fn from_config(json: TokenizerJson) -> Result<Self, Error> {
        let normalizer = json.normalizer.map(Normalizer::from_config).transpose()?;
        let added_tokens =
            AddedTokens::from_configs_with_normalizer(&json.added_tokens, normalizer.as_ref())
                .map_err(Error::Model)?;
        let pre_tokenizer = json
            .pre_tokenizer
            .map(PreTokenizer::from_config)
            .transpose()?;
        let model = Model::from_config(json.model).map_err(Error::Model)?;
        let post_processor = json
            .post_processor
            .map(PostProcessor::from_config)
            .transpose()?;
        let decoder = json.decoder.map(Decoder::from_config).transpose()?;

        let needs_vocab_splitting = model.bpe().is_some()
            && !pre_tokenizer
                .as_ref()
                .is_some_and(PreTokenizer::contains_byte_level);

        static NEXT_DECODE_IDENTITY: AtomicU64 = AtomicU64::new(1);
        let mut decode_identity = NEXT_DECODE_IDENTITY.load(Ordering::Relaxed);
        loop {
            let next = decode_identity
                .checked_add(1)
                .expect("exhausted tokenizer decode identities");
            match NEXT_DECODE_IDENTITY.compare_exchange_weak(
                decode_identity,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(current) => decode_identity = current,
            }
        }
        Ok(Self {
            added_tokens,
            normalizer,
            pre_tokenizer,
            model,
            post_processor,
            decoder,
            needs_vocab_splitting,
            compiled_decoder: OnceLock::new(),
            decode_identity,
            replaced_cut_plan: OnceLock::new(),
        })
    }

    /// Builds a tokenizer from the parsed contents of `tokenizer.json`.
    pub fn from_json(json: Value) -> Result<Self, Error> {
        let json: TokenizerJson = serde_json::from_value(json)?;
        Self::from_config(json)
    }

    /// Loads and parses a JSON tokenizer file without reading or writing a cache.
    pub fn load_file(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::load_file_with_mode(path.as_ref(), LoadMode::JsonOnly)
    }

    /// Loads a BPE or Unigram `.st` snapshot, or creates or reuses one beside JSON.
    ///
    /// A valid snapshot is reused without reading JSON. Delete it to pick up JSON
    /// changes. An invalid snapshot is rebuilt if its JSON source is available.
    /// Loading a `.st` path directly reports validation errors without rebuilding.
    pub fn load_file_with_st_cache(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::load_file_with_mode(path.as_ref(), LoadMode::StCache)
    }

    fn load_file_with_mode(path: &Path, mode: LoadMode) -> Result<Self, Error> {
        TokenizerJson::load_file_with(path, mode, Self::from_config).map_err(|error| match error {
            json_structs::LoadError::Load(error) | json_structs::LoadError::Construct(error) => {
                error
            }
        })
    }

    /// Returns the configured normalizer, if the tokenizer has one.
    pub fn normalizer(&self) -> Option<&Normalizer> {
        self.normalizer.as_ref()
    }

    /// Returns the configured pre-tokenizer, if the tokenizer has one.
    pub fn pre_tokenizer(&self) -> Option<&PreTokenizer> {
        self.pre_tokenizer.as_ref()
    }

    /// Returns the configured post-processor, if the tokenizer has one.
    pub fn post_processor(&self) -> Option<&PostProcessor> {
        self.post_processor.as_ref()
    }

    /// Returns the configured model used to encode ordinary text.
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// Returns the added-token table, if the tokenizer defines added tokens.
    pub fn added_tokens(&self) -> Option<&AddedTokens> {
        self.added_tokens.as_ref()
    }

    /// Returns the configured decoder, if the tokenizer has one.
    pub fn decoder(&self) -> Option<&Decoder> {
        self.decoder.as_ref()
    }

    /// Encodes one string, applying configured post-processor special tokens when requested.
    pub fn encode(&self, input: &str, add_special_tokens: bool) -> Result<Vec<u32>, Error> {
        self.encode_input(input, add_special_tokens, false)
    }

    /// Encode at most `max_tokens` content tokens and report whether any were discarded.
    ///
    /// Normalization and splitting still inspect the full input. Model merging stops
    /// after the retained prefix or suffix, while discarded pieces are validated.
    /// Special tokens are not inserted; callers must reserve their space separately.
    pub fn encode_with_limit(
        &self,
        input: &str,
        max_tokens: usize,
        direction: TruncationDirection,
    ) -> Result<(Vec<u32>, bool), Error> {
        if input.is_empty() {
            return Ok((Vec::new(), false));
        }
        let mut pts = self.build_pre_tokenized(input);
        if let Some(pre_tokenizer) = &self.pre_tokenizer {
            pre_tokenizer.pre_tokenize(&mut pts)?;
        }
        self.apply_vocab_splits(&mut pts);
        pts.tokenize_with_limit(
            max_tokens,
            direction,
            |text, ids| self.model.tokenize_into(text, ids),
            |text| self.model.validate_input(text),
        )
        .map_err(Error::Model)
    }

    /// Apply the same content-token limit to each input, preserving batch order.
    pub fn encode_batch_with_limit<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        max_tokens: usize,
        direction: TruncationDirection,
    ) -> Result<Vec<(Vec<u32>, bool)>, Error> {
        inputs
            .par_iter()
            .map(|input| self.encode_with_limit(input.as_ref(), max_tokens, direction))
            .collect()
    }

    fn encode_input(
        &self,
        input: &str,
        add_special_tokens: bool,
        use_parallel_cache: bool,
    ) -> Result<Vec<u32>, Error> {
        if input.is_empty() {
            return if add_special_tokens {
                Ok(self.post_process(Vec::new(), true))
            } else {
                Ok(Vec::new())
            };
        }

        if let Some(ids) = self.try_encode_fused_bpe(input, use_parallel_cache)? {
            return Ok(self.post_process(ids, add_special_tokens));
        }
        let fused_unigram = self.fused_unigram();
        if let Some((unigram, metaspace)) = fused_unigram
            && let Some(ids) = self.try_encode_fused_unigram(input, unigram, metaspace)?
        {
            return Ok(self.post_process(ids, add_special_tokens));
        }

        let mut pts = self.build_pre_tokenized(input);

        if let Some(ids) = self.encode_fused_bpe_pre_tokenized(&mut pts)? {
            return Ok(self.post_process(ids, add_special_tokens));
        }
        if let Some((unigram, metaspace)) = fused_unigram {
            let ids = Self::encode_fused_unigram_pre_tokenized(&mut pts, unigram, metaspace)?;
            return Ok(self.post_process(ids, add_special_tokens));
        }

        if let Some(ref pt) = self.pre_tokenizer {
            pt.pre_tokenize(&mut pts)?;
        }
        self.apply_vocab_splits(&mut pts);

        let ids = match &self.model {
            Model::Unigram(unigram) => pts.tokenize_batched(|buffer, splits, out| {
                unigram.append_split_viterbi_ids(buffer, splits, out)
            }),
            Model::Bpe(bpe) => pts.tokenize(|text, out| bpe.append_bpe_ids(text, out)),
        }
        .map_err(Error::Model)?;

        Ok(self.post_process(ids, add_special_tokens))
    }

    /// Encodes strings in input order, parallelizing substantial batches when useful.
    ///
    /// When `add_special_tokens` is `true`, applies configured post-processor special tokens to
    /// every input.
    pub fn encode_batch<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        add_special_tokens: bool,
    ) -> Result<Vec<Vec<u32>>, Error> {
        let total_bytes = inputs
            .iter()
            .map(|input| input.as_ref().len())
            .sum::<usize>();
        let parallel_bytes = parallel_batch_bytes();
        if total_bytes <= parallel_bytes
            && (inputs.len() < WIDE_BATCH_TASKS || !self.needs_vocab_splitting)
        {
            return inputs
                .iter()
                .map(|input| self.encode(input.as_ref(), add_special_tokens))
                .collect();
        }

        let outer_tasks = inputs.len().min(rayon::current_num_threads());
        if outer_tasks < 2 {
            return inputs
                .par_iter()
                .map(|input| self.encode(input.as_ref(), add_special_tokens))
                .collect();
        }

        self.encode_outer_batch(inputs, add_special_tokens, outer_tasks)
    }

    pub(crate) fn simple_single_wrap(
        &self,
        add_special_tokens: bool,
    ) -> Option<post_processors::SimpleSingleWrap<'_>> {
        if !add_special_tokens {
            return Some((Cow::Borrowed(&[]), Cow::Borrowed(&[])));
        }
        match &self.post_processor {
            None => Some((Cow::Borrowed(&[]), Cow::Borrowed(&[]))),
            Some(pp) => pp.as_simple_single_wrap(),
        }
    }

    fn encode_input_raw_into(
        &self,
        input: &str,
        use_parallel_cache: bool,
        out: &mut Vec<u32>,
    ) -> Result<(), Error> {
        if input.is_empty() {
            return Ok(());
        }

        if let Some(ids) = self.try_encode_fused_bpe(input, use_parallel_cache)? {
            out.extend_from_slice(&ids);
            return Ok(());
        }
        let fused_unigram = self.fused_unigram();
        if let Some((unigram, metaspace)) = fused_unigram
            && self.try_encode_fused_unigram_into(input, unigram, metaspace, out)?
        {
            return Ok(());
        }

        let mut pts = self.build_pre_tokenized(input);

        if self.encode_fused_bpe_pre_tokenized_into(&mut pts, out)? {
            return Ok(());
        }
        if let Some((unigram, metaspace)) = fused_unigram {
            return Self::encode_fused_unigram_pre_tokenized_into(
                &mut pts, unigram, metaspace, out,
            );
        }

        if let Some(ref pt) = self.pre_tokenizer {
            pt.pre_tokenize(&mut pts)?;
        }
        self.apply_vocab_splits(&mut pts);

        match &self.model {
            Model::Unigram(unigram) => pts.tokenize_batched_into(
                |buffer, splits, out| unigram.append_split_viterbi_ids(buffer, splits, out),
                out,
            ),
            Model::Bpe(bpe) => pts.tokenize_into(|text, out| bpe.append_bpe_ids(text, out), out),
        }
        .map_err(Error::Model)
    }

    /// Encodes a batch into one ID buffer and one token length per input row.
    ///
    /// Concatenating slices of `ids` using `lengths` reconstructs the rows that
    /// [`Self::encode_batch`] would return in the same order, including configured special
    /// tokens when `add_special_tokens` is `true`.
    pub fn encode_batch_ragged<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        add_special_tokens: bool,
    ) -> Result<(Vec<u32>, Vec<usize>), Error> {
        if inputs.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        if let Some(encoded) = self.try_encode_fused_bpe_ragged(inputs, add_special_tokens)? {
            return Ok(encoded);
        }

        let Some((prefix, suffix)) = self.simple_single_wrap(add_special_tokens) else {
            let rows = self.encode_batch(inputs, add_special_tokens)?;
            let total = rows.iter().map(Vec::len).sum();
            let mut ids = Vec::with_capacity(total);
            let mut lengths = Vec::with_capacity(rows.len());
            for row in rows {
                lengths.push(row.len());
                ids.extend_from_slice(&row);
            }
            return Ok((ids, lengths));
        };

        self.encode_generic_ragged(inputs, prefix.as_ref(), suffix.as_ref())
    }

    fn encode_generic_ragged<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        prefix: &[u32],
        suffix: &[u32],
    ) -> Result<(Vec<u32>, Vec<usize>), Error> {
        let total_bytes: usize = inputs.iter().map(|input| input.as_ref().len()).sum();
        let parallel_bytes = parallel_batch_bytes();
        let workers = inputs.len().min(rayon::current_num_threads());
        let is_parallel = workers >= 2
            && (total_bytes > parallel_bytes
                || (inputs.len() >= WIDE_BATCH_TASKS && self.needs_vocab_splitting));
        let wrap_per_row = prefix.len() + suffix.len();
        let mut lengths = vec![0usize; inputs.len()];

        if !is_parallel {
            let mut ids = Vec::with_capacity(
                output_capacity(total_bytes)
                    .saturating_add(wrap_per_row.saturating_mul(inputs.len())),
            );
            for (input, length_slot) in inputs.iter().zip(lengths.iter_mut()) {
                let input = input.as_ref();
                let start = ids.len();
                ids.extend_from_slice(prefix);
                if !input.is_empty() {
                    self.encode_input_raw_into(input, false, &mut ids)?;
                }
                ids.extend_from_slice(suffix);
                *length_slot = ids.len() - start;
            }
            return Ok((ids, lengths));
        }

        let use_parallel_cache = total_bytes >= PARALLEL_CACHE_BATCH_BYTES;
        let chunk_size = inputs.len().div_ceil(workers * RAGGED_CHUNKS_PER_WORKER);
        let chunks = inputs
            .par_chunks(chunk_size)
            .zip(lengths.par_chunks_mut(chunk_size))
            .map(|(chunk, chunk_lengths)| {
                let chunk_bytes: usize = chunk.iter().map(|input| input.as_ref().len()).sum();
                let mut ids = Vec::with_capacity(
                    output_capacity(chunk_bytes)
                        .saturating_add(wrap_per_row.saturating_mul(chunk.len())),
                );
                for (input, length_slot) in chunk.iter().zip(chunk_lengths.iter_mut()) {
                    let input = input.as_ref();
                    let start = ids.len();
                    ids.extend_from_slice(prefix);
                    if !input.is_empty() {
                        if (workers >= WIDE_BATCH_TASKS || input.len() <= SHORT_BATCH_INPUT_BYTES)
                            && self.model.unigram().is_none()
                        {
                            pre_tokenized::without_inner_parallelism(|| {
                                self.encode_input_raw_into(input, use_parallel_cache, &mut ids)
                            })?;
                        } else {
                            self.encode_input_raw_into(input, use_parallel_cache, &mut ids)?;
                        }
                    }
                    ids.extend_from_slice(suffix);
                    *length_slot = ids.len() - start;
                }
                Ok(ids)
            })
            .collect::<Vec<_>>();
        merge_ragged_id_chunks(chunks, lengths)
    }

    #[inline(never)]
    fn encode_outer_batch<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        add_special_tokens: bool,
        outer_tasks: usize,
    ) -> Result<Vec<Vec<u32>>, Error> {
        let use_parallel_cache = inputs
            .iter()
            .map(|input| input.as_ref().len())
            .sum::<usize>()
            >= PARALLEL_CACHE_BATCH_BYTES;
        inputs
            .par_iter()
            .map(|input| {
                let input = input.as_ref();
                if (outer_tasks >= WIDE_BATCH_TASKS || input.len() <= SHORT_BATCH_INPUT_BYTES)
                    && self.model.unigram().is_none()
                {
                    pre_tokenized::without_inner_parallelism(|| {
                        self.encode_input(input, add_special_tokens, use_parallel_cache)
                    })
                } else {
                    self.encode_input(input, add_special_tokens, use_parallel_cache)
                }
            })
            .collect()
    }

    /// Replaces the post-processor used by encoding with special tokens.
    pub fn set_post_processor(&mut self, pp: Option<PostProcessor>) {
        self.post_processor = pp;
    }

    /// Replaces the normalizer applied before pre-tokenization.
    pub fn set_normalizer(&mut self, normalizer: Option<Normalizer>) -> Result<(), Error> {
        if let Some(added_tokens) = &mut self.added_tokens {
            added_tokens
                .set_normalizer(normalizer.as_ref())
                .map_err(Error::Model)?;
        }
        self.normalizer = normalizer;
        self.replaced_cut_plan = OnceLock::new();
        Ok(())
    }

    /// Applies the configured single-sequence post-processor to token IDs.
    pub fn post_process(&self, ids: Vec<u32>, add_special_tokens: bool) -> Vec<u32> {
        match &self.post_processor {
            Some(pp) => pp.post_process_single(ids, add_special_tokens),
            None => ids,
        }
    }

    /// Applies single-sequence post-processing, also returning per-token type
    /// IDs and the special-token mask. IDs equal [`Self::post_process`].
    pub fn post_process_meta(&self, ids: Vec<u32>, add_special_tokens: bool) -> PostProcessed {
        match &self.post_processor {
            Some(pp) => pp.post_process_single_meta(ids, add_special_tokens),
            None => PostProcessed::untyped(ids),
        }
    }

    /// Encodes a sequence pair, applying configured pair post-processing.
    ///
    /// A pair template drives the output when the post-processor defines one;
    /// otherwise the sequences concatenate with the second typed `1`, matching
    /// Hugging Face. Pair truncation and overflow are not supported.
    pub fn encode_pair(
        &self,
        first: &str,
        second: &str,
        add_special_tokens: bool,
    ) -> Result<PostProcessed, Error> {
        let first = self.encode(first, false)?;
        let second = self.encode(second, false)?;
        Ok(self.post_process_pair(first, second, add_special_tokens))
    }

    /// Encodes a batch like [`Self::encode_batch`], returning aligned per-token
    /// metadata rows. Post-processing parallelizes across substantial batches.
    pub fn encode_batch_meta<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        add_special_tokens: bool,
    ) -> Result<Vec<PostProcessed>, Error> {
        let rows = self.encode_batch(inputs, false)?;
        if rows.len() < PARALLEL_META_MIN_ROWS {
            return Ok(rows
                .into_iter()
                .map(|ids| self.post_process_meta(ids, add_special_tokens))
                .collect());
        }
        Ok(rows
            .into_par_iter()
            .map(|ids| self.post_process_meta(ids, add_special_tokens))
            .collect())
    }

    /// Encodes sequence pairs in input order, parallelizing across pairs.
    pub fn encode_pair_batch<S: AsRef<str> + Sync>(
        &self,
        pairs: &[(S, S)],
        add_special_tokens: bool,
    ) -> Result<Vec<PostProcessed>, Error> {
        pairs
            .par_iter()
            .map(|(first, second)| {
                self.encode_pair(first.as_ref(), second.as_ref(), add_special_tokens)
            })
            .collect()
    }

    /// Applies configured pair post-processing to two encoded ID sequences.
    pub fn post_process_pair(
        &self,
        first: Vec<u32>,
        second: Vec<u32>,
        add_special_tokens: bool,
    ) -> PostProcessed {
        match &self.post_processor {
            Some(pp) => pp.post_process_pair(first, second, add_special_tokens),
            None => post_processors::concat_pair(first, &second),
        }
    }

    /// Decodes token IDs into text.
    ///
    /// If `skip_special_tokens` is true, added tokens marked as special are
    /// omitted. Unknown IDs are ignored to match Hugging Face behavior.
    pub fn decode(&self, ids: &[u32], skip_special_tokens: bool) -> Result<String, Error> {
        if let Some(compiled) = self
            .compiled_decoder
            .get_or_init(|| self.compile_decoder())
            .as_ref()
        {
            return Ok(compiled.decode(
                ids,
                skip_special_tokens,
                self.added_tokens.as_ref(),
                &self.model,
            ));
        }
        self.decode_generic(ids, skip_special_tokens)
    }

    #[cold]
    #[inline(never)]
    fn compile_decoder(&self) -> Option<Arc<CompiledDecoder>> {
        CompiledDecoder::compile(
            self.decoder.as_ref()?,
            self.added_tokens.as_ref(),
            &self.model,
        )
        .map(Arc::new)
    }

    #[inline]
    fn decode_identity(&self) -> u64 {
        self.decode_identity
    }

    fn compiled_byte_level(&self) -> Option<&Arc<CompiledDecoder>> {
        self.compiled_decoder
            .get_or_init(|| self.compile_decoder())
            .as_ref()
            .filter(|compiled| compiled.is_byte_level())
    }

    /// Decodes through the step-by-step pipeline for decoders without a compiled table.
    #[cold]
    #[inline(never)]
    fn decode_generic(&self, ids: &[u32], skip_special_tokens: bool) -> Result<String, Error> {
        let tokens = ids
            .iter()
            .filter_map(|&id| self.decode_token(id, skip_special_tokens));
        let Some(decoder) = &self.decoder else {
            return Ok(tokens.collect());
        };
        let mut owned = Vec::with_capacity(ids.len());
        if let Decoder::Sequence(steps) = decoder
            && let Some((Decoder::Replace(replace), remaining)) = steps.split_first()
        {
            // Borrowed tokens go straight into the first replacement.
            owned.extend(tokens.map(|token| replace.decode_token(token).into_owned()));
            for step in remaining {
                owned = step.decode_chain(owned).map_err(Error::Decoder)?;
            }
            return Ok(decoders::join_tokens(owned));
        }
        owned.extend(tokens.map(str::to_owned));
        decoder.decode(owned).map_err(Error::Decoder)
    }

    /// Returns the text decoding uses for an ID, or `None` when it is skipped or unknown.
    fn decode_token(&self, id: u32, skip_special_tokens: bool) -> Option<&str> {
        match self
            .added_tokens
            .as_ref()
            .map_or(AddedLookup::Absent, |added| {
                added.decode_lookup(id, skip_special_tokens)
            }) {
            AddedLookup::Skip => None,
            AddedLookup::Token(token) => Some(token),
            AddedLookup::Absent => self.model.id_to_token(id),
        }
    }

    /// Decode a sequence of token strings back into text.
    ///
    /// Applies the decoder pipeline (e.g. ByteLevel → convert "Ġ" back to " ")
    /// without going through the ID→string lookup.  When no decoder is
    /// configured the tokens are concatenated with no separator.
    pub fn decode_tokens(&self, tokens: Vec<String>) -> Result<String, Error> {
        match &self.decoder {
            Some(dec) => dec.decode(tokens).map_err(Error::Decoder),
            None => Ok(decoders::join_tokens(tokens)),
        }
    }

    /// Decodes every ID row in order.
    pub fn decode_batch(
        &self,
        sentences: &[&[u32]],
        skip_special_tokens: bool,
    ) -> Result<Vec<String>, Error> {
        let total_ids: usize = sentences.iter().map(|ids| ids.len()).sum();
        if sentences.len() <= 1 || total_ids < PARALLEL_DECODE_MIN_IDS {
            return sentences
                .iter()
                .map(|ids| self.decode(ids, skip_special_tokens))
                .collect();
        }
        pre_tokenized::bpe_pool().install(|| {
            sentences
                .par_iter()
                .map(|ids| self.decode(ids, skip_special_tokens))
                .collect()
        })
    }

    /// Returns the token text for an ID, including added tokens.
    pub fn id_to_token(&self, id: u32) -> Option<&str> {
        if let Some(ref at) = self.added_tokens
            && let Some(s) = at.id_to_token(id)
        {
            return Some(s);
        }
        self.model.id_to_token(id)
    }

    /// Returns the ID for token text, checking added tokens before the model vocabulary.
    pub fn token_to_id(&self, token: &str) -> Option<u32> {
        if let Some(ref at) = self.added_tokens
            && let Some(id) = at.token_to_id(token)
        {
            return Some(id);
        }
        self.model.token_to_id(token)
    }

    /// Returns the model vocabulary size plus the number of added tokens.
    pub fn vocab_size(&self) -> usize {
        let model_size = self.model.vocab_size();
        let added_size = self.added_tokens.as_ref().map_or(0, |at| at.len());
        model_size + added_size
    }

    /// Returns whether an added token ID is marked as special.
    pub fn is_special_token(&self, id: u32) -> bool {
        self.added_tokens
            .as_ref()
            .is_some_and(|added_tokens| added_tokens.is_special(id))
    }

    /// Applies added-token handling and normalization to construct an intermediate value.
    pub fn build_pre_tokenized(&self, input: &str) -> PreTokenizedString {
        let segments = self.segment_input(input);
        self.build_pre_tokenized_from_segments(input, &segments)
    }

    fn segment_input<'a>(&self, input: &'a str) -> Vec<Segment<'a>> {
        match &self.added_tokens {
            Some(at) => at.split_non_normalized(input),
            None => vec![Segment::Text(input)],
        }
    }

    fn build_pre_tokenized_from_segments(
        &self,
        input: &str,
        segments: &[Segment<'_>],
    ) -> PreTokenizedString {
        let normalized_added_tokens = self
            .added_tokens
            .as_ref()
            .filter(|added_tokens| added_tokens.has_normalized());

        if segments.len() == 1
            && let Segment::Text(text) = segments[0]
            && normalized_added_tokens.is_none()
        {
            let normalized = match &self.normalizer {
                Some(n) => n.normalize(text),
                None => std::borrow::Cow::Borrowed(text),
            };
            return match normalized {
                std::borrow::Cow::Borrowed(_) => PreTokenizedString::from_text(text),
                std::borrow::Cow::Owned(s) => {
                    let len = s.len();
                    PreTokenizedString::new(
                        s,
                        vec![PtSplit {
                            range: 0..len,
                            token_id: None,
                        }],
                    )
                }
            };
        }

        let mut buffer = String::with_capacity(input.len());
        let mut splits = Vec::new();

        let Ok(()) = self.for_each_normalized_segment(segments, |segment| {
            let start = buffer.len();
            match segment {
                Segment::Token(id) => {
                    splits.push(PtSplit {
                        range: start..start,
                        token_id: Some(id),
                    });
                }
                Segment::Text(text) => {
                    buffer.push_str(text);
                    splits.push(PtSplit {
                        range: start..buffer.len(),
                        token_id: None,
                    });
                }
            }
            Ok::<(), std::convert::Infallible>(())
        });

        PreTokenizedString::new(buffer, splits)
    }

    fn for_each_normalized_segment<E>(
        &self,
        segments: &[Segment<'_>],
        mut emit: impl FnMut(Segment<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        let normalized_added_tokens = self
            .added_tokens
            .as_ref()
            .filter(|added_tokens| added_tokens.has_normalized());
        for segment in segments {
            match segment {
                Segment::Token(id) => emit(Segment::Token(*id))?,
                Segment::Text(text) => {
                    if text.is_empty() {
                        continue;
                    }
                    let normalized = self
                        .normalizer
                        .as_ref()
                        .map_or(Cow::Borrowed(*text), |normalizer| {
                            normalizer.normalize(text)
                        });
                    if let Some(added_tokens) = normalized_added_tokens {
                        for segment in added_tokens.split_normalized(&normalized) {
                            emit(segment)?;
                        }
                    } else {
                        emit(Segment::Text(&normalized))?;
                    }
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn reject_native_sentencepiece_model(path: &Path) -> Result<(), Error> {
    if path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("model"))
    {
        return Err(Error::Unsupported(
            "native SentencePiece .model files are not supported; export a compatible tokenizer.json"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
    fn parallel_batch_bytes_clamps_across_core_counts() {
        assert_eq!(parallel_batch_bytes_for_threads(1), 8 * 1024);
        assert_eq!(parallel_batch_bytes_for_threads(2), 8 * 1024);
        assert_eq!(parallel_batch_bytes_for_threads(4), 8 * 1024);
        assert_eq!(parallel_batch_bytes_for_threads(8), 16 * 1024);
        assert_eq!(parallel_batch_bytes_for_threads(16), 32 * 1024);
        assert_eq!(parallel_batch_bytes_for_threads(64), 32 * 1024);
        assert_eq!(parallel_batch_bytes_for_threads(128), 32 * 1024);
    }

    #[test]
    fn generic_bpe_and_unigram_ragged_match_encode_batch_across_sizes() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();

        // 1. Generic Gemma-like BPE (Replace normalizer, no ByteLevel -> needs_vocab_splitting = true, BOS wrap)
        let gemma_like = Tokenizer::from_json(json!({
            "normalizer": {"type": "Replace", "pattern": {"String": " "}, "content": "\u{2581}"},
            "model": {
                "type": "BPE",
                "vocab": {
                    "\u{2581}": 0, "a": 1, "b": 2, "c": 3, "\u{2581}a": 4, "ab": 5, "bc": 6,
                    "<s>": 7, "</s>": 8
                },
                "merges": [["\u{2581}", "a"], ["a", "b"], ["b", "c"]]
            },
            "post_processor": {
                "type": "TemplateProcessing",
                "single": [
                    {"SpecialToken": {"id": "<s>", "type_id": 0}},
                    {"Sequence": {"id": "A", "type_id": 0}}
                ],
                "pair": [],
                "special_tokens": {"<s>": {"id": "<s>", "ids": [7], "tokens": ["<s>"]}}
            }
        }))
        .unwrap();
        assert!(gemma_like.needs_vocab_splitting);

        // 2. BPE + ByteLevel + normalizer (no Split -> hits encode_fused_bpe_pre_tokenized_into)
        let mut bl_vocab = serde_json::Map::new();
        let mut alphabet: Vec<_> = tokenizers::pre_tokenizers::byte_level::ByteLevel::alphabet()
            .into_iter()
            .collect();
        alphabet.sort_unstable();
        for (id, ch) in alphabet.into_iter().enumerate() {
            bl_vocab.insert(ch.to_string(), json!(id));
        }
        bl_vocab.insert("<s>".into(), json!(256));
        bl_vocab.insert("</s>".into(), json!(257));
        let bpe_bl_norm = Tokenizer::from_json(json!({
            "normalizer": {"type": "NFC"},
            "pre_tokenizer": {"type": "ByteLevel", "add_prefix_space": false, "trim_offsets": false, "use_regex": true},
            "model": {"type": "BPE", "vocab": bl_vocab, "merges": []},
            "post_processor": {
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
            }
        }))
        .unwrap();

        // 3. T5-like Unigram + Metaspace + EOS wrap
        let unigram_t5 = Tokenizer::from_json(json!({
            "pre_tokenizer": {"type": "Metaspace", "replacement": "\u{2581}", "prepend_scheme": "always"},
            "model": {
                "type": "Unigram",
                "unk_id": 0,
                "vocab": [
                    ["<unk>", 0.0],
                    ["</s>", 0.0],
                    ["\u{2581}", -2.0],
                    ["a", -1.5],
                    ["b", -1.5],
                    ["c", -1.5],
                    ["\u{2581}ab", -0.5],
                    ["bc", -0.6]
                ]
            },
            "post_processor": {
                "type": "TemplateProcessing",
                "single": [
                    {"Sequence": {"id": "A", "type_id": 0}},
                    {"SpecialToken": {"id": "</s>", "type_id": 0}}
                ],
                "pair": [],
                "special_tokens": {"</s>": {"id": "</s>", "ids": [1], "tokens": ["</s>"]}}
            }
        }))
        .unwrap();

        // 4. Generic BPE with non-wrapping post-processor (falls back cleanly)
        let non_wrapping = Tokenizer::from_json(json!({
            "model": {"type": "BPE", "vocab": {"a": 0, "b": 1, "c": 2, " ": 3}, "merges": []},
            "post_processor": {
                "type": "TemplateProcessing",
                "single": [
                    {"Sequence": {"id": "A", "type_id": 0}},
                    {"Sequence": {"id": "A", "type_id": 0}}
                ],
                "pair": [],
                "special_tokens": {}
            }
        }))
        .unwrap();

        for (name, tok) in [
            ("gemma_like", &gemma_like),
            ("bpe_bl_norm", &bpe_bl_norm),
            ("unigram_t5", &unigram_t5),
            ("non_wrapping", &non_wrapping),
        ] {
            for count in [0usize, 1, 2, 3, 32, 512] {
                let rows: Vec<String> = (0..count)
                    .map(|i| match i % 4 {
                        0 => String::new(),
                        1 => "abc ab bc".to_string(),
                        2 => "ab bc a ".repeat(16),
                        _ => "a bc ab c ".repeat(40),
                    })
                    .collect();
                for add_special_tokens in [false, true] {
                    let (ids, lengths) = pool
                        .install(|| tok.encode_batch_ragged(&rows, add_special_tokens))
                        .unwrap();
                    let expected = pool
                        .install(|| tok.encode_batch(&rows, add_special_tokens))
                        .unwrap();
                    assert_eq!(
                        unpack_ragged(&ids, &lengths),
                        expected,
                        "model={name} count={count} special={add_special_tokens}"
                    );
                }
            }

            // Single >= 20 KiB document (exercises inner parallelism / try_encode_fused_unigram_into).
            let large_doc = "abc ab bc a ".repeat(2000);
            assert!(large_doc.len() >= 20 * 1024);
            for add_special_tokens in [false, true] {
                let (ids, lengths) = pool
                    .install(|| tok.encode_batch_ragged(&[large_doc.as_str()], add_special_tokens))
                    .unwrap();
                let expected = pool
                    .install(|| tok.encode(&large_doc, add_special_tokens))
                    .unwrap();
                assert_eq!(
                    ids, expected,
                    "large single model={name} special={add_special_tokens}"
                );
                assert_eq!(lengths, vec![expected.len()]);
            }
        }
    }

    #[test]
    fn generic_ragged_preserves_exact_error_ordering() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let tok = Tokenizer::from_json(json!({
            "model": {"type": "BPE", "vocab": {"a": 0, "b": 1, "<s>": 2, "</s>": 3}, "merges": []},
            "post_processor": {
                "type": "TemplateProcessing",
                "single": [
                    {"SpecialToken": {"id": "<s>", "type_id": 0}},
                    {"Sequence": {"id": "A", "type_id": 0}},
                    {"SpecialToken": {"id": "</s>", "type_id": 0}}
                ],
                "pair": [],
                "special_tokens": {
                    "<s>": {"id": "<s>", "ids": [2], "tokens": ["<s>"]},
                    "</s>": {"id": "</s>", "ids": [3], "tokens": ["</s>"]}
                }
            }
        }))
        .unwrap();

        let ok_row = "ab".repeat(250);
        for add_special_tokens in [false, true] {
            // Serial batch: row 0 ('x') fails before row 1 ('y').
            let err_xy = tok
                .encode_batch_ragged(&["ax", "ay"], add_special_tokens)
                .unwrap_err();
            let err_x = tok.encode("ax", add_special_tokens).unwrap_err();
            assert_eq!(err_xy.to_string(), err_x.to_string());

            // Parallel batch (> 8 KiB, 32 rows): earliest failing row ('x' at idx 4) beats 'y' at idx 28.
            let mut rows = vec![ok_row.as_str(); 32];
            rows[4] = "ax";
            rows[28] = "ay";
            let par_err = pool
                .install(|| tok.encode_batch_ragged(&rows, add_special_tokens))
                .unwrap_err();
            assert_eq!(par_err.to_string(), err_x.to_string());

            rows.swap(4, 28);
            let err_y = tok.encode("ay", add_special_tokens).unwrap_err();
            let par_err_swapped = pool
                .install(|| tok.encode_batch_ragged(&rows, add_special_tokens))
                .unwrap_err();
            assert_eq!(par_err_swapped.to_string(), err_y.to_string());
        }
    }
}

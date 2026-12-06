use std::{borrow::Cow, collections::HashMap};

use serde::Deserialize;
use serde_json::Value;

use crate::json_structs::PostProcessorConfig;

/// An error while constructing a post-processor.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A template or special-token definition was invalid.
    #[error("invalid post-processor config: {0}")]
    InvalidConfig(String),
}

/// A sequence referenced by a template post-processor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum SequenceId {
    /// The primary encoded sequence.
    A,
    /// The optional pair sequence.
    B,
}

/// One operation in a template post-processor.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub enum TemplatePiece {
    /// Inserts one encoded sequence.
    Sequence {
        /// The template sequence to insert.
        id: SequenceId,
        /// Type ID stamped on every inserted position.
        type_id: u32,
    },
    /// Inserts IDs for a named configured special token.
    SpecialToken {
        /// Name of the special-token definition to insert.
        id: String,
        /// Type ID stamped on every inserted position.
        type_id: u32,
    },
}

/// Prefix and suffix special token IDs wrapped around a single encoded sequence.
pub type SimpleSingleWrap<'a> = (Cow<'a, [u32]>, Cow<'a, [u32]>);

/// Token IDs with the aligned per-token metadata produced by post-processing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostProcessed {
    /// Final token IDs.
    pub ids: Vec<u32>,
    /// Per-token type IDs from template pieces, or `1` on a plainly
    /// concatenated second sequence.
    pub type_ids: Vec<u32>,
    /// Ones exactly at positions inserted from template special tokens.
    pub special_tokens_mask: Vec<u32>,
}

impl PostProcessed {
    pub(crate) fn untyped(ids: Vec<u32>) -> Self {
        let len = ids.len();
        Self {
            ids,
            type_ids: vec![0; len],
            special_tokens_mask: vec![0; len],
        }
    }
}

// Hugging Face's default when no template merges a pair: concatenate with type 1.
pub(crate) fn concat_pair(first: Vec<u32>, second: &[u32]) -> PostProcessed {
    let mut type_ids = vec![0; first.len()];
    type_ids.resize(first.len() + second.len(), 1);
    let mut ids = first;
    ids.extend_from_slice(second);
    let len = ids.len();
    PostProcessed {
        ids,
        type_ids,
        special_tokens_mask: vec![0; len],
    }
}

fn concat_processed(pieces: Vec<PostProcessed>) -> PostProcessed {
    let len = pieces.iter().map(|piece| piece.ids.len()).sum();
    let mut out = PostProcessed {
        ids: Vec::with_capacity(len),
        type_ids: Vec::with_capacity(len),
        special_tokens_mask: Vec::with_capacity(len),
    };
    for piece in pieces {
        out.ids.extend_from_slice(&piece.ids);
        out.type_ids.extend_from_slice(&piece.type_ids);
        out.special_tokens_mask
            .extend_from_slice(&piece.special_tokens_mask);
    }
    out
}

#[derive(Debug, Deserialize)]
struct SpecialTokenDef {
    id: String,
    ids: Vec<u32>,
}

/// A single- and pair-sequence template post-processor.
#[derive(Debug)]
pub struct TemplateProcessing {
    single: Vec<TemplatePiece>,
    pair: Vec<TemplatePiece>,
    special_tokens: HashMap<String, Vec<u32>>,
}

impl TemplateProcessing {
    /// Builds a template post-processor from raw Hugging Face JSON values.
    pub fn from_config(
        single: Value,
        pair: Value,
        special_tokens_val: Value,
    ) -> Result<Self, Error> {
        let single: Vec<TemplatePiece> = match single {
            Value::Null => vec![],
            v => serde_json::from_value(v)
                .map_err(|e| Error::InvalidConfig(format!("single template: {e}")))?,
        };
        let pair: Vec<TemplatePiece> = match pair {
            Value::Null => vec![],
            v => serde_json::from_value(v)
                .map_err(|e| Error::InvalidConfig(format!("pair template: {e}")))?,
        };
        let special_tokens_raw: HashMap<String, SpecialTokenDef> = match special_tokens_val {
            Value::Null => HashMap::new(),
            v => serde_json::from_value(v)
                .map_err(|e| Error::InvalidConfig(format!("special_tokens: {e}")))?,
        };

        let special_tokens: HashMap<String, Vec<u32>> = special_tokens_raw
            .into_values()
            .map(|v| (v.id, v.ids))
            .collect();

        Ok(Self {
            single,
            pair,
            special_tokens,
        })
    }

    // Hugging Face applies templates even without special tokens requested,
    // dropping only the SpecialToken insertions; sequence pieces still stamp types.
    fn apply_template(
        &self,
        template: &[TemplatePiece],
        first: &[u32],
        second: Option<&[u32]>,
        add_special_tokens: bool,
    ) -> PostProcessed {
        let capacity = first.len() + second.map_or(0, <[u32]>::len) + 4;
        let mut out = PostProcessed {
            ids: Vec::with_capacity(capacity),
            type_ids: Vec::with_capacity(capacity),
            special_tokens_mask: Vec::with_capacity(capacity),
        };
        for piece in template {
            match piece {
                TemplatePiece::Sequence { id, type_id } => {
                    let sequence = match id {
                        SequenceId::A => first,
                        SequenceId::B => second.unwrap_or(&[]),
                    };
                    out.ids.extend_from_slice(sequence);
                    out.type_ids.resize(out.ids.len(), *type_id);
                    out.special_tokens_mask.resize(out.ids.len(), 0);
                }
                TemplatePiece::SpecialToken { id, type_id } => {
                    if add_special_tokens && let Some(ids) = self.special_tokens.get(id) {
                        out.ids.extend_from_slice(ids);
                        out.type_ids.resize(out.ids.len(), *type_id);
                        out.special_tokens_mask.resize(out.ids.len(), 1);
                    }
                }
            }
        }
        out
    }

    fn apply_template_pieces(
        &self,
        template: &[TemplatePiece],
        encodings: &[PostProcessed],
        add_special_tokens: bool,
    ) -> Vec<PostProcessed> {
        let mut out = Vec::with_capacity(template.len());
        for piece in template {
            match piece {
                TemplatePiece::Sequence { id, type_id } => {
                    let index = usize::from(*id == SequenceId::B);
                    let mut encoding = encodings
                        .get(index)
                        .cloned()
                        .unwrap_or_else(|| PostProcessed::untyped(Vec::new()));
                    encoding.type_ids.fill(*type_id);
                    out.push(encoding);
                }
                TemplatePiece::SpecialToken { id, type_id } => {
                    if add_special_tokens && let Some(ids) = self.special_tokens.get(id) {
                        out.push(PostProcessed {
                            ids: ids.clone(),
                            type_ids: vec![*type_id; ids.len()],
                            special_tokens_mask: vec![1; ids.len()],
                        });
                    }
                }
            }
        }
        out
    }

    /// Applies the pair template to two encoded sequences.
    pub fn apply_pair(
        &self,
        first: &[u32],
        second: &[u32],
        add_special_tokens: bool,
    ) -> PostProcessed {
        self.apply_template(&self.pair, first, Some(second), add_special_tokens)
    }

    /// Applies the single-sequence template to encoded IDs.
    pub fn apply_single(&self, encoded: Vec<u32>) -> Vec<u32> {
        // Metadata-free hot-path twin of apply_template; keep piece semantics in sync.
        // Only this exact template is identity; A may otherwise repeat or be absent.
        if matches!(
            self.single.as_slice(),
            [TemplatePiece::Sequence {
                id: SequenceId::A,
                ..
            }]
        ) {
            return encoded;
        }
        let mut result = Vec::with_capacity(encoded.len() + 4);
        for piece in &self.single {
            match piece {
                TemplatePiece::Sequence {
                    id: SequenceId::A, ..
                } => {
                    result.extend_from_slice(&encoded);
                }
                TemplatePiece::SpecialToken { id, .. } => {
                    if let Some(ids) = self.special_tokens.get(id) {
                        result.extend_from_slice(ids);
                    }
                }
                _ => {}
            }
        }
        result
    }

    /// Whether the single template leaves both metadata rows all zero.
    ///
    /// Only nonzero template type IDs and inserted special tokens produce
    /// nonzero metadata, so a template that has neither can be reported with
    /// lazily repeated zeros instead of two materialized rows.
    fn single_meta_is_zero(&self, add_special_tokens: bool) -> bool {
        self.single.iter().all(|piece| match piece {
            TemplatePiece::Sequence { type_id, .. } => *type_id == 0,
            // A dropped or unresolved special token inserts nothing at all.
            TemplatePiece::SpecialToken { id, .. } => {
                !add_special_tokens || self.special_tokens.get(id).is_none_or(Vec::is_empty)
            }
        })
    }

    fn as_simple_single_wrap(&self) -> Option<SimpleSingleWrap<'_>> {
        let mut seen_a = false;
        let mut prefix: Cow<'_, [u32]> = Cow::Borrowed(&[]);
        let mut suffix: Cow<'_, [u32]> = Cow::Borrowed(&[]);
        for piece in &self.single {
            match piece {
                TemplatePiece::Sequence {
                    id: SequenceId::A, ..
                } => {
                    if seen_a {
                        return None;
                    }
                    seen_a = true;
                }
                TemplatePiece::Sequence {
                    id: SequenceId::B, ..
                } => return None,
                TemplatePiece::SpecialToken { id, .. } => {
                    if let Some(ids) = self.special_tokens.get(id)
                        && !ids.is_empty()
                    {
                        let target = if seen_a { &mut suffix } else { &mut prefix };
                        let prev = std::mem::replace(target, Cow::Borrowed(&[]));
                        *target = concat_wrap(prev, Cow::Borrowed(ids.as_slice()));
                    }
                }
            }
        }
        seen_a.then_some((prefix, suffix))
    }
}

fn concat_wrap<'a>(left: Cow<'a, [u32]>, right: Cow<'a, [u32]>) -> Cow<'a, [u32]> {
    if left.is_empty() {
        return right;
    }
    if right.is_empty() {
        return left;
    }
    let mut combined = Vec::with_capacity(left.len() + right.len());
    combined.extend_from_slice(&left);
    combined.extend_from_slice(&right);
    Cow::Owned(combined)
}

/// A supported token-ID post-processing step.
#[derive(Debug)]
pub enum PostProcessor {
    /// Identity byte-level post-processor.
    ByteLevel,
    /// A template that inserts special token IDs.
    TemplateProcessing(TemplateProcessing),
    /// Post-processors applied from left to right.
    Sequence(Vec<PostProcessor>),
}

impl PostProcessor {
    /// Builds a post-processor from parsed tokenizer JSON configuration.
    pub fn from_config(config: PostProcessorConfig) -> Result<Self, Error> {
        match config {
            PostProcessorConfig::ByteLevel { .. } => Ok(Self::ByteLevel),
            PostProcessorConfig::TemplateProcessing {
                single,
                pair,
                special_tokens,
            } => Ok(Self::TemplateProcessing(TemplateProcessing::from_config(
                single,
                pair,
                special_tokens,
            )?)),
            PostProcessorConfig::Sequence { processors } => {
                let steps = processors
                    .into_iter()
                    .map(Self::from_config)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Self::Sequence(steps))
            }
        }
    }

    /// Returns `(prefix, suffix)` token IDs when single-sequence post-processing
    /// simply wraps encoded IDs as `prefix + encoded + suffix`.
    ///
    /// Returns `None` for templates that drop, repeat, or otherwise restructure
    /// the primary sequence.
    pub fn as_simple_single_wrap(&self) -> Option<SimpleSingleWrap<'_>> {
        match self {
            Self::ByteLevel => Some((Cow::Borrowed(&[]), Cow::Borrowed(&[]))),
            Self::TemplateProcessing(tp) => tp.as_simple_single_wrap(),
            Self::Sequence(steps) => {
                let mut prefix: Cow<'_, [u32]> = Cow::Borrowed(&[]);
                let mut suffix: Cow<'_, [u32]> = Cow::Borrowed(&[]);
                for step in steps {
                    let (step_prefix, step_suffix) = step.as_simple_single_wrap()?;
                    prefix = concat_wrap(step_prefix, prefix);
                    suffix = concat_wrap(suffix, step_suffix);
                }
                Some((prefix, suffix))
            }
        }
    }

    /// Applies this step to one ID sequence when special tokens are requested.
    pub fn post_process_single(&self, encoded: Vec<u32>, add_special_tokens: bool) -> Vec<u32> {
        if !add_special_tokens {
            return encoded;
        }
        match self {
            Self::ByteLevel => encoded,
            Self::TemplateProcessing(tp) => tp.apply_single(encoded),
            Self::Sequence(steps) => steps.iter().fold(encoded, |acc, step| {
                step.post_process_single(acc, add_special_tokens)
            }),
        }
    }

    /// Applies this step chain to a pair of encoded sequences.
    ///
    /// Hugging Face keeps the sequences separate until a template merges them,
    /// so a chain with no template falls back to plain concatenation with the
    /// second sequence typed `1`.
    pub fn post_process_pair(
        &self,
        first: Vec<u32>,
        second: Vec<u32>,
        add_special_tokens: bool,
    ) -> PostProcessed {
        if let Some(template) = self.sole_template() {
            return match template {
                Some(tp) => tp.apply_pair(&first, &second, add_special_tokens),
                None => concat_pair(first, &second),
            };
        }
        match self.fold_pair(PairState::Split(first, second), add_special_tokens) {
            PairState::Split(first, second) => concat_pair(first, &second),
            PairState::Merged(pieces) => concat_processed(pieces),
        }
    }

    fn fold_pair(&self, state: PairState, add_special_tokens: bool) -> PairState {
        match self {
            Self::ByteLevel => state,
            Self::TemplateProcessing(tp) => {
                let pieces = match state {
                    PairState::Split(first, second) => {
                        let second_len = second.len();
                        let encodings = [
                            PostProcessed::untyped(first),
                            PostProcessed {
                                ids: second,
                                type_ids: vec![1; second_len],
                                special_tokens_mask: vec![0; second_len],
                            },
                        ];
                        tp.apply_template_pieces(&tp.pair, &encodings, add_special_tokens)
                    }
                    PairState::Merged(pieces) => {
                        let template = if pieces.len() == 2 {
                            &tp.pair
                        } else {
                            &tp.single
                        };
                        tp.apply_template_pieces(template, &pieces, add_special_tokens)
                    }
                };
                PairState::Merged(pieces)
            }
            Self::Sequence(steps) => steps.iter().fold(state, |state, step| {
                step.fold_pair(state, add_special_tokens)
            }),
        }
    }

    /// Applies this step to one sequence, also computing aligned metadata.
    ///
    /// IDs always equal [`Self::post_process_single`]; when a degenerate
    /// template makes the metadata replay diverge from that ID-only path, the
    /// metadata falls back to zeros.
    pub fn post_process_single_meta(
        &self,
        encoded: Vec<u32>,
        add_special_tokens: bool,
    ) -> PostProcessed {
        // Only templates produce nonzero metadata, so other chains skip the replay.
        if !self.contains_template() {
            return PostProcessed::untyped(self.post_process_single(encoded, add_special_tokens));
        }
        let replay = self.fold_single(PostProcessed::untyped(encoded.clone()), add_special_tokens);
        let ids = self.post_process_single(encoded, add_special_tokens);
        if replay.ids == ids {
            replay
        } else {
            PostProcessed::untyped(ids)
        }
    }

    fn sole_template(&self) -> Option<Option<&TemplateProcessing>> {
        match self {
            Self::ByteLevel => Some(None),
            Self::TemplateProcessing(tp) => Some(Some(tp)),
            Self::Sequence(steps) => {
                let mut found = None;
                for step in steps {
                    match step.sole_template()? {
                        Some(_) if found.is_some() => return None,
                        Some(tp) => found = Some(tp),
                        None => {}
                    }
                }
                Some(found)
            }
        }
    }

    pub(crate) fn contains_template(&self) -> bool {
        match self {
            Self::ByteLevel => false,
            Self::TemplateProcessing(_) => true,
            Self::Sequence(steps) => steps.iter().any(Self::contains_template),
        }
    }

    /// Whether single-sequence post-processing yields all-zero per-token metadata.
    ///
    /// When it does, callers can report type IDs and the special-token mask as
    /// repeated zeros instead of allocating and filling two rows per encoding.
    pub fn single_meta_is_zero(&self, add_special_tokens: bool) -> bool {
        match self {
            Self::ByteLevel => true,
            Self::TemplateProcessing(tp) => tp.single_meta_is_zero(add_special_tokens),
            Self::Sequence(steps) => steps
                .iter()
                .all(|step| step.single_meta_is_zero(add_special_tokens)),
        }
    }

    fn fold_single(&self, state: PostProcessed, add_special_tokens: bool) -> PostProcessed {
        match self {
            Self::ByteLevel => state,
            Self::TemplateProcessing(tp) => {
                tp.apply_template(&tp.single, &state.ids, None, add_special_tokens)
            }
            Self::Sequence(steps) => steps.iter().fold(state, |state, step| {
                step.fold_single(state, add_special_tokens)
            }),
        }
    }
}

enum PairState {
    Split(Vec<u32>, Vec<u32>),
    Merged(Vec<PostProcessed>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tokenizer;
    use serde_json::{Value, json};

    #[test]
    fn template_processing_bos_only() {
        let tp = TemplateProcessing {
            single: vec![
                TemplatePiece::SpecialToken {
                    id: "<s>".into(),
                    type_id: 0,
                },
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
            ],
            pair: vec![],
            special_tokens: HashMap::from([("<s>".to_string(), vec![1])]),
        };
        assert_eq!(tp.apply_single(vec![100, 200, 300]), vec![1, 100, 200, 300]);
    }

    #[test]
    fn template_processing_cls_sep() {
        let tp = TemplateProcessing {
            single: vec![
                TemplatePiece::SpecialToken {
                    id: "[CLS]".into(),
                    type_id: 0,
                },
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
                TemplatePiece::SpecialToken {
                    id: "[SEP]".into(),
                    type_id: 0,
                },
            ],
            pair: vec![],
            special_tokens: HashMap::from([
                ("[CLS]".to_string(), vec![101]),
                ("[SEP]".to_string(), vec![102]),
            ]),
        };
        assert_eq!(tp.apply_single(vec![50, 60]), vec![101, 50, 60, 102]);
    }

    #[test]
    fn template_processing_empty_input() {
        let tp = TemplateProcessing {
            single: vec![
                TemplatePiece::SpecialToken {
                    id: "<s>".into(),
                    type_id: 0,
                },
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
            ],
            pair: vec![],
            special_tokens: HashMap::from([("<s>".to_string(), vec![1])]),
        };
        assert_eq!(tp.apply_single(vec![]), vec![1]);
    }

    #[test]
    fn parse_from_json() {
        let single = serde_json::json!([
            {"SpecialToken": {"id": "<s>", "type_id": 0}},
            {"Sequence": {"id": "A", "type_id": 0}}
        ]);
        let pair = serde_json::json!([]);
        let special_tokens = serde_json::json!({
            "<s>": {"id": "<s>", "ids": [1], "tokens": ["<s>"]}
        });
        let tp = TemplateProcessing::from_config(single, pair, special_tokens).unwrap();
        assert_eq!(tp.apply_single(vec![10, 20]), vec![1, 10, 20]);
    }

    #[test]
    fn post_process_single_respects_flag() {
        let pp = PostProcessor::TemplateProcessing(TemplateProcessing {
            single: vec![
                TemplatePiece::SpecialToken {
                    id: "<s>".into(),
                    type_id: 0,
                },
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
            ],
            pair: vec![],
            special_tokens: HashMap::from([("<s>".to_string(), vec![1])]),
        });

        assert_eq!(pp.post_process_single(vec![10, 20], true), vec![1, 10, 20]);
        assert_eq!(pp.post_process_single(vec![10, 20], false), vec![10, 20]);
    }

    #[test]
    fn template_processing_null_special_tokens_loads_ok() {
        let single = serde_json::json!([
            {"Sequence": {"id": "A", "type_id": 0}}
        ]);
        let pp = PostProcessor::from_config(PostProcessorConfig::TemplateProcessing {
            single,
            pair: Value::Null,
            special_tokens: Value::Null,
        })
        .unwrap();
        assert_eq!(pp.post_process_single(vec![10, 20], true), vec![10, 20]);
    }

    #[test]
    fn template_processing_special_token_def_without_tokens_field() {
        let single = serde_json::json!([
            {"SpecialToken": {"id": "<bos>", "type_id": 0}},
            {"Sequence":     {"id": "A",    "type_id": 0}},
        ]);
        let special_tokens = serde_json::json!({
            "<bos>": {"id": "<bos>", "ids": [1]}
        });
        let pp = PostProcessor::from_config(PostProcessorConfig::TemplateProcessing {
            single,
            pair: Value::Null,
            special_tokens,
        })
        .unwrap();
        assert_eq!(pp.post_process_single(vec![10, 20], true), vec![1, 10, 20]);
    }

    #[test]
    fn template_processing_special_token_keyed_by_inner_id() {
        let single = serde_json::json!([
            {"SpecialToken": {"id": "<s>", "type_id": 0}},
            {"Sequence":     {"id": "A",   "type_id": 0}},
        ]);
        let special_tokens = serde_json::json!({
            "bos_alias": {"id": "<s>", "ids": [1], "tokens": ["<s>"]}
        });
        let pp = PostProcessor::from_config(PostProcessorConfig::TemplateProcessing {
            single,
            pair: serde_json::json!([]),
            special_tokens,
        })
        .unwrap();

        assert_eq!(
            pp.post_process_single(vec![10, 20], true),
            vec![1, 10, 20],
            "BOS must be added even when outer JSON key differs from SpecialToken.id"
        );
    }

    #[test]
    fn template_processing_suffix_only() {
        let tp = TemplateProcessing {
            single: vec![
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
                TemplatePiece::SpecialToken {
                    id: "</s>".into(),
                    type_id: 0,
                },
            ],
            pair: vec![],
            special_tokens: HashMap::from([("</s>".to_string(), vec![2])]),
        };
        assert_eq!(tp.apply_single(vec![10, 20]), vec![10, 20, 2]);
    }

    #[test]
    fn template_processing_bos_and_eos() {
        let tp = TemplateProcessing {
            single: vec![
                TemplatePiece::SpecialToken {
                    id: "<s>".into(),
                    type_id: 0,
                },
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
                TemplatePiece::SpecialToken {
                    id: "</s>".into(),
                    type_id: 0,
                },
            ],
            pair: vec![],
            special_tokens: HashMap::from([
                ("<s>".to_string(), vec![1]),
                ("</s>".to_string(), vec![2]),
            ]),
        };
        assert_eq!(tp.apply_single(vec![10, 20, 30]), vec![1, 10, 20, 30, 2]);
        assert_eq!(tp.apply_single(vec![]), vec![1, 2]);
    }

    #[test]
    fn template_processing_multi_id_special_token() {
        let tp = TemplateProcessing {
            single: vec![
                TemplatePiece::SpecialToken {
                    id: "<prefix>".into(),
                    type_id: 0,
                },
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
            ],
            pair: vec![],
            special_tokens: HashMap::from([("<prefix>".to_string(), vec![100, 101])]),
        };
        assert_eq!(tp.apply_single(vec![10, 20]), vec![100, 101, 10, 20]);
    }

    #[test]
    fn byte_level_post_processor_is_identity() {
        let pp = PostProcessor::ByteLevel;
        assert_eq!(pp.post_process_single(vec![1, 2, 3], true), vec![1, 2, 3]);
        assert_eq!(pp.post_process_single(vec![1, 2, 3], false), vec![1, 2, 3]);
        assert_eq!(
            pp.post_process_single(Vec::<u32>::new(), true),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn num_special_tokens_matches_post_process_delta() {
        let pp = PostProcessor::TemplateProcessing(TemplateProcessing {
            single: vec![
                TemplatePiece::SpecialToken {
                    id: "<s>".into(),
                    type_id: 0,
                },
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
                TemplatePiece::SpecialToken {
                    id: "</s>".into(),
                    type_id: 0,
                },
            ],
            pair: vec![],
            special_tokens: HashMap::from([
                ("<s>".to_string(), vec![1]),
                ("</s>".to_string(), vec![2]),
            ]),
        });
        let payload = vec![10u32, 20, 30];
        let with_special = pp.post_process_single(payload.clone(), true);
        let without_special = pp.post_process_single(payload.clone(), false);
        assert_eq!(with_special.len() - without_special.len(), 2);
    }

    #[test]
    fn sequence_post_processor_applies_all() {
        let pp_inner_a = PostProcessor::TemplateProcessing(TemplateProcessing {
            single: vec![
                TemplatePiece::SpecialToken {
                    id: "<a>".into(),
                    type_id: 0,
                },
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
            ],
            pair: vec![],
            special_tokens: HashMap::from([("<a>".to_string(), vec![99])]),
        });
        let pp_inner_b = PostProcessor::ByteLevel;
        let pp = PostProcessor::Sequence(vec![pp_inner_a, pp_inner_b]);
        assert_eq!(pp.post_process_single(vec![10, 20], true), vec![99, 10, 20]);
        assert_eq!(pp.post_process_single(vec![10, 20], false), vec![10, 20]);
    }

    #[test]
    fn identity_template_does_not_capture_repeated_or_absent_sequences() {
        for (single, expected) in [
            (
                vec![TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                }],
                vec![10, 20],
            ),
            (
                vec![
                    TemplatePiece::Sequence {
                        id: SequenceId::A,
                        type_id: 0
                    };
                    2
                ],
                vec![10, 20, 10, 20],
            ),
            (
                vec![TemplatePiece::Sequence {
                    id: SequenceId::B,
                    type_id: 0,
                }],
                vec![],
            ),
            (vec![], vec![]),
        ] {
            let template = TemplateProcessing {
                single,
                pair: vec![],
                special_tokens: HashMap::new(),
            };
            assert_eq!(template.apply_single(vec![10, 20]), expected);
        }
    }

    #[test]
    fn post_processing_applies_only_when_requested() {
        for processor in [
            Value::Null,
            json!({
                "type":"TemplateProcessing", "single":[
                    {"SpecialToken":{"id":"<s>","type_id":0}},
                    {"Sequence":{"id":"A","type_id":0}}
                ], "special_tokens":{"<s>":{"id":"<s>","ids":[1],"tokens":["<s>"]}}
            }),
        ] {
            let has_processor = !processor.is_null();
            let tokenizer = Tokenizer::from_json(json!({
                "model":{"type":"BPE","vocab":{"a":0,"<s>":1},"merges":[]},
                "post_processor":processor
            }))
            .unwrap();
            for input in ["", "a"] {
                let raw = tokenizer.encode(input, false).unwrap();
                assert_eq!(tokenizer.post_process(raw.clone(), false), raw);
                let mut expected = if has_processor { vec![1] } else { vec![] };
                expected.extend(&raw);
                assert_eq!(tokenizer.post_process(raw, true), expected);
                assert_eq!(tokenizer.encode(input, true).unwrap(), expected);
            }
        }
    }

    // Mirrors the Hugging Face reference template: <s>:0 $A:0 </s>:1 $B:1 </s>:1.
    fn pair_template() -> TemplateProcessing {
        TemplateProcessing {
            single: vec![
                TemplatePiece::SpecialToken {
                    id: "<s>".into(),
                    type_id: 0,
                },
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
            ],
            pair: vec![
                TemplatePiece::SpecialToken {
                    id: "<s>".into(),
                    type_id: 0,
                },
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
                TemplatePiece::SpecialToken {
                    id: "</s>".into(),
                    type_id: 1,
                },
                TemplatePiece::Sequence {
                    id: SequenceId::B,
                    type_id: 1,
                },
                TemplatePiece::SpecialToken {
                    id: "</s>".into(),
                    type_id: 1,
                },
            ],
            special_tokens: HashMap::from([
                ("<s>".to_string(), vec![2]),
                ("</s>".to_string(), vec![3]),
            ]),
        }
    }

    #[test]
    fn pair_template_matches_hugging_face() {
        let pp = PostProcessor::TemplateProcessing(pair_template());
        let out = pp.post_process_pair(vec![0, 1], vec![1, 0], true);
        assert_eq!(out.ids, vec![2, 0, 1, 3, 1, 0, 3]);
        assert_eq!(out.type_ids, vec![0, 0, 0, 1, 1, 1, 1]);
        assert_eq!(out.special_tokens_mask, vec![1, 0, 0, 1, 0, 0, 1]);
    }

    #[test]
    fn pair_template_without_special_tokens_still_stamps_types() {
        let pp = PostProcessor::TemplateProcessing(pair_template());
        let out = pp.post_process_pair(vec![0, 1], vec![1, 0], false);
        assert_eq!(out.ids, vec![0, 1, 1, 0]);
        assert_eq!(out.type_ids, vec![0, 0, 1, 1]);
        assert_eq!(out.special_tokens_mask, vec![0, 0, 0, 0]);
    }

    #[test]
    fn pair_template_type_ids_override_default_pair_types() {
        // A pair template typing B as 0 must not fall back to the default 1.
        let pp = PostProcessor::TemplateProcessing(TemplateProcessing {
            single: vec![TemplatePiece::Sequence {
                id: SequenceId::A,
                type_id: 0,
            }],
            pair: vec![
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
                TemplatePiece::Sequence {
                    id: SequenceId::B,
                    type_id: 0,
                },
            ],
            special_tokens: HashMap::new(),
        });
        let out = pp.post_process_pair(vec![0, 1], vec![1, 0], true);
        assert_eq!(out.ids, vec![0, 1, 1, 0]);
        assert_eq!(out.type_ids, vec![0, 0, 0, 0]);
    }

    #[test]
    fn byte_level_pair_concatenates_with_default_types() {
        let out = PostProcessor::ByteLevel.post_process_pair(vec![0, 1], vec![1, 0], true);
        assert_eq!(out.ids, vec![0, 1, 1, 0]);
        assert_eq!(out.type_ids, vec![0, 0, 1, 1]);
        assert_eq!(out.special_tokens_mask, vec![0, 0, 0, 0]);
    }

    #[test]
    fn empty_pair_template_produces_empty_output() {
        // Hugging Face loads an empty pair template and encodes pairs to [].
        let pp = PostProcessor::TemplateProcessing(TemplateProcessing {
            single: vec![TemplatePiece::Sequence {
                id: SequenceId::A,
                type_id: 0,
            }],
            pair: vec![],
            special_tokens: HashMap::new(),
        });
        let out = pp.post_process_pair(vec![0], vec![1], true);
        assert_eq!(out.ids, Vec::<u32>::new());
    }

    #[test]
    fn sequence_chain_lets_template_merge_pair() {
        let pp = PostProcessor::Sequence(vec![
            PostProcessor::ByteLevel,
            PostProcessor::TemplateProcessing(pair_template()),
        ]);
        let out = pp.post_process_pair(vec![0, 1], vec![1, 0], true);
        assert_eq!(out.ids, vec![2, 0, 1, 3, 1, 0, 3]);
        assert_eq!(out.type_ids, vec![0, 0, 0, 1, 1, 1, 1]);
    }

    fn chained_pair_config(first_pair: Value, second_pair: Value) -> Value {
        json!({
            "pre_tokenizer": {"type": "WhitespaceSplit"},
            "model": {"type": "BPE", "vocab": {"a": 0, "b": 1, "<s>": 2}, "merges": []},
            "post_processor": {"type": "Sequence", "processors": [
                {"type": "TemplateProcessing",
                 "single": [{"Sequence": {"id": "A", "type_id": 0}}],
                 "pair": first_pair,
                 "special_tokens": {"<s>": {"id": "<s>", "ids": [2], "tokens": ["<s>"]}}},
                {"type": "TemplateProcessing",
                 "single": [{"Sequence": {"id": "A", "type_id": 0}}],
                 "pair": second_pair,
                 "special_tokens": {"<s>": {"id": "<s>", "ids": [2], "tokens": ["<s>"]}}}
            ]}
        })
    }

    fn assert_pair_matches_hf(config: &Value) {
        let tokenizer = Tokenizer::from_json(config.clone()).unwrap();
        let reference =
            tokenizers::Tokenizer::from_bytes(serde_json::to_vec(config).unwrap()).unwrap();
        for add_special_tokens in [true, false] {
            let actual = tokenizer.encode_pair("a", "b", add_special_tokens).unwrap();
            let expected = reference.encode(("a", "b"), add_special_tokens).unwrap();
            assert_eq!(actual.ids, expected.get_ids());
            assert_eq!(actual.type_ids, expected.get_type_ids());
            assert_eq!(
                actual.special_tokens_mask,
                expected.get_special_tokens_mask()
            );
        }
    }

    #[test]
    fn sequence_pair_preserves_template_piece_arity() {
        let config = chained_pair_config(
            json!([
                {"Sequence": {"id": "A", "type_id": 0}},
                {"Sequence": {"id": "B", "type_id": 1}}
            ]),
            json!([
                {"SpecialToken": {"id": "<s>", "type_id": 0}},
                {"Sequence": {"id": "A", "type_id": 0}},
                {"Sequence": {"id": "B", "type_id": 1}}
            ]),
        );
        assert_pair_matches_hf(&config);

        let directory =
            std::env::temp_dir().join(format!("snaptokens-sequence-pair-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("tokenizer.json");
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let cached = Tokenizer::load_file_with_st_cache(&path).unwrap();
        let direct = Tokenizer::load_file_with_st_cache(directory.join("tokenizer.st")).unwrap();
        for add_special_tokens in [true, false] {
            let expected = if add_special_tokens {
                PostProcessed {
                    ids: vec![2, 0, 1],
                    type_ids: vec![0, 0, 1],
                    special_tokens_mask: vec![1, 0, 0],
                }
            } else {
                PostProcessed {
                    ids: vec![0, 1],
                    type_ids: vec![0, 1],
                    special_tokens_mask: vec![0, 0],
                }
            };
            assert_eq!(
                cached.encode_pair("a", "b", add_special_tokens).unwrap(),
                expected
            );
            assert_eq!(
                direct.encode_pair("a", "b", add_special_tokens).unwrap(),
                expected
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn sequence_pair_preserves_repeated_pieces_and_upstream_masks() {
        for (first_pair, second_pair) in [
            (
                json!([
                    {"Sequence": {"id": "A", "type_id": 0}},
                    {"Sequence": {"id": "A", "type_id": 1}}
                ]),
                json!([
                    {"SpecialToken": {"id": "<s>", "type_id": 0}},
                    {"Sequence": {"id": "B", "type_id": 1}},
                    {"Sequence": {"id": "A", "type_id": 0}}
                ]),
            ),
            (
                json!([
                    {"SpecialToken": {"id": "<s>", "type_id": 0}},
                    {"Sequence": {"id": "A", "type_id": 0}}
                ]),
                json!([
                    {"Sequence": {"id": "B", "type_id": 1}},
                    {"Sequence": {"id": "A", "type_id": 0}}
                ]),
            ),
        ] {
            assert_pair_matches_hf(&chained_pair_config(first_pair, second_pair));
        }
    }

    #[test]
    fn single_meta_stamps_template_type_ids_and_mask() {
        // Hugging Face stamps template type IDs on singles too: $A:0 </s>:1.
        let pp = PostProcessor::TemplateProcessing(TemplateProcessing {
            single: vec![
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 0,
                },
                TemplatePiece::SpecialToken {
                    id: "</s>".into(),
                    type_id: 1,
                },
            ],
            pair: vec![],
            special_tokens: HashMap::from([("</s>".to_string(), vec![3])]),
        });
        let with = pp.post_process_single_meta(vec![0, 1], true);
        assert_eq!(with.ids, vec![0, 1, 3]);
        assert_eq!(with.type_ids, vec![0, 0, 1]);
        assert_eq!(with.special_tokens_mask, vec![0, 0, 1]);
        let without = pp.post_process_single_meta(vec![0, 1], false);
        assert_eq!(without.ids, vec![0, 1]);
        assert_eq!(without.type_ids, vec![0, 0]);
        assert_eq!(without.special_tokens_mask, vec![0, 0]);
    }

    #[test]
    fn single_meta_type_stamp_applies_without_special_tokens() {
        // Hugging Face applies the template minus specials, so $A:1 still types 1.
        let pp = PostProcessor::TemplateProcessing(TemplateProcessing {
            single: vec![TemplatePiece::Sequence {
                id: SequenceId::A,
                type_id: 1,
            }],
            pair: vec![],
            special_tokens: HashMap::new(),
        });
        let out = pp.post_process_single_meta(vec![0, 1], false);
        assert_eq!(out.ids, vec![0, 1]);
        assert_eq!(out.type_ids, vec![1, 1]);
    }

    #[test]
    fn single_meta_falls_back_when_replay_diverges() {
        // A repeated-A template duplicates IDs only in the metadata replay when
        // specials are off; IDs must follow the ID-only path with zero metadata.
        let pp = PostProcessor::TemplateProcessing(TemplateProcessing {
            single: vec![
                TemplatePiece::Sequence {
                    id: SequenceId::A,
                    type_id: 1,
                };
                2
            ],
            pair: vec![],
            special_tokens: HashMap::new(),
        });
        let out = pp.post_process_single_meta(vec![7, 8], false);
        assert_eq!(out.ids, vec![7, 8]);
        assert_eq!(out.type_ids, vec![0, 0]);
    }

    #[test]
    fn single_meta_is_zero_never_hides_stamped_metadata() {
        // The zero-metadata fast path is only sound if every processor it
        // reports as zero really does replay to zero type IDs and mask.
        fn assert_sound(pp: &PostProcessor) {
            for add_special_tokens in [true, false] {
                if !pp.single_meta_is_zero(add_special_tokens) {
                    continue;
                }
                let out = pp.post_process_single_meta(vec![7, 8], add_special_tokens);
                assert!(
                    out.type_ids.iter().all(|&type_id| type_id == 0),
                    "hidden type IDs for {pp:?}"
                );
                assert!(
                    out.special_tokens_mask.iter().all(|&mask| mask == 0),
                    "hidden special-token mask for {pp:?}"
                );
                assert_eq!(
                    out.ids,
                    pp.post_process_single(vec![7, 8], add_special_tokens)
                );
            }
        }

        let template = |single: Vec<TemplatePiece>, specials: &[(&str, Vec<u32>)]| {
            PostProcessor::TemplateProcessing(TemplateProcessing {
                single,
                pair: vec![],
                special_tokens: specials
                    .iter()
                    .map(|(name, ids)| ((*name).to_string(), ids.clone()))
                    .collect(),
            })
        };
        let sequence = |type_id| TemplatePiece::Sequence {
            id: SequenceId::A,
            type_id,
        };
        let special = |type_id| TemplatePiece::SpecialToken {
            id: "<s>".into(),
            type_id,
        };
        let specs = [("<s>", vec![1u32])];

        assert_sound(&PostProcessor::ByteLevel);
        assert_sound(&template(vec![sequence(0)], &[]));
        assert_sound(&template(vec![special(0), sequence(0)], &specs));
        assert_sound(&template(vec![sequence(1)], &[]));
        assert_sound(&template(vec![special(1), sequence(0)], &specs));
        assert_sound(&PostProcessor::Sequence(vec![
            PostProcessor::ByteLevel,
            template(vec![special(0), sequence(0)], &specs),
        ]));

        // A stamped type ID and an inserted special token must stay materialized.
        assert!(!template(vec![special(1), sequence(0)], &specs).single_meta_is_zero(true));
        assert!(!template(vec![special(0), sequence(0)], &specs).single_meta_is_zero(true));
        assert!(!template(vec![sequence(1)], &[]).single_meta_is_zero(false));
        assert!(template(vec![special(0), sequence(0)], &specs).single_meta_is_zero(false));
    }

    #[test]
    fn tokenizer_encode_pair_matches_hugging_face_probe() {
        let tokenizer = Tokenizer::from_json(json!({
            "pre_tokenizer": {"type": "WhitespaceSplit"},
            "model": {"type":"BPE","vocab":{"a":0,"b":1,"<s>":2,"</s>":3},"merges":[]},
            "post_processor": {"type":"TemplateProcessing",
                "single":[{"SpecialToken":{"id":"<s>","type_id":0}},{"Sequence":{"id":"A","type_id":0}}],
                "pair":[{"SpecialToken":{"id":"<s>","type_id":0}},{"Sequence":{"id":"A","type_id":0}},
                        {"SpecialToken":{"id":"</s>","type_id":1}},{"Sequence":{"id":"B","type_id":1}},
                        {"SpecialToken":{"id":"</s>","type_id":1}}],
                "special_tokens":{"<s>":{"id":"<s>","ids":[2],"tokens":["<s>"]},
                                   "</s>":{"id":"</s>","ids":[3],"tokens":["</s>"]}}}
        }))
        .unwrap();
        let out = tokenizer.encode_pair("a b", "b a", true).unwrap();
        assert_eq!(out.ids, vec![2, 0, 1, 3, 1, 0, 3]);
        assert_eq!(out.type_ids, vec![0, 0, 0, 1, 1, 1, 1]);
        assert_eq!(out.special_tokens_mask, vec![1, 0, 0, 1, 0, 0, 1]);
    }

    #[test]
    fn tokenizer_without_post_processor_concatenates_pair() {
        let tokenizer = Tokenizer::from_json(json!({
            "pre_tokenizer": {"type": "WhitespaceSplit"},
            "model": {"type":"BPE","vocab":{"a":0,"b":1},"merges":[]}
        }))
        .unwrap();
        let out = tokenizer.encode_pair("a b", "b a", true).unwrap();
        assert_eq!(out.ids, vec![0, 1, 1, 0]);
        assert_eq!(out.type_ids, vec![0, 0, 1, 1]);
        assert_eq!(out.special_tokens_mask, vec![0, 0, 0, 0]);
    }

    #[test]
    fn as_simple_single_wrap_matches_post_process_single() {
        let seq_a = |type_id| TemplatePiece::Sequence {
            id: SequenceId::A,
            type_id,
        };
        let sp = |id: &str, type_id| TemplatePiece::SpecialToken {
            id: id.into(),
            type_id,
        };
        let specials = HashMap::from([
            ("<s>".to_string(), vec![1]),
            ("</s>".to_string(), vec![2]),
            ("[CLS]".to_string(), vec![101]),
            ("[SEP]".to_string(), vec![102]),
            ("<multi>".to_string(), vec![7, 8]),
            ("<empty>".to_string(), vec![]),
        ]);
        let tp = |single| {
            PostProcessor::TemplateProcessing(TemplateProcessing {
                single,
                pair: vec![],
                special_tokens: specials.clone(),
            })
        };

        let cases: Vec<(PostProcessor, Vec<u32>, Vec<u32>, bool)> = vec![
            (PostProcessor::ByteLevel, vec![], vec![], true),
            (tp(vec![seq_a(0)]), vec![], vec![], true),
            (tp(vec![sp("<s>", 0), seq_a(0)]), vec![1], vec![], true),
            (tp(vec![seq_a(0), sp("</s>", 1)]), vec![], vec![2], true),
            (
                tp(vec![sp("[CLS]", 0), seq_a(1), sp("[SEP]", 1)]),
                vec![101],
                vec![102],
                true,
            ),
            (
                tp(vec![
                    sp("<missing>", 0),
                    sp("<empty>", 0),
                    sp("<s>", 0),
                    seq_a(0),
                ]),
                vec![1],
                vec![],
                true,
            ),
            (
                tp(vec![
                    sp("<s>", 0),
                    sp("<multi>", 0),
                    seq_a(0),
                    sp("</s>", 0),
                    sp("[SEP]", 0),
                ]),
                vec![1, 7, 8],
                vec![2, 102],
                false,
            ),
            (PostProcessor::Sequence(vec![]), vec![], vec![], true),
            (
                PostProcessor::Sequence(vec![
                    PostProcessor::ByteLevel,
                    tp(vec![sp("<s>", 0), seq_a(0)]),
                    PostProcessor::ByteLevel,
                ]),
                vec![1],
                vec![],
                true,
            ),
            // Outer step wraps inner step: p_outer ++ p_inner and s_inner ++ s_outer.
            (
                PostProcessor::Sequence(vec![
                    tp(vec![sp("<s>", 0), seq_a(0), sp("</s>", 0)]),
                    tp(vec![sp("[CLS]", 0), seq_a(0), sp("[SEP]", 0)]),
                ]),
                vec![101, 1],
                vec![2, 102],
                false,
            ),
        ];

        for (pp, expected_prefix, expected_suffix, expect_borrowed) in cases {
            let (prefix, suffix) = pp
                .as_simple_single_wrap()
                .unwrap_or_else(|| panic!("expected wrap for {pp:?}"));
            assert_eq!(prefix.as_ref(), expected_prefix.as_slice());
            assert_eq!(suffix.as_ref(), expected_suffix.as_slice());
            if expect_borrowed {
                assert!(
                    matches!(prefix, Cow::Borrowed(_)),
                    "expected borrowed prefix"
                );
                assert!(
                    matches!(suffix, Cow::Borrowed(_)),
                    "expected borrowed suffix"
                );
            }
            for payload in [vec![], vec![10, 20, 30]] {
                let mut wrapped = prefix.to_vec();
                wrapped.extend_from_slice(&payload);
                wrapped.extend_from_slice(&suffix);
                assert_eq!(wrapped, pp.post_process_single(payload, true));
            }
        }
    }

    #[test]
    fn as_simple_single_wrap_rejects_non_wrapping_templates() {
        let tp = |single| {
            PostProcessor::TemplateProcessing(TemplateProcessing {
                single,
                pair: vec![],
                special_tokens: HashMap::from([("<s>".to_string(), vec![1])]),
            })
        };
        let seq_a = TemplatePiece::Sequence {
            id: SequenceId::A,
            type_id: 0,
        };
        let seq_b = TemplatePiece::Sequence {
            id: SequenceId::B,
            type_id: 0,
        };
        let bos = TemplatePiece::SpecialToken {
            id: "<s>".into(),
            type_id: 0,
        };

        for pp in [
            tp(vec![]),
            tp(vec![bos.clone()]),
            tp(vec![seq_b.clone()]),
            tp(vec![seq_a.clone(), seq_a.clone()]),
            tp(vec![seq_a.clone(), seq_b]),
            PostProcessor::Sequence(vec![
                PostProcessor::ByteLevel,
                tp(vec![seq_a.clone(), seq_a]),
            ]),
        ] {
            assert_eq!(pp.as_simple_single_wrap(), None, "expected None for {pp:?}");
        }
    }
}

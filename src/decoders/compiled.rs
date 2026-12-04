//! Per-ID decoded byte tables for the decoder pipelines whose steps act on
//! each token independently, built lazily on the first decode.

use super::{
    Decoder, byte_fallback::parse_byte_token_bytes, byte_level::append_decoded_token,
    byte_level::utf8_lossy,
};
use crate::{
    added_tokens::{AddedLookup, AddedTokens},
    models::Model,
};

// `ends[id + 1]` packs the end offset of `id` with these flags; `ends[id]` is its start.
const SPECIAL: u32 = 1 << 31;
const ABSENT: u32 = 1 << 30;
const BYTE: u32 = 1 << 29;
const OFFSET: u32 = BYTE - 1;
/// Added IDs at most this far past the model vocabulary extend the table;
/// sparser IDs are decoded on demand.
const MAX_ADDED_TAIL: usize = 1 << 16;

/// A decoder pipeline reduced to an independent per-token transform.
enum Plan {
    /// `ByteLevel`: GPT-2 characters back to raw bytes, per whole token.
    ByteLevel,
    /// `Replace(literal) → ByteFallback [→ Fuse]`: a replaced token or one fallback byte.
    ByteFallback {
        needle: Box<[u8]>,
        replacement: Box<[u8]>,
    },
    /// `Metaspace`: markers become spaces, except in the first surviving token
    /// when `strip_first` is set, where they are dropped.
    Metaspace {
        marker: Box<[u8]>,
        strip_first: bool,
    },
}

impl Plan {
    fn from_decoder(decoder: &Decoder) -> Option<Self> {
        match decoder {
            Decoder::ByteLevel(_) => Some(Self::ByteLevel),
            Decoder::Metaspace(metaspace) => {
                let (marker, strip_first) = metaspace.decode_marker();
                let mut buffer = [0; 4];
                Some(Self::Metaspace {
                    marker: marker.encode_utf8(&mut buffer).as_bytes().into(),
                    strip_first,
                })
            }
            Decoder::Sequence(steps) => match steps.as_slice() {
                [step] => Self::from_decoder(step),
                // A trailing Fuse only joins pieces, which decoding does anyway.
                [Decoder::Replace(replace), Decoder::ByteFallback(_)]
                | [
                    Decoder::Replace(replace),
                    Decoder::ByteFallback(_),
                    Decoder::Fuse,
                ] => {
                    let (needle, replacement) = replace.literal_parts()?;
                    // An empty needle also rewrites around every character; keep it generic.
                    (!needle.is_empty()).then(|| Self::ByteFallback {
                        needle: needle.as_bytes().into(),
                        replacement: replacement.as_bytes().into(),
                    })
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// Appends the decoded form of one token and returns `BYTE` for a fallback byte,
    /// which is then the single appended byte.
    fn append(&self, token: &[u8], out: &mut Vec<u8>) -> u32 {
        match self {
            Self::ByteLevel => {
                append_decoded_token(token, out);
                0
            }
            Self::ByteFallback {
                needle,
                replacement,
            } => {
                let start = out.len();
                // Hugging Face's Replace decoder leaves empty tokens untouched.
                if !token.is_empty() {
                    append_replaced(token, needle, replacement, out);
                }
                match parse_byte_token_bytes(&out[start..]) {
                    Some(byte) => {
                        out.truncate(start);
                        out.push(byte);
                        BYTE
                    }
                    None => 0,
                }
            }
            Self::Metaspace { marker, .. } => {
                append_replaced(token, marker, b" ", out);
                0
            }
        }
    }
}

/// Appends `token` with every non-overlapping, non-empty `needle` match replaced, left to right.
///
/// The needle and token are valid UTF-8, so byte matches fall on character
/// boundaries exactly where `str::match_indices` finds them. A first-byte scan
/// plus verification beats a substring searcher on short vocabulary tokens.
fn append_replaced(token: &[u8], needle: &[u8], replacement: &[u8], out: &mut Vec<u8>) {
    let mut previous_end = 0;
    let mut cursor = 0;
    while token.len() - cursor >= needle.len() {
        let Some(offset) =
            memchr::memchr(needle[0], &token[cursor..token.len() + 1 - needle.len()])
        else {
            break;
        };
        let start = cursor + offset;
        if token[start..].starts_with(needle) {
            out.extend_from_slice(&token[previous_end..start]);
            out.extend_from_slice(replacement);
            previous_end = start + needle.len();
            cursor = previous_end;
        } else {
            cursor = start + 1;
        }
    }
    out.extend_from_slice(&token[previous_end..]);
}

/// Resolves token text exactly like the generic decode path: special added
/// tokens are skipped on request, other added tokens override the model.
#[inline]
pub(crate) fn token_bytes<'a>(
    added: Option<&'a AddedTokens>,
    model: &'a Model,
    id: u32,
    skip_special: bool,
) -> Option<&'a [u8]> {
    match added.map_or(AddedLookup::Absent, |added| {
        added.decode_lookup(id, skip_special)
    }) {
        AddedLookup::Skip => None,
        AddedLookup::Token(token) => Some(token.as_bytes()),
        AddedLookup::Absent => model.id_to_token_bytes(id),
    }
}

/// Every in-range ID's decoded bytes packed into one arena.
pub(crate) struct CompiledDecoder {
    plan: Plan,
    bytes: Vec<u8>,
    ends: Vec<u32>,
}

impl CompiledDecoder {
    /// Pre-decodes the vocabulary when every decoder step is per-token.
    pub(crate) fn compile(
        decoder: &Decoder,
        added: Option<&AddedTokens>,
        model: &Model,
    ) -> Option<Self> {
        let plan = Plan::from_decoder(decoder)?;
        let model_len = model.vocab_size();
        let added_end = added.map_or(0, AddedTokens::id_end);
        let len = if added_end > model_len && added_end - model_len <= MAX_ADDED_TAIL {
            added_end
        } else {
            model_len
        };
        let len = u32::try_from(len).ok()?;
        let mut bytes = Vec::new();
        let mut ends = Vec::with_capacity(len as usize + 1);
        ends.push(0);
        for id in 0..len {
            let (token, special) = match token_bytes(added, model, id, true) {
                Some(token) => (Some(token), 0),
                // Only special added tokens are skipped; resolve their text unfiltered.
                None => (token_bytes(added, model, id, false), SPECIAL),
            };
            let flags = match token {
                None => ABSENT,
                Some(token) => plan.append(token, &mut bytes) | special,
            };
            let end = u32::try_from(bytes.len())
                .ok()
                .filter(|&end| end <= OFFSET)?;
            ends.push(end | flags);
        }
        bytes.shrink_to_fit();
        Some(Self { plan, bytes, ends })
    }

    /// Returns the arena span start and flagged end of an in-table ID.
    #[inline(always)]
    fn span(&self, id: u32) -> Option<(usize, u32)> {
        let index = id as usize;
        match *self.ends.get(index..index.wrapping_add(2))? {
            [start, end] => Some(((start & OFFSET) as usize, end)),
            _ => None,
        }
    }

    #[inline(always)]
    fn piece(&self, start: usize, end: u32) -> &[u8] {
        &self.bytes[start..(end & OFFSET) as usize]
    }

    /// Decodes IDs with the same output as the generic decoder pipeline.
    pub(crate) fn decode(
        &self,
        ids: &[u32],
        skip_special: bool,
        added: Option<&AddedTokens>,
        model: &Model,
    ) -> String {
        let skip_mask = ABSENT | if skip_special { SPECIAL } else { 0 };
        // Size the output exactly from the table; filtered rows allocate nothing.
        let capacity = ids
            .iter()
            .filter_map(|&id| self.span(id))
            .filter(|&(_, end)| end & skip_mask == 0)
            .map(|(start, end)| (end & OFFSET) as usize - start)
            .sum();
        let mut out = Vec::with_capacity(capacity);
        let lookup = |id| token_bytes(added, model, id, skip_special);
        match &self.plan {
            Plan::ByteLevel => self.decode_concat(ids, skip_mask, &lookup, &mut out),
            Plan::Metaspace {
                marker,
                strip_first,
            } => {
                // Only the first surviving token treats markers differently.
                let first = ids.iter().position(|&id| lookup(id).is_some());
                if let Some(index) = first {
                    let token = lookup(ids[index]).unwrap_or_default();
                    let replacement: &[u8] = if *strip_first { b"" } else { b" " };
                    append_replaced(token, marker, replacement, &mut out);
                    self.decode_concat(&ids[index + 1..], skip_mask, &lookup, &mut out);
                }
            }
            Plan::ByteFallback { .. } => {
                self.decode_byte_runs(ids, skip_mask, &lookup, &mut out);
            }
        }
        // Retained capacity stays bounded when decoded text is much shorter than sized.
        if out.capacity() > out.len().saturating_mul(2).saturating_add(64) {
            out.shrink_to_fit();
        }
        utf8_lossy(out)
    }

    fn decode_concat<'a>(
        &self,
        ids: &[u32],
        skip_mask: u32,
        lookup: &impl Fn(u32) -> Option<&'a [u8]>,
        out: &mut Vec<u8>,
    ) {
        for &id in ids {
            match self.span(id) {
                Some((start, end)) => {
                    if end & skip_mask == 0 {
                        out.extend_from_slice(self.piece(start, end));
                    }
                }
                None => {
                    self.append_untabled(lookup(id), out);
                }
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn append_untabled(&self, token: Option<&[u8]>, out: &mut Vec<u8>) -> u32 {
        token.map_or(ABSENT, |token| self.plan.append(token, out))
    }

    fn decode_byte_runs<'a>(
        &self,
        ids: &[u32],
        skip_mask: u32,
        lookup: &impl Fn(u32) -> Option<&'a [u8]>,
        out: &mut Vec<u8>,
    ) {
        // A run of fallback bytes is written straight into `out` from `run_start`.
        let mut run_start = None;
        let mut scratch = Vec::new();
        for &id in ids {
            let (piece, flags) = match self.span(id) {
                Some((start, end)) => (self.piece(start, end), end),
                None => {
                    scratch.clear();
                    let flags = self.append_untabled(lookup(id), &mut scratch);
                    (scratch.as_slice(), flags)
                }
            };
            if flags & skip_mask != 0 {
                continue;
            }
            if flags & BYTE != 0 {
                run_start.get_or_insert(out.len());
                out.push(piece[0]);
                continue;
            }
            if let Some(start) = run_start.take() {
                finish_byte_run(out, start);
            }
            out.extend_from_slice(piece);
        }
        if let Some(start) = run_start {
            finish_byte_run(out, start);
        }
    }
}

/// Keeps a valid UTF-8 byte run, or replaces it with one U+FFFD per byte as
/// Hugging Face's ByteFallback does.
fn finish_byte_run(out: &mut Vec<u8>, start: usize) {
    if std::str::from_utf8(&out[start..]).is_ok() {
        return;
    }
    let count = out.len() - start;
    out.truncate(start);
    for _ in 0..count {
        out.extend_from_slice("\u{FFFD}".as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::Tokenizer;
    use crate::pre_tokenizers::byte_level::BYTE_TO_CHAR;

    fn byte_level_text(bytes: &[u8]) -> String {
        bytes
            .iter()
            .map(|&byte| BYTE_TO_CHAR[byte as usize])
            .collect()
    }

    /// Model tokens shared by every decoder shape: markers, byte tokens,
    /// unmapped characters, empty text, and malformed byte-level pieces.
    fn vocabulary() -> Vec<String> {
        let mut tokens: Vec<String> = [
            "",
            "a",
            "b",
            "ab",
            "Ġ",
            "Ġhello",
            "Ġ叫",
            "叫",
            " raw space",
            "▁",
            "▁a",
            "x▁y▁",
            "▁▁",
            "~",
            "~a~",
            "é",
            "<0x61>",
            "<0xE5>",
            "<0x8f>",
            "<0xab>",
            "<0xff>",
            "<0x+a>",
            "<0x+F>",
            "<0xé>",
            "<0x-1>",
            "<0x0A>",
            "X",
            "|",
            "\u{00ad}",
            "🦀",
        ]
        .map(str::to_owned)
        .to_vec();
        for bytes in [
            b"\xe2\x82\xac".as_slice(),
            b"\xe2\x82",
            b"\xac",
            b"\xf0\x9f",
            b"\x99\x82",
            b"\xff\xfe",
            b"\xc3",
            b"\xed\xa0\x80",
        ] {
            tokens.push(byte_level_text(bytes));
        }
        tokens
    }

    fn added(id: usize, content: &str, special: bool) -> Value {
        json!({"id": id, "content": content, "special": special, "single_word": false,
            "lstrip": false, "rstrip": false, "normalized": false})
    }

    fn decoders() -> Vec<Value> {
        let byte_level = json!({"type": "ByteLevel", "add_prefix_space": false,
            "trim_offsets": false, "use_regex": false});
        let fallback = json!({"type": "ByteFallback"});
        let fuse = json!({"type": "Fuse"});
        let mut decoders = vec![
            byte_level.clone(),
            json!({"type": "Sequence", "decoders": [byte_level]}),
        ];
        for marker in ["▁", " ", "~", "é", "🦀"] {
            for scheme in ["always", "never"] {
                let metaspace = json!({"type": "Metaspace", "replacement": marker,
                    "prepend_scheme": scheme, "split": true});
                decoders.push(metaspace.clone());
                decoders.push(json!({"type": "Sequence", "decoders": [metaspace]}));
            }
        }
        for (needle, content) in [("▁", " "), ("X", "<0x+a>"), ("<0", "("), ("a", "")] {
            let replace = json!({"type": "Replace", "pattern": {"String": needle},
                "content": content});
            decoders.push(json!({"type": "Sequence",
                "decoders": [replace.clone(), fallback.clone(), fuse.clone()]}));
            decoders.push(json!({"type": "Sequence",
                "decoders": [replace, fallback.clone()]}));
        }
        decoders
    }

    fn config(model: &str, decoder: &Value, extra_added: &[Value]) -> Value {
        let tokens = vocabulary();
        let model = if model == "BPE" {
            let vocab: serde_json::Map<String, Value> = tokens
                .iter()
                .enumerate()
                .map(|(id, token)| (token.clone(), json!(id)))
                .collect();
            json!({"type": "BPE", "vocab": vocab, "merges": []})
        } else {
            let vocab: Vec<Value> = tokens
                .iter()
                .enumerate()
                .map(|(id, token)| json!([token, -(id as f64)]))
                .collect();
            json!({"type": "Unigram", "vocab": vocab, "unk_id": 1, "byte_fallback": false})
        };
        let n = tokens.len();
        let mut added_tokens = vec![
            added(n, "<s>", true),
            added(n + 1, "▁addedĠ", false),
            // Hugging Face skips special tokens by text, so keep their text out of the vocabulary.
            added(n + 2, "<0x0B>", true),
            added(n + 3, "<0x8E>", false),
        ];
        added_tokens.extend_from_slice(extra_added);
        json!({"version": "1.0", "model": model, "added_tokens": added_tokens,
            "decoder": decoder})
    }

    /// Deterministic ID rows mixing vocabulary, added, gap, and unknown IDs.
    fn id_rows(max_id: u32, extra: &[u32]) -> Vec<Vec<u32>> {
        let mut rows = vec![vec![], vec![u32::MAX], vec![0], vec![0, 0]];
        let mut state = 0x9e37_79b9_u32;
        for len in 1..48 {
            let mut row = Vec::with_capacity(len);
            for _ in 0..len {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                row.push(match state % 16 {
                    0 => u32::MAX,
                    1 if !extra.is_empty() => extra[(state as usize >> 8) % extra.len()],
                    _ => (state >> 8) % (max_id + 3),
                });
            }
            rows.push(row);
        }
        rows
    }

    #[test]
    fn byte_replacement_matches_str_replace() {
        for input in [
            "",
            "a",
            "é",
            "ababa",
            "aaaa",
            "aé中é",
            "🚀🚀",
            "\0a\0",
            "▁▁x▁",
        ] {
            for needle in ["a", "aba", "aa", "é", "🚀", "\0", "▁", "missing"] {
                for replacement in ["", " ", "中中"] {
                    let mut out = b"prefix".to_vec();
                    super::append_replaced(
                        input.as_bytes(),
                        needle.as_bytes(),
                        replacement.as_bytes(),
                        &mut out,
                    );
                    assert_eq!(
                        out,
                        format!("prefix{}", input.replace(needle, replacement)).into_bytes(),
                        "{input:?} {needle:?} {replacement:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn compiled_table_matches_hugging_face_and_generic_pipeline() {
        let n = vocabulary().len() as u32;
        for model in ["BPE", "Unigram"] {
            for decoder in decoders() {
                let config = config(model, &decoder, &[]);
                let tokenizer = Tokenizer::from_json(config.clone()).unwrap();
                let reference =
                    tokenizers::Tokenizer::from_bytes(serde_json::to_vec(&config).unwrap())
                        .unwrap();
                assert!(tokenizer.compiled_decoder.get().is_none());
                for ids in id_rows(n + 3, &[]) {
                    for skip in [false, true] {
                        let actual = tokenizer.decode(&ids, skip).unwrap();
                        assert_eq!(
                            actual,
                            reference.decode(&ids, skip).unwrap(),
                            "{model} {decoder} {ids:?} skip={skip}"
                        );
                        assert_eq!(actual, tokenizer.decode_generic(&ids, skip).unwrap());
                    }
                }
                assert!(
                    tokenizer.compiled_decoder.get().unwrap().is_some(),
                    "{decoder} should compile"
                );
            }
        }
    }

    #[test]
    fn compiled_table_preserves_overrides_gaps_and_sparse_added_ids() {
        let n = vocabulary().len();
        let far = n + super::MAX_ADDED_TAIL + 7;
        let extra = [
            // Overrides model IDs, including a byte token and the empty token.
            added(1, "▁override", false),
            added(16, "<0xff>", true),
            added(0, "Ġ", false),
            // A tabled gap ID beyond the vocabulary, then an untabled sparse ID.
            added(n + 10, "~gap~", true),
            added(far, "<0x61>", false),
        ];
        let extra_ids = [
            0,
            1,
            16,
            (n + 10) as u32,
            far as u32,
            far as u32 - 1,
            n as u32 + 9,
        ];
        for model in ["BPE", "Unigram"] {
            for decoder in decoders() {
                let tokenizer = Tokenizer::from_json(config(model, &decoder, &extra)).unwrap();
                for ids in id_rows(n as u32 + 3, &extra_ids) {
                    for skip in [false, true] {
                        assert_eq!(
                            tokenizer.decode(&ids, skip).unwrap(),
                            tokenizer.decode_generic(&ids, skip).unwrap(),
                            "{model} {decoder} {ids:?} skip={skip}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn unsupported_decoders_stay_generic_and_encode_never_compiles() {
        let regex = json!({"type": "Sequence", "decoders": [
            {"type": "Replace", "pattern": {"Regex": "a+"}, "content": "-"},
            {"type": "ByteFallback"}, {"type": "Fuse"}]});
        let empty_needle = json!({"type": "Sequence", "decoders": [
            {"type": "Replace", "pattern": {"String": ""}, "content": "-"},
            {"type": "ByteFallback"}]});
        let fuse_first = json!({"type": "Sequence", "decoders": [
            {"type": "Fuse"}, {"type": "Replace", "pattern": {"String": "ab"}, "content": "x"}]});
        for decoder in [regex, empty_needle, fuse_first, json!({"type": "Fuse"})] {
            let config = config("BPE", &decoder, &[]);
            let tokenizer = Tokenizer::from_json(config.clone()).unwrap();
            let reference =
                tokenizers::Tokenizer::from_bytes(serde_json::to_vec(&config).unwrap()).unwrap();
            tokenizer.encode("ab", false).unwrap();
            assert!(tokenizer.compiled_decoder.get().is_none());
            for ids in [vec![1, 2], vec![3, 0, 16, 1], vec![2, 2, 1]] {
                for skip in [false, true] {
                    assert_eq!(
                        tokenizer.decode(&ids, skip).unwrap(),
                        reference.decode(&ids, skip).unwrap()
                    );
                }
            }
            assert!(tokenizer.compiled_decoder.get().unwrap().is_none());
        }
    }

    #[test]
    fn byte_runs_and_skipped_rows_allocate_like_the_pipeline() {
        let decoder = json!({"type": "Sequence", "decoders": [
            {"type": "Replace", "pattern": {"String": "▁"}, "content": " "},
            {"type": "ByteFallback"}, {"type": "Fuse"}]});
        let tokenizer = Tokenizer::from_json(config("BPE", &decoder, &[])).unwrap();
        let n = vocabulary().len() as u32;
        // <0xE5> <0x8f> <0xab> is "叫"; an empty token or skipped special splits runs.
        assert_eq!(tokenizer.decode(&[17, 18, 19], false).unwrap(), "叫");
        assert_eq!(tokenizer.decode(&[17, 0, 18, 19], false).unwrap(), "���");
        assert_eq!(tokenizer.decode(&[17, n, 18, 19], true).unwrap(), "叫");
        assert_eq!(tokenizer.decode(&[16, 21, 22], false).unwrap(), "a\n\u{f}");
        let skipped = tokenizer.decode(&[n, n, u32::MAX], true).unwrap();
        assert_eq!(skipped, "");
        assert_eq!(skipped.capacity(), 0);
    }

    #[test]
    fn parallel_decode_batch_matches_serial_rows() {
        let decoder = json!({"type": "ByteLevel", "add_prefix_space": false,
            "trim_offsets": false, "use_regex": false});
        let config = config("BPE", &decoder, &[]);
        let tokenizer = Tokenizer::from_json(config.clone()).unwrap();
        let reference =
            tokenizers::Tokenizer::from_bytes(serde_json::to_vec(&config).unwrap()).unwrap();
        let n = vocabulary().len() as u32;
        let rows: Vec<Vec<u32>> = (0..96)
            .flat_map(|_| id_rows(n + 3, &[]))
            .collect::<Vec<_>>();
        let borrowed: Vec<&[u32]> = rows.iter().map(Vec::as_slice).collect();
        assert!(
            borrowed.iter().map(|row| row.len()).sum::<usize>()
                >= super::super::super::PARALLEL_DECODE_MIN_IDS
        );
        for skip in [false, true] {
            let batch = tokenizer.decode_batch(&borrowed, skip).unwrap();
            let serial: Vec<String> = borrowed
                .iter()
                .map(|ids| tokenizer.decode(ids, skip).unwrap())
                .collect();
            assert_eq!(batch, serial);
            assert_eq!(
                batch,
                reference.decode_batch(&borrowed, skip).unwrap(),
                "skip={skip}"
            );
        }
    }
}

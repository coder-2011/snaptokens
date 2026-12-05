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
/// Pieces up to this long are copied as one fixed-width window: the arena is
/// padded by this much and decoding keeps this much spare output capacity.
const WINDOW: usize = 16;
/// Output is sized from the exact table length of this many IDs; shorter rows are sized exactly.
const SAMPLE_IDS: usize = 256;
/// Caps the extrapolated reserve so a skewed sample cannot reserve a huge buffer up front.
const MAX_EXTRAPOLATED: usize = 1 << 26;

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
        bytes.resize(bytes.len() + WINDOW, 0);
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

    pub(crate) fn is_byte_level(&self) -> bool {
        matches!(self.plan, Plan::ByteLevel)
    }

    /// Appends the raw bytes from a known ByteLevel table without a capacity pass.
    #[inline]
    pub(crate) fn append_byte_level_ids(
        &self,
        tokenizer: &crate::Tokenizer,
        ids: &[u32],
        skip_special: bool,
        out: &mut Vec<u8>,
    ) {
        let lookup = |id| {
            token_bytes(
                tokenizer.added_tokens.as_ref(),
                &tokenizer.model,
                id,
                skip_special,
            )
        };
        let skip_mask = ABSENT | if skip_special { SPECIAL } else { 0 };
        self.decode_concat(ids, skip_mask, &lookup, out);
    }

    /// Appends the raw bytes of `ids` when the table holds every one of them, so
    /// no tokenizer is needed; otherwise appends nothing and returns `false`.
    #[inline]
    pub(crate) fn append_tabled_byte_level_ids(
        &self,
        ids: &[u32],
        skip_special: bool,
        out: &mut Vec<u8>,
    ) -> bool {
        if !ids.iter().all(|&id| self.span(id).is_some()) {
            return false;
        }
        let skip_mask = ABSENT | if skip_special { SPECIAL } else { 0 };
        self.decode_concat(ids, skip_mask, &|_| None, out);
        true
    }

    /// Reads only the trailing arena bytes required to inspect a final UTF-8 scalar.
    pub(crate) fn byte_level_suffix<'a>(
        &self,
        tokenizer: &crate::Tokenizer,
        ids: &[u32],
        skip_special: bool,
        suffix: &'a mut [u8; 4],
    ) -> &'a [u8] {
        let skip_mask = ABSENT | if skip_special { SPECIAL } else { 0 };
        let mut start = suffix.len();
        let mut scratch = Vec::new();
        for &id in ids.iter().rev() {
            let piece = match self.span(id) {
                Some((start, end)) if end & skip_mask == 0 => self.piece(start, end),
                Some(_) => continue,
                None => {
                    scratch.clear();
                    let token = token_bytes(
                        tokenizer.added_tokens.as_ref(),
                        &tokenizer.model,
                        id,
                        skip_special,
                    );
                    self.append_untabled(token, &mut scratch);
                    &scratch
                }
            };
            let len = start.min(piece.len());
            suffix[start - len..start].copy_from_slice(&piece[piece.len() - len..]);
            start -= len;
            if start == 0 {
                break;
            }
        }
        &suffix[start..]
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
        if matches!(self.plan, Plan::ByteLevel | Plan::ByteFallback { .. }) {
            match *ids {
                [id] => {
                    if let Some((start, end)) = self.span(id)
                        && end & BYTE == 0
                    {
                        if end & skip_mask != 0 {
                            return String::new();
                        }
                        let piece = self.piece(start, end);
                        if piece.is_empty() {
                            return String::new();
                        }
                        return std::str::from_utf8(piece)
                            .map(str::to_owned)
                            .unwrap_or_else(|_| String::from_utf8_lossy(piece).into_owned());
                    }
                }
                [id0, id1] => {
                    if let (Some((s0, e0)), Some((s1, e1))) = (self.span(id0), self.span(id1))
                        && (e0 | e1) & BYTE == 0
                    {
                        let p0 = if e0 & skip_mask == 0 {
                            self.piece(s0, e0)
                        } else {
                            b""
                        };
                        let p1 = if e1 & skip_mask == 0 {
                            self.piece(s1, e1)
                        } else {
                            b""
                        };
                        let total = p0.len() + p1.len();
                        if total == 0 {
                            return String::new();
                        }
                        let mut buf = Vec::with_capacity(total);
                        buf.extend_from_slice(p0);
                        buf.extend_from_slice(p1);
                        return utf8_lossy(buf);
                    }
                }
                _ => {}
            }
        }
        // Allocated by the first surviving piece, so filtered rows allocate nothing.
        let mut out = Vec::new();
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
                    let rest = &ids[index + 1..];
                    let token = lookup(ids[index]).unwrap_or_default();
                    let replacement: &[u8] = if *strip_first { b"" } else { b" " };
                    if rest.is_empty() {
                        out.reserve_exact(token.len());
                        append_replaced(token, marker, replacement, &mut out);
                    } else if let &[next_id] = rest
                        && let Some((s1, e1)) = self.span(next_id)
                    {
                        let p1 = if e1 & skip_mask == 0 {
                            self.piece(s1, e1)
                        } else {
                            b""
                        };
                        out.reserve_exact(token.len() + p1.len());
                        append_replaced(token, marker, replacement, &mut out);
                        out.extend_from_slice(p1);
                    } else {
                        self.reserve_rest(&ids[index..], skip_mask, 0, &mut out);
                        append_replaced(token, marker, replacement, &mut out);
                        self.decode_concat(rest, skip_mask, &lookup, &mut out);
                    }
                }
            }
            Plan::ByteFallback { .. } => {
                self.decode_byte_runs(ids, skip_mask, &lookup, &mut out);
            }
        }
        if out.is_empty() {
            return String::new();
        }
        // Retained capacity stays bounded when decoded text is much shorter than sized.
        if out.capacity() > out.len().saturating_mul(2).saturating_add(64) {
            out.shrink_to_fit();
        }
        utf8_lossy(out)
    }

    fn table_len(&self, ids: &[u32], skip_mask: u32) -> usize {
        ids.iter()
            .filter_map(|&id| self.span(id))
            .filter(|&(_, end)| end & skip_mask == 0)
            .map(|(start, end)| (end & OFFSET) as usize - start)
            .sum()
    }

    /// Reserves for `rest`, the IDs from the current one on, by extrapolating its
    /// sampled table length with 1/8 headroom; regrowth by at least a quarter stays amortized.
    #[cold]
    #[inline(never)]
    fn reserve_rest(&self, rest: &[u32], skip_mask: u32, needed: usize, out: &mut Vec<u8>) {
        let sample = &rest[..rest.len().min(SAMPLE_IDS)];
        let sampled = self.table_len(sample, skip_mask);
        let unsampled = rest.len() - sample.len();
        let extrapolated =
            (sampled.saturating_mul(unsampled) / sample.len().max(1)).saturating_mul(9) / 8;
        let estimate = sampled.saturating_add(extrapolated.min(MAX_EXTRAPOLATED));
        out.reserve_exact(
            estimate
                .max(needed)
                .max(out.len() / 4)
                .saturating_add(WINDOW),
        );
    }

    /// Copies tabled pieces until an ID that is untabled, has a `stop_mask` flag,
    /// or no longer fits with `WINDOW` spare bytes; returns how many IDs it consumed.
    #[inline(always)]
    fn copy_pieces(&self, ids: &[u32], skip_mask: u32, stop_mask: u32, out: &mut Vec<u8>) -> usize {
        let (mut len, capacity, dst) = (out.len(), out.capacity(), out.as_mut_ptr());
        let mut consumed = 0;
        for &id in ids {
            let Some((start, end)) = self.span(id) else {
                break;
            };
            if end & skip_mask == 0 {
                let piece_len = (end & OFFSET) as usize - start;
                if end & stop_mask != 0 || capacity - len < piece_len + WINDOW {
                    break;
                }
                debug_assert!((end & OFFSET) as usize + WINDOW <= self.bytes.len());
                // SAFETY: at most `piece_len + WINDOW <= capacity - len` bytes are written
                // past `len`, and `len` grows only over the copied piece. `compile` pads
                // the arena with `WINDOW` initialized bytes after the final span.
                unsafe {
                    let source = self.bytes.as_ptr().add(start);
                    let destination = dst.add(len);
                    if piece_len <= WINDOW {
                        // A typed copy keeps the window one fixed-width move rather than a `memcpy` call.
                        let window = source.cast::<[u8; WINDOW]>().read_unaligned();
                        destination.cast::<[u8; WINDOW]>().write_unaligned(window);
                    } else {
                        destination.copy_from_nonoverlapping(source, piece_len);
                    }
                }
                len += piece_len;
            }
            consumed += 1;
        }
        // SAFETY: `out[..len]` was initialized above or before the call.
        unsafe { out.set_len(len) };
        consumed
    }

    fn decode_concat<'a>(
        &self,
        mut ids: &[u32],
        skip_mask: u32,
        lookup: &impl Fn(u32) -> Option<&'a [u8]>,
        out: &mut Vec<u8>,
    ) {
        loop {
            ids = &ids[self.copy_pieces(ids, skip_mask, 0, out)..];
            let Some((&id, rest)) = ids.split_first() else {
                break;
            };
            match self.span(id) {
                Some((start, end)) => {
                    let piece = self.piece(start, end);
                    self.reserve_rest(ids, skip_mask, piece.len(), out);
                    out.extend_from_slice(piece);
                }
                None => {
                    self.append_untabled(lookup(id), out);
                }
            }
            ids = rest;
        }
    }

    #[cold]
    #[inline(never)]
    fn append_untabled(&self, token: Option<&[u8]>, out: &mut Vec<u8>) -> u32 {
        token.map_or(ABSENT, |token| self.plan.append(token, out))
    }

    fn decode_byte_runs<'a>(
        &self,
        mut ids: &[u32],
        skip_mask: u32,
        lookup: &impl Fn(u32) -> Option<&'a [u8]>,
        out: &mut Vec<u8>,
    ) {
        // A run of fallback bytes is written straight into `out` from `run_start`.
        let mut run_start = None;
        let mut scratch = Vec::new();
        loop {
            if run_start.is_none() {
                ids = &ids[self.copy_pieces(ids, skip_mask, BYTE, out)..];
            }
            let Some((&id, rest)) = ids.split_first() else {
                break;
            };
            let (piece, flags) = match self.span(id) {
                Some((start, end)) => (self.piece(start, end), end),
                None => {
                    scratch.clear();
                    let flags = self.append_untabled(lookup(id), &mut scratch);
                    (scratch.as_slice(), flags)
                }
            };
            if flags & skip_mask == 0 {
                if out.capacity() - out.len() < piece.len() + WINDOW {
                    self.reserve_rest(ids, skip_mask, piece.len(), out);
                }
                if flags & BYTE != 0 {
                    run_start.get_or_insert(out.len());
                    out.push(piece[0]);
                } else {
                    if let Some(start) = run_start.take() {
                        finish_byte_run(out, start);
                    }
                    out.extend_from_slice(piece);
                }
            }
            ids = rest;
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
    fn long_pieces_and_mis_sampled_rows_match_and_bound_capacity() {
        let n = vocabulary().len() as u32;
        let long = n + 4;
        let extra = [added(long as usize, &"x▁yĠ~<0x61>é".repeat(4), false)];
        let short: Vec<u32> = (0..n).cycle().take(600).collect();
        let rows = [
            // The sample underestimates, then overestimates the rest of the row.
            [short.clone(), vec![long; 600]].concat(),
            [vec![long; 300], vec![n; 2000], short].concat(),
        ];
        for model in ["BPE", "Unigram"] {
            for decoder in decoders() {
                let config = config(model, &decoder, &extra);
                let tokenizer = Tokenizer::from_json(config.clone()).unwrap();
                let reference =
                    tokenizers::Tokenizer::from_bytes(serde_json::to_vec(&config).unwrap())
                        .unwrap();
                for ids in &rows {
                    for skip in [false, true] {
                        let actual = tokenizer.decode(ids, skip).unwrap();
                        assert_eq!(
                            actual,
                            reference.decode(ids, skip).unwrap(),
                            "{model} {decoder} skip={skip}"
                        );
                        assert!(actual.capacity() <= actual.len() * 2 + 64);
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
        assert_eq!(tokenizer.decode(&[0, 0], false).unwrap().capacity(), 0);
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

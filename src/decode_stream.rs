use std::sync::Arc;

use crate::{Tokenizer, decoders::CompiledDecoder};

const REPLACEMENT: char = '\u{FFFD}';

/// Stateful incremental decoder that waits for valid UTF-8 before yielding text.
pub struct DecodeStream {
    skip_special_tokens: bool,
    ids: Vec<u32>,
    prefix: String,
    prefix_index: usize,
    state: StreamState,
}

enum StreamState {
    Uninitialized,
    ByteLevel(ByteLevelState),
    Generic,
}

struct ByteLevelState {
    identity: u64,
    // The table of the tokenizer with this identity, shared so that a step on
    // IDs it holds needs no tokenizer.
    decoder: Arc<CompiledDecoder>,
    prefix_bytes: Vec<u8>,
    pending_bytes: Vec<u8>,
}

impl DecodeStream {
    /// Starts a stream, optionally seeded with already-decoded prompt IDs.
    pub fn new(ids: Vec<u32>, skip_special_tokens: bool) -> Self {
        Self {
            skip_special_tokens,
            ids,
            prefix: String::new(),
            prefix_index: 0,
            state: StreamState::Uninitialized,
        }
    }

    /// Appends IDs and returns newly completed text, if any.
    pub fn step(
        &mut self,
        tokenizer: &Tokenizer,
        token_ids: Vec<u32>,
    ) -> Result<Option<String>, String> {
        self.step_slice(tokenizer, &token_ids)
    }

    /// Appends one ID without allocating an input vector.
    #[inline]
    pub fn step_one(&mut self, tokenizer: &Tokenizer, id: u32) -> Result<Option<String>, String> {
        self.step_slice(tokenizer, std::slice::from_ref(&id))
    }

    /// Appends borrowed IDs and returns newly completed text, if any.
    pub fn step_slice(
        &mut self,
        tokenizer: &Tokenizer,
        token_ids: &[u32],
    ) -> Result<Option<String>, String> {
        self.step_with(tokenizer, token_ids, str::to_owned)
    }

    /// Appends borrowed IDs and passes newly completed text, if any, to `emit`.
    ///
    /// The text is borrowed from the stream, so a caller that builds its own
    /// string type, such as a language binding, skips the intermediate `String`.
    #[inline]
    pub fn step_with<R>(
        &mut self,
        tokenizer: &Tokenizer,
        token_ids: &[u32],
        emit: impl FnOnce(&str) -> R,
    ) -> Result<Option<R>, String> {
        match &mut self.state {
            StreamState::ByteLevel(state) if state.identity == tokenizer.decode_identity() => {
                // The same immutable tokenizer already initialized this ByteLevel table.
                return Ok(state.append(
                    tokenizer,
                    self.skip_special_tokens,
                    token_ids,
                    &mut self.ids,
                    &mut self.prefix_index,
                    emit,
                ));
            }
            StreamState::Uninitialized => {
                if let Some(decoder) = tokenizer.compiled_byte_level() {
                    return Ok(self.start_byte_level(tokenizer, decoder, token_ids, emit));
                }
                self.state = StreamState::Generic;
            }
            StreamState::ByteLevel(state) => {
                // Preserve the old tokenizer's prefix even if it was moved or dropped.
                self.prefix = String::from_utf8_lossy(&state.prefix_bytes).into_owned();
                self.state = StreamState::Generic;
            }
            StreamState::Generic => {}
        }
        step_generic(
            tokenizer,
            token_ids.iter().copied(),
            self.skip_special_tokens,
            &mut self.ids,
            &mut self.prefix,
            &mut self.prefix_index,
            emit,
        )
    }

    /// Continues on the tokenizer of the previous step without borrowing it.
    ///
    /// Returns `None`, leaving the stream untouched, when the step needs that
    /// tokenizer: the stream is not decoding from its ByteLevel table, or an
    /// ID lies outside the table. Pass it to [`Self::step_with`] then. A
    /// caller that cannot tell the tokenizer is the same must use `step_with`.
    #[inline]
    pub fn step_cached_with<R>(
        &mut self,
        token_ids: &[u32],
        emit: impl FnOnce(&str) -> R,
    ) -> Option<Option<R>> {
        let StreamState::ByteLevel(state) = &mut self.state else {
            return None;
        };
        state.append_tabled(
            self.skip_special_tokens,
            token_ids,
            &mut self.ids,
            &mut self.prefix_index,
            emit,
        )
    }

    #[cold]
    fn start_byte_level<R>(
        &mut self,
        tokenizer: &Tokenizer,
        decoder: &Arc<CompiledDecoder>,
        token_ids: &[u32],
        emit: impl FnOnce(&str) -> R,
    ) -> Option<R> {
        let prompt_len = self.ids.len();
        let skip = self.skip_special_tokens;
        let mut tail = [0; 4];
        let clean_prompt = prompt_len == 0
            || !ends_with_replacement(
                decoder.byte_level_suffix(tokenizer, &self.ids, skip, &mut tail),
            );
        let mut state = ByteLevelState {
            identity: tokenizer.decode_identity(),
            decoder: Arc::clone(decoder),
            prefix_bytes: Vec::new(),
            pending_bytes: Vec::new(),
        };
        if clean_prompt {
            self.prefix_index = prompt_len;
        } else {
            decoder.append_byte_level_ids(tokenizer, &self.ids, skip, &mut state.pending_bytes);
        }
        let output = state.append(
            tokenizer,
            skip,
            token_ids,
            &mut self.ids,
            &mut self.prefix_index,
            emit,
        );
        if output.is_none() && clean_prompt && prompt_len != 0 {
            // Usually the first step retires a clean prompt without decoding it.
            // If no text was emitted, a later tokenizer switch can still need it.
            decoder.append_byte_level_ids(
                tokenizer,
                &self.ids[..prompt_len],
                skip,
                &mut state.prefix_bytes,
            );
        }
        self.state = StreamState::ByteLevel(state);
        output
    }
}

impl ByteLevelState {
    /// Whether the prefix is empty, which the overlap algorithm re-primes on each step.
    #[inline]
    fn reprimes(&self) -> bool {
        self.prefix_bytes.is_empty() && self.pending_bytes.is_empty()
    }

    #[inline]
    fn append<R>(
        &mut self,
        tokenizer: &Tokenizer,
        skip: bool,
        token_ids: &[u32],
        ids: &mut Vec<u32>,
        prefix_index: &mut usize,
        emit: impl FnOnce(&str) -> R,
    ) -> Option<R> {
        if self.reprimes() {
            *prefix_index = ids.len();
        }
        self.decoder
            .append_byte_level_ids(tokenizer, token_ids, skip, &mut self.pending_bytes);
        self.emit_pending(token_ids, ids, prefix_index, emit)
    }

    /// As [`Self::append`] from the shared table alone; `None` changes nothing
    /// because an ID lies outside the table.
    #[inline]
    fn append_tabled<R>(
        &mut self,
        skip: bool,
        token_ids: &[u32],
        ids: &mut Vec<u32>,
        prefix_index: &mut usize,
        emit: impl FnOnce(&str) -> R,
    ) -> Option<Option<R>> {
        let reprimes = self.reprimes();
        if !self
            .decoder
            .append_tabled_byte_level_ids(token_ids, skip, &mut self.pending_bytes)
        {
            return None;
        }
        if reprimes {
            *prefix_index = ids.len();
        }
        Some(self.emit_pending(token_ids, ids, prefix_index, emit))
    }

    /// Emits the pending bytes once they end on a character and retires the prefix.
    #[inline]
    fn emit_pending<R>(
        &mut self,
        token_ids: &[u32],
        ids: &mut Vec<u32>,
        prefix_index: &mut usize,
        emit: impl FnOnce(&str) -> R,
    ) -> Option<R> {
        // A clean prefix ends on a UTF-8 boundary, so appended bytes cannot change
        // its lossy decoding. Only validate/copy the new suffix, not the overlap.
        let output = match std::str::from_utf8(&self.pending_bytes) {
            Ok(text) if !text.is_empty() && !text.ends_with(REPLACEMENT) => emit(text),
            Err(err)
                if err.error_len().is_some() && !ends_with_replacement(&self.pending_bytes) =>
            {
                emit(&String::from_utf8_lossy(&self.pending_bytes))
            }
            _ => {
                ids.extend_from_slice(token_ids);
                return None;
            }
        };
        // Retire the old prefix before appending IDs, so a large clean prompt
        // is never reallocated just to discard it moments later.
        drop(ids.drain(..*prefix_index));
        ids.extend_from_slice(token_ids);
        *prefix_index = ids.len();
        std::mem::swap(&mut self.prefix_bytes, &mut self.pending_bytes);
        self.pending_bytes.clear();
        Some(output)
    }
}

/// Whether lossy UTF-8 would end in U+FFFD, including a literal replacement.
fn ends_with_replacement(bytes: &[u8]) -> bool {
    let Some(&last) = bytes.last() else {
        return false;
    };
    if last.is_ascii() {
        return false;
    }
    // A valid final scalar is at most four bytes and starts at the last
    // non-continuation byte. Earlier malformed bytes do not affect it.
    let tail = &bytes[bytes.len().saturating_sub(4)..];
    tail.iter()
        .rposition(|byte| byte & 0xc0 != 0x80)
        .and_then(|start| std::str::from_utf8(&tail[start..]).ok())
        .is_none_or(|text| text.ends_with(REPLACEMENT))
}

/// Advances explicit incremental-decoder state, retaining incomplete UTF-8 until it resolves.
pub fn decode_stream_step(
    tokenizer: &Tokenizer,
    token_ids: Vec<u32>,
    skip_special_tokens: bool,
    ids: &mut Vec<u32>,
    prefix: &mut String,
    prefix_index: &mut usize,
) -> Result<Option<String>, String> {
    step_generic(
        tokenizer,
        token_ids,
        skip_special_tokens,
        ids,
        prefix,
        prefix_index,
        str::to_owned,
    )
}

fn step_generic<R>(
    tokenizer: &Tokenizer,
    token_ids: impl IntoIterator<Item = u32>,
    skip_special_tokens: bool,
    ids: &mut Vec<u32>,
    prefix: &mut String,
    prefix_index: &mut usize,
    emit: impl FnOnce(&str) -> R,
) -> Result<Option<R>, String> {
    if prefix.is_empty() && !ids.is_empty() {
        let s = tokenizer
            .decode(ids, skip_special_tokens)
            .map_err(|e| e.to_string())?;
        if !s.ends_with(REPLACEMENT) {
            *prefix = s;
            *prefix_index = ids.len();
        }
    }

    ids.extend(token_ids);

    let string = tokenizer
        .decode(ids, skip_special_tokens)
        .map_err(|e| e.to_string())?;

    if string.len() > prefix.len() && !string.ends_with(REPLACEMENT) {
        if !string.starts_with(prefix.as_str()) {
            return Err(format!(
                "Invalid prefix encountered while decoding stream. \
                 Expected prefix: '{}', Actual string: '{}'",
                prefix, string,
            ));
        }
        let new_text = emit(&string[prefix.len()..]);
        drop(ids.drain(..*prefix_index));
        *prefix = tokenizer
            .decode(ids, skip_special_tokens)
            .map_err(|e| e.to_string())?;
        *prefix_index = ids.len();
        Ok(Some(new_text))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoding_stream_suffix_matches_lossy_utf8() {
        let mut random = 0x9e37_79b9_u32;
        for first in 0..=u8::MAX {
            for second in 0..=u8::MAX {
                let mut bytes = [first, second, 0, 0, 0, 0, 0, 0];
                for byte in &mut bytes[2..] {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    *byte = random as u8;
                }
                for len in 0..=bytes.len() {
                    let bytes = &bytes[..len];
                    assert_eq!(
                        ends_with_replacement(bytes),
                        String::from_utf8_lossy(bytes).ends_with(REPLACEMENT),
                        "{bytes:?}",
                    );
                }
            }
        }
    }
}

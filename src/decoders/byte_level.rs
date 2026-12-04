use crate::pre_tokenizers::byte_level::BYTE_TO_CHAR;

// Indexed by `codepoint - 0x80` for U+0080..=U+017F; `u16::MAX` marks unmapped scalars.
const NON_ASCII_TO_BYTE: [u16; 256] = build_non_ascii_to_byte();

const fn build_non_ascii_to_byte() -> [u16; 256] {
    let mut table = [u16::MAX; 256];
    let mut i = 0u16;
    while i < 256 {
        let cp = BYTE_TO_CHAR[i as usize] as usize;
        if cp >= 0x80 {
            table[cp - 0x80] = i;
        }
        i += 1;
    }
    table
}

/// Decoder for the GPT-2 byte-level Unicode representation.
#[derive(Debug)]
pub struct ByteLevelDecoder;

impl ByteLevelDecoder {
    /// Apply byte-level decoding to a list of token strings.
    ///
    /// Maps every token character back to its byte value using the reverse
    /// GPT-2 table, keeping a token's original UTF-8 when any of its characters
    /// is unmapped, then interprets the combined bytes as UTF-8.
    pub fn decode_chain(&self, tokens: Vec<String>) -> Vec<String> {
        let capacity = tokens.iter().map(String::len).sum();
        let mut bytes: Vec<u8> = Vec::with_capacity(capacity);
        for token in &tokens {
            append_decoded_token(token.as_bytes(), &mut bytes);
        }
        vec![utf8_lossy(bytes)]
    }
}

/// Appends one token's raw bytes, or its unchanged text if any character is
/// outside the GPT-2 alphabet, as Hugging Face's whole-token fallback does.
pub(crate) fn append_decoded_token(token: &[u8], out: &mut Vec<u8>) {
    let start = out.len();
    // Decoded bytes never outnumber the token's UTF-8 bytes.
    out.resize(start + token.len(), 0);
    let decoded = &mut out[start..];
    let mut written = 0;
    let mut offset = 0;
    while offset < token.len() {
        let lead = token[offset];
        if (b'!'..=b'~').contains(&lead) {
            decoded[written] = lead;
            written += 1;
            offset += 1;
            continue;
        }
        if (0xc2..=0xc5).contains(&lead)
            && let Some(&next) = token.get(offset + 1)
            && (0x80..=0xbf).contains(&next)
        {
            let byte = NON_ASCII_TO_BYTE[usize::from(lead - 0xc2) * 64 + usize::from(next - 0x80)];
            if byte != u16::MAX {
                decoded[written] = byte as u8;
                written += 1;
                offset += 2;
                continue;
            }
        }
        decoded.copy_from_slice(token);
        return;
    }
    out.truncate(start + written);
}

/// Converts bytes to a string, replacing invalid sequences only when validation fails.
pub(crate) fn utf8_lossy(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokenizers::Decoder as _;

    fn reference(tokens: &[String]) -> String {
        tokenizers::pre_tokenizers::byte_level::ByteLevel::default()
            .decode_chain(tokens.to_vec())
            .unwrap()
            .concat()
    }

    #[test]
    fn whole_token_fallback_matches_hugging_face_for_low_scalars() {
        for scalar in 0..=0x200 {
            let character = char::from_u32(scalar).unwrap();
            for token in [
                character.to_string(),
                format!("Ġ{character}"),
                format!("{character}Ġ"),
                format!("Ġ{character}Ġ"),
            ] {
                let tokens = vec![token];
                assert_eq!(
                    ByteLevelDecoder.decode_chain(tokens.clone()),
                    [reference(&tokens)],
                    "{tokens:?}"
                );
            }
        }
    }

    #[test]
    fn mixed_mapped_unmapped_tokens_match_hugging_face() {
        for tokens in [
            vec![],
            vec!["", ""],
            vec!["Ġ", "叫"],
            vec!["Ġ叫"],
            vec!["叫Ġa"],
            vec!["Ġa\u{00ad}"],
            vec!["Hello", "Ġ叫", "Ġworld"],
            vec!["Ġa b"],
        ] {
            let tokens: Vec<String> = tokens.into_iter().map(str::to_owned).collect();
            assert_eq!(
                ByteLevelDecoder.decode_chain(tokens.clone()),
                [reference(&tokens)],
                "{tokens:?}"
            );
        }
    }

    #[test]
    fn raw_token_bytes_keep_whole_token_fallback() {
        for token in [
            b"\xc4".as_slice(),
            b"\xc4A",
            b"\xc4\xa0\xc4",
            b"\xc4\xa0\xc4A",
            b"\xc4\xa0\xed\xa0\x80",
        ] {
            let mut out = b"before".to_vec();
            append_decoded_token(token, &mut out);
            append_decoded_token("Ġafter".as_bytes(), &mut out);
            assert_eq!(out, [b"before".as_slice(), token, b" after"].concat());
        }
    }

    #[test]
    fn roundtrip_ascii() {
        let dec = ByteLevelDecoder;
        let result = dec.decode_chain(vec!["Hello".to_string()]);
        assert_eq!(result, vec!["Hello"]);
    }

    #[test]
    fn roundtrip_space() {
        let dec = ByteLevelDecoder;
        let result = dec.decode_chain(vec!["\u{120}Hello".to_string()]);
        assert_eq!(result, vec![" Hello"]);
    }

    #[test]
    fn roundtrip_multibyte() {
        let dec = ByteLevelDecoder;
        let encoded: String = [0xE2u8, 0x82, 0xAC]
            .iter()
            .map(|&b| BYTE_TO_CHAR[b as usize])
            .collect();
        let result = dec.decode_chain(vec![encoded]);
        assert_eq!(result, vec!["€"]);
    }

    #[test]
    fn non_gpt2_chars_preserved() {
        let dec = ByteLevelDecoder;
        let result = dec.decode_chain(vec![
            "\u{00AD}".to_string(),
            "<\u{FF5C}begin\u{2581}of\u{2581}sentence\u{FF5C}>".to_string(),
        ]);
        assert_eq!(result, vec!["\u{00AD}<｜begin▁of▁sentence｜>"]);
    }

    #[test]
    fn malformed_bytes_keep_lossy_utf8_replacement_boundaries() {
        for bytes in [
            b"\xf0\x90\x80x".as_slice(),
            b"\xff\xfe",
            b"a\xc3",
            b"\xed\xa0\x80",
        ] {
            let tokens = bytes
                .iter()
                .map(|&byte| BYTE_TO_CHAR[byte as usize].to_string())
                .collect();
            assert_eq!(
                ByteLevelDecoder.decode_chain(tokens),
                [String::from_utf8_lossy(bytes)]
            );
        }
    }
}

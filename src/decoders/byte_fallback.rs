/// Decoder for Hugging Face byte-fallback tokens such as `<0x0A>`.
#[derive(Debug)]
pub struct ByteFallbackDecoder;

impl ByteFallbackDecoder {
    /// Replaces consecutive byte-fallback tokens with decoded UTF-8 text.
    pub fn decode_chain(&self, tokens: Vec<String>) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(tokens.len());
        let mut byte_run: Vec<u8> = Vec::new();

        for token in tokens {
            if let Some(b) = parse_byte_token(&token) {
                byte_run.push(b);
                continue;
            }

            flush_byte_run(&mut out, &mut byte_run);
            out.push(token);
        }

        flush_byte_run(&mut out, &mut byte_run);
        out
    }
}

fn parse_byte_token(token: &str) -> Option<u8> {
    parse_byte_token_bytes(token.as_bytes())
}

/// Parses `<0xNN>` exactly like Hugging Face, including `u8::from_str_radix`'s optional `+`.
pub(crate) fn parse_byte_token_bytes(bytes: &[u8]) -> Option<u8> {
    if bytes.len() != 6 || !bytes.starts_with(b"<0x") || bytes[5] != b'>' {
        return None;
    }
    u8::from_str_radix(std::str::from_utf8(&bytes[3..5]).ok()?, 16).ok()
}

fn flush_byte_run(out: &mut Vec<String>, byte_run: &mut Vec<u8>) {
    if byte_run.is_empty() {
        return;
    }

    let bytes = std::mem::take(byte_run);

    match String::from_utf8(bytes) {
        Ok(s) => out.push(s),
        Err(err) => {
            for _ in 0..err.into_bytes().len() {
                out.push("\u{FFFD}".to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokenizers::Decoder as _;

    #[test]
    fn optional_plus_payload_matches_hugging_face() {
        let reference = tokenizers::decoders::byte_fallback::ByteFallback::new();
        let mut tokens: Vec<String> = [
            "<0x+a>", "<0x+F>", "<0x+0>", "<0x0a>", "<0xAf>", "<0x+g>", "<0x-1>", "<0x++>",
            "<0x+aa>", "<0xé>", "<0x 1>", "<0X61>",
        ]
        .map(str::to_owned)
        .to_vec();
        for first in b' '..=b'~' {
            for second in b' '..=b'~' {
                tokens.push(format!("<0x{}{}>", first as char, second as char));
            }
        }
        for token in tokens {
            let tokens = vec![token];
            assert_eq!(
                ByteFallbackDecoder.decode_chain(tokens.clone()),
                reference.decode_chain(tokens.clone()).unwrap(),
                "{tokens:?}"
            );
        }
    }

    #[test]
    fn decode() {
        let decoder = ByteFallbackDecoder;

        let res = decoder.decode_chain(vec!["Hey".into(), "friend!".into()]);
        assert_eq!(res, vec!["Hey", "friend!"]);

        let res = decoder.decode_chain(vec!["<0x61>".into()]);
        assert_eq!(res, vec!["a"]);

        let res = decoder.decode_chain(vec!["<0xE5>".into()]);
        assert_eq!(res, vec!["�"]);

        let res = decoder.decode_chain(vec!["<0xE5>".into(), "<0x8f>".into()]);
        assert_eq!(res, vec!["�", "�"]);

        let res = decoder.decode_chain(vec!["<0xE5>".into(), "<0x8f>".into(), "<0xab>".into()]);
        assert_eq!(res, vec!["叫"]);

        let res = decoder.decode_chain(vec![
            "<0xE5>".into(),
            "<0x8f>".into(),
            "<0xab>".into(),
            "a".into(),
        ]);
        assert_eq!(res, vec!["叫", "a"]);

        let res = decoder.decode_chain(vec!["<0xE5>".into(), "<0x8f>".into(), "a".into()]);
        assert_eq!(res, vec!["�", "�", "a"]);
    }
}

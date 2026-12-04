use std::borrow::Cow;

use serde_json::Value;

use super::Error;
use crate::normalizers::Replace;

/// Decoder that applies a configured literal or regular-expression replacement.
#[derive(Clone, Debug)]
pub struct ReplaceDecoder {
    inner: Replace,
}

impl ReplaceDecoder {
    /// Builds a replacement decoder from a JSON pattern and replacement text.
    pub fn from_config(pattern: Value, content: String) -> Result<Self, Error> {
        Ok(Self {
            inner: Replace::from_config(pattern, content)?,
        })
    }

    /// Applies the replacement independently to every token string.
    pub fn decode_chain(&self, tokens: Vec<String>) -> Vec<String> {
        tokens
            .into_iter()
            .map(|token| match self.decode_token(&token) {
                Cow::Borrowed(_) => token,
                Cow::Owned(replaced) => replaced,
            })
            .collect()
    }

    /// Applies the replacement to one token; Hugging Face leaves empty tokens untouched.
    pub(crate) fn decode_token<'a>(&self, token: &'a str) -> Cow<'a, str> {
        if token.is_empty() {
            Cow::Borrowed(token)
        } else {
            self.inner.normalize(token)
        }
    }

    /// Returns the needle and replacement when this is a literal replacement.
    pub(crate) fn literal_parts(&self) -> Option<(&str, &str)> {
        self.inner.literal_parts()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokenizers::Decoder as _;

    use super::*;

    #[test]
    fn empty_tokens_match_hugging_face() {
        for pattern in [
            json!({"String": ""}),
            json!({"Regex": ""}),
            json!({"Regex": "^"}),
            json!({"Regex": "$"}),
            json!({"Regex": "a*"}),
        ] {
            let config = json!({"type": "Replace", "pattern": pattern, "content": "-"});
            let reference: tokenizers::decoders::DecoderWrapper =
                serde_json::from_value(config.clone()).unwrap();
            let decoder =
                crate::decoders::Decoder::from_config(serde_json::from_value(config).unwrap())
                    .unwrap();
            for tokens in [
                vec![],
                vec![""],
                vec!["", ""],
                vec!["ab"],
                vec!["é", "", "a"],
            ] {
                let tokens: Vec<String> = tokens.into_iter().map(str::to_owned).collect();
                assert_eq!(
                    decoder.decode_chain(tokens.clone()).unwrap(),
                    reference.decode_chain(tokens.clone()).unwrap(),
                    "{pattern} {tokens:?}"
                );
            }
        }
    }

    #[test]
    fn literal_replace_decoder() {
        let dec = ReplaceDecoder::from_config(json!("▁"), " ".to_string()).unwrap();
        let out = dec.decode_chain(vec!["▁Hello".to_string(), "▁world".to_string()]);
        assert_eq!(out, vec![" Hello", " world"]);
    }

    #[test]
    fn regex_replace_decoder() {
        let dec = ReplaceDecoder::from_config(json!({"Regex": "[0-9]+"}), "#".to_string()).unwrap();
        let out = dec.decode_chain(vec!["a12b".to_string(), "34".to_string()]);
        assert_eq!(out, vec!["a#b", "#"]);
    }

    #[test]
    fn literal_empty_pattern_is_not_noop() {
        let dec = ReplaceDecoder::from_config(json!(""), "-".to_string()).unwrap();
        let out = dec.decode_chain(vec!["ab".to_string()]);
        assert_eq!(out, vec!["-a-b-"]);
    }

    #[test]
    fn regex_replacement_content_is_literal() {
        let dec =
            ReplaceDecoder::from_config(json!({"Regex": "([a-z]+)"}), "$1".to_string()).unwrap();
        let out = dec.decode_chain(vec!["abc".to_string()]);
        assert_eq!(out, vec!["$1"]);
    }
}

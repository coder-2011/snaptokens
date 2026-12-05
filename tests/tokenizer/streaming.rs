use crate::common::load_tokenizer;
use serde_json::{Value, json};
use snaptokens::{DecodeStream, Tokenizer, decode_stream_step};

#[test]
fn streaming_reconstructs_text_for_single_and_batched_steps() {
    let tokenizer = load_tokenizer("Qwen/Qwen3-0.6B").unwrap();
    for text in [
        "",
        "hello",
        "Hello, world! This is a streaming decode test.",
        "日本語テスト: こんにちは 🌍 — привет мир",
        r#"fn main() { println!("hello"); }"#,
        "The quick brown fox jumps over the lazy dog.",
        "one two three four five six seven eight nine ten",
    ] {
        let ids = tokenizer.encode(text, false).unwrap();
        for chunk_size in [1, 3, ids.len().max(1)] {
            let mut stream = DecodeStream::new(vec![], false);
            let mut output = String::new();
            for chunk in ids.chunks(chunk_size) {
                if let Some(piece) = stream.step(&tokenizer, chunk.to_vec()).unwrap() {
                    assert!(!piece.is_empty());
                    output.push_str(&piece);
                }
            }
            assert_eq!(output, text, "chunk_size={chunk_size}");
        }
    }
}

#[test]
fn seeded_stream_emits_only_the_continuation() {
    let tokenizer = load_tokenizer("Qwen/Qwen3-0.6B").unwrap();
    let prompt = tokenizer.encode("The capital of France is", false).unwrap();
    let continuation = tokenizer.encode(" Paris.", false).unwrap();
    let mut stream = DecodeStream::new(prompt, false);
    let output: String = continuation
        .into_iter()
        .filter_map(|id| stream.step(&tokenizer, vec![id]).unwrap())
        .collect();
    assert_eq!(output, " Paris.");
}

#[test]
fn streaming_skips_special_and_unknown_ids() {
    let tokenizer = load_tokenizer("mistralai/Mistral-Nemo-Instruct-2407").unwrap();
    let mut ids = tokenizer.encode("hello", true).unwrap();
    ids.insert(1, u32::MAX);
    for skip in [false, true] {
        let mut stream = DecodeStream::new(vec![], skip);
        assert_eq!(stream.step(&tokenizer, vec![u32::MAX]).unwrap(), None);
        assert_eq!(
            stream.step(&tokenizer, ids.clone()).unwrap(),
            Some(tokenizer.decode(&ids, skip).unwrap())
        );
    }
}

#[test]
fn stream_state_remains_bounded_and_rejects_invalid_prefix() {
    let tokenizer = load_tokenizer("Qwen/Qwen3-0.6B").unwrap();
    let ids = tokenizer.encode("word ".repeat(80).trim(), false).unwrap();
    let (mut buffer, mut prefix, mut index) = (vec![], String::new(), 0);
    for id in ids {
        decode_stream_step(
            &tokenizer,
            vec![id],
            false,
            &mut buffer,
            &mut prefix,
            &mut index,
        )
        .unwrap();
    }
    assert!(buffer.len() < 10, "buffer grew to {} entries", buffer.len());
    let mut prefix = "Z".to_owned();
    let error = decode_stream_step(
        &tokenizer,
        tokenizer.encode("hello", false).unwrap(),
        false,
        &mut vec![],
        &mut prefix,
        &mut 0,
    )
    .unwrap_err();
    assert!(error.starts_with("Invalid prefix encountered"), "{error}");
}

fn stream_config(first: &str, decoder: Value) -> Value {
    // 2–5 decode to the four raw bytes of 🌍, 6 is malformed UTF-8, 7 is
    // a literal replacement, and 8–10 spell its bytes across three IDs.
    json!({
        "version": "1.0",
        "model": {"type": "BPE", "merges": [], "vocab": {
            (first): 0, "b": 1, "ð": 2, "Ł": 3, "Į": 4, "į": 5,
            "ÿ": 6, "�": 7, "ï": 8, "¿": 9, "½": 10, "": 11
        }},
        "added_tokens": [{"id": 12, "content": "<s>", "special": true,
                          "single_word": false, "lstrip": false, "rstrip": false,
                          "normalized": false}],
        "decoder": decoder,
    })
}

fn byte_level() -> Value {
    json!({"type": "ByteLevel", "add_prefix_space": false,
           "trim_offsets": false, "use_regex": false})
}

#[test]
fn byte_level_stream_matches_hugging_face_per_step() {
    for decoder in [
        byte_level(),
        json!({"type": "Sequence", "decoders": [byte_level()]}),
    ] {
        let config = stream_config("a", decoder);
        let tokenizer = Tokenizer::from_json(config.clone()).unwrap();
        let hf = tokenizers::Tokenizer::from_bytes(serde_json::to_vec(&config).unwrap()).unwrap();
        for skip in [false, true] {
            for prompt in [
                &[][..],
                &[0],
                &[6, 0],
                &[2],
                &[2, 3, 4],
                &[2, 3, 4, 5],
                &[7],
                &[8, 9, 10],
                &[11, 12, u32::MAX],
            ] {
                let mut stream = DecodeStream::new(prompt.to_vec(), skip);
                // Steps without the tokenizer whenever the shared table allows it.
                let mut cached = DecodeStream::new(prompt.to_vec(), skip);
                let mut started = false;
                let (mut ids, mut prefix, mut index) = (prompt.to_vec(), String::new(), 0);
                for chunk in [
                    &[][..],
                    &[u32::MAX, 11, 12],
                    &[3, 4],
                    &[5],
                    &[6],
                    &[7],
                    &[0],
                    &[8, 9],
                    &[10],
                    &[1, 12, 0],
                    &[2, 3],
                    &[4],
                    &[5, 1],
                    &[],
                ] {
                    let expected = tokenizers::tokenizer::step_decode_stream(
                        &*hf,
                        chunk.to_vec(),
                        skip,
                        &mut ids,
                        &mut prefix,
                        &mut index,
                    )
                    .unwrap();
                    let actual = match chunk {
                        &[id] => stream.step_one(&tokenizer, id),
                        _ => stream.step_slice(&tokenizer, chunk),
                    }
                    .unwrap();
                    assert_eq!(
                        actual, expected,
                        "prompt={prompt:?}, chunk={chunk:?}, skip={skip}"
                    );
                    let from_table = cached.step_cached_with(chunk, str::to_owned);
                    // Only the first step and IDs outside the table need the tokenizer.
                    assert_eq!(
                        from_table.is_some(),
                        started && !chunk.contains(&u32::MAX),
                        "prompt={prompt:?}, chunk={chunk:?}, skip={skip}"
                    );
                    let actual = from_table.unwrap_or_else(|| {
                        cached.step_with(&tokenizer, chunk, str::to_owned).unwrap()
                    });
                    assert_eq!(
                        actual, expected,
                        "cached prompt={prompt:?}, chunk={chunk:?}, skip={skip}"
                    );
                    started = true;
                }
            }
        }
    }
}

#[test]
fn switching_tokenizers_preserves_overlap_and_invalid_prefix_errors() {
    let original = stream_config("a", byte_level());
    let replacement = Tokenizer::from_json(stream_config("z", byte_level())).unwrap();
    let no_decoder = Tokenizer::from_json(stream_config("z", Value::Null)).unwrap();
    for (prompt, before_switch) in [
        (vec![], vec![0]),
        (vec![0], vec![]),        // clean prompt, empty first step
        (vec![6, 0], vec![2, 3]), // lossy clean prompt, withheld continuation
        (vec![2, 3], vec![4]),
        (vec![12], vec![u32::MAX]), // empty decoded prefix
    ] {
        let mut stream = DecodeStream::new(prompt.clone(), true);
        let (mut ids, mut prefix, mut index) = (prompt, String::new(), 0);
        // The original may be dropped or moved between calls.
        let tokenizer = Tokenizer::from_json(original.clone()).unwrap();
        let moved = Box::new(tokenizer);
        assert_eq!(
            stream.step_slice(&moved, &before_switch),
            decode_stream_step(
                &moved,
                before_switch,
                true,
                &mut ids,
                &mut prefix,
                &mut index
            ),
        );
        drop(moved);
        for (tokenizer, chunk) in [
            (&replacement, vec![1]),
            (&replacement, vec![5, 1]),
            (&no_decoder, vec![0, 1]),
            (&replacement, vec![u32::MAX]),
        ] {
            assert_eq!(
                stream.step_slice(tokenizer, &chunk),
                decode_stream_step(tokenizer, chunk, true, &mut ids, &mut prefix, &mut index),
            );
        }
    }
    let mut stream = DecodeStream::new(vec![0], false);
    assert_eq!(
        stream.step_one(&no_decoder, 1).unwrap().as_deref(),
        Some("b")
    );
    assert_eq!(
        stream.step_slice(&no_decoder, &[0, 1]).unwrap().as_deref(),
        Some("zb")
    );
    // A stream without a ByteLevel table always needs its tokenizer.
    assert!(stream.step_cached_with(&[0], str::to_owned).is_none());
    let byte_level = Tokenizer::from_json(original).unwrap();
    let mut stream = DecodeStream::new(vec![], false);
    assert!(stream.step_cached_with(&[0], str::to_owned).is_none());
    assert_eq!(
        stream.step_one(&byte_level, 0).unwrap().as_deref(),
        Some("a")
    );
    assert_eq!(
        stream.step_cached_with(&[1], str::to_owned),
        Some(Some("b".to_owned()))
    );
    // Switching tokenizers drops the shared table with the ByteLevel state.
    assert_eq!(
        stream.step_one(&no_decoder, 1).unwrap().as_deref(),
        Some("b")
    );
    assert!(stream.step_cached_with(&[0], str::to_owned).is_none());
}

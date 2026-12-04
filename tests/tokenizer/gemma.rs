use std::path::PathBuf;

use snaptokens::Tokenizer;

use crate::common::CORPUS;

// Gemma is gated on the Hub, so these checks read a local copy of its tokenizer.json.
const GEMMA_ENV: &str = "SNAPTOKENS_GEMMA_TOKENIZER";
// Optional plain-text corpus (such as enwik8) for a 1 MiB real-prose document.
const CORPUS_ENV: &str = "SNAPTOKENS_CORPUS";

const EXTRA: &[&str] = &[
    "<start_of_turn>user\nHi there<end_of_turn>\n<start_of_turn>model\n",
    "<bos>text<eos> <pad><unk><mask>[multimodal] <unused0><unused99>",
    "raw \u{2581}marker \u{2581}\u{2581}runs \u{2581}\u{2581}\u{2581} and  spaces",
    "\n\n\n\n\t\t\t  \u{2581}\u{2581}\n \n",
    "emoji 🦀🦀 👨\u{200d}👩\u{200d}👧 ok 🫠",
    "中文字符 日本語テキスト 한국어 \u{3000}x",
    "byte fallback \u{1}\u{7f}\u{e000} 𓀀𓀁 \u{10ffff} ꙮ",
    "a\u{a0}b\u{2009}c\u{85}d\u{feff}e",
    "cafe\u{301} e\u{301}\u{302} n\u{303}o",
    "   leading and trailing   ",
];

const UNITS: &[&str] = &[
    "word ",
    "a  1",
    "x\t\t2 ",
    "a\n\n\n\n1",
    "word   \r\n\r\n  next",
    "<start_of_turn>a b<end_of_turn>\n",
    "emoji 🦀🦀 ok ",
    "中文字符 日本語 ",
    "\u{2581}\u{2581} x \u{2581}",
    "nonewlinesjustwords",
];

const ATOMS: &[&str] = &[
    "a",
    "Z",
    "é",
    "\u{301}",
    "1",
    " ",
    "  ",
    "\t",
    "\n",
    "\r\n",
    ".",
    "/",
    "中",
    "🦀",
    "\u{2581}",
    "<eos>",
    "<unused3>",
    "\u{1}",
    "𓀀",
    "the",
    " of",
];

fn gemma_path() -> Option<PathBuf> {
    std::env::var_os(GEMMA_ENV).map(PathBuf::from)
}

fn random_document(seed: u64, bytes: usize) -> String {
    let mut state = seed;
    let mut text = String::new();
    while text.len() < bytes {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        text.push_str(ATOMS[(state >> 33) as usize % ATOMS.len()]);
    }
    text
}

fn documents() -> Vec<String> {
    const DOCUMENT_BYTES: usize = 128 * 1024 + 1;
    let mut documents = Vec::new();
    for unit in UNITS {
        for tail in [0, 1, 3] {
            let mut text = unit.repeat(DOCUMENT_BYTES.div_ceil(unit.len()));
            text.push_str(&"q".repeat(tail));
            documents.push(text);
        }
    }
    for seed in 0..4 {
        documents.push(random_document(seed, DOCUMENT_BYTES));
    }
    let mut prose = String::new();
    while prose.len() < 3 * DOCUMENT_BYTES {
        for (index, text) in CORPUS.iter().chain(EXTRA).enumerate() {
            prose.push_str(text);
            prose.push_str([" ", "\n", "  ", "\r\n"][index % 4]);
        }
    }
    let mut at_cuts = prose.clone();
    // Put added tokens on the 1/4, 1/2 and 3/4 partition targets.
    for part in [3usize, 2, 1] {
        let target = part * at_cuts.len() / 4;
        let at = (target..).find(|&at| at_cuts.is_char_boundary(at)).unwrap();
        at_cuts.insert_str(at, "<start_of_turn>");
    }
    documents.push(prose);
    documents.push(at_cuts);
    if let Some(corpus) = std::env::var_os(CORPUS_ENV) {
        let corpus = std::fs::read(corpus).unwrap();
        let window = &corpus[3_000_000..3_000_000 + (1 << 20)];
        documents.push(String::from_utf8_lossy(window).into_owned());
    }
    documents
}

#[test]
#[ignore = "set SNAPTOKENS_GEMMA_TOKENIZER to a local Gemma 3 tokenizer.json"]
fn gemma_fused_lane_matches_hugging_face() {
    let path = gemma_path().expect(GEMMA_ENV);
    let ours = Tokenizer::load_file(&path).unwrap();
    // Build the `.st` snapshot from a private copy, leaving the caller's directory untouched.
    let snapshot_dir =
        std::env::temp_dir().join(format!("snaptokens-gemma-{}", std::process::id()));
    std::fs::create_dir_all(&snapshot_dir).unwrap();
    let snapshot_json = snapshot_dir.join("tokenizer.json");
    std::fs::copy(&path, &snapshot_json).unwrap();
    Tokenizer::load_file_with_st_cache(&snapshot_json).unwrap();
    let snapshot = Tokenizer::load_file_with_st_cache(&snapshot_json).unwrap();
    let reference = tokenizers::Tokenizer::from_file(&path).unwrap();
    let serial = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .unwrap();

    let mut short: Vec<String> = CORPUS.iter().chain(EXTRA).map(|s| s.to_string()).collect();
    short.push(short.concat());
    short.push(random_document(42, 4096));
    for special in [false, true] {
        let expected: Vec<Vec<u32>> = short
            .iter()
            .map(|input| {
                reference
                    .encode(input.as_str(), special)
                    .unwrap()
                    .get_ids()
                    .to_vec()
            })
            .collect();
        for tokenizer in [&ours, &snapshot] {
            for (input, ids) in short.iter().zip(&expected) {
                for _ in 0..2 {
                    assert_eq!(&tokenizer.encode(input, special).unwrap(), ids, "{input:?}");
                }
            }
            for threads in [&serial, &pool] {
                assert_eq!(
                    threads
                        .install(|| tokenizer.encode_batch(&short, special))
                        .unwrap(),
                    expected
                );
                let (ids, lengths) = threads
                    .install(|| tokenizer.encode_batch_ragged(&short, special))
                    .unwrap();
                assert_eq!(lengths, expected.iter().map(Vec::len).collect::<Vec<_>>());
                assert_eq!(ids, expected.concat());
            }
        }
    }

    for document in documents() {
        let prefix: String = document.chars().take(40).collect();
        for special in [false, true] {
            let expected = reference.encode(document.as_str(), special).unwrap();
            let expected = expected.get_ids();
            for tokenizer in [&ours, &snapshot] {
                for threads in [&serial, &pool] {
                    for _ in 0..2 {
                        assert_eq!(
                            threads
                                .install(|| tokenizer.encode(&document, special))
                                .unwrap(),
                            expected,
                            "special={special} {prefix:?}"
                        );
                    }
                }
            }
        }
        let batch = [document.as_str(), "short <eos> row", document.as_str()];
        let expected: Vec<Vec<u32>> = batch
            .iter()
            .map(|input| reference.encode(*input, false).unwrap().get_ids().to_vec())
            .collect();
        assert_eq!(
            pool.install(|| ours.encode_batch(&batch, false)).unwrap(),
            expected,
            "batch {prefix:?}"
        );
    }
}

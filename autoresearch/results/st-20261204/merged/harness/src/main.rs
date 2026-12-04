use std::fs;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::Instant;

use snaptokens::{DecodeStream, Tokenizer};

fn read_proc_status_kib(key: &str) -> u64 {
    let Ok(text) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            if let Some(num) = rest.split_whitespace().next() {
                if let Ok(v) = num.parse::<u64>() {
                    return v;
                }
            }
        }
    }
    0
}

fn vm_hwm_kib() -> u64 {
    read_proc_status_kib("VmHWM:")
}

fn vm_rss_kib() -> u64 {
    read_proc_status_kib("VmRSS:")
}

fn floor_char(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn slice_window(corpus: &str, offset: usize, len: usize) -> &str {
    let n = corpus.len();
    let start = floor_char(corpus, offset % (n.saturating_sub(len).max(1)));
    let end = floor_char(corpus, (start + len).min(n));
    &corpus[start..end]
}

fn build_batch<'a>(corpus: &'a str, base_offset: usize, batch: usize, row_len: usize) -> Vec<&'a str> {
    let mut rows = Vec::with_capacity(batch);
    let stride = row_len + 137;
    for i in 0..batch {
        rows.push(slice_window(corpus, base_offset + i * stride, row_len));
    }
    rows
}

fn hash_u32s(ids: &[u32]) -> String {
    let mut hasher = blake3::Hasher::new();
    for &id in ids {
        hasher.update(&id.to_le_bytes());
    }
    hasher.finalize().to_hex()[..16].to_string()
}

fn hash_strings(strings: &[String]) -> String {
    let mut hasher = blake3::Hasher::new();
    for s in strings {
        hasher.update(&(s.len() as u64).to_le_bytes());
        hasher.update(s.as_bytes());
    }
    hasher.finalize().to_hex()[..16].to_string()
}

fn verify_all(tok_dir: &Path, corpus_path: &Path, filter: Option<&str>) {
    let corpus = fs::read_to_string(corpus_path).expect("read corpus");
    let mut entries: Vec<PathBuf> = fs::read_dir(tok_dir)
        .expect("read tok_dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    entries.sort();

    let adversarial: Vec<String> = vec![
        String::new(),
        " ".into(),
        "  \t\r\n  ".into(),
        "Hello, world!".into(),
        "a  1".repeat(20_000),
        "x\t\t2 ".repeat(16_000),
        "word   \r\n\r\n  next".repeat(5_000),
        "it's we'LL THEY'RE you've I'd 12345 67890 ".repeat(2_000),
        "cafe\u{301} e\u{301}\u{302} n\u{303}o 中文字符 日本語テキスト 🦀👨\u{200d}👩\u{200d}👧 ".repeat(1_500),
        "<p>[[a|b]] <s </s [INS <|im_star <thin <dsml </tool_cal ]~ ]! x</p>\n".repeat(1_500),
        slice_window(&corpus, 100_000, 140).to_string(),
        slice_window(&corpus, 500_000, 4096).to_string(),
        slice_window(&corpus, 2_000_000, 65536 + 7).to_string(),
        slice_window(&corpus, 5_000_000, 1_048_576).to_string(),
    ];

    let tmp_dir = std::env::temp_dir().join(format!("snaptokens-verify-{}", std::process::id()));
    fs::create_dir(&tmp_dir).unwrap();

    for path in entries {
        let name = path.file_stem().unwrap().to_str().unwrap();
        if let Some(f) = filter {
            if !f.split(',').any(|x| x == name) {
                continue;
            }
        }
        eprint!("verify {name} ... ");
        let raw_bytes = fs::read(&path).expect("read tok");
        let hf = tokenizers::Tokenizer::from_bytes(&raw_bytes).expect("hf load");
        let st_json = Tokenizer::load_file(&path).expect("snaptokens load_file");
        let val: serde_json::Value = serde_json::from_slice(&raw_bytes).expect("parse val");
        let st_val = Tokenizer::from_json(val).expect("snaptokens from_json");

        // ST roundtrip
        let tmp_json = tmp_dir.join(format!("{name}.json"));
        fs::write(&tmp_json, &raw_bytes).unwrap();
        let st_created = Tokenizer::load_file_with_st_cache(&tmp_json).expect("st create");
        let st_cached = Tokenizer::load_file_with_st_cache(&tmp_json).expect("st cached");
        let st_direct = Tokenizer::load_file_with_st_cache(tmp_json.with_extension("st")).expect("st direct");

        // Inject real added tokens into one large doc
        let mut added_tokens: Vec<(u32, String)> = hf
            .get_added_tokens_decoder()
            .into_iter()
            .map(|(id, t)| (id, t.content))
            .collect();
        added_tokens.sort_by_key(|(id, _)| *id);
        let mut with_added = slice_window(&corpus, 1_000_000, 70_000).to_string();
        for (i, (_, tok)) in added_tokens.iter().take(6).enumerate() {
            let at = floor_char(&with_added, (i + 1) * 10_000);
            with_added.insert_str(at, tok);
        }

        let mut inputs: Vec<&str> = adversarial.iter().map(String::as_str).collect();
        inputs.push(with_added.as_str());

        for add_special in [false, true] {
            let expected_rows: Vec<Vec<u32>> = inputs
                .iter()
                .map(|s| hf.encode(*s, add_special).expect("hf encode").get_ids().to_vec())
                .collect();

            // Check all loaded variants on a sample of inputs
            for (vname, tok) in [
                ("json", &st_json),
                ("value", &st_val),
                ("st_created", &st_created),
                ("st_cached", &st_cached),
                ("st_direct", &st_direct),
            ] {
                for (i, s) in inputs.iter().enumerate() {
                    if vname != "json" && i > 10 && i < inputs.len() - 1 {
                        continue;
                    }
                    let got = tok.encode(s, add_special).expect("encode");
                    assert_eq!(got, expected_rows[i], "{name} ({vname}) encode idx={i} special={add_special}");
                }
            }

            // Check encode_batch & encode_batch_ragged
            let batch_got = st_json.encode_batch(&inputs, add_special).expect("encode_batch");
            assert_eq!(batch_got, expected_rows, "{name} encode_batch special={add_special}");
            let (ragged_ids, ragged_lens) = st_json.encode_batch_ragged(&inputs, add_special).expect("encode_batch_ragged");
            let mut off = 0;
            for (i, &len) in ragged_lens.iter().enumerate() {
                assert_eq!(&ragged_ids[off..off + len], expected_rows[i].as_slice(), "{name} ragged idx={i} special={add_special}");
                off += len;
            }
            assert_eq!(off, ragged_ids.len());

            // Single-doc ragged >= 64KiB (partition trigger!)
            for &idx in &[4, 5, 6, 7, 8, 9, 12, 13, inputs.len() - 1] {
                let (r_ids, r_lens) = st_json.encode_batch_ragged(&[inputs[idx]], add_special).expect("single ragged");
                assert_eq!(r_ids, expected_rows[idx], "{name} single ragged idx={idx} special={add_special}");
                assert_eq!(r_lens, vec![expected_rows[idx].len()]);
            }

            // Decode checks (skip_special = false, true)
            for skip_special in [false, true] {
                let mut decode_cases: Vec<Vec<u32>> = expected_rows.iter().take(12).cloned().collect();
                // Add an added-token-heavy case + out-of-range ID
                if !added_tokens.is_empty() {
                    let mut mixed = Vec::new();
                    for i in 0..64 {
                        mixed.push(added_tokens[i % added_tokens.len()].0);
                        if let Some(row) = expected_rows.get(10) {
                            if !row.is_empty() {
                                mixed.push(row[i % row.len()]);
                            }
                        }
                    }
                    mixed.push(u32::MAX);
                    decode_cases.push(mixed);
                }

                let mut hf_decoded = Vec::with_capacity(decode_cases.len());
                for (i, ids) in decode_cases.iter().enumerate() {
                    let exp = hf.decode(ids, skip_special).expect("hf decode");
                    let got = st_json.decode(ids, skip_special).expect("st decode");
                    assert_eq!(got, exp, "{name} decode idx={i} skip={skip_special}");
                    hf_decoded.push(exp);
                }

                let refs: Vec<&[u32]> = decode_cases.iter().map(Vec::as_slice).collect();
                let batch_dec = st_json.decode_batch(&refs, skip_special).expect("decode_batch");
                assert_eq!(batch_dec, hf_decoded, "{name} decode_batch skip={skip_special}");

                // DecodeStream test on a unicode + prose slice (compare step-by-step against HF DecodeStream!)
                if let Some(ids) = expected_rows.get(8) {
                    let sample = &ids[..ids.len().min(200)];
                    let mut hf_stream = hf.decode_stream(skip_special);
                    let mut stream = DecodeStream::new(vec![], skip_special);
                    for (si, &id) in sample.iter().enumerate() {
                        let exp_step = hf_stream.step(id).expect("hf stream step");
                        let got_step = stream.step(&st_json, vec![id]).expect("st stream step");
                        assert_eq!(got_step, exp_step, "{name} DecodeStream step1 idx={si} skip={skip_special}");
                    }
                }
            }
        }
        eprintln!("OK");
    }
    let _ = fs::remove_dir_all(&tmp_dir);
}

fn bench_encode(tok_path: &Path, corpus_path: &Path, mode: &str, rounds: usize) {
    let corpus = fs::read_to_string(corpus_path).expect("read corpus");
    let tok = Tokenizer::load_file_with_st_cache(tok_path).expect("load tok");
    bench_encode_loaded(&tok, tok_path, &corpus, mode, rounds);
}

fn bench_encode_loaded(tok: &Tokenizer, tok_path: &Path, corpus: &str, mode: &str, rounds: usize) {

    // Pre-build synthetic markup / added-token 1 MiB strings if needed
    let added_tok_str: Option<String> = if mode == "ragged1_1m_added" {
        let raw_bytes = fs::read(tok_path).unwrap();
        let hf = tokenizers::Tokenizer::from_bytes(&raw_bytes).unwrap();
        let mut added: Vec<(u32, String)> = hf
            .get_added_tokens_decoder()
            .into_iter()
            .map(|(id, t)| (id, t.content))
            .collect();
        added.sort_by_key(|(id, _)| *id);
        added.first().map(|(_, s)| s.clone())
    } else {
        None
    };

    // Warmup 1 round (except cold_novel)
    let warmup = if mode == "cold_novel" { 0 } else { 1 };
    let total_rounds = warmup + rounds;
    let base_stride = 4_000_000usize;

    for r in 0..total_rounds {
        let offset = 1_000_000 + r * base_stride;
        match mode {
            "scalar_140" => {
                let rows = build_batch(corpus, offset, 2000, 140);
                let mut total_bytes = 0usize;
                let mut total_toks = 0usize;
                let mut h = blake3::Hasher::new();
                let t0 = Instant::now();
                for &s in &rows {
                    let ids = tok.encode(black_box(s), false).unwrap();
                    total_toks += ids.len();
                    total_bytes += s.len();
                    if let Some(&first) = ids.first() {
                        h.update(&first.to_le_bytes());
                    }
                    drop(black_box(ids));
                }
                let ns = t0.elapsed().as_nanos();
                if r >= warmup {
                    println!(
                        "{{\"mode\":\"{}\",\"round\":{},\"ns\":{},\"bytes\":{},\"tokens\":{},\"rss_kib\":{},\"hwm_kib\":{},\"hash\":\"{}\"}}",
                        mode, r - warmup, ns, total_bytes, total_toks, vm_rss_kib(), vm_hwm_kib(), &h.finalize().to_hex()[..16]
                    );
                }
            }
            "scalar_4k" => {
                let rows = build_batch(corpus, offset, 256, 4096);
                let mut total_bytes = 0usize;
                let mut total_toks = 0usize;
                let mut h = blake3::Hasher::new();
                let t0 = Instant::now();
                for &s in &rows {
                    let ids = tok.encode(black_box(s), false).unwrap();
                    total_toks += ids.len();
                    total_bytes += s.len();
                    h.update(&(ids.len() as u64).to_le_bytes());
                    drop(black_box(ids));
                }
                let ns = t0.elapsed().as_nanos();
                if r >= warmup {
                    println!(
                        "{{\"mode\":\"{}\",\"round\":{},\"ns\":{},\"bytes\":{},\"tokens\":{},\"rss_kib\":{},\"hwm_kib\":{},\"hash\":\"{}\"}}",
                        mode, r - warmup, ns, total_bytes, total_toks, vm_rss_kib(), vm_hwm_kib(), &h.finalize().to_hex()[..16]
                    );
                }
            }
            "scalar_64k" => {
                let rows = build_batch(corpus, offset, 32, 65536);
                let mut total_bytes = 0usize;
                let mut total_toks = 0usize;
                let mut h = blake3::Hasher::new();
                let t0 = Instant::now();
                for &s in &rows {
                    let ids = tok.encode(black_box(s), false).unwrap();
                    total_toks += ids.len();
                    total_bytes += s.len();
                    h.update(&(ids.len() as u64).to_le_bytes());
                    drop(black_box(ids));
                }
                let ns = t0.elapsed().as_nanos();
                if r >= warmup {
                    println!(
                        "{{\"mode\":\"{}\",\"round\":{},\"ns\":{},\"bytes\":{},\"tokens\":{},\"rss_kib\":{},\"hwm_kib\":{},\"hash\":\"{}\"}}",
                        mode, r - warmup, ns, total_bytes, total_toks, vm_rss_kib(), vm_hwm_kib(), &h.finalize().to_hex()[..16]
                    );
                }
            }
            "scalar_1m" => {
                let rows = build_batch(corpus, offset, 4, 1_048_576);
                let mut total_bytes = 0usize;
                let mut total_toks = 0usize;
                let mut h = blake3::Hasher::new();
                let t0 = Instant::now();
                for &s in &rows {
                    let ids = tok.encode(black_box(s), false).unwrap();
                    total_toks += ids.len();
                    total_bytes += s.len();
                    h.update(&(ids.len() as u64).to_le_bytes());
                    drop(black_box(ids));
                }
                let ns = t0.elapsed().as_nanos();
                if r >= warmup {
                    println!(
                        "{{\"mode\":\"{}\",\"round\":{},\"ns\":{},\"bytes\":{},\"tokens\":{},\"rss_kib\":{},\"hwm_kib\":{},\"hash\":\"{}\"}}",
                        mode, r - warmup, ns, total_bytes, total_toks, vm_rss_kib(), vm_hwm_kib(), &h.finalize().to_hex()[..16]
                    );
                }
            }
            "batch32_140" | "batch512_140" | "ragged32_140" | "ragged512_140" => {
                let batch = if mode.contains("512") { 512 } else { 32 };
                let reps = if batch == 512 { 16 } else { 128 };
                let is_ragged = mode.starts_with("ragged");
                let mut batches = Vec::with_capacity(reps);
                for b in 0..reps {
                    batches.push(build_batch(corpus, offset + b * batch * 280, batch, 140));
                }
                let mut total_bytes = 0usize;
                let mut total_toks = 0usize;
                let mut h = blake3::Hasher::new();
                let t0 = Instant::now();
                for rows in &batches {
                    total_bytes += rows.iter().map(|s| s.len()).sum::<usize>();
                    if is_ragged {
                        let (ids, lens) = tok.encode_batch_ragged(black_box(rows), false).unwrap();
                        total_toks += ids.len();
                        h.update(&(ids.len() as u64).to_le_bytes());
                        drop(black_box((ids, lens)));
                    } else {
                        let out = tok.encode_batch(black_box(rows), false).unwrap();
                        let toks: usize = out.iter().map(Vec::len).sum();
                        total_toks += toks;
                        h.update(&(toks as u64).to_le_bytes());
                        drop(black_box(out));
                    }
                }
                let ns = t0.elapsed().as_nanos();
                if r >= warmup {
                    println!(
                        "{{\"mode\":\"{}\",\"round\":{},\"ns\":{},\"bytes\":{},\"tokens\":{},\"rss_kib\":{},\"hwm_kib\":{},\"hash\":\"{}\"}}",
                        mode, r - warmup, ns, total_bytes, total_toks, vm_rss_kib(), vm_hwm_kib(), &h.finalize().to_hex()[..16]
                    );
                }
            }
            "ragged1_64k" | "ragged1_1m" => {
                let (reps, len) = if mode == "ragged1_1m" { (4, 1_048_576) } else { (32, 65536) };
                let rows = build_batch(corpus, offset, reps, len);
                let mut total_bytes = 0usize;
                let mut total_toks = 0usize;
                let mut h = blake3::Hasher::new();
                let t0 = Instant::now();
                for &s in &rows {
                    let (ids, lens) = tok.encode_batch_ragged(black_box(&[s]), false).unwrap();
                    total_bytes += s.len();
                    total_toks += ids.len();
                    h.update(&(ids.len() as u64).to_le_bytes());
                    drop(black_box((ids, lens)));
                }
                let ns = t0.elapsed().as_nanos();
                if r >= warmup {
                    println!(
                        "{{\"mode\":\"{}\",\"round\":{},\"ns\":{},\"bytes\":{},\"tokens\":{},\"rss_kib\":{},\"hwm_kib\":{},\"hash\":\"{}\"}}",
                        mode, r - warmup, ns, total_bytes, total_toks, vm_rss_kib(), vm_hwm_kib(), &h.finalize().to_hex()[..16]
                    );
                }
            }
            "ragged1_1m_markup" => {
                let base = slice_window(corpus, offset, 1_048_576);
                let mut doc = String::with_capacity(base.len() + 65536);
                for (i, chunk) in base.as_bytes().chunks(64).enumerate() {
                    if let Ok(s) = std::str::from_utf8(chunk) {
                        doc.push_str(s);
                    }
                    if i % 2 == 0 {
                        doc.push_str(" <div class=\"x\">[ref]</div> ");
                    }
                }
                let mut total_bytes = 0usize;
                let mut total_toks = 0usize;
                let mut h = blake3::Hasher::new();
                let t0 = Instant::now();
                for _ in 0..4 {
                    let (ids, lens) = tok.encode_batch_ragged(black_box(&[doc.as_str()]), false).unwrap();
                    total_bytes += doc.len();
                    total_toks += ids.len();
                    h.update(&(ids.len() as u64).to_le_bytes());
                    drop(black_box((ids, lens)));
                }
                let ns = t0.elapsed().as_nanos();
                if r >= warmup {
                    println!(
                        "{{\"mode\":\"{}\",\"round\":{},\"ns\":{},\"bytes\":{},\"tokens\":{},\"rss_kib\":{},\"hwm_kib\":{},\"hash\":\"{}\"}}",
                        mode, r - warmup, ns, total_bytes, total_toks, vm_rss_kib(), vm_hwm_kib(), &h.finalize().to_hex()[..16]
                    );
                }
            }
            "ragged1_1m_added" => {
                let base = slice_window(corpus, offset, 1_048_576);
                let mut doc = base.to_string();
                if let Some(ref atok) = added_tok_str {
                    let pos = floor_char(&doc, doc.len() / 2);
                    doc.insert_str(pos, atok);
                }
                let mut total_bytes = 0usize;
                let mut total_toks = 0usize;
                let mut h = blake3::Hasher::new();
                let t0 = Instant::now();
                for _ in 0..4 {
                    let (ids, lens) = tok.encode_batch_ragged(black_box(&[doc.as_str()]), false).unwrap();
                    total_bytes += doc.len();
                    total_toks += ids.len();
                    h.update(&(ids.len() as u64).to_le_bytes());
                    drop(black_box((ids, lens)));
                }
                let ns = t0.elapsed().as_nanos();
                if r >= warmup {
                    println!(
                        "{{\"mode\":\"{}\",\"round\":{},\"ns\":{},\"bytes\":{},\"tokens\":{},\"rss_kib\":{},\"hwm_kib\":{},\"hash\":\"{}\"}}",
                        mode, r - warmup, ns, total_bytes, total_toks, vm_rss_kib(), vm_hwm_kib(), &h.finalize().to_hex()[..16]
                    );
                }
            }
            "cold_novel" => {
                // Fresh tokenizer instance per round so piece caches are 100% cold (exercises BPE merge heap & lookup!)
                let fresh = Tokenizer::load_file_with_st_cache(tok_path).unwrap();
                let slice = slice_window(corpus, offset, 512 * 1024);
                let t0 = Instant::now();
                let ids = fresh.encode(black_box(slice), false).unwrap();
                let toks = ids.len();
                let hash = hash_u32s(&ids);
                drop(black_box(ids));
                let ns = t0.elapsed().as_nanos();
                drop(fresh);
                println!(
                    "{{\"mode\":\"{}\",\"round\":{},\"ns\":{},\"bytes\":{},\"tokens\":{},\"rss_kib\":{},\"hwm_kib\":{},\"hash\":\"{}\"}}",
                    mode, r, ns, slice.len(), toks, vm_rss_kib(), vm_hwm_kib(), hash
                );
            }
            other => panic!("unknown encode mode: {other}"),
        }
    }
}

fn bench_decode(tok_path: &Path, corpus_path: &Path, mode: &str, rounds: usize) {
    let corpus = fs::read_to_string(corpus_path).expect("read corpus");
    let tok = Tokenizer::load_file_with_st_cache(tok_path).expect("load tok");
    bench_decode_loaded(&tok, tok_path, &corpus, mode, rounds);
}

fn bench_decode_loaded(tok: &Tokenizer, tok_path: &Path, corpus: &str, mode: &str, rounds: usize) {

    let skip = !mode.ends_with("_noskip");

    // Prepare deterministic ID streams
    let ids_pool: Vec<Vec<u32>> = match mode {
        "dec_128_skip" | "dec_128_noskip" => {
            build_batch(corpus, 200_000, 1024, 600)
                .into_iter()
                .map(|s| {
                    let mut v = tok.encode(s, true).unwrap();
                    v.truncate(128);
                    v
                })
                .collect()
        }
        "dec_4k_skip" | "dec_4k_noskip" => {
            build_batch(corpus, 500_000, 64, 18_000)
                .into_iter()
                .map(|s| {
                    let mut v = tok.encode(s, true).unwrap();
                    v.truncate(4096);
                    v
                })
                .collect()
        }
        "dec_64k_skip" => {
            build_batch(corpus, 1_000_000, 8, 280_000)
                .into_iter()
                .map(|s| {
                    let mut v = tok.encode(s, true).unwrap();
                    v.truncate(65536);
                    v
                })
                .collect()
        }
        "dec_batch8_128" => {
            build_batch(corpus, 300_000, 1024, 600)
                .into_iter()
                .map(|s| {
                    let mut v = tok.encode(s, true).unwrap();
                    v.truncate(128);
                    v
                })
                .collect()
        }
        "dec_batch32_1k" => {
            build_batch(corpus, 700_000, 256, 5_000)
                .into_iter()
                .map(|s| {
                    let mut v = tok.encode(s, true).unwrap();
                    v.truncate(1024);
                    v
                })
                .collect()
        }
        "dec_giant" => {
            let chunk = slice_window(corpus, 2_000_000, 9_000_000);
            let mut v = tok.encode(chunk, false).unwrap();
            v.truncate(2_000_000);
            vec![v]
        }
        "dec_stream1" | "dec_stream8" => {
            build_batch(corpus, 400_000, 16, 4096)
                .into_iter()
                .map(|s| {
                    let mut v = tok.encode(s, true).unwrap();
                    v.truncate(512);
                    v
                })
                .collect()
        }
        "dec_added_heavy" => {
            let raw_bytes = fs::read(tok_path).unwrap();
            let hf = tokenizers::Tokenizer::from_bytes(&raw_bytes).unwrap();
            let mut added_ids: Vec<u32> = hf.get_added_tokens_decoder().keys().copied().collect();
            added_ids.sort_unstable();
            build_batch(corpus, 600_000, 1024, 400)
                .into_iter()
                .map(|s| {
                    let base = tok.encode(s, false).unwrap();
                    let mut row = Vec::with_capacity(128);
                    for i in 0..128 {
                        if i % 2 == 0 && !added_ids.is_empty() {
                            row.push(added_ids[i % added_ids.len()]);
                        } else if !base.is_empty() {
                            row.push(base[i % base.len()]);
                        }
                    }
                    row
                })
                .collect()
        }
        other => panic!("unknown decode mode: {other}"),
    };

    let warmup = 1usize;
    for r in 0..(warmup + rounds) {
        let mut total_ids = 0usize;
        let mut out_bytes = 0usize;
        let mut h = blake3::Hasher::new();
        let t0 = Instant::now();
        match mode {
            "dec_batch8_128" | "dec_batch32_1k" => {
                let bsz = if mode == "dec_batch32_1k" { 32 } else { 8 };
                let refs: Vec<&[u32]> = ids_pool.iter().map(Vec::as_slice).collect();
                for chunk in refs.chunks(bsz) {
                    total_ids += chunk.iter().map(|s| s.len()).sum::<usize>();
                    let out = tok.decode_batch(black_box(chunk), skip).unwrap();
                    for s in &out {
                        out_bytes += s.len();
                    }
                    h.update(hash_strings(&out).as_bytes());
                    drop(black_box(out));
                }
            }
            "dec_stream1" | "dec_stream8" => {
                let step_sz = if mode == "dec_stream8" { 8 } else { 1 };
                for row in &ids_pool {
                    let mut stream = DecodeStream::new(vec![], skip);
                    total_ids += row.len();
                    for chunk in row.chunks(step_sz) {
                        if let Some(piece) = stream.step(&tok, chunk.to_vec()).unwrap() {
                            out_bytes += piece.len();
                            h.update(piece.as_bytes());
                            drop(black_box(piece));
                        }
                    }
                }
            }
            _ => {
                let use_skip = if mode == "dec_added_heavy" { false } else { skip };
                for row in &ids_pool {
                    total_ids += row.len();
                    let s = tok.decode(black_box(row), use_skip).unwrap();
                    out_bytes += s.len();
                    h.update(s.as_bytes());
                    drop(black_box(s));
                }
            }
        }
        let ns = t0.elapsed().as_nanos();
        if r >= warmup {
            println!(
                "{{\"mode\":\"{}\",\"round\":{},\"ns\":{},\"ids\":{},\"out_bytes\":{},\"rss_kib\":{},\"hwm_kib\":{},\"hash\":\"{}\"}}",
                mode, r - warmup, ns, total_ids, out_bytes, vm_rss_kib(), vm_hwm_kib(), &h.finalize().to_hex()[..16]
            );
        }
    }
}

fn bench_load(tok_path: &Path, mode: &str, rounds: usize, tmp_dir: &Path) {
    fs::create_dir_all(tmp_dir).unwrap();
    let raw_bytes = fs::read(tok_path).expect("read tok json");
    match mode {
        "json" => {
            for r in 0..rounds {
                let t0 = Instant::now();
                let tok = Tokenizer::load_file(black_box(tok_path)).unwrap();
                let rss = vm_rss_kib();
                let hwm = vm_hwm_kib();
                drop(black_box(tok));
                let ns = t0.elapsed().as_nanos();
                println!("{{\"round\":{r},\"ns\":{ns},\"rss_kib\":{rss},\"hwm_kib\":{hwm}}}");
            }
        }
        "value" => {
            let val: serde_json::Value = serde_json::from_slice(&raw_bytes).unwrap();
            for r in 0..rounds {
                let input = val.clone();
                let t0 = Instant::now();
                let tok = Tokenizer::from_json(black_box(input)).unwrap();
                let rss = vm_rss_kib();
                let hwm = vm_hwm_kib();
                drop(black_box(tok));
                let ns = t0.elapsed().as_nanos();
                println!("{{\"round\":{r},\"ns\":{ns},\"rss_kib\":{rss},\"hwm_kib\":{hwm}}}");
            }
        }
        "st" => {
            let st_json = tmp_dir.join("cached.json");
            fs::write(&st_json, &raw_bytes).unwrap();
            let _ = Tokenizer::load_file_with_st_cache(&st_json).unwrap();
            let st_path = st_json.with_extension("st");
            for r in 0..rounds {
                let t0 = Instant::now();
                let tok = Tokenizer::load_file_with_st_cache(black_box(&st_path)).unwrap();
                let rss = vm_rss_kib();
                let hwm = vm_hwm_kib();
                drop(black_box(tok));
                let ns = t0.elapsed().as_nanos();
                println!("{{\"round\":{r},\"ns\":{ns},\"rss_kib\":{rss},\"hwm_kib\":{hwm}}}");
            }
        }
        "st_create" => {
            let fresh = tmp_dir.join("fresh.json");
            for r in 0..rounds {
                fs::write(&fresh, &raw_bytes).unwrap();
                let _ = fs::remove_file(fresh.with_extension("st"));
                let t0 = Instant::now();
                let tok = Tokenizer::load_file_with_st_cache(black_box(&fresh)).unwrap();
                let rss = vm_rss_kib();
                let hwm = vm_hwm_kib();
                drop(black_box(tok));
                let ns = t0.elapsed().as_nanos();
                println!("{{\"round\":{r},\"ns\":{ns},\"rss_kib\":{rss},\"hwm_kib\":{hwm}}}");
            }
        }
        "rss" => {
            // Measure steady-state RSS delta of holding one loaded Tokenizer
            let before = vm_rss_kib();
            let tok = Tokenizer::load_file(tok_path).unwrap();
            let after = vm_rss_kib();
            let hwm = vm_hwm_kib();
            black_box(&tok);
            println!("{{\"before_rss_kib\":{before},\"after_rss_kib\":{after},\"delta_rss_kib\":{},\"hwm_kib\":{hwm}}}", after.saturating_sub(before));
            drop(tok);
        }
        other => panic!("unknown load mode: {other}"),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: eval-harness <verify|encode|decode|load> ...");
        std::process::exit(2);
    }
    match args[1].as_str() {
        "verify" => {
            let tok_dir = Path::new(&args[2]);
            let corpus = Path::new(&args[3]);
            let filter = args.get(4).map(String::as_str);
            verify_all(tok_dir, corpus, filter);
        }
        "encode" => {
            let tok = Path::new(&args[2]);
            let corpus = Path::new(&args[3]);
            let mode = &args[4];
            let rounds: usize = args[5].parse().unwrap();
            bench_encode(tok, corpus, mode, rounds);
        }
        "encode_multi" => {
            let tok = Path::new(&args[2]);
            let corpus = Path::new(&args[3]);
            let modes = &args[4];
            let rounds: usize = args[5].parse().unwrap();
            let corpus_text = fs::read_to_string(corpus).expect("read corpus");
            let loaded = Tokenizer::load_file_with_st_cache(tok).expect("load tok");
            for mode in modes.split(',') {
                bench_encode_loaded(&loaded, tok, &corpus_text, mode, rounds);
            }
        }
        "decode" => {
            let tok = Path::new(&args[2]);
            let corpus = Path::new(&args[3]);
            let mode = &args[4];
            let rounds: usize = args[5].parse().unwrap();
            bench_decode(tok, corpus, mode, rounds);
        }
        "decode_multi" => {
            let tok = Path::new(&args[2]);
            let corpus = Path::new(&args[3]);
            let modes = &args[4];
            let rounds: usize = args[5].parse().unwrap();
            let corpus_text = fs::read_to_string(corpus).expect("read corpus");
            let loaded = Tokenizer::load_file_with_st_cache(tok).expect("load tok");
            for mode in modes.split(',') {
                bench_decode_loaded(&loaded, tok, &corpus_text, mode, rounds);
            }
        }
        "load" => {
            let tok = Path::new(&args[2]);
            let mode = &args[3];
            let rounds: usize = args[4].parse().unwrap();
            let tmp = Path::new(&args[5]);
            bench_load(tok, mode, rounds, tmp);
        }
        other => panic!("unknown command: {other}"),
    }
}

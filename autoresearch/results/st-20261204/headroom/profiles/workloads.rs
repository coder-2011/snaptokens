use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::fs;
use std::hint::black_box;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use snaptokens::{DecodeStream, Tokenizer};

struct CountingAlloc;
static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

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

fn profile_workload<F: FnMut()>(name: &str, mut f: F) {
    // Warmup
    f();
    let a0 = ALLOC_CALLS.load(Ordering::Relaxed);
    let b0 = ALLOC_BYTES.load(Ordering::Relaxed);
    let guard = pprof::ProfilerGuardBuilder::default()
        .frequency(1000)
        .blocklist(&["libc", "libgcc", "pthread", "vdso"])
        .build()
        .unwrap();
    let t0 = Instant::now();
    let mut iters = 0u64;
    while t0.elapsed().as_millis() < 600 {
        f();
        iters += 1;
    }
    let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let a1 = ALLOC_CALLS.load(Ordering::Relaxed) - a0;
    let b1 = ALLOC_BYTES.load(Ordering::Relaxed) - b0;
    let report = guard.report().build().unwrap();

    // Aggregate self + inclusive leaf symbols
    let mut self_counts: HashMap<String, isize> = HashMap::new();
    let mut total_samples: isize = 0;
    for (frames, &count) in &report.data {
        total_samples += count;
        // Find top non-std/non-alloc user frame for self attribution
        let mut chosen = String::from("<unknown>");
        for frame in &frames.frames {
            for sym in frame {
                let s = sym.name();
                if s.contains("snaptokens") || s.contains("daachorse") || s.contains("icu_") || s.contains("memchr") || s.contains("rayon") || s.contains("serde_json") || s.contains("bincode") || s.contains("blake3") {
                    chosen = s;
                    break;
                }
            }
            if chosen != "<unknown>" {
                break;
            }
        }
        *self_counts.entry(chosen).or_default() += count;
    }
    let mut ranked: Vec<_> = self_counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1));

    println!("\n=== PROFILE: {name} ({iters} iters, {:.2} ms/iter, {:.1} allocs/iter, {:.1} KiB/iter, {total_samples} samples) ===",
        dt_ms / iters as f64, a1 as f64 / iters as f64, (b1 as f64 / iters as f64) / 1024.0);
    for (sym, cnt) in ranked.into_iter().take(10) {
        let pct = 100.0 * cnt as f64 / total_samples.max(1) as f64;
        println!("  {:5.1}%  ({:4})  {}", pct, cnt, sym);
    }
}

fn main() {
    let root = std::path::PathBuf::from(std::env::var_os("BENCH_INPUTS").expect("set BENCH_INPUTS"));
    let tok_dir = root.join("tokenizers");
    let corpus = fs::read_to_string(root.join("corpora/enwik8.txt")).unwrap();

    // Load profiles (using fresh copies)
    for m in ["qwen-3", "gemma-3", "t5-base"] {
        let p = tok_dir.join(format!("{m}.json"));
        let st_p = Path::new("/tmp/prof-st").join(format!("{m}.json"));
        fs::create_dir_all("/tmp/prof-st").unwrap();
        fs::copy(&p, &st_p).unwrap();
        let _ = Tokenizer::load_file_with_st_cache(&st_p).unwrap();
        let st_file = st_p.with_extension("st");
        profile_workload(&format!("{m}:load_st"), || {
            let t = Tokenizer::load_file_with_st_cache(&st_file).unwrap();
            black_box(t);
        });
    }

    // Encode + Decode + Stream profiles
    for m in ["gpt-2", "qwen-3", "deepseek-v3-2", "gpt-oss", "gemma-3", "t5-base"] {
        let p = tok_dir.join(format!("{m}.json"));
        let tok = Tokenizer::load_file_with_st_cache(&p).unwrap();
        let rows_32: Vec<&str> = (0..32).map(|i| slice_window(&corpus, 500_000 + i * 2600, 2200)).collect();
        let rows_512: Vec<&str> = (0..512).map(|i| slice_window(&corpus, 200_000 + i * 280, 140)).collect();
        let doc_1m = slice_window(&corpus, 3_000_000, 1_048_576);
        let s_4k = slice_window(&corpus, 1_000_000, 4096);

        profile_workload(&format!("{m}:encode_4k_scalar"), || {
            let ids = tok.encode(black_box(s_4k), false).unwrap();
            black_box(ids);
        });
        profile_workload(&format!("{m}:ragged_32x512_special_true"), || {
            let r = tok.encode_batch_ragged(black_box(&rows_32), true).unwrap();
            black_box(r);
        });
        profile_workload(&format!("{m}:ragged_512x140_special_false"), || {
            let r = tok.encode_batch_ragged(black_box(&rows_512), false).unwrap();
            black_box(r);
        });
        if m != "gpt-2" {
            profile_workload(&format!("{m}:encode_1m_single"), || {
                let ids = tok.encode(black_box(doc_1m), false).unwrap();
                black_box(ids);
            });
        }

        // Decode + DecodeStream
        let ids_4k: Vec<u32> = tok.encode(slice_window(&corpus, 4_000_000, 18_000), true).unwrap().into_iter().take(4096).collect();
        let ids_stream: Vec<u32> = ids_4k.iter().copied().take(512).collect();
        profile_workload(&format!("{m}:decode_4k"), || {
            let s = tok.decode(black_box(&ids_4k), true).unwrap();
            black_box(s);
        });
        profile_workload(&format!("{m}:decode_stream1_512"), || {
            let mut st = DecodeStream::new(vec![], true);
            for &id in &ids_stream {
                black_box(st.step(&tok, vec![id]).unwrap());
            }
        });
    }
}

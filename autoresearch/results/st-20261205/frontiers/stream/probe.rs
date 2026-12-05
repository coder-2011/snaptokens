use snaptokens::{DecodeStream, Tokenizer};
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

struct Alloc;
static TRACK: AtomicBool = AtomicBool::new(false);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static REALLOCS: AtomicUsize = AtomicUsize::new(0);
fn change(old: usize, new: usize) {
    let live = if new >= old {
        LIVE.fetch_add(new - old, Relaxed) + (new - old)
    } else {
        LIVE.fetch_sub(old - new, Relaxed) - (old - new)
    };
    PEAK.fetch_max(live, Relaxed);
}
unsafe impl GlobalAlloc for Alloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && TRACK.load(Relaxed) {
            ALLOCS.fetch_add(1, Relaxed);
            change(0, layout.size());
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        if TRACK.load(Relaxed) { change(layout.size(), 0); }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, new) };
        if !ptr.is_null() && TRACK.load(Relaxed) {
            REALLOCS.fetch_add(1, Relaxed);
            change(layout.size(), new);
        }
        ptr
    }
}
#[global_allocator]
static ALLOCATOR: Alloc = Alloc;

fn tokenizer() -> Tokenizer {
    let json = r#"{"version":"1.0","model":{"type":"BPE","merges":[],"vocab":{
        "a":0,"hello":1,"ðŁĮį":2,"�":3,"ð":4,"Ġworld":5}},
        "decoder":{"type":"ByteLevel","add_prefix_space":false,
        "trim_offsets":false,"use_regex":false}}"#;
    Tokenizer::from_json(serde_json::from_str(json).unwrap()).unwrap()
}
fn run(t: &Tokenizer, kind: &str, steps: usize, streams: usize) -> (usize, usize) {
    let mut digest = 0usize;
    let mut retained = 0;
    for _ in 0..streams {
        let mut stream = DecodeStream::new(vec![], false);
        for i in 0..steps {
            let id = match kind {
                "ascii" => [0, 1, 5][i % 3],
                "unicode" => [2, 0, 2, 1][i % 4],
                "withheld" if i + 1 != steps => 3,
                "burst" if i % 257 != 256 => 3,
                _ => 0,
            };
            if let Some(text) = stream.step_one(black_box(t), black_box(id)).unwrap() {
                digest = digest.wrapping_add(text.len() + usize::from(text.as_bytes()[0]));
                drop(black_box(text));
            }
        }
        for _ in 0..16 { drop(black_box(stream.step_one(t, 0).unwrap())); }
        retained = retained.max(LIVE.load(Relaxed));
    }
    (digest, retained)
}
fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap();
    let kind = args.next().unwrap();
    let steps = args.next().unwrap().parse().unwrap();
    let streams = args.next().unwrap().parse().unwrap();
    let t = tokenizer();
    black_box(t.decode(&[0, 2, 3, 4, 5], false).unwrap());
    if mode == "alloc" {
        TRACK.store(true, Relaxed);
        let (digest, retained) = run(&t, &kind, steps, streams);
        TRACK.store(false, Relaxed);
        assert_eq!(LIVE.load(Relaxed), 0);
        println!("{kind},{steps},{streams},{digest},{},{},{},{retained}", ALLOCS.load(Relaxed), REALLOCS.load(Relaxed), PEAK.load(Relaxed));
    } else {
        run(&t, &kind, steps.min(64), 2);
        let start = Instant::now();
        let (digest, _) = run(&t, &kind, steps, streams);
        println!("{kind},{steps},{streams},{digest},{}", start.elapsed().as_nanos());
    }
}

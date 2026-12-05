# Stream snapshot writes without holding the full encoded Vec

The candidate keeps the atomic temporary-file, 52-byte header, incremental BLAKE3 checksum and rename protocol; it does not optimize direct `.st` reads. Baseline `bfc61710`; prototype `4ae6b031`; `6c752267` adds tests only. Initial fresh-process allocation screen (single observations, no CI):

| Model | Requested live heap peak, bytes (parent → candidate) | Process RSS peak, KiB | Wall s |
|---|---:|---:|---:|
| Qwen-3 | 56,271,628 → 55,218,869 | 89,628 → 78,792 | 0.661 → 0.555 |
| T5-base | 17,639,500 → 17,639,520 | 28,136 → 27,744 | 0.127 → 0.105 |

Each `*.events.txt` records the requested-heap peak and large allocation/reallocation/free events. It does not model simultaneous old/new realloc buffers, allocator retention or non-Rust allocations. Qwen's baseline event 47 grew a buffer from 10,987,392 to 21,974,784 B, leaving requested live heap 94 bytes below peak. Attribution to the output buffer is inferred, not stack-traced. The candidate removes this event but has an earlier near-equal peak. T5 peaks earlier than the output allocation.

Across independent calls T5 generated hashes agree; Qwen snapshot hashes differ. That does **not** isolate the serializer: separately constructed in-memory payloads can differ. The cause was not proven. [11 targeted tests](unit-tests.txt) subsequently passed, including old/new byte identity on the *same* BPE and Unigram payloads, decoding, replacement, partial writes and failed-rename cleanup. These tests neither overturn the observed Qwen cross-run mismatch nor establish broad HF parity. See the [predeclared fresh-process screen](screen-protocol.txt); no promotion based on this diagnostic alone.

## Final directional creation screen: park

[All 48 process rows](screen-rows.jsonl) are retained. One host, same instrumented driver and toolchain for both arms; no production throughput or parallel startup result. Each fresh process created a new `.st` from a symlink to the immutable JSON, in a unique temporary file location. Six alternating AB/BA pairs **per model**, followed by two baseline A/A pairs per model. `wall_s` covers process spawn to exit; `rss_kib` is OS-reported process HWM (`wait4`). A/B reports median of within-pair ratios, not a ratio of medians. A/A compares first/second launch for wall and second-minus-first for memory. A/A is not a calibrated confidence interval.

| Model | Wall A/B, parent ÷ candidate | Median RSS delta, candidate − parent (KiB) | Baseline A/A wall | A/A RSS delta (KiB) |
|---|---:|---:|---:|---:|
| Qwen-3 BPE | 0.991× | −10,976 | 1.026× | −50 |
| Gemma-3 BPE | 1.016× | −44 | 0.924× | −60 |
| T5-base Unigram | 0.995× | invalid: inherited floor | 0.996× | invalid: inherited floor |

All 16 T5 processes reported exactly 55,780 KiB. The launcher read the larger Gemma input first; its high-water floor was inherited by the children. **T5 RSS in this screen is invalid**, not evidence for equal physical memory use. The separate single-launch T5 observations above do not establish a repeatable memory effect. Qwen and Gemma exceeded that floor.

Qwen's median paired HWM ratio is 0.878×, but Gemma did not show a material reduction. The predeclared gate asked for **both** BPE models to improve; it failed. Park the [prototype](prototype.patch), not a general memory or latency improvement. No wider real-model parity, portability or full performance gate was established. Revisit only for a target where an allocation-lifetime trace shows the output buffer overlaps the actual peak.

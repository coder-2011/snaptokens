# Wave 3 decision cards

Parent for all 18 lanes: `86dcfea1`. These are retrospective cards, not 18 new
whole-matrix measurements. A PR number below identifies the source; read the
[head inventory](pr-inventory.json) rather than assuming the tested head is the
merge commit. See [paired guards](candidates/README.md) for underlying rows.

| Lane / proposed mechanism | What decided it; what would change the decision |
|---|---|
| 01 — ranked hash instead of merge adjacency | **Reject.** On 68,863 missed Qwen pieces, equal outputs but 819 vs 777 ns/piece (best-of-round replay). Repeats E56. Large sorted adjacency rows remain an untested alternative: profile on multiple novel families before changing storage. |
| 02 — integer carry masks, reanchored EOF | **Reject, #69 closed.** Original EOF path split a punctuation span after a combining mark despite passing random/seam tests. Reverted reanchoring. Carry-only gained 1.0079× overall in 84 cells but Gemma warm 64 KiB lost; the follow-up with identical-binary control did not establish robust benefit. |
| 03 — wider batch fan-out | **Reject bundle.** Limiting workers does not cap caller-owned cache lifetime. About 23 MiB per participating application thread is a layout estimate, not measured process growth. Keep deterministic error ordering. |
| 04 — T5 exact-word certificates; Gemma bridge gather | **Hold #68.** Certificates are installed after exact Viterbi agreement, not on mere vocab membership. Six T5 cells 1.1567× [1.1372, 1.1692]; Gemma warm 64 KiB 0.8889× [0.8572, 0.9340]. Two excluded smoke and 12 measurement quartets planned **per model** ([driver](candidates/pr68/confirmation/schedule.json)); four excluded smoke completed and only one of 24 measurement model-quartets accepted in bounded confirmation, no score. Independent Gemma gather uses existing 8 KiB table; ~0.27 vs ~0.88 s kernel gain did not survive the [whole-tokenizer screen](exploratory/README.md#gemma-bridge-gather-rejected). Reject the gather, including the hoisted-dispatch variant. |
| 05 — decode/stream bundle | **Hold.** 206 library passes, two ignored. Earlier 14-model check compared against parent, not HF, before last edit. Separate stream restart and output-conversion hypotheses from the copy-loop work in lane 11. |
| 06 — cold cache allocation/seed layout | **Reject bundle.** GPT-OSS first-encode RSS increase 4,572 vs 12,016 KiB, but Llama seed backing grew 3,908→5,120 KiB before encode. Snapshot zero-key assumption not enforced. Early release of serialized data repeats E13's failed Apple guard. |
| 07 — 512×512 rank-ordered grid | **Reject prototype.** Did not build. Nominal table adds 2 MiB/model; JSON and snapshot compact-ID construction differed. No timing or parity result. |
| 08 — extend dense product grid | **Reject** `787eefb3`: +768 KiB per previously width-256 instance (allocated backing, not measured RSS). Focused differential tests do not clear this guard. Separate stack-only `(rank, position)` minimum was reverted unmeasured. |
| 09 — retain Python UTF-8 backing; nested via ragged | **Merged as allocation reduction.** #71 removes one Rust copy, not Python's backing bytes. 3,660 HF 0.23.3 comparisons; CPython 3.9/3.12/3.14 smoke. Pair batch removed 64 allocations/call. Fresh-process nested-via-ragged guard, 32 rows/16 MiB, instead added 25.8 MiB Qwen and 35.6 MiB T5 with equal digests; reject that change. Eight unpinned A/B pairs/model gave 0.982× on affected APIs versus 1.032× same-binary A/A. Final pinned affected/control aggregates 1.010× / 0.998×, within calibration drift; no throughput claim. |
| 10 — bypass queue lookup on one byte | **Reject** `0b273523`. Immediate ID is exact, but new dispatch is paid on all flushes. Four models × six novel/warm scalar shapes, matched whole-tokenizer smoke 0.90912×; ByteLevel warm 4/64 KiB about 0.75–0.82×. No full-suite promotion run. |
| 11 — compiled arena copy | **Isolate** `d8eb2944` from lane 05. Reduced redundant checks in padded copies; require end-to-end decode, long-piece controls and integration checks on same binary, not disassembly alone. |
| 12 — 4–8 added-token start-byte prefilter | **Draft #70**, exact nibble lookup, bounded vector reads, scalar fallback, stable match order. Targeted scalar/AVX2/AVX-512 and native NEON comparisons separate from the 14-model run on an earlier head. Scan-only corpus at 8 B / 64 KiB: 0.81× / 3.27×. Quiet whole-tokenizer attempt stopped before timing. |
| 13 — aggregate scratch reuse | **Reject.** T5 ragged 512×140 allocation calls 7,554→11.2, but duplicates a 237,535-byte charsmap and retains uncapped decode capacity. Do not extract TLS on this evidence; profile per-batch local scratch on #68 first. |
| 14 — direct-slot copy and high-bit hash | **Hold** `11602e02`. Four-lane copy in unchanged 32-byte slots; [replay](exploratory/cache-simulation.txt) showed 11.5–12.4% fewer simulated warm misses vs baseline (three traces). Not a tokenizer timing. Integration timed out, not a pass. |
| 15 — long multilingual piece splits | **Park** `ef77b11c`. [180 paired corpus digests](exploratory/README.md) agree, not direct HF parity. Warm whole-piece cache is bypassed and eligible models allocate 40–136 KiB lazy tables; no matched RSS or quiet guard. |
| 16 — reuse ranked lookup at JSON construction | **Reject** `f3b95e3f`. Twelve paired direct-JSON loads per model: all six intervals crossed 1 (GPT-OSS 1.002× [0.926, 1.077]). Separate parsed-Value and `.st` controls; no reliable JSON-load benefit. |
| 17 — cached Gemma bridge cuts | **Reject.** Mutable normalizer replacement was absent from cache key; 208 passing library tests missed that mutation. Stateless gather in lane 04 does not share this risk. |
| 18 — backtracking BPE | **Reject.** Prototype had 204 passing / two failing library tests: invalid Unicode boundary and empty output on nonempty DeepSeek input. No throughput inference. |

Two separate correctness proposals, [#72](https://github.com/coder-2011/snaptokens/pull/72)
and [#74](https://github.com/coder-2011/snaptokens/pull/74), are not part of
#68–71. See [correctness](correctness/README.md) for tested heads and scope.

At this audit cutoff, the residual decoder-copy (11) work and follow-up timing for #70 had no final quiet decision. Do not
infer a pass from any partial run. The #72 warm Qwen control also produced
[zero accepted quartets](correctness/scanner/qwen-final/quartets.jsonl) out
of 12, so the previously observed +5.47% synthetic warm-time increase is unresolved. The
four draft source PRs in the inventory are not a combined release candidate.

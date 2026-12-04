# Replay and multilingual checks: what the numbers measure

These three files are **original result rows**, not reconstructed timings.
[Metadata and original hashes](manifest.json). From this directory run
`python3 verify.py`. No tokenizer or corpus download is needed to verify rows.

* `cache-simulation.txt`: `hash-results` from a packed-key cache simulator.
  H0 folds the product, H2 takes high bits. Compare the **miss rates**
  `(100 − hot %)`, not percentage-point changes to hit rate or total encode
  time. Five hash variants, three model traces. The simulation's masks and
  inputs are not a deployed tokenizer; no interval, RSS or gain on new text
  follows from the replay.
* [Base hashes](../candidates/w3-15/hash_base.tsv) / [candidate hashes](../candidates/w3-15/hash_new.tsv).
  Tab columns: arm, operation, model, corpus, first 16 hex characters of
  BLAKE3 over encoded IDs, token count. All 12×15 pairs agree. A truncated
  digest and count comparison to baseline is **not** byte-for-byte proof,
  nor an independent HF comparison. Same harness linked two package IDs;
  baseline Rust sources matched Git, candidate built before its final
  safety-comment edit. No timing is inferred from the contested host runs.

These result files are archived once in this campaign bundle. The packed-key traces, fixture texts
and linked binary are not distributed with the repository. The original
multilingual executable was recorded as SHA-256
`4d37adb5f8703917c3bff0e972080a25385cb954108c42ed616b95fe94fd53fe`.

## Gemma bridge gather: rejected

[Original measurements](gemma-results.txt) for a hoisted-dispatch variant:
48 fresh processes, one Rayon thread, two repeats of base/base/candidate/
candidate per cell. Each loads Gemma JSON and enwik8, warms eight windows,
then encodes 4 MiB of windows with specials off. Timing includes an ID checksum.
Candidate throughput relative to baseline (base median seconds / candidate median):

| Nominal window | 512 B | 4 KiB | 64 KiB |
|---|---:|---:|---:|
| Novel windows | 0.929× | 0.909× | 0.935× |
| Same window | 0.869× | 0.999× | 0.977× |

The per-cell 64-bit checksums agreed, **not** an independent HF comparison.
RSS below each row is per-process Linux `ru_maxrss` in KiB, not a model-only
measurement. No isolation or uncertainty interval established a precise loss;
repeat timings varied. Neither the earlier isolated gather kernel nor dispatch
hoisting justified retaining this change. Binary and harness digests are in
the [manifest](manifest.json); the hoist was an uncommitted local variant,
not a reproducibly attested commit or a test of #68.

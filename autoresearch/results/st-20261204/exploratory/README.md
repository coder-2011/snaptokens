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

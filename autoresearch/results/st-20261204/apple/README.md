# Native ARM64: exact heads, filtered checks only

An Apple M2 ran **24 Cargo tests**: [19 on #70](pr70-tests.txt),
[four on #72](pr72-tests.txt) and [one on #74](pr74-tests.txt). Each file
contains the original per-test verdict lines, excluding build noise. A separate
standalone runtime probe observed NEON and passed two related tests; these are
not counted twice. See [tested commits / SHA-256](manifest.json). Re-run the
named tests via `cargo test --locked --lib <name> -- --exact` from the matching
PR head on native ARM64. No cross-compiled result is counted as execution.

This covers added-token vector lanes/tails, scalar/mask Unicode classification,
DeepSeek/split semantic edges and long-s contractions. It was not the full
suite, release mode, an AMD test, a combined PR test or a performance gate.

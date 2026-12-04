# Tokenizer correctness evidence · 2026-12-04

**A local integration of [#72](https://github.com/coder-2011/snaptokens/pull/72) and [#74](https://github.com/coder-2011/snaptokens/pull/74) matched Hugging Face `tokenizers==0.22.2` on all 98,600 valid-input comparisons.** This is not a result on either PR alone, an exhaustive parity claim, or evidence of release readiness. No products were rebuilt or exercised to assemble this archive.

## Combined result

[Full machine output](combined/full.jsonl) has one progress row per model followed by the original summary. It includes 14 real tokenizers and 24 generated valid BPE/Unigram configurations, 12 rounds each, seed `72074022`. Both JSON and serialized `.st` loaders were compared to HF. Its counters sum to **98,624**: subtract **24 successful generated JSON→`.st` constructions** to count comparisons. They cover scalar/batch and pair encodings (IDs, masks, type IDs, number of sequences), flat IDs/offsets, scalar/batch decode on sampled valid IDs, token lookup in both directions, and streaming one ID or a list. They do not represent 98,600 distinct texts. [Smoke output](combined/smoke.jsonl) is separate, not added to that total.

[Manifest](manifest.json) identifies the pre-run harness and loaded Python extension by SHA-256. The recorded hashes still matched the retained files at archive time. The test checkout `fb9ee0fa` has the same `src/` and `python/` trees as local integration `6ce7a2a1` of the final PR heads. Whole repository trees differ; the #72 follow-up changed the license. [Individual Rust probes](scanner/individual-gpt-oss.txt) print PR number, commit, `src/` tree, then model outputs. [Python probes](scanner/python-gpt-oss-glm.txt) print native IDs then HF IDs. With specials disabled on GPT-OSS:

| Build | U+A7CE followed by `'S[` | ` I'ſ` |
|---|---|---|
| Baseline | differs from HF | differs from HF |
| #72 only | matches | differs |
| #74 only | differs | matches |
| Combined | matches | matches |

[Model manifest](combined/pinned-models.json) records both file digests, independently checked against all 14 surviving inputs. Twelve model origins/revisions were cross-checked in `benchmarks/prepare-inputs.sh`; null means not independently pinned by that script. Full output also records both digests for every generated configuration; their temporary files were not retained. For a valid-input rerun, supply these exact 14 JSONs and corresponding `.st` files in `TOKENIZER_JSON_DIR` and `TOKENIZER_ST_DIR`, respectively; select the intended snaptokens extension and HF 0.22.2 in the same Python environment. [Harness](combined/campaign.py) is the original with only the two local data paths replaced by environment lookups. Use the environment and `full_args` in the manifest. Compare outputs/counters, not time or RSS. Model `offsets` in the flat interface are row boundaries, not per-token character alignment.

## Earlier gates and contrary evidence

| Evidence | What it establishes |
|---|---|
| [Baseline gate](earlier/baseline-gate.txt) | `86dcfea1`: all 14 named models passed the earlier fixed HF 0.22.2 corpus. The evaluator compared fixed texts, added-token examples, enwik8 windows, flags, ragged encode, decode and stream cases. It did **not** establish universal parity. The manifest records the surviving evaluator and corpus hashes, not contemporaneous build attestations. |
| [Clean baseline wheel](earlier/baseline-valid.txt) | A later HF 0.22.2 comparison counted 2,240 checks, with 18 encode discrepancies: one Unicode text across both special-token settings on nine models. The original fixed corpus missed it. |
| [Earlier instrumented Rust differential](earlier/rust-differential.txt) | Default AVX-512-capable Intel path, HF 0.22.2, 13 completed model summaries: 1,799,584 counted checks and 44 discrepancies across four models. Not 44 independent bugs. GPT-2 was exercised separately but has no completed end-to-end summary here; not counted. |
| [Earlier Python differential](earlier/python-differential.txt) | HF 0.23.3, CPython 3.12: 174,666 cumulative checks on 14 models, 870 differences. Of these, 20 valid encode reports came from one GPT-OSS text across modes; 850 were API-contract/invalid-input differences. Do not compare the raw 870 against the valid-only combined run. |

## Individual fixes, architecture and CI

- **#72, Unicode 16 properties:** [Oniguruma comparison](scanner/pr72-unicode-oracle.txt) checks 12 property classes over every valid Unicode scalar. [Release workspace output](scanner/pr72-workspace.txt) includes the production scanner property test and AVX2/AVX-512 comparison (64 seam positions), 208 library + 44 integration + 3 binding + 1 doc test passing, 12 ignored. [Per-model output](scanner/pr72-models.txt): 10,128 exact HF 0.22.2 checks on 14 models with JSON and `.st`, including partitioned encodes, ragged and streaming. These local results were on the code-changing #72 revision `f4fd928f`, not a retest after the license-only follow-up.
- **#74, case-folded contractions:** [HF regex oracle](scanner/pr74-fold-oracle.txt) shows only `s` has a non-ASCII single-scalar equivalent among the tested suffix letters, and no single scalar matches `ll`, `ve` or `re`. [Intel results](scanner/pr74-dispatch.txt): default release-library suite (206 passed, 2 ignored), then the same 520-case HF boundary test with dispatch capped separately to AVX2 and scalar in a scratch build. Those caps were not production flags. Neither this nor the combined campaign establishes execution on ARM, AMD, or multiple Python versions.
- **#72 final Qwen timing control:** [all 12 quartet attempts](scanner/qwen-final/README.md) and exact-ID preflight. Zero quartets passed the contention gates; no timing estimate. Separate [Apple evidence](../apple/README.md) and [CI investigation](../ci/README.md) have different scopes.
- **GitHub Actions:** linked job results and timestamps for [baseline](scanner/ci-86dcfea1.json), [#72 head](scanner/ci-631ca40b.json), and [#74 head](scanner/ci-dcf1b6d1.json). All three snapshots show Rust, both Python jobs and artifact smoke successful; benchmark harness failed; publishing skipped. [IREE diagnostics](scanner/iree-diagnostics.json) match on the [baseline job](https://github.com/coder-2011/snaptokens/actions/runs/47377109408/job/145195032824) and [#72 job](https://github.com/coder-2011/snaptokens/actions/runs/47436108319/job/145401550859). A pre-existing benchmark build failure is not a passing job. These are individual-head checks, not CI on the local combined commit.

## Native AddressSanitizer evidence

[Target-level completion rows](native/completions.csv) preserve only target, execution count, duration, completion line and available binary digest. Counts are libFuzzer executions, **not** code coverage or independent test cases. No inputs, dictionaries, crash artifacts, full logs, or invocation recipes are included.

- `original`: six targets built on baseline `86dcfea1`, nightly release `x86_64-unknown-linux-gnu` with AddressSanitizer and sanitizer coverage. Each original completion line came with exit 0. No per-target build-time hashes survived for these initial runs.
- `path-only`: later runs used paths from the same build directory; absent immutable per-build receipts they cannot all be attributed to the clean baseline.
- `experimental`: later local harness/source modifications, including stream, structural and SIMD targets, not a merged revision. Two earlier stream fixture setups failed before a campaign completed. Only completed runs appear in the CSV. No completed post-fix campaign is established for the local structural-validation experiment.
- `hashed-follow-up`: saved pre-run binary hashes rechecked against surviving executables containing `__asan_init`; only logs with an explicit `Done` line are counted. No source-to-binary attestation is available for these follow-ups. The [hashed follow-up](native/hashed-follow-up.json) completed 100 smoke + 10,000 more executions on **each** of encode, round-trip and Unigram (30,300 total). Seed 48215, maximum 512 bytes. These are earlier experimental binaries, not a sanitizer run on merged main.

No sanitizer conclusion here extends outside the named binary, target and bounded run. In particular, an exit 0 on selected runs does not establish the absence of bugs in this campaign or in the library.

## Verify the archive

From this directory, run `sha256sum -c SHA256SUMS` then `python3 verify.py`. The latter reconciles recorded counters and model identities without importing the tokenizer, running tests, or using the network. Full/smoke JSONL are byte-for-byte copies. Other machine output is allowlisted by field or line; local paths and unrelated output were removed. Binaries, heavyweight model files and private transcripts are not distributed.

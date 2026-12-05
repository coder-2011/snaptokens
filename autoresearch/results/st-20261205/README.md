# Wave 3 closeout and Wave 4: what changed after #75

**One more runtime change landed: [#76](https://github.com/coder-2011/snaptokens/pull/76) removes redundant source bounds checks when copying from the padded decode arena.** The new implementation baseline is `392ce3bc`. The fixed Intel confirmation found 24.08% lower latency across 18 decoder cells (95% interval: 19.91–28.04% lower). The comparison was performed on `86dcfea1` versus the isolated `d8eb2944` candidate, not on the merge commit. No new combined encode/decode/load score was measured. The previous [124-cell comparison](../st-20261204/merged/README.md), its baseline and its two allowlisted encode cells are unchanged.

| Question | Result and supporting measurements |
|---|---|
| What finally happened to the Wave 3 candidates? | [Closeout and guardrails](wave3/README.md): #76 merged; #68 and #70 closed without merging. #72 and #74 address separate scanner bugs; don't substitute a combined build for either branch or main. |
| Which low-level changes survived testing? | [CSR, packed minimum, ragged allocations, first call and snapshot creation](mechanisms/README.md). Scalar CSR lookup replay improved, but the four-seed whole-tokenizer screen did not establish a general win. Ragged output removed allocations; the latency screen failed its own A/A gate. |
| Which new discrepancies affect the public contract? | [Pair handling, normalization, stream, competitor and output-sizing experiments](frontiers/README.md). Issues [#77](https://github.com/coder-2011/snaptokens/issues/77) and [#78](https://github.com/coder-2011/snaptokens/issues/78) are distinct pair bugs; [#79](https://github.com/coder-2011/snaptokens/issues/79) is NFC, not scanner classification; [#80](https://github.com/coder-2011/snaptokens/issues/80) concerns absent initial symbols, not general unknown-token support. |
| Which code can be treated as integrated? | [Timestamped PR / issue inventory](refs.json). [#81](https://github.com/coder-2011/snaptokens/pull/81) proposes a narrow #77 repair, **not** a complete processor-sequence fix. Confirm the current integration SHA and recheck the original failure before closing an issue. |

**CI on that main revision:** [job receipts](main-ci.json) show the Rust and both Python jobs and the release-artifact smoke passed, both publication jobs skipped, and the [benchmark-harness build failed](https://github.com/coder-2011/snaptokens/actions/runs/47449577378/job/145447626170). The previous [IREE toolchain diagnosis](../st-20261204/ci/README.md) records the proposed fix and its workflow-permission blocker. None of these experiments makes the overall check green.

Read the `as_of_utc` field in the [inventory](refs.json) for the UTC evidence cutoff. Later merges or checks do not retroactively validate an earlier executable.

Most initial Wave 4 experiments used `bfc61710` (the previous evidence merge); some tested `392ce3bc` or an older executable with a matching relevant source tree. Read each result's provenance before comparing it to another. A kernel replay, allocation count, process high-water mark, elapsed time and count of matching oracle outputs measure different things. No September general-champion promotion, new holdout query, package or release is recorded here.

**Verify without running the tokenizer:** `python3 autoresearch/results/st-20261205/verify.py`. The checker verifies the [archive hashes](files.sha256), parses the data, checks relative links and runs the family analyses. It does not repeat any benchmark, build, fuzz run or CI job.

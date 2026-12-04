# December tokenizer campaign: evidence index

**Seventeen Waves 1–2 PRs landed. Wave 3 #71 then landed at `53116c28`
for lower Python allocation traffic, not a throughput win.** On the
four-vCPU Intel host, the merged implementation at `86dcfea1` compared with
the benchmark baseline `8a6246fd` gave the following separate suite results:

| Suite | Cells | Baseline time / candidate time (reported 95% interval) |
|---|---:|---:|
| Encode | 54 | 1.6261× [1.6088, 1.6482] |
| Decode | 50 | 12.0648× [11.8638, 12.5772] |
| Construction/load | 20 | 1.2194× [1.2160, 1.2242] |

`0d6744be` was the campaign start, **not the measured baseline**. The encode
matrix kept two explicitly allowlisted corrected-output cells; see the
[original matrices and baseline attribution](merged/README.md) before reusing
these numbers. Intervals are the original driver's estimates, not cross-CPU
uncertainty or confidence on a serving deployment. No sealed holdout queried.

| Question | Open |
|---|---|
| Which revisions actually landed? | [PRs and exact heads](pr-inventory.json), [historical log](../../../log.md#pr-backlog-and-three-optimization-waves--2026-12-04) |
| Where are the measurements and their limits? | [Merged stages, aggregate matrices and RSS](merged/README.md); [competitor and profile evidence](headroom/README.md) |
| Which ideas are worth rerunning? | [18 Wave 3 cards](wave3.md), [paired observations and controls](candidates/README.md), [exploratory replay](exploratory/README.md) |
| Is the tested candidate the merged code? | [Correctness and native provenance](correctness/README.md): separate PRs, combined local source and clean baseline |
| Why is benchmark CI red? | [Binding-generation experiment and maintainer action](ci/README.md) |

**Decision boundaries.** Exactness of a finite oracle corpus did not imply
universal parity. PR #72 aligns fixed-scanner properties to HF's Unicode 16;
#74 separately handles long s in case-insensitive contractions. The 98,600
valid-input comparisons with no differences were on their **combined local
implementation**, not `main` or either head alone. The native ASan campaign,
[focused Apple M2 tests](apple/README.md), and timing experiments are separate checks with their
own binaries, fixture sets and exclusions. There is no native AMD/Apple
performance confirmation of the cumulative Intel score. No package release,
evaluator recalibration, changes to the September manifest or general champion
promotion follows from these results.

**Verify without building:** from the repository root, run
`python3 autoresearch/results/st-20261204/verify.py`. It checks the
[file hashes](files.sha256), parses the structured evidence, checks local
links and runs each family's analysis on the retained rows. Verification is
not a fresh oracle run, rebuild, benchmark or Actions rerun.

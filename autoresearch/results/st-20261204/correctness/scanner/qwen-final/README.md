# #72 final Qwen-3 Unicode timing control

**Exact IDs matched, but no timing estimate survived the predeclared controls.** [Complete run output](result.txt) and [12 attempted quartets](quartets.jsonl) are byte-for-byte copies. Eleven were rejected before timing; the twelfth collected samples but failed its in-quartet contention gate. Do not turn the rejected samples or smoke pair into a speedup, regression, interval, or equivalence claim.

The unit of analysis was a quartet, alternating ABBA/BAAB across attempts (A = parent, B = candidate). CPU 1 was pinned, CPU 3 its measured SMT sibling, one Rayon thread. Each arm visit summed three independent processes' `warm_ns`; each process loaded Qwen-3, encoded once cold with specials disabled, warmed twice, then timed **20 encodes together**. Times are ns; `pre_rss`, `rss`, `hwm` are KiB. `other` is non-runner CPU usage in cores (total cgroup usage for the idle checks); `sibling` is the sibling's busy fraction. Two one-second prechecks each required other ≤0.20 and sibling ≤0.12; every timed sample required other ≤0.30 and sibling ≤0.20. At least eight accepted quartets were required for the planned geometric mean candidate/parent warm-time ratio and paired t interval on log ratios; **0/12** qualified.

Matched runner SHA-256: parent `3621a4e15e17bd6701c67ec86d8027f4374914879a9532eea07534eb7d0bd0ae`, candidate `bb823e65c696541fcac59e887e6fea8fac3bada7161d27cb707b19a11dc4adc9`. Fixture SHA-256: `aeb13307a71acd8fe81861d94ad54ab689df773318809eed3cbe794b4492dae4`. This one 77,900-byte workload produced 34,200 IDs on each arm. Both full 136,800-byte ID files independently hashed to `ecbaa2a2b0f16b2c7c6418301752732486c55745e064b9ad16285a5c79b7b227`. The preflight compares parent and candidate, not HF. Timed runs used the uninstrumented executables after the separate exact-ID preflight.

The [earlier resource-smoke retry](prior-guard-retry.jsonl) retained 16 pairs
across four model/shape cells, including four dense-Unicode Qwen pairs.
Their median `candidate.warm_ns / parent.warm_ns` is **1.0547066**
(+5.47% elapsed time); one individual ratio was 0.6403. This is a median
of four paired ratios, not a confidence interval. The zero-accepted final
confirmation above neither replicates nor refutes it.

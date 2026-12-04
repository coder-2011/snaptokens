# Benchmark harness CI: lockfile vs system libclang

The [main harness job](https://github.com/coder-2011/snaptokens/actions/runs/47377109408/job/145195032824)
failed on Ubuntu 26.04 where the [previous green job](https://github.com/coder-2011/snaptokens/actions/runs/36675227658/job/109758643818)
used Ubuntu 24.04. The workflow, pinned IREE manifest and lockfile were unchanged;
Rust and both Python jobs passed on that `main` run. This is **not** a failed
tokenizer parity assertion, nor is the full check green.

A separate controlled probe varied bindgen and the **loaded libclang** while
holding target, four IREE headers, wrapper allowlists, clang 21 builtin headers
and Rust typecheck fixed. On 24.04, bindgen 0.71.1 works with libclang 21, but
with 22 produces an opaque allocator and the [same compiler errors](old22-errors.txt).
Version 0.72.1 passes with both and produces byte-identical bindings. See the
[four original digests](generated-bindings.sha256), [matrix](manifest.json) and
[upstream bindgen change](https://github.com/rust-lang/rust-bindgen/pull/3278).
The hosted failure never logged the loaded library, so the probe demonstrates
a sufficient cause, **not** proof of what the runner loaded.

A maintainer can pin **only** `benchmark-harness.runs-on` to `ubuntu-24.04`, or
pin the matching `LIBCLANG_PATH` with the development package installed. A
longer-lived fix updates the wrapper's bindgen constraint and its lock/revision.
The workflow branch push was rejected for missing `workflows` permission, so no
runner change was submitted or verified in Actions. Run the actual harness and
the Rust/Python matrix before treating either proposal as fixed.

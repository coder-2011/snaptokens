#!/usr/bin/env bash
set -euo pipefail
cd /tmp/snap-w4-competitor
D=$HOME/research-notes/wave4/competitor
export CARGO_TARGET_DIR=/tmp/verify74/target CARGO_BUILD_JOBS=1 SNAPTOKENS_BENCH_INPUTS=$HOME/bench-inputs
# Called under global lock. No new build directory, no timing if build fails.
rustc --version
lscpu -p=cpu,core | grep -v '^#'
if [ "$(lscpu -p=cpu,core | awk -F, '$1==0 || $1==1 {print $2}' | sort -u | wc -l)" -ne 2 ]; then exit 2; fi
sha=$(git rev-parse HEAD)
echo "sha=$sha"
test -z "$(git status --porcelain)"
cargo test --locked --offline --release -p snaptokens --lib --no-run --message-format=json > "$D/cargo-timing.tmp"
exe=$(jq -r 'select(.reason=="compiler-artifact" and .target.name=="snaptokens" and .profile.test and .executable!=null)|.executable' "$D/cargo-timing.tmp")
test -x "$exe"
rm "$D/cargo-timing.tmp"
sha256sum "$exe"
for round in 1 2; do
  for workers in 1 2; do
    for model in gpt-2 gpt-oss qwen-3; do
      arms=(serial forced); [[ "$round" = 2 ]] && arms=(forced serial)
      for arm in "${arms[@]}"; do
        echo "CELL $round $model $workers $arm"
        RAYON_NUM_THREADS=$workers SNAPTOKENS_DIAG_MODEL=$model SNAPTOKENS_DIAG_ARM=$arm taskset -c 0,1 "$exe" --ignored --nocapture --test-threads=1 two_part_public_encode_timing
      done
    done
  done
done

#!/usr/bin/env bash
# Build two separate copies of the same driver. Do not edit the arm worktrees.
set -euo pipefail
: "${1:?usage: bash build.sh ARM_SOURCE NEW_BUILD_DIRECTORY}"
: "${2:?supply a new directory for this arm}"
arm=$(realpath "$1")
here=$(cd "$(dirname "$0")" && pwd)
mkdir "$2"
cd "$2"
cp -R "$here"/src "$here"/Cargo.lock .
python3 - "$arm" "$here/Cargo.toml.in" <<'PY'
import json, pathlib, sys
pathlib.Path('Cargo.toml').write_text(pathlib.Path(sys.argv[2]).read_text().replace('"@ARM_SOURCE@"', json.dumps(sys.argv[1])))
PY
RUSTFLAGS='-C target-cpu=native' CARGO_TARGET_DIR="$PWD/target" cargo build --release --locked

#!/bin/sh
set -eu
cd "$(dirname "$0")/../.."
cargo build --release --quiet -p semble-core --example workspace_bench
exec support/bench/seed_repo.sh sh -ec '"$1" query "$2"; node apps/workspace-symbols/test/bench.cjs "$2"' sh "${CARGO_TARGET_DIR:-target}/release/examples/workspace_bench"

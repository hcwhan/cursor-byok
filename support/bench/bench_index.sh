#!/bin/sh
set -eu
cd "$(dirname "$0")/../.."
cargo build --release --quiet -p semble-core --example workspace_bench
exec support/bench/seed_repo.sh "${CARGO_TARGET_DIR:-target}/release/examples/workspace_bench" index

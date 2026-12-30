#!/usr/bin/env bash
# The extra suite of paragc's CI: every test once more with `--cfg paragc_share_all`, in which collector threads share work however little it is (see src/layout.rs).
set -euo pipefail
export RUSTFLAGS="--cfg paragc_share_all"
exec cargo nextest run --workspace --all-features --locked --no-fail-fast

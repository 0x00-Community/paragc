#!/usr/bin/env bash
# The extra suite of paragc's CI: every test once more with `--cfg paragc_share_all`, in which collector threads share work however little it is (see src/layout.rs).
# On Linux it gets a /dev of its own, as the unit tests' sandbox gives them: cross-heaps live in /dev/shm, and the runner's user may not write to the machine's.
set -euo pipefail
export RUSTFLAGS="--cfg paragc_share_all"
run=(cargo nextest run --workspace --all-features --locked --no-fail-fast)
if [[ $(uname) == Linux ]]; then
  # The unit tests' step fetches bubblewrap where it is not installed
  bwrap=$(command -v bwrap || find "${RUNNER_TEMP:-/tmp}" -maxdepth 5 -path '*/ci-sandbox.*/extracted/usr/bin/bwrap' -print -quit)
  [[ -n $bwrap ]] || { echo "::error::no bubblewrap: neither installed nor left by the unit tests" && exit 1; }
  run=("$bwrap" --unshare-user --dev-bind / / --dev /dev --chdir "$PWD" -- "${run[@]}")
fi
exec "${run[@]}"

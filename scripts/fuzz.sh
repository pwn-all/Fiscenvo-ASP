#!/usr/bin/env bash
# Coverage-guided fuzzing (cargo-fuzz, libFuzzer) of every parser and of the client API's inputs, seeded with
# the fixtures and the real-world catalogue (fuzz/examples/seeds.rs). Needs a nightly toolchain and cargo-fuzz.
#   scripts/fuzz.sh            FUZZ_SECONDS (default 60) per target
#   scripts/fuzz.sh short      15 s per target (CI)
#   TARGETS="xml as4_mutate" scripts/fuzz.sh
# A failing input (crash, timeout, out of memory) stops the run and stays in fuzz/artifacts/<target>/; reproduce it with
#   cd fuzz && cargo +nightly fuzz run -s none <target> artifacts/<target>/<file>
set -euo pipefail
cd "$(dirname "$0")/../fuzz"
secs=${FUZZ_SECONDS:-60}
[ "${1:-}" = short ] && secs=15
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-3}
toolchain=${FUZZ_TOOLCHAIN:-nightly}
targets=${TARGETS:-$(ls fuzz_targets | sed 's/\.rs$//')}
cargo "+$toolchain" run --quiet --release --example seeds
cargo "+$toolchain" fuzz build -s none -O --debug-assertions
for t in $targets; do
  echo "== $t ($secs s)"
  cargo "+$toolchain" fuzz run -s none -O --debug-assertions "$t" "corpus/$t" -- \
    -max_total_time="$secs" -rss_limit_mb=2048 -timeout=10 -max_len=262144 -print_final_stats=1 2>&1 \
    | grep -E '^(#[0-9]+ +DONE|stat::number_of_executed_units|stat::peak_rss_mb|==|SUMMARY|.*panicked)' || true
  if ls "artifacts/$t"/* >/dev/null 2>&1; then echo "failing input in $t: fuzz/artifacts/$t"; exit 1; fi
done

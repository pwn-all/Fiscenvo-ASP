#!/usr/bin/env bash
# Dependency audit as CI runs it: RustSec advisories (cargo audit), licences, bans and sources (cargo deny, deny.toml),
# and whether THIRD-PARTY-LICENSES is up to date. Needs `cargo install --locked cargo-audit cargo-deny` and cargo-about
# (scripts/licenses.sh says which).
set -euo pipefail
cd "$(dirname "$0")/.."
cargo audit --deny warnings
cargo deny check
scripts/licenses.sh --check

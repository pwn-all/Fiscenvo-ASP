#!/usr/bin/env bash
# Dependency audit as CI runs it: RustSec advisories (cargo audit) and licences, bans and sources (cargo deny,
# deny.toml). Needs `cargo install --locked cargo-audit cargo-deny`.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo audit --deny warnings
cargo deny check

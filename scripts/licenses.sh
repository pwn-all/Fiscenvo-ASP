#!/usr/bin/env bash
# Writes THIRD-PARTY-LICENSES, which goes into every archive and image: the terms of each crate in the released programs
# (cargo-about with about.toml and about.hbs), then those of the toolchain's libraries (third_party/toolchain.txt) and of what
# is taken from the UBL standard (third_party/ubl.txt).
#   scripts/licenses.sh           writes the file: after every change of Cargo.lock
#   scripts/licenses.sh --check   fails when the file is not up to date (CI)
set -euo pipefail
cd "$(dirname "$0")/.."
VERSION=0.9.3 # another version may find other texts; ci.yml installs the same
[ "$(cargo about --version 2>/dev/null)" = "cargo-about $VERSION" ] || {
  echo "needs: cargo install --locked --features cli cargo-about@$VERSION" >&2; exit 1; }
new=$(mktemp); trap 'rm -f "$new"' EXIT
cargo about generate --locked --fail --manifest-path crates/asp/Cargo.toml -c about.toml about.hbs | tr -d '\r' > "$new"
cat third_party/toolchain.txt third_party/ubl.txt >> "$new"
if grep 'NO LICENCE FILE FOUND$' "$new"; then echo "say in about.toml which file it is" >&2; exit 1; fi
# cargo-about looked at fiscenvo-asp, whose code the other programs are: no crate of any of them may be missing.
missing=$(cargo tree --locked -p fiscenvo-asp -p asp-api -p asp-ap -p asp-smp -p asp-worker -e normal,no-proc-macro \
    --target x86_64-unknown-linux-musl --target aarch64-unknown-linux-gnu --prefix none -f '{p}' |
  sed -nE '/\/crates\//d; s/^(\S+) v(\S+).*/\1 \2/p' | sort -u |
  comm -23 - <(sed -nE 's/^(\S+ \S+) \(.*\)$/\1/p' "$new" | sort -u))
[ -z "$missing" ] || { echo "not in the list: $missing" >&2; exit 1; }
if [ "${1:-}" != --check ]; then cat "$new" > THIRD-PARTY-LICENSES; exit; fi
cmp -s "$new" THIRD-PARTY-LICENSES && exit
diff THIRD-PARTY-LICENSES "$new" | head -40 || true
echo "THIRD-PARTY-LICENSES is out of date: run scripts/licenses.sh" >&2; exit 1

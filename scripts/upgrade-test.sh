#!/usr/bin/env bash
# From the last release to this build and back, under load, one node after the other (chaos_nodes.rs): fetches the release's
# static program, checked against the sum below, and runs the test with a throw-away PostgreSQL (scripts/test.sh). After a
# release, VERSION and SHA256 (its SHA256SUMS) become that one's.
#   scripts/upgrade-test.sh
set -euo pipefail
cd "$(dirname "$0")/.."
VERSION=2.2.1
SHA256=f862b1df150bf8398b3f75dc32bce7a7aa92f6b1c8bd48cfb26f6043c28d487f
NAME="fiscenvo-asp-$VERSION-linux-x86_64"
DIR=.cache/releases
if [ ! -x "$DIR/$NAME/fiscenvo-asp" ]; then
  mkdir -p "$DIR"
  curl -fsSL --retry 3 --retry-all-errors -o "$DIR/$NAME.part" \
    "https://github.com/pwn-all/Fiscenvo-ASP/releases/download/v$VERSION/$NAME.tar.gz"
  echo "$SHA256  $DIR/$NAME.part" | sha256sum -c --quiet
  tar -xzf "$DIR/$NAME.part" -C "$DIR" && rm "$DIR/$NAME.part"
fi
ASP_OLD_BIN="$PWD/$DIR/$NAME/fiscenvo-asp" exec scripts/test.sh -p fiscenvo-asp --test chaos_nodes nodes_replaced

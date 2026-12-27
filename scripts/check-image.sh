#!/usr/bin/env bash
# Checks the built image itself (crates/asp/tests/hardening.rs checks the files): it runs as a non-root user,
# has no shell, works on a read-only root file system without capabilities, and every service binary and the licences of
# what is in them are in it.
#   scripts/check-image.sh [image]   (default fiscenvo-asp:dev)
set -euo pipefail
img=${1:-fiscenvo-asp:dev}
fail() { echo "FAIL: $*"; exit 1; }
user=$(docker image inspect -f '{{.Config.User}}' "$img")
[ "$user" = nonroot ] || [ "$user" = 65532 ] || fail "image user is '$user', not nonroot"
for sh in /bin/sh /bin/bash /busybox/sh; do
  if docker run --rm --entrypoint "$sh" "$img" -c true >/dev/null 2>&1; then fail "the image has a shell ($sh)"; fi
done
run() { docker run --rm --read-only --cap-drop ALL --security-opt no-new-privileges:true --user 65532:65532 "$@"; }
key=$(run "$img" keygen) || fail "does not run read-only without capabilities"
[ "${#key}" -ge 40 ] || fail "unexpected keygen output"
for b in asp-api asp-ap asp-smp asp-worker; do
  out=$(run --entrypoint "/usr/local/bin/$b" -e PEPPOL_STAGE=test "$img" 2>&1 || true)
  echo "$out" | grep -q "ARCHIVE_KEYS\|required\|configuration" || fail "$b did not start and check its configuration: $out"
done
doc=$(mktemp -d); trap 'rm -rf "$doc"' EXIT
box=$(docker create "$img"); docker cp -q "$box:/usr/share/doc/fiscenvo-asp/." "$doc" || true; docker rm "$box" >/dev/null
for f in LICENSE THIRD-PARTY-LICENSES; do
  cmp "$doc/$f" "$(dirname "$0")/../$f" || fail "the image does not have this tree's $f"
done
echo "ok: $img runs as $user, has no shell, works read-only without capabilities, has every service binary and the licences"

#!/usr/bin/env bash
# Checks the built image itself (crates/asp/tests/hardening.rs checks the files): it runs as a non-root user,
# has no shell, works on a read-only root file system without capabilities, and every service binary is in it.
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
echo "ok: $img runs as $user, has no shell, works read-only without capabilities, has every service binary"

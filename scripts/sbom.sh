#!/usr/bin/env bash
# Writes what is in an image, or in a directory with the released programs, as a CycloneDX list (SBOM): the packages of
# the base image, and the crates with their licences. Each program names its crates itself (cargo auditable).
#   scripts/sbom.sh IMAGE|DIRECTORY VERSION > FILE
set -euo pipefail
here=$(dirname "$0")
SYFT=ghcr.io/anchore/syft:v1.58.0@sha256:1be4f32a53fdf0e20751603b88a26853044648089a017cc5cad7f5778a9fda03
SYFT=$("$here/pull.sh" "$SYFT")
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
if [ -d "$1" ]; then
  in=$(realpath "$1"); source=dir:/in
else
  in=$tmp; source=docker-archive:/in/image; docker save -o "$tmp/image" "$1"
fi
docker run --rm --network none -v "$in:/in:ro" -e SYFT_CHECK_FOR_APP_UPDATE=false "$SYFT" scan "$source" \
  --source-name fiscenvo-asp --source-version "$2" -o cyclonedx-json@1.6 > "$tmp/found.json"
# Each crate once, although every program has it, and only what is in THIRD-PARTY-LICENSES: the programs also name some
# forty crates that cargo's metadata counts and nothing compiles, such as SQLite for a part of sqlx that is turned off.
# shortcut: scanners see those too, until cargo's own list (-Z sbom), which cargo auditable reads, is stable.
jq --rawfile texts "$here/../THIRD-PARTY-LICENSES" '
  ([$texts | split("\n")[] | capture("^(?<key>[\\w-]+ \\d\\S*) \\((?<value>.*)\\)$")] | from_entries) as $licences
  | .components |= [group_by(.purl // ."bom-ref")[][0] | select(.type != "file") | del(.properties)
      | if .purl // "" | startswith("pkg:cargo/")
        then $licences["\(.name) \(.version)"] as $licence | select($licence) | .licenses = [{expression: $licence}]
        else . end]
  | del(.dependencies)
  | if any(.components[]; .purl // "" | startswith("pkg:cargo/")) then . else error("the programs name no crates") end
  ' "$tmp/found.json"

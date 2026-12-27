#!/usr/bin/env bash
# The clients that docs/API.md has integrators generate from the API description, TypeScript and Python: each has every
# operation, compiles or type-checks, and submits an invoice, reads pages and answers in a small program against a
# stub of the service (scripts/check-client/). Needs Docker and python3.
#   scripts/check-client.sh
set -euo pipefail
cd "$(dirname "$0")/.."
GENERATOR=openapitools/openapi-generator-cli:v7.29.0
GENERATOR_DIGEST=sha256:78b78e238fabfed5bc9359acad3c91e8fe4b88b771a8abb89a4fc34c9dabb6da
NODE=public.ecr.aws/docker/library/node:24.24.0-slim@sha256:57701ab7c5e907b8a28c043c4ae5dad66156fc2016bc05602f07d688cf2c0202
PYTHON=public.ecr.aws/docker/library/python:3.14.11-slim@sha256:6d1ef73b35eb9aa9e2e268517bc82e2e8ec7a74dbac397b46c70b020331084d0
PACKAGES_OF=2026-12-27T00:00:00Z # npm and PyPI as they were then
SELECT=(--global-property apis,models,supportingFiles,splitOperationsByContentType=true)
TYPES=(--additional-properties dateLibrary=string,generateAnyOfAsUnion=true)
for part in "$GENERATOR" "${SELECT[*]}" "${TYPES[*]}"; do
  grep -qF -- "$part" docs/API.md || { echo "docs/API.md gives another command, without $part"; exit 1; }
done

STUB="asp-check-client-$$"; TMP="$(mktemp -d)"
cleanup() { docker rm -f "$STUB" >/dev/null 2>&1 || true; rm -rf "$TMP"; }
trap cleanup EXIT
cp crates/asp/src/openapi.json scripts/check-client/* "$TMP"
cp crates/asp/tests/json/standard-invoice.json "$TMP/invoice.json"
GENERATOR=$(scripts/pull.sh "$GENERATOR@$GENERATOR_DIGEST")
NODE=$(scripts/pull.sh "$NODE"); PYTHON=$(scripts/pull.sh "$PYTHON")

generate() { # directory, arguments of the generator...
  docker run --rm --network none -u "$(id -u):$(id -g)" -v "$TMP:/local" "$GENERATOR" generate -i /local/openapi.json \
    -o "/local/$1" "${@:2}" >"$TMP/log" 2>&1 || { cat "$TMP/log"; exit 1; }
}
generate asp-typescript -g typescript-fetch "${SELECT[@]}" "${TYPES[@]}"
generate asp-python -g python "${SELECT[@]}"
generate plain -g typescript-fetch # as most try it first, without our options: it has every operation too
python3 -I - "$TMP" <<'PY'
import json, re, sys
from pathlib import Path
tmp = Path(sys.argv[1])
paths = json.loads((tmp / "openapi.json").read_text())["paths"]
operations = [op["operationId"] for item in paths.values() for op in item.values() if "operationId" in op]
snake = lambda name: re.sub("([A-Z])", r"_\1", name).lower()
for client, method in (("plain", lambda o: rf"async {o}\("), ("asp-typescript", lambda o: rf"async {o}\("),
                       ("asp-python", lambda o: rf"def {snake(o)}(_(with|as)_[a-z]+)?\(")):
    code = "".join(f.read_text() for f in (tmp / client).rglob("*") if re.search(r"Api\.ts$|_api\.py$", f.name))
    missing = [o for o in operations if not re.search(method(o), code)]
    if missing:
        sys.exit(f"{client} lacks {len(missing)} of {len(operations)} operations: {', '.join(missing)}")
print(f"ok: every client has all {len(operations)} operations")
PY

docker run -d --name "$STUB" -v "$TMP:/work:ro" -w /work "$PYTHON" python stub.py >/dev/null
for _ in $(seq 100); do [[ $(docker logs "$STUB" 2>&1) != *ready* ]] || break; sleep 0.1; done
try() { # image, commands: with the stub on 127.0.0.1, in a copy of the files
  docker run --rm --network "container:$STUB" -e PACKAGES_OF="$PACKAGES_OF" -v "$TMP:/work:ro" "$1" \
    sh -ec "cp -r /work /tmp/work; cd /tmp/work; $2" || { docker logs "$STUB"; exit 1; }
}
try "$NODE" '
  npm install --loglevel error --no-audit --no-fund --ignore-scripts --before "$PACKAGES_OF" typescript@7.1.2
  npx tsc --strict --target es2022 --module commonjs --resolveJsonModule --outDir js client.ts
  node js/client.js'
echo "ok: the TypeScript client compiles and submits"
# (mypy refuses how rest.py of every client that this generator writes overrides a method.)
try "$PYTHON" '
  cd asp-python; cp ../client.py ../invoice.json .
  pip install -q --root-user-action ignore --disable-pip-version-check --uploaded-prior-to "$PACKAGES_OF" \
    -r requirements.txt mypy types-python-dateutil
  python -m mypy --disable-error-code override openapi_client client.py
  python client.py'
echo "ok: the Python client type-checks and submits"

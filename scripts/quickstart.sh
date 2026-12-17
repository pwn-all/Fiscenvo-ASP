#!/usr/bin/env bash
# One command on a machine with Docker: a development PKI and secrets in secrets/ (gitignored), the image built,
# the dev stack started (PostgreSQL, MinIO, the ASP in one process, a fake FTA corner 5), two client companies
# with API keys and registered Peppol participants, and a sample PINT AE invoice sent from one to the other until
# it is delivered (the buyer acknowledged it, MLS back) and the FTA's corner 5 accepted its Tax Data Document; then a
# demo partner with a partner key and, through the partner API, a sandbox company whose invoice goes to the
# simulated network (docs/PARTNERS.md, docs/SANDBOX.md).
#   scripts/quickstart.sh          (make quickstart)      then: make down
set -euo pipefail
cd "$(dirname "$0")/.."
command -v docker >/dev/null || { echo "Docker is required" >&2; exit 1; }
docker compose version >/dev/null || { echo "Docker Compose v2 is required" >&2; exit 1; }
for t in openssl python3 curl; do command -v $t >/dev/null || { echo "$t is required" >&2; exit 1; }; done
for v in "ASP_API_PORT:${ASP_API_PORT:-8080}" "ASP_AS4_PORT:${ASP_AS4_PORT:-8081}" "ASP_SMP_PORT:${ASP_SMP_PORT:-8082}" "ASP_OPS_PORT:${ASP_OPS_PORT:-9090}"; do
  if (exec 3<>"/dev/tcp/127.0.0.1/${v#*:}") 2>/dev/null; then
    echo "port ${v#*:} is in use on 127.0.0.1: set ${v%%:*} to a free port and run again" >&2; exit 1
  fi
done
START=$(date +%s)
API="http://127.0.0.1:${ASP_API_PORT:-8080}"
dc() { docker compose -p "${PROJECT:-fiscenvo-asp}" --env-file secrets/.env.dev --profile dev "$@"; }
step() { printf '\n== %s\n' "$*"; }

step "development secrets and test PKI (secrets/)"
scripts/dev-setup.sh >/dev/null
step "building the image and starting PostgreSQL, MinIO, the ASP and a fake FTA corner 5"
# The filter may print nothing; a failed `up` still fails the script (pipefail).
dc up -d --build --quiet-pull 2>&1 | { grep -vE '^ (Container|Network|Volume)|^#' || true; }
until curl -fsS "$API/healthz" >/dev/null 2>&1; do sleep 1; done
cli() { dc exec -T asp /usr/local/bin/fiscenvo-asp "$@" 2>/dev/null | tail -1; }
json() { python3 -c "import json,sys; print(json.load(sys.stdin)$1)"; }

step "two client companies with API keys"
A=$(cli client-create "Falcon Trading L.L.C"); KA=$(cli key-create "$A")
B=$(cli client-create "Oasis Retail LLC"); KB=$(cli key-create "$B")
echo "seller $A, buyer $B"

step "their Peppol participants (claimed through the API, verified by the operator)"
claim() { curl -fsS "$API/v1/participants" -H "Authorization: Bearer $1" -H 'Content-Type: application/json' \
  -d "{\"identifier\":\"0235:$2\",\"name\":\"$3\"}" | json '["id"]'; }
PA=$(claim "$KA" 1001234567 "Falcon Trading L.L.C"); PB=$(claim "$KB" 1007654321 "Oasis Retail LLC")
cli participant-verify "$PA" >/dev/null; cli participant-verify "$PB" >/dev/null
for p in "$KA:$PA" "$KB:$PB"; do
  until curl -fsS "$API/v1/participants/${p#*:}" -H "Authorization: Bearer ${p%%:*}" | grep -q '"registered"'; do sleep 1; done
done
echo "0235:1001234567 and 0235:1007654321 registered"

step "a PINT AE invoice from the seller to the buyer"
UUID=$(python3 -c 'import uuid; print(uuid.uuid4())')
sed -e "s/6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d/$UUID/" -e "s/INV-2026-0001/QS-${UUID:0:8}/" crates/asp/tests/fixtures/invoice.xml > secrets/quickstart-invoice.xml
DOC=$(curl -fsS "$API/v1/documents" -H "Authorization: Bearer $KA" -H 'Content-Type: application/xml' \
  -H "Idempotency-Key: $UUID" --data-binary @secrets/quickstart-invoice.xml)
ID=$(echo "$DOC" | json '["id"]'); echo "submitted $ID: $(echo "$DOC" | json '["status"]'), PINT AE $(echo "$DOC" | json '["pint_version"]')"
doc() { curl -fsS "$API/v1/documents/$ID" -H "Authorization: Bearer $KA"; }
field() { doc | json "[\"$1\"]"; }
until [ "$(field state)" != validated ]; do sleep 1; done
echo "sent over Peppol AS4: state $(field state), FTA $(field fta_state)"

step "the buyer receives it and acknowledges it"
until INBOX=$(curl -fsS "$API/v1/documents?direction=inbound" -H "Authorization: Bearer $KB") && [ "$(echo "$INBOX" | json '["items"].__len__()')" -gt 0 ]; do sleep 1; done
BID=$(echo "$INBOX" | json '["items"][0]["id"]')
curl -fsS -X POST "$API/v1/documents/$BID/acknowledge" -H "Authorization: Bearer $KB" >/dev/null
until [ "$(field state)" = delivered ] && [ "$(field fta_state)" = accepted ]; do sleep 1; done
echo "seller's document: status $(field status), state $(field state), FTA $(field fta_state)"
doc | python3 -c 'import json,sys; [print("   ", e["at"], e["event"], (e["detail"] or "")[:90]) for e in json.load(sys.stdin)["events"]]'

step "a demo partner and, through the partner API, a sandbox company (docs/PARTNERS.md, docs/SANDBOX.md)"
P=$(cli partner-create "Demo ERP Partner"); PK=$(cli partner-key-create "$P")
papi() { curl -fsS "$API$1" -H "Authorization: Bearer $PK" -H 'Content-Type: application/json' "${@:2}"; }
SB=$(papi /v1/partner/clients -d '{"name":"Falcon Trading (sandbox)","sandbox":true}' | json '["id"]')
SK=$(papi "/v1/partner/clients/$SB/keys" \
  -d '{"scopes":["documents:write","documents:read","participants:write","participants:read","webhooks:write","archive:read"],"label":"quickstart"}' \
  | json '["key"]')
curl -fsS "$API/v1/participants" -H "Authorization: Bearer $SK" -H 'Content-Type: application/json' \
  -d '{"identifier":"0235:1001234567","name":"Falcon Trading L.L.C"}' >/dev/null
echo "partner $P, sandbox company $SB (key ${SK:0:22}…)"
SUUID=$(python3 -c 'import uuid; print(uuid.uuid4())')
sed -e "s/6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d/$SUUID/" -e "s/INV-2026-0001/SB-${SUUID:0:8}/" crates/asp/tests/fixtures/invoice.xml > secrets/quickstart-sandbox-invoice.xml
SID=$(curl -fsS "$API/v1/documents" -H "Authorization: Bearer $SK" -H 'Content-Type: application/xml' \
  -H "Idempotency-Key: $SUUID" --data-binary @secrets/quickstart-sandbox-invoice.xml | json '["id"]')
sdoc() { curl -fsS "$API/v1/documents/$SID" -H "Authorization: Bearer $SK"; }
until [ "$(sdoc | json '["state"]')" = delivered ] && [ "$(sdoc | json '["fta_state"]')" = accepted ]; do sleep 1; done
echo "sandbox document $SID: status $(sdoc | json '["status"]') (simulated network; nothing left the service)"
sdoc | python3 -c 'import json,sys; [print("   ", e["at"], e["event"], (e["detail"] or "")[:90]) for e in json.load(sys.stdin)["events"]]'

# Owner-only from the first byte: it holds API keys.
(umask 077; cat > secrets/quickstart.env) <<ENV
ASP_API=$API
SELLER_KEY=$KA
BUYER_KEY=$KB
DOCUMENT_ID=$ID
PARTNER_ID=$P
PARTNER_KEY=$PK
SANDBOX_CLIENT_ID=$SB
SANDBOX_KEY=$SK
SANDBOX_DOCUMENT_ID=$SID
ENV
step "done in $(( $(date +%s) - START )) s"
cat <<NEXT
The API keys are in secrets/quickstart.env (development only). Try:
  source secrets/quickstart.env
  curl -s \$ASP_API/v1/documents/\$DOCUMENT_ID -H "Authorization: Bearer \$SELLER_KEY"
  curl -s \$ASP_API/v1/documents/\$DOCUMENT_ID/tdd -H "Authorization: Bearer \$SELLER_KEY"     # the FTA report
  curl -s \$ASP_API/v1/documents/\$DOCUMENT_ID/evidence -H "Authorization: Bearer \$SELLER_KEY" # signed AS4 receipt
  curl -s \$ASP_API/v1/partner/clients -H "Authorization: Bearer \$PARTNER_KEY"                # the partner's companies
  curl -s \$ASP_API/v1/documents/\$SANDBOX_DOCUMENT_ID -H "Authorization: Bearer \$SANDBOX_KEY"  # the sandbox invoice
Next: docs/SANDBOX.md (a sandbox company from zero), docs/PARTNERS.md (the partner API), docs/CONNECTING.md
(connect your software), make cluster (the scaled services), make test, make bench, and make down (removes the
containers and volumes).
NEXT

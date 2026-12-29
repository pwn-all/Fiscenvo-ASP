# Sandbox: your first invoice in five minutes

The sandbox is a company account that works exactly like a production one, on a simulated network. Its documents
go through the real API, validation, the sealed archive, statuses and webhooks; then a simulated receiving access
point takes them and answers, and a simulated corner 5 takes the Tax Data Document, where the country's tax authority
gets one (in the UAE the FTA), and gives its verdict. Nothing reaches the network: no Peppol message, no SML or SMP
entry, no report. (Webhooks are real, and so is a validation service where the operator has one.) The examples are of a UAE company; another country's participant and documents are as in
[API.md](API.md#participants).

Same host, same endpoints, same JSON: the key decides. A sandbox key starts `fasp_test_`, a production key `fasp_`.
A company is created as one or the other and never changes ([PARTNERS.md](PARTNERS.md), "Going live").

## 0. Start the service (1–2 minutes after the first build)

```sh
make quickstart                 # needs Docker; prints the keys and writes them to secrets/quickstart.env
source secrets/quickstart.env   # ASP_API, PARTNER_KEY, SANDBOX_CLIENT_ID, SANDBOX_KEY, ...
```

`make quickstart` creates a demo partner with a partner key, and a sandbox company with a key and a participant.
The steps below make a second sandbox company from zero with that partner key. With a hosted service, use the
partner key the operator gave you and its address as `ASP_API`.

A small helper to read one field of an answer:

```sh
field() { python3 -c "import json,sys; print(json.load(sys.stdin)$1)"; }
```

## 1. A sandbox company and its key

```sh
CLIENT=$(curl -sS $ASP_API/v1/partner/clients -H "Authorization: Bearer $PARTNER_KEY" \
  -H 'Content-Type: application/json' -d '{"name":"Falcon Trading (sandbox)","sandbox":true}' | field '["id"]')
KEY=$(curl -sS $ASP_API/v1/partner/clients/$CLIENT/keys -H "Authorization: Bearer $PARTNER_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"scopes":["documents:write","documents:read","participants:write","participants:read","webhooks:write","archive:read"]}' \
  | field '["key"]')
echo $KEY            # fasp_test_…: shown once; this is what the company's software uses
curl -sS $ASP_API/v1/me -H "Authorization: Bearer $KEY"
```

## 2. Its Peppol participant

```sh
curl -sS $ASP_API/v1/participants -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"identifier":"0235:1001234567","name":"Falcon Trading L.L.C"}'
# 201 {"status":"registered","status_detail":"sandbox: usable at once, never published to the SMP or the SML",…}
```

In production this claim waits for the operator's verification (`unverified`); in the sandbox it is ready at once
and any TIN will do. It is never published, so it holds the TIN for nobody: the real company can still register it.

## 3. Send an invoice

The repository's sample invoice comes from `0235:1001234567` to `0235:1007654321`. Give it a fresh UUID and number:

```sh
UUID=$(python3 -c 'import uuid; print(uuid.uuid4())')
sed -e "s/6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d/$UUID/" -e "s/INV-2026-0001/SB-${UUID:0:8}/" \
  crates/asp/tests/fixtures/invoice.xml > /tmp/sandbox-invoice.xml
ID=$(curl -sS $ASP_API/v1/documents -H "Authorization: Bearer $KEY" -H 'Content-Type: application/xml' \
  -H "Idempotency-Key: $UUID" --data-binary @/tmp/sandbox-invoice.xml | field '["id"]')
```

The JSON document ([JSON-INVOICES.md](JSON-INVOICES.md)) takes the same path: send it as `application/json` with
the sandbox key and the UBL written from it goes to the simulated network.

## 4. Watch its statuses

```sh
sleep 6
curl -sS $ASP_API/v1/documents/$ID -H "Authorization: Bearer $KEY" | python3 -c '
import json,sys; d=json.load(sys.stdin); print(d["status"], d["state"], d["fta_state"])
[print(" ", e["at"], e["event"], e["detail"] or "") for e in d["events"]]'
```

```
delivered delivered accepted
  …  received
  …  validated
  …  sent          taken by the sandbox's simulated receiving access point (nothing left this service)
  …  fta_reported  Tax Data Document handed to the sandbox's simulated corner 5 (nothing was reported to the FTA)
  …  delivered     MLS AP: the receiver accepted the document (simulated receiver)
  …  fta_accepted  MLS AP from the simulated corner 5
```

Each step comes `SANDBOX_STEP_SECS` (default 2 seconds) after the one before; delivery and reporting run side by
side, so `sent` and `fta_reported` may come in either order, as in production. The Tax Data Document is built and
kept as for a real report (`GET /v1/documents/{id}/tdd`); there is no AS4 receipt
(`GET /v1/documents/{id}/evidence` answers `404`).

## 5. Force the failures your software must handle

Send the invoice to one of these buyers (`cbc:EndpointID` of the buyer, scheme `0235`):

| Buyer endpoint | What happens | Final |
| -------------- | ------------ | ----- |
| `0235:1999999901` | the receiver is not on Peppol: refused at once, and nothing is stored | `422` `receiver_not_on_peppol` |
| `0235:1999999902` | the receiver's access point rejects it (MLS `RE`) | `sent`, then `failed` |
| `0235:1999999903` | the FTA refuses the Tax Data Document (MLS `RE` from corner 5) | `delivered`, `fta_state` `rejected`, `status` `failed` |
| `0235:1999999904` | the receiver's access point does not answer at first: the event `delayed` and [`delay`](API.md#a-document-that-is-delayed), after `SANDBOX_STEP_SECS` instead of ten minutes, until the second attempt about half a minute later | `delivered` |
| `0235:1999999905` | the receiver's access point does not take the message, until you [send it again](API.md#sending-it-again) | `failed`; after `POST /v1/documents/{id}/retry` `delivered` |

```sh
for BUYER in 1999999901 1999999902 1999999903 1999999904 1999999905; do
  U=$(python3 -c 'import uuid; print(uuid.uuid4())')
  sed -e "s/6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d/$U/" -e "s/INV-2026-0001/SB-${U:0:8}/" \
      -e "s/>1007654321</>$BUYER</" crates/asp/tests/fixtures/invoice.xml > /tmp/sb-$BUYER.xml
  curl -sS $ASP_API/v1/documents -H "Authorization: Bearer $KEY" -H 'Content-Type: application/xml' \
    -H "Idempotency-Key: $U" --data-binary @/tmp/sb-$BUYER.xml; echo
done
```

Each one that fails says why and what helps, in [`failure`](API.md#why-a-document-has-failed): `credit_note` for `…902`,
`operator` for `…903`, and `retry` for `…905`, which this sends again:

```sh
sleep 6
FAILED=$(curl -sS "$ASP_API/v1/documents?state=failed&counterparty=0235:1999999905&limit=1" -H "Authorization: Bearer $KEY" \
  | field '["items"][0]["id"]')
curl -sS $ASP_API/v1/documents/$FAILED -H "Authorization: Bearer $KEY" | field '["failure"]'
curl -sS -X POST $ASP_API/v1/documents/$FAILED/retry -H "Authorization: Bearer $KEY"
```

A validation refusal needs no trigger: change an amount and you get `422` with the rule ids, as in production.
`GET /v1/lookup?participant=0235:1999999901` answers `reachable: false`; every other identifier is reachable in
the sandbox (`"sandbox": true` in the answer).

## 6. Receive an invoice

`POST /v1/sandbox/inbound` (documents:write, sandbox keys only) takes a UBL document whose receiver is one of the
company's participants, as if another access point had sent it. It then flows like a real inbound document:
validation (a refused one is `rejected`, MLS `RE` to the sender, a Tax Data Document of type `F`), the
`document.received` webhook, the report to corner 5, and the MLS `AP` once you acknowledge it (`AB` after 5
minutes otherwise, `MLS_GRACE_SECONDS`, default `300` s). A sender of `0235:1999999903` gets the report refused. With an `Idempotency-Key` header a
repeat of the request (after a timeout or a `503`) is the same message again: `200` with the document it stored,
never a second one.

```sh
U=$(python3 -c 'import uuid; print(uuid.uuid4())')
sed -e "s/6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d/$U/" -e "s/INV-2026-0001/IN-${U:0:8}/" \
    -e "s/>1001234567</>SELLER</" -e "s/>1007654321</>1001234567</" -e "s/>SELLER</>1007654321</" \
    crates/asp/tests/fixtures/invoice.xml > /tmp/sb-inbound.xml
IN=$(curl -sS $ASP_API/v1/sandbox/inbound -H "Authorization: Bearer $KEY" -H 'Content-Type: application/xml' \
  --data-binary @/tmp/sb-inbound.xml | field '["id"]')
curl -sS "$ASP_API/v1/documents?direction=inbound&acknowledged=false" -H "Authorization: Bearer $KEY"
curl -sS -X POST $ASP_API/v1/documents/$IN/acknowledge -H "Authorization: Bearer $KEY"
```

## 7. Webhooks

Webhooks are real in the sandbox: set a URL you control and every status change is signed and delivered as in
production ([API.md](API.md), "Webhooks").

```sh
curl -sS -X PUT $ASP_API/v1/webhook -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"url":"https://erp.example.com/hooks/asp"}'
curl -sS -X POST $ASP_API/v1/webhook/test -H "Authorization: Bearer $KEY"
curl -sS $ASP_API/v1/webhook/deliveries -H "Authorization: Bearer $KEY"
```

## What is different from production

| | Sandbox | Production |
| - | ------- | ---------- |
| Keys | `fasp_test_…` | `fasp_…` |
| Participants | ready at once, any TIN, never published to the SMP or the SML; at most 100 per company. `end_user` can be tried out, nothing waits for it, and it goes like the documents | verified by the operator once `end_user_status.missing` is empty, then registered; at most 100 waiting for verification |
| Companies | at most 100 per partner | as the operator allows the partner (at most 10 000 per partner in all) |
| Sending | a simulated access point; no AS4 receipt | Peppol AS4; the signed receipt is kept |
| Tax authority | a simulated corner 5; the Tax Data Document is built and kept, never sent, nor withdrawn when the receiver refuses the document. `POST /v1/documents/{id}/cancel` is always `409`. MyInvois and IRAS are not asked: no `clearance`, `fta_state` `not_required` | sent to the authority's corner 5 (in the UAE the FTA's); MyInvois and IRAS are asked for participants with a `tax_id` other than `exempt` |
| Lookup | simulated (`"sandbox": true`) | the Peppol SML and the receiver's SMP |
| Invoice numbers | unique per sandbox company | unique per issuer |
| Peppol Reporting (TSR/EUSR) | not counted | counted |
| Rate limit | `SANDBOX_RATE_LIMIT_PER_MINUTE` per key (default 120) | `RATE_LIMIT_PER_MINUTE` (default 600) |
| Volume | `SANDBOX_DAILY_DOCUMENTS` per company in any 24 hours (default 1000; `429 quota_exceeded`, also for requests sent at the same moment; the partner gets `quota.reached` once a day; a retry with the `Idempotency-Key` of a document already stored gets it, quota or not) | no quota |
| Kept | `SANDBOX_RETENTION_DAYS` (default 30), then removed by the hourly cleanup | `RETENTION_YEARS` (default 7, with PINT AE also the minimum, UAE PASR): tax records |

Sandbox documents are not tax records: nothing about them reaches the FTA, and they are deleted after the
retention period.

## How "nothing leaves" is made sure

A sandbox company's API requests and jobs run in a sandbox scope. Inside it, the outbound client for the Peppol
network, MyInvois and IRAS refuses to connect; the transport (AS4 send, SMP lookup, SML DNS), the SML, national
SMP and Peppol Directory clients and the corner-5 sender each refuse as well. The transport, the corner-5 and the IRAS sender also refuse any
document marked sandbox, and the jobs of the SML and the Directory and the migration commands any participant of a sandbox company, so a routing mistake cannot send one
anywhere either. A sandbox company using a real company's TIN never stands in the real company's way: the check is
on the participant's own company. Tests
send sandbox work through the real AS4, corner-5 and MLS senders and the SML client, with a listener standing in for
the network, and check it never gets a connection ([SECURITY-TESTS.md](SECURITY-TESTS.md), "Partners and the sandbox").

## Errors you may see only in the sandbox

| Status | `error` | Meaning |
| ------ | ------- | ------- |
| `403` | `forbidden` | `POST /v1/sandbox/inbound` with a production key, for a receiver that is not this company's participant, or in a specification that this participant does not exchange. |
| `409` | `conflict` | `POST /v1/sandbox/inbound` with an `Idempotency-Key` already used for a different document. |
| `422` | `invalid_document` | `POST /v1/sandbox/inbound` with a document that cannot be read at all (no sender or receiver to route by). |
| `429` | `quota_exceeded` | The company's daily document quota is used up; retry later. |

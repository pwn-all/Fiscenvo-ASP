# Connecting client software

How accounting software — Fiscenvo or any ERP — connects to a Fiscenvo ASP operator to send and receive
e-invoices. The examples are of a UAE company. Elsewhere the calls are the same; the participant, the document and what
the tax authority asks for differ ([API.md](API.md#participants)). Every call is in the reference, [openapi.yaml](openapi.yaml) (how it fits together: [API.md](API.md)); a
client library can be [generated from it](API.md#a-generated-client). The example host is `https://api.example.ae`.

Start in the sandbox: a sandbox account (keys `fasp_test_…`) takes the same calls on a simulated network, with test
triggers for the failures your software must handle ([SANDBOX.md](SANDBOX.md)). Then the same steps below with a
production account.

## 1. Get an account and a key

The operator creates your account and an API key, or your software vendor does through the partner API
([PARTNERS.md](PARTNERS.md)); there is no self-service sign-up: the operator is an Accredited Service Provider and
must know its clients:

```sh
fiscenvo-asp client-create "Falcon Trading L.L.C"            # → client id (in production with --by "<operator's name>")
fiscenvo-asp key-create <client-id>                          # → fasp_<id>_<secret>, shown once
```

Keep the key in your secrets store; send it as `Authorization: Bearer fasp_…`. Ask for narrower keys where you can
(`key-create <client-id> documents:read` for a reporting tool). Test the connection:

```sh
curl -sS https://api.example.ae/v1/me -H "Authorization: Bearer $ASP_KEY"
# {"client_id":"…","name":"Falcon Trading L.L.C","key_id":"…","scopes":[…],"webhook_url":null}
```

Rotate keys by creating a new one, switching over, then asking the operator to revoke the old one
(`fiscenvo-asp key-revoke <key-id>`).

## 2. Register your company as a Peppol participant

Your UAE identity on Peppol is your TIN (the first 10 digits of the TRN) under scheme `0235`:

```sh
curl -sS https://api.example.ae/v1/participants -H "Authorization: Bearer $ASP_KEY" \
  -H 'Content-Type: application/json' -d '{"identifier":"0235:1001234567","name":"Falcon Trading L.L.C"}'
# 201 {"id":"…","identifier":"0235:1001234567","status":"unverified",…}
```

The operator has to know whom it serves. Say it with the claim (`end_user`) or afterwards; the example has every item:

```sh
curl -sS -X PATCH https://api.example.ae/v1/participants/$PARTICIPANT_ID/end-user -H "Authorization: Bearer $ASP_KEY" \
  -H 'Content-Type: application/json' -d '{
    "legal_id": {"type": "trade licence", "value": "CN-1234567"},
    "legal_name": "Falcon Trading L.L.C",
    "address": {"text": "Office 512, Sheikh Zayed Road, Dubai", "territory": "Dubai", "country": "AE"},
    "contact": {"name": "Ahmed Al Mansoori", "email": "finance@falcon.example", "phone": "+971 4 000 0000"},
    "proof_of_ownership": "Confirmed from the e-mail address in the commercial register, 2026-12-01",
    "signatory": {"name": "Ahmed Al Mansoori", "authority": "Manager, by the trade licence"},
    "intermediaries": [],
    "consent": {"text": "Service terms 2026-10, clause 4", "given_on": "2026-12-01", "given_by": "Ahmed Al Mansoori"},
    "agreement_date": "2026-12-01"}'
# 200 {"id":"…","status":"unverified","end_user_status":{"missing":[],"checked_at":null,"check_due":null},…}
```

`consent` is yours to being registered on Peppol: `text` names what you agreed to. Later changes go the same way
([API.md](API.md#who-the-company-is)).

The claim stays `unverified` until `end_user_status.missing` is empty and the operator has checked that you are that company and the
TIN is yours (EmaraTax, trade licence; `fiscenvo-asp participant-verify`); it then goes `pending` → `registered` (our SMP and the
Peppol SML). Only a registered participant can send and receive. Poll `GET /v1/participants/{id}`.

## 3. Receive notifications

```sh
curl -sS -X PUT https://api.example.ae/v1/webhook -H "Authorization: Bearer $ASP_KEY" \
  -H 'Content-Type: application/json' -d '{"url":"https://erp.example.com/hooks/asp"}'
# {"url":"https://erp.example.com/hooks/asp","secret":"whsec_…"}    ← store the secret; shown once
```

Verify every delivery's `X-ASP-Signature` over the raw body with that secret and reject timestamps older than five
minutes (code in [API.md](API.md), "Webhooks"); use `X-ASP-Delivery` to drop repeats (delivery is at least once).
Answer `2xx` quickly and do the work afterwards. Without a webhook, poll instead (step 5).

Check the receiver end to end with a signed test event, and see what was delivered (or is still waiting) after an
outage on your side:

```sh
curl -sS -X POST https://api.example.ae/v1/webhook/test -H "Authorization: Bearer $ASP_KEY"
# {"id":"…","delivered":true,"error":null,"elapsed_ms":84}
curl -sS https://api.example.ae/v1/webhook/deliveries -H "Authorization: Bearer $ASP_KEY"
```

## 4. Send an invoice or credit note

Build a PINT AE document (UBL 2.1; the current PINT AE release, or the previous one while it is accepted — see
`pint_version` in the answer) with your participant as the seller endpoint (`cac:AccountingSupplierParty/cac:Party/
cbc:EndpointID schemeID="0235"`), and submit it with an `Idempotency-Key` (the document's UUID is a good one):

```sh
curl -sS https://api.example.ae/v1/documents -H "Authorization: Bearer $ASP_KEY" \
  -H 'Content-Type: application/xml' -H "Idempotency-Key: $INVOICE_UUID" --data-binary @invoice.xml
```

* `202`: accepted. It will be sent over Peppol to the buyer's access point and reported to the FTA (a Tax Data
  Document to corner 5); follow `status`: `submitted` → `accepted` (delivered to the buyer's access point, signed
  receipt kept) → `delivered` (the buyer's access point confirmed with an MLS); `fta_state` → `reported` →
  `accepted`.
* `422`: refused; nothing was sent or reported. It has `errors` when validation refused the document: each says what is
  wrong and what to write instead (`message`) and by which rule (`rule`, the official id), and where that can be told also
  the place in your document (`xpath`, `line`) and the rule's page (`link`). `receiver_not_on_peppol` and
  `receiver_unreachable` have none: `message` says what to do ([API.md](API.md#a-document-that-does-not-arrive)).
* `409`: this UUID or number was already submitted (or the key was used for another document).
* `503`: send the same again later, with the same `Idempotency-Key`. (Should it have been stored at the last moment, you get that one.)
* `502` or `504` (from the web server in front, while the service is restarted for a moment), network error or timeout: retry with the
  same `Idempotency-Key`: `202` when it is taken only now, `200` with that same document when it was taken before, `422` when it was or
  is refused; never a second invoice.

To check a document without submitting it (while building your export, or in a test suite), `POST` it to
`/v1/validate`: the same verdict, nothing stored. To check a buyer first,
`GET /v1/lookup?participant=0235:1007654321` says whether it can receive PINT AE over Peppol and which document
types it registered.

Log `warnings` of both calls and look at them: they refuse nothing today, but one with a `mandatory_from` names the day
from which the next release of the rules refuses such a document (a day that is past: a PINT AE document that satisfies
only the release before the current one, as long as your operator takes that). `/v1/validate?on=2027-02-22` checks as
on that day, so that your test suite can be green before it ([API.md](API.md#what-is-wrong-and-what-will-be)). Leave
`on` out once the day has come: one that is past gets `400`. Use it once every `asp-api` of your operator runs release
2.2.0: an answer without `warnings` is of an older one, which has checked by today's rules.

Buyers that are not on Peppol (the MoF's predefined endpoints `0235:9900000097/98/99`: deemed supply, buyer outside
the system, export) are reported to the FTA only, and the document becomes `delivered` once reported.

**Without a UBL writer**, send our JSON document instead (`Content-Type: application/json`, same calls, same
answers): we calculate the amounts and totals and write the UBL, which is what is sent, reported and kept. It is PINT AE;
`"specification": "bis-billing-3"`, `"xrechnung"` or `"nlcius"` makes it one of those, where the operator exchanges them.
Errors name the JSON field (`path`: `lines[2].vat.category`). Step by step, every field, the calculation and examples:
[JSON-INVOICES.md](JSON-INVOICES.md).

Fiscenvo does all of this with its generic `http` ASP connector: endpoint `https://api.example.ae/v1`, the API key,
and the participant registered as above.

## 5. Follow up

```sh
curl -sS https://api.example.ae/v1/documents/$ID -H "Authorization: Bearer $ASP_KEY"          # with events
curl -sS https://api.example.ae/v1/documents/$ID/evidence -H "Authorization: Bearer $ASP_KEY"  # AS4 receipt
curl -sS https://api.example.ae/v1/documents/$ID/tdd -H "Authorization: Bearer $ASP_KEY"       # what the FTA got
```

`status = failed` needs attention, and `failure` says why, here and in the webhook:

```json
"failure": {
  "code": "not_delivered",
  "message": "It could not be delivered in three days: the receiver's access point POP000123 does not answer, or answers with an error",
  "reasons": [],
  "repair": "retry"
}
```

Show `message` and `reasons` to the user, and do what `repair` says ([API.md](API.md#why-a-document-has-failed)):

* `retry`: send it again once the reason is gone. `409` says why it cannot be, `429` that it was five times within the hour.

  ```sh
  curl -sS -X POST https://api.example.ae/v1/documents/$ID/retry -H "Authorization: Bearer $ASP_KEY"
  ```
* `credit_note`: its number stays taken. Take the document back with a credit note, and issue the corrected one under another
  number. Outside the UAE it is mostly `correct`: submit the corrected document under the same number.
* `operator`: tell your service provider, who has to look at it first.

The event `delayed` needs nothing: the buyer's provider has not taken the document for ten minutes, and it is tried on
([API.md](API.md#a-document-that-is-delayed)).

## 6. Receive invoices

Documents sent to your participant arrive as `direction=inbound` (and a `document.received` webhook), with who asks for how
much (`seller_name`, `currency`, `amount_due`, `due_date`):

```sh
curl -fsS 'https://api.example.ae/v1/documents?direction=inbound&state=validated&acknowledged=false' -H "Authorization: Bearer $ASP_KEY"
RECEIVED=…          # the `id` of one of the `items`; when there is none, nothing has come
curl -fsS https://api.example.ae/v1/documents/$RECEIVED/xml -H "Authorization: Bearer $ASP_KEY" -o $RECEIVED.xml
```

Only once your system has taken the document (not after a `503`, or half a file), acknowledge it:

```sh
curl -fsS -X POST https://api.example.ae/v1/documents/$RECEIVED/acknowledge -H "Authorization: Bearer $ASP_KEY"
```

The sender's access point then gets the MLS `AP` ("accepted
by the receiver"). Unacknowledged documents get `AB` ("made available") after 5 minutes (`MLS_GRACE_SECONDS`, default `300` s), within the 10-minute UAE PASR MLS
time limit. Documents that fail validation are `rejected`; the sender gets an MLS `RE` with the rule ids, and the
FTA a report of the failure, as the UAE rules require. What you receive from UAE senders is reported to the FTA on your
behalf too.

## 7. Keep your archive

Everything but refused submissions (30 days) is kept, sealed, for at least seven years (`RETENTION_YEARS`, UAE PASR). Export yours whenever you like:

```sh
curl -fsS 'https://api.example.ae/v1/archive/export?from=2026-01-01&to=2027-01-01' -H "Authorization: Bearer $ASP_KEY" -o 2026.ndjson
```

[API.md](API.md#archive-and-usage) says how to see that all of it has come.

## Usage

`GET /v1/usage?from=2026-01-01&to=2027-01-01&period=month` counts your documents sent, refused and received per
day, week or month (API.md, "Archive and usage"; `getUsage` in [openapi.yaml](openapi.yaml)).

## Limits

Per key: `RATE_LIMIT_PER_MINUTE` requests per minute (default 600) and at most `CLIENT_MAX_CONCURRENT` requests in
progress for your account (default 32), across all of the operator's servers: `429` → wait and retry. Documents
up to `MAX_DOCUMENT_BYTES` (default 20 MiB).

# Partner API (`/v1/partner`)

A partner is an ERP or accounting vendor that resells e-invoicing to its own customers. With the partner API it
onboards those customers itself: it creates their accounts, gives them API keys, submits their Peppol participants
and follows their usage. Every integration starts in the [sandbox](SANDBOX.md); production comes after the
operator has vetted the partner and verified each company.

The client API ([API.md](API.md)) is what each company's software uses to send and receive documents. The partner
API manages the companies; it never reads or sends a company's documents. The reference for every call, answer and
webhook of both is [openapi.yaml](openapi.yaml); a [generated client](API.md#a-generated-client) has the calls of both.

All examples work against `make quickstart`, which creates a demo partner and a sandbox company and writes their
keys to `secrets/quickstart.env`:

```sh
source secrets/quickstart.env    # ASP_API, PARTNER_KEY, SANDBOX_CLIENT_ID, SANDBOX_KEY, ...
```

## Why `/v1/partner`

The partner routes sit under one prefix of the same host and version as the client API:

* one API version for everything a partner integrates with (`/v1`), one host, one TLS certificate;
* the client API has no `partner` segment, so the two route trees never overlap, and each has its own
  authentication: a handler serves either clients or partners, never both;
* a gateway or WAF can treat `/v1/partner/*` as one unit (allow it only from a partner's addresses, log it apart).

## Onboarding flow

```
operator                          partner (this API)                          the company's software (/v1)
--------                          ------------------                          ----------------------------
partner-create, partner-key-create
                                  POST /v1/partner/clients {"sandbox":true}
                                  POST /v1/partner/clients/{id}/keys  ───────► fasp_test_… key
                                                                              POST /v1/participants, /v1/documents
                                                                              (simulated network, docs/SANDBOX.md)
partner-set <id> production on    (go-live checklist below)
                                  POST /v1/partner/clients {"sandbox":false}
                                  POST /v1/partner/clients/{id}/participants  (status "unverified", with who the
                                                                               company is, and evidence)
participant-pending
participant-verify <id>  ───────► webhook participant.verified, then participant.registered (SMP and SML)
                                  POST /v1/partner/clients/{id}/keys  ───────► fasp_… key: live invoices
```

## Authentication

`Authorization: Bearer fasp_partner_<key id>_<secret>`. The operator creates partner keys
(`fiscenvo-asp partner-key-create`); a key is shown once and kept only as a keyed hash, like client keys.

Three kinds of key exist, told apart by their prefix. Each works only where it belongs:

| Key | Prefix | Works on |
| --- | ------ | -------- |
| Partner key | `fasp_partner_` | `/v1/partner/*` only |
| Production client key | `fasp_` | the client API, for one production company |
| Sandbox client key | `fasp_test_` | the client API, for one sandbox company |

A client key on a partner route, a partner key on a client route, or a key edited to look like another kind all
get the same `401`. Partner keys have their own rate limit (`PARTNER_RATE_LIMIT_PER_MINUTE`, default 300 a minute
per key) and their own concurrency quota.

Partner scopes:

| Scope | Allows |
| ----- | ------ |
| `clients:read` | list and read clients, their keys' metadata, participants and usage |
| `clients:write` | create, rename, suspend and reactivate clients; submit and remove participants, and say who the companies are |
| `keys:write` | issue, rotate and revoke client keys |
| `webhooks:write` | set and remove the partner webhook |

`GET /v1/partner/me` (any scope) is the connection test:

```sh
curl -sS $ASP_API/v1/partner/me -H "Authorization: Bearer $PARTNER_KEY"
# {"partner_id":"…","name":"Demo ERP Partner","key_id":"…","scopes":[…],"production_allowed":false,
#  "grantable_scopes":["documents:write",…],"webhook_url":null}
```

## Clients

| Call | Scope | |
| ---- | ----- | - |
| `POST /v1/partner/clients` `{"name":"…","sandbox":true}` | clients:write | `201` with the client. `sandbox` defaults to `true`. A production client (`"sandbox":false`) needs the operator's permission for this partner (`403` otherwise). A client never changes between sandbox and production. A partner has at most 10 000 clients, 100 of them sandbox ones (`409` beyond: each client has its own quotas). |
| `GET /v1/partner/clients?sandbox=&status=&after=&limit=` | clients:read | Oldest first; `status` `active` or `suspended`; the next page with `after` = `next_after`; `limit` 1 to 200 (default 50). |
| `GET /v1/partner/clients/{id}` | clients:read | |
| `PATCH /v1/partner/clients/{id}` `{"name":"…"}` | clients:write | Only the name can change. |
| `POST /v1/partner/clients/{id}/suspend` | clients:write | Every key of the client stops with its next request. Documents already accepted are still sent and reported: they are tax records. |
| `POST /v1/partner/clients/{id}/reactivate` | clients:write | The keys work again, unless the operator suspended the client too: the operator's suspension is its own, and only the operator lifts it (`403` here). |

A client: `{"id","name","sandbox","status":"active|suspended","created_at"}`.

```sh
curl -sS $ASP_API/v1/partner/clients -H "Authorization: Bearer $PARTNER_KEY" \
  -H 'Content-Type: application/json' -d '{"name":"Oasis Retail (test)","sandbox":true}'
# 201 {"id":"…","name":"Oasis Retail (test)","sandbox":true,"status":"active","created_at":"…"}
curl -sS "$ASP_API/v1/partner/clients?sandbox=true" -H "Authorization: Bearer $PARTNER_KEY"
```

Every client route answers `404` for a client of another partner, exactly as for one that does not exist.

## Client keys

| Call | Scope | |
| ---- | ----- | - |
| `POST /v1/partner/clients/{id}/keys` `{"scopes":[…],"label":"…"}` | keys:write | `201` `{"id","key","scopes","label","sandbox"}`. The key is shown **once**. A sandbox client's keys start `fasp_test_`. A client has at most 100 live keys, those in a rotation's grace counted (`409` beyond: revoke unused ones; a rotation with a grace period counts too, one without is not refused for it). |
| `GET /v1/partner/clients/{id}/keys` | clients:read | Metadata only: `id`, `scopes`, `label`, `created_at`, `last_used_at`, `revoked_at`, `active`. |
| `POST /v1/partner/clients/{id}/keys/{key_id}/rotate` `{"grace_seconds":3600}` | keys:write | A new key with the same scopes and label (`201`, `replaces`, `replaced_key_works_until`: when the old key stops, as recorded). The old key keeps working for `grace_seconds` (0 to 604 800; default 0, an empty body is fine). A key is replaced once: during its grace period another rotation is `409` (a retry or a concurrent call makes no second replacement); revoke it to end the grace period at once. |
| `DELETE /v1/partner/clients/{id}/keys/{key_id}` | keys:write | Revoked at once (`204`). |

Scopes are the client API's (`documents:write`, `documents:read`, `participants:write`, `participants:read`,
`webhooks:write`, `archive:read`). A partner can grant only the scopes the operator allowed it
(`grantable_scopes`; all six by default): anything wider is `403`, an unknown scope `400`. When the operator narrows
what a partner may grant, the working keys of its clients lose the scopes it may no longer grant at once, so a key
cannot outlive a narrowing (a rotation checks again too).

```sh
curl -sS $ASP_API/v1/partner/clients/$SANDBOX_CLIENT_ID/keys -H "Authorization: Bearer $PARTNER_KEY" \
  -H 'Content-Type: application/json' -d '{"scopes":["documents:read"],"label":"reporting"}'
# 201 {"id":"3f2a…","key":"fasp_test_3f2a…_…","scopes":["documents:read"],"label":"reporting","sandbox":true}
curl -sS -X POST $ASP_API/v1/partner/clients/$SANDBOX_CLIENT_ID/keys/<key id>/rotate \
  -H "Authorization: Bearer $PARTNER_KEY" -H 'Content-Type: application/json' -d '{"grace_seconds":3600}'
curl -sS -X DELETE $ASP_API/v1/partner/clients/$SANDBOX_CLIENT_ID/keys/<key id> -H "Authorization: Bearer $PARTNER_KEY"
```

Key life cycle: issue one key per installation, store it in your secrets store, rotate it on a schedule with a grace
period long enough to deploy the new key, and revoke a key at once when it may have leaked. Every issue and
revocation is in the audit log and goes to your webhook (`key.created`, `key.revoked`).

## Participants and verification

| Call | Scope | |
| ---- | ----- | - |
| `POST /v1/partner/clients/{id}/participants` `{"identifier":"0235:<TIN>","name":"…","country":"AE","end_user":{…},"evidence":{…}}` | clients:write | `201`. A production client's participant is `unverified` until the operator verifies it; a sandbox client's is usable at once. `end_user` says who the company is (below). `evidence` is optional: a JSON object of at most 8 KiB, kept sealed, for the operator. A company outside the UAE: its own identifier, `country` and `specifications`, in Malaysia and Singapore also `tax_id` (or `exempt`). `"directory": true` when the client agreed that its name and country are published in the Peppol Directory ([API.md](API.md#participants)). |
| `PATCH /v1/partner/clients/{id}/participants/{participant_id}/end-user` `{"contact":{…},…}` | clients:write | `200` with the participant. Completes or changes who the company is: each item given takes the place of the stored one. |
| `DELETE /v1/partner/clients/{id}/participants/{participant_id}` | clients:write | `202`: it is taken off the network (`deleting`, then `deleted`, or `delete_failed`); `204` when it was never published; `404` when it is removed already. Also while the client is suspended. Nothing new is sent for it from then on; what was accepted before still goes out, but in Singapore not to IRAS any more: have the client stop, and wait until no sale that has reached its buyer (`sent`, `delivered`) has the `fta_state` `pending`, nor `failed`, which the operator has to send again (the client sees that with its own key, `GET /v1/documents?fta_state=pending`, and the operator for you). |
| `GET /v1/partner/clients/{id}/participants` | clients:read | Every participant with its `status` and `status_detail`, removed and refused ones too (when the operator did it, with the reason), and in `end_user_status` what the company's record lacks. |

Statuses: `unverified` (waiting for the operator) → `pending` (verified; its registration is under way, `status_detail` says what it waits for) →
`registered` (in our SMP and the Peppol SML, in Malaysia, Oman, Singapore and Slovakia at the national SMP; it sends and receives) or `failed`; `deleting` and `deleted` when it was removed, or `deleted` at once with the reason when the
operator refused it. A sandbox participant shows `registered` at once, with the `status_detail` "sandbox: usable at
once, never published to the SMP or the SML".

```sh
curl -sS $ASP_API/v1/partner/clients/$SANDBOX_CLIENT_ID/participants -H "Authorization: Bearer $PARTNER_KEY"
```

**When a company leaves you,** remove its participant on that day, or have it do so with its own key: until it is `deleted` the next
provider cannot register it, and the authorities give the operator 1 working day (Oman), 2 (Italy) or 3 for it. In Oman the company
also has to disconnect the operator in the Fawtara portal; until it has, the participant is `deleting` and receives as before.

**Who the company is.** Peppol has the operator know every company it serves: legal identifier, name and address, a contact, the
person who signed and why they may, consent, the date of the contract ([API.md](API.md#who-the-company-is); the items and an example
are in the reference, `EndUser`). Your client's contract may be with you: then you are who stands between the company and the
operator, so name yourself in `intermediaries`, with your own legal identifier, name and country (an empty list is refused). In
production the operator cannot verify a participant while `end_user_status.missing` names anything. When a company moves, or gets
another name or signatory, send the change: the participant stays on the network while the operator checks it. The company reads the
whole record with its own key; you see what is missing.

Useful evidence beside it: the TRN certificate reference from EmaraTax, the trade licence's issuing authority. Never put document
scans in it; send those to the operator through your agreed channel.

**Why a person verifies every production participant.** Whoever holds a participant sends tax invoices and Tax Data
Documents to the FTA under that TIN, and receives that company's invoices. An Accredited Service Provider answers
for its end users: the accreditation decision (MD 168/2026 Art. 12) tests the "end-user verification" with the
FTA, and the EmaraTax end-user verification API it names is not public yet. On the Peppol side, publishing an
identifier in the SML and our SMP makes us the provider of record for that identifier (Peppol Policy for use of
Identifiers). So a partner submits; the operator checks that the company is who its record says and owns the TIN, and runs
`fiscenvo-asp participant-verify`; only then is the participant registered in the SMP and the SML. A partner,
or a client key, has no way to verify; a sandbox participant with the same TIN changes nothing.

There is no "trusted to verify" flag for partners. It would hand the ASP's own verification duty to a third
party and let one leaked partner key publish any company's TIN. If the EmaraTax verification API becomes
available, automatic verification against it is the better path.

## Production clients

A partner creates sandbox clients freely. Production clients need the operator's permission for that partner
(`fiscenvo-asp partner-set <id> production on`), not an approval per client: the operator vets the partner once
(the reseller contract, its own customer checks), and every company is still checked where it matters, at its
participant's verification. A production client without a verified participant cannot send or receive anything.

## Going live (sandbox → production)

1. Your integration passes in the sandbox: submissions, the statuses up to `delivered` and `accepted`, the three
   test triggers, simulated inbound documents with acknowledgement, signed webhooks with the replay window, retries
   with the same `Idempotency-Key` ([SANDBOX.md](SANDBOX.md)).
2. Ask the operator to allow production clients for your partner (`production_allowed` in `GET /v1/partner/me`).
3. Create the company again as a production client (`"sandbox":false`): a sandbox client is never converted.
4. Submit its participant with who the company is and evidence; wait for `participant.verified` and `participant.registered`.
5. Issue production keys (`fasp_…`) with the scopes the company needs; set the company's webhook with its key.
6. Send a first real invoice; follow it to `delivered` and `fta_state` `accepted`.
7. Revoke the sandbox keys you no longer use. Sandbox data goes by itself after `SANDBOX_RETENTION_DAYS`.

## Usage

| Call | Scope | |
| ---- | ----- | - |
| `GET /v1/partner/usage?from=YYYY-MM-DD&to=YYYY-MM-DD` | clients:read | Every client's documents in the range and the totals: `{"from","to","clients":[{"client_id","name","sandbox","outbound","outbound_rejected","inbound","inbound_rejected"}],"total":{…},"sandbox_total":{…}}`. `total` counts production clients only (what a bill is made from), `sandbox_total` the sandbox clients. `to` exclusive, at most 366 days. |
| `GET /v1/partner/clients/{id}/usage?from=&to=&period=day\|week\|month` | clients:read | One client by period, as `GET /v1/usage` answers it ([API.md](API.md)). |

```sh
curl -sS "$ASP_API/v1/partner/usage?from=2026-12-01&to=2027-01-01" -H "Authorization: Bearer $PARTNER_KEY"
```

## Webhook

`PUT /v1/partner/webhook {"url":"https://…"}` (webhooks:write) sets the partner's URL and returns a new `secret`
(shown once); `DELETE /v1/partner/webhook` removes it. Deliveries are signed and retried exactly like client
webhooks ([API.md](API.md), "Webhooks": `X-ASP-Signature`, `X-ASP-Event`, `X-ASP-Delivery`), with the partner's own
secret; a client's webhook never gets partner events and the reverse.

Events (each `data` has the `client_id`):

| Event | When | `data` |
| ----- | ---- | ------ |
| `key.created` | a key of one of your clients was issued (by you or the operator) | `key_id`, `scopes` |
| `key.revoked` | a key was revoked, or rotated (then `revoked_at` is the end of the grace period) | `key_id`, `revoked_at` |
| `client.suspended`, `client.reactivated` | by you or the operator | `by` (`partner` or `operator`), `status` (`active` or `suspended`: the keys work only when neither suspension holds) |
| `participant.verified` | the operator verified a participant | `participant_id`, `identifier`, `status`, `status_detail` |
| `participant.registered`, `participant.failed` | the registration (SML or national SMP) succeeded, or failed until the operator repeats it | the same |
| `participant.rejected` | the operator refused a participant | `participant_id`, `identifier`, `reason` |
| `quota.reached` | a sandbox client used its daily quota (once a day) | `quota`, `window_hours` |

`key.created` for a key you did not issue is the first sign of a leaked partner key: ask the operator to revoke
the partner key and the client key at once.

## Audit

Every change through the partner API, every command by which the operator changes something, and what a company changes
with its own key (participants, its record, its webhook, an archive export, a cancellation) is recorded with who did it
(`partner_key:<key id>`, `operator:<name>`, `key:<key id>`), the client, the action and its target; never a secret, of a
webhook the host only. The operator reads yours, with those of your clients, with `fiscenvo-asp partner-audit
<partner-id> [count]`. The log shows when somebody has touched it ([OPERATIONS.md](OPERATIONS.md#who-did-what)).

## Errors

Errors are the client API's JSON: `{"error":"<code>","message":"<text>"}`.

| Status | `error` | Meaning |
| ------ | ------- | ------- |
| `400` | `bad_request` | A malformed value: name, label or evidence too long, an unknown scope, a bad identifier, date or cursor, `grace_seconds` over 604 800, an item of `end_user` that does not fit (the message names it). |
| `401` | `unauthorized` | No key, a wrong or revoked key, a key of another kind, a disabled partner. Always the same answer. |
| `403` | `forbidden` | The key lacks the scope; a production client without the operator's permission; a client-key scope the partner may not grant; reactivating a client the operator suspended. |
| `404` | `not_found` | No such client or key, or one of another partner. |
| `409` | `conflict` | The participant is already this client's, or another company's verified participant; the key is already being replaced (in its grace period); the partner's 10 000 clients (100 sandbox ones), the client's 100 live keys or its 100 claims waiting for verification (a sandbox client: 100 participants) are reached. |
| `413` | `payload_too_large` | A body over 64 KiB. |
| `415` | `unsupported_media_type` | Not `application/json`. |
| `422` | `bad_request` | A body that is not the expected JSON, including any field the call does not name (`sandbox` or `partner_id` on a rename, `status` on a participant): nothing is set that the call does not name. |
| `429` | `rate_limited` | Over `PARTNER_RATE_LIMIT_PER_MINUTE` for this key, too many requests in progress, or a company's record changed 100 times in 24 hours. |
| `503` | `unavailable` | Temporarily unavailable; nothing changed; retry after `Retry-After`. |

## The operator's commands

In production those that change something also want `--by "<your name>"`, or `OPERATOR` in the environment
([OPERATIONS.md](OPERATIONS.md#say-who-you-are)).

```sh
fiscenvo-asp partner-create "Desert ERP"                       # prints the partner id
fiscenvo-asp partner-key-create <partner-id> [scope,...] [label]  # prints the key once
fiscenvo-asp partner-key-revoke <key-id>
fiscenvo-asp partner-set <partner-id> production on|off       # may it create production clients
fiscenvo-asp partner-set <partner-id> scopes documents:write,documents:read,participants:read  # its clients' keys too
fiscenvo-asp partner-set <partner-id> disabled on|off         # its keys and webhook stop; its clients keep working
fiscenvo-asp partner-list | partner-show <partner-id> | partner-audit <partner-id> [count]
fiscenvo-asp client-create <name> [sandbox|production] [partner-id]
fiscenvo-asp client-list | client-show <client-id>            # with its partner, keys and participants
fiscenvo-asp client-suspend <client-id> | client-reactivate <client-id>  # the operator's own suspension
fiscenvo-asp key-create <client-id> [scope,...] [label] | key-revoke <key-id>
fiscenvo-asp participant-pending                               # claims waiting, with the partner's evidence and what the record lacks
fiscenvo-asp end-user-evidence <participant-id>                # who the company is, and its history
fiscenvo-asp participant-verify <participant-id> --against <register or document> --record <number of the record that was checked>
fiscenvo-asp participant-reject <participant-id> <reason>
fiscenvo-asp participant-list [--client <client-id>] [--status <status>] | participant-remove <participant-id> <reason>
fiscenvo-asp participant-directory <participant-id> on|off     # its name and country in the Peppol Directory
fiscenvo-asp sandbox-cleanup
```

Disabling a partner stops its keys and its webhook (events still queued are not delivered, and none are queued while
it is disabled), not its clients: the companies are taxable persons with documents in flight; suspend them one by
one if that is what the contract says.

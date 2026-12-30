# Client API (`/v1`)

The client API is what a company's software (an ERP, an accounting app such as Fiscenvo) uses to send invoices
and credit notes, follow them to the receiver and the tax authority, and receive documents. Partners manage their client
companies with the partner API under `/v1/partner` ([PARTNERS.md](PARTNERS.md)); a sandbox company uses the same
calls on a simulated network ([SANDBOX.md](SANDBOX.md)).

This page explains how the API works. **The reference is [openapi.yaml](openapi.yaml)**: every operation with its
key, scope, parameters, bodies, answers, error codes, headers and examples, and every webhook. Step by step for a
new integration: [CONNECTING.md](CONNECTING.md).

## The reference

* [openapi.yaml](openapi.yaml) is an OpenAPI 3.1 document. Open it in any OpenAPI viewer. The JSON document's body
  refers to [json-document.schema.json](json-document.schema.json).
* The service serves the same document as JSON at `GET /v1/openapi.json`, without a key, cacheable for an hour, in one
  file: that schema is in it. [Generate a client](#a-generated-client) from this one.
* Why `/v1/openapi.json`: it describes `/v1`, so it sits under `/v1`; software configured with the base URL
  `https://<host>/v1` finds it at `<base URL>/openapi.json`; and the root of the host stays free.
* Tests keep it true. Every route the service has is an operation in the document and the reverse; each
  operation needs the key kind and scope it names; every example validates against its schema; the error codes
  are the code's; and real answers of a test server, every operation at least once, and real webhook deliveries
  validate against the documented status, media type, headers and schema
  ([SECURITY-TESTS.md](SECURITY-TESTS.md), API5 and API9; `crates/asp/tests/openapi.rs`).

## A generated client

These commands make a client in TypeScript and one in Python. `scripts/check-client.sh`, part of CI, makes the same two,
compiles or type-checks them, and submits an invoice with each ([client.ts](../scripts/check-client/client.ts),
[client.py](../scripts/check-client/client.py)).

```sh
curl -sSfO https://api.example.ae/v1/openapi.json
generate() {
  docker run --rm -u "$(id -u):$(id -g)" -v "$PWD:/local" openapitools/openapi-generator-cli:v7.29.0 generate \
    -i /local/openapi.json --global-property apis,models,supportingFiles,splitOperationsByContentType=true "$@"
}
generate -g typescript-fetch -o /local/asp-typescript --additional-properties dateLibrary=string,generateAnyOfAsUnion=true
generate -g python -o /local/asp-python
```

* A document goes out as JSON or as UBL: `submitDocument({ contentType: 'application/json', jsonDocument })` or
  `submitDocument({ contentType: 'application/xml', body })`, in Python `submit_document_with_json(invoice)` or
  `submit_document_with_xml(ubl)`. Without `splitOperationsByContentType` there is only one of the two.
* The webhook events are not calls of yours: the client has their payloads (`DocumentUpdatedEvent`), no methods.
* After an upgrade of the service make it again only when every node runs the new release: one of the release before
  answers without the fields that are new, and the description has them as required.
* The generated Python reads only JSON. XML comes with `get_document_xml_without_preload_content(id)`, which raises no
  error: look at its `status`.
* The evidence is typed as the JSON that only `part: 'all'` gives. For the receipt, which is XML, add
  `accept: 'application/soap+xml'`; in Python it is `get_document_evidence_as_soap_without_preload_content(id)`.
* The archive export is a line of JSON for each document. Read it as it comes, with `exportArchiveRaw(…)` (`.raw`) or
  `export_archive_without_preload_content(…)`.

## Try it

After `make quickstart` (see the [README](../README.md)), from the repository, with the sandbox company it made:

```sh
source secrets/quickstart.env
curl -s $ASP_API/v1/openapi.json | head -c 300; echo           # the reference, no key
curl -s $ASP_API/v1/me -H "Authorization: Bearer $SANDBOX_KEY"
curl -s "$ASP_API/v1/documents?limit=5" -H "Authorization: Bearer $SANDBOX_KEY"
curl -s $ASP_API/v1/documents/$SANDBOX_DOCUMENT_ID -H "Authorization: Bearer $SANDBOX_KEY"
# Check a JSON invoice without submitting it: the verdict, the UBL we would write and our totals.
curl -s $ASP_API/v1/validate -H "Authorization: Bearer $SANDBOX_KEY" \
  -H 'Content-Type: application/json' --data-binary @crates/asp/tests/json/standard-invoice.json
# Submit it to the simulated network; the same request again answers 200 with the same document.
curl -s $ASP_API/v1/documents -H "Authorization: Bearer $SANDBOX_KEY" -H 'Idempotency-Key: try-it-1' \
  -H 'Content-Type: application/json' --data-binary @crates/asp/tests/json/standard-invoice.json
```

[SANDBOX.md](SANDBOX.md) goes on from there: statuses, test triggers, received documents, webhooks.

## Keys and scopes

Every call except the public ones needs `Authorization: Bearer <key>`. A production company's key starts `fasp_`, a
sandbox company's `fasp_test_`, a partner's `fasp_partner_`; each kind works only where it belongs. Keys are
created by the operator (`fiscenvo-asp key-create`) or by the company's partner, shown once and stored only as a
keyed hash. A key has scopes (`documents:write`, `documents:read`, `participants:write`, `participants:read`,
`webhooks:write`, `archive:read`); the reference names the one each operation needs. Give each installation its
own key with the scopes it uses: the operator's log says which key has changed a participant or the webhook, cancelled a document or
had it sent again, or exported the archive.

## A document's life

`POST /v1/documents` takes an invoice or credit note of a specification the operator exchanges, PINT AE by default, as
UBL 2.1 (`application/xml`); one of PINT AE, BIS Billing 3.0, XRechnung or NLCIUS also as our JSON document
(`application/json`, [JSON-INVOICES.md](JSON-INVOICES.md)). The service validates it against the rules of that
specification (of PINT AE the current release first, then the legacy one; `pint_version` says which one it satisfied),
stores it, sends it over Peppol and reports it where the country's tax authority wants that (in the UAE the FTA). The
document, its events and its jobs are stored together or not at all, so nothing that was accepted is forgotten: `state`
and `fta_state` say what became of it. A refused one is answered `422` with the rule ids and kept 30 days for
troubleshooting; it is no tax record.

Three fields follow it:

* `state`, the Peppol side: `received`, `validated` (or `rejected`), `sent` (the receiving access point signed a
  receipt; `GET /v1/documents/{id}/evidence`), `delivered` (its MLS said accepted) or `failed`: refused by the receiver's
  access point, or not delivered in three days (`delivered` after all when that MLS arrives later: only the receipts were
  lost). [`failure`](#why-a-document-has-failed) says which; what becomes of the report then is
  [below](#a-document-that-does-not-arrive).
* `fta_state`, the report to the tax authority: `pending`, `reported` (the Tax Data Document reached its corner 5;
  `GET /v1/documents/{id}/tdd`), `accepted`, `rejected`, `withdrawn` (corner 5 has confirmed that the report is taken
  back), `not_required` or `failed`.
* `status`, one word for software that wants one: `submitted`, `accepted`, `delivered`, `rejected` or `failed`. It
  is the vocabulary of Fiscenvo's generic `http` ASP connector, so Fiscenvo works with endpoint `https://<host>/v1`
  and no code change.

`GET /v1/documents/{id}` adds every event with its time and detail, and `delay` while the receiver cannot be reached
([below](#a-document-that-is-delayed)). The stored tax record is the UBL
(`GET /v1/documents/{id}/xml`); for a JSON submission that is the UBL written from it, and the JSON is not kept.
`POST /v1/validate` runs the same checks and stores nothing. It does not ask whether the buyer can be reached
(`receiver_not_on_peppol` below).

The same UUID (BTAE-07) cannot be submitted twice, nor the same invoice or credit note number of the same seller
under another UUID: an ERP that exports an invoice again after a timeout must not create a second tax invoice. Outside
the UAE there is one exception: a document that the receiver's access point refused with an MLS `RE` (`state` `failed`)
is corrected under the same number, and the new one takes its place (what some countries ask for beside is below).

### What is wrong, and what will be

A refused document has `errors`, one for each rule that it breaks:

```json
{"rule": "ibr-co-15", "severity": "fatal",
 "message": "The total with VAT does not add up: cbc:TaxInclusiveAmount (IBT-112) must be cbc:TaxExclusiveAmount (IBT-109) plus the VAT total (IBT-110)",
 "xpath": "/Invoice/cac:LegalMonetaryTotal/cbc:TaxInclusiveAmount", "line": 71,
 "link": "https://docs.peppol.eu/poac/ae/v1.0.5/pint-ae/trn-invoice/rule/ibr-co-15/"}
```

* `message` says for PINT AE what is wrong and what to write instead, in our words, with the UBL element and the number
  of the business term. The rules of another specification come with their publisher's text.
* `xpath` and `line` lead to the element in the UBL that you sent, or to the one that lacks something. The same mistake in
  many places is named once, at the first. An error in a JSON document has `path` instead, your own field.
* `link` is the page on which OpenPeppol publishes a PINT AE rule.

`warnings` have the same form and refuse nothing. They are in the answers of `POST /v1/documents` and
`POST /v1/validate` only, 100 at most; nothing keeps them. There are two kinds:

* what the rules of a specification only advise;
* with a day in `mandatory_from`: what another release of the rules refuses than the one that the document satisfies.
  OpenPeppol makes a new release mandatory on a fixed day (Peppol BIS Billing 3.1.0 on 22 February 2027). A document that
  passes is tried with the next release at once, so you hear weeks before that day what to change. One of more than about
  a thousand lines is not: the warning `asp-next-release` says so, without `mandatory_from`, and how to ask. A PINT AE
  document that satisfies only the release before the current one hears why the current one refuses it.

To try a document with rules that are not in force yet, name a day: `POST /v1/validate?on=2027-02-22`. The service has the
releases that were published before its own version; by the last of them it checks every later day. That day is also today
for the rules that ask for it: Oman's refuse an invoice whose issue date is still to come. A day before today is refused
(`400`): the service does not have the rules of the past. Use `on` once every `asp-api` runs release 2.2.0: an answer
without `warnings` is of an older one, which takes no notice of `on` and has checked by today's rules.

### A document that is delayed

Nearly every document has its receipt within a second. When one has none after ten minutes, you hear of it as soon as we
have tried it: the event `delayed` (`document.updated`) says why, and when the document is tried next. Once, and once more should the
document fail and be sent again. It keeps `state` `validated`, and as long as it waits `GET /v1/documents/{id}` says the same, brought up to date:

```json
"delay": {
  "since": "2026-12-28T10:00:00.512345Z",
  "reason": "the receiver's access point POP000123 does not answer, or answers with an error",
  "next_attempt_at": "2026-12-28T10:16:04.080706Z"
}
```

You need do nothing: it is tried for three days, sooner than `next_attempt_at` once the receiver answers something else, and then it
is `sent` like any other. (A sale to a Slovak buyer who is not on Peppol may be the exception: when an event says that it was only
[reported](#oman-and-slovakia-reports-and-corrections), you give it to the buyer another way.) Tell the buyer, or their provider,
when it is urgent, or give it up as below. `The receiver's access point POP000123 takes no message of this size` is for their provider to
mend, who raises its limit: then the document arrives, or does so once you [send it again](#sending-it-again). Issue another one with
smaller attachments only where you can [cancel](#a-document-that-does-not-arrive) this one, and have done so. Elsewhere the buyer may
get both, days later: this one is still tried, and your service provider may send it again after it has failed. In the sandbox a document for
`0235:1999999904` is delayed ([SANDBOX.md](SANDBOX.md#5-force-the-failures-your-software-must-handle)).

### Why a document has failed

`status` is `failed` when the document has failed (`state`), or its report to the tax authority (`fta_state` `rejected` or
`failed`). `failure` says why, and what helps: in `GET /v1/documents/{id}`, in the list, and in every `document.updated`. It
is `null` as long as nothing has failed. (A received document that was refused here stays `rejected` when its report fails.
An event that was queued before the upgrade from 2.1 comes without `failure`.)

```json
"failure": {
  "code": "refused_by_receiver",
  "message": "The receiver's access point has refused the document",
  "reasons": [{"code": "BV", "text": "[ibr-co-15] The total with VAT is wrong", "location": "/Invoice/cac:LegalMonetaryTotal"}],
  "repair": "credit_note"
}
```

`message` is for people. `reasons` are the other side's own words: from the receiver's status message, from its access
point or from the tax authority; often there are none. `repair` is what helps:

| `repair` | What to do |
| --- | --- |
| `retry` | [send it again](#sending-it-again), once the reason is gone |
| `correct` | submit the corrected document under the same number |
| `credit_note` | its number stays taken: take the document back with a credit note, and issue the corrected one under another number |
| `operator` | tell your service provider, who has to look at it first |
| `null` | nothing, or not here |

| `code` | What has happened | `repair` |
| --- | --- | --- |
| `refused_by_receiver` | the receiver's access point has refused the document (MLS `RE`) | `correct`; `credit_note` in the UAE, and in Malaysia after 72 hours |
| `cancelled` | you have cancelled it, or it was cancelled at MyInvois before it was sent | `correct` where its number is free again, else `null` |
| `receiver_not_on_peppol` | the receiver is not registered there, or not for this document | `retry` |
| `receiver_unreachable` | the receiver is registered, and that entry cannot be used: their provider has to mend it | `retry` |
| `refused_by_access_point` | the receiver's access point has refused the message itself, whatever is in it: its operator has to see to that | `retry`; `operator` when an earlier attempt had no answer |
| `not_delivered` | somebody on the way has not answered for three days, or takes no message of this size: `message` says who | `retry` |
| `not_validated` | MyInvois has not validated it, for more than a week | `retry` |
| `service_error` | this service could not send the document, or its report | `operator` |
| `report_refused` | the tax authority has refused the report | `operator`; `null` in Singapore |
| `report_not_delivered` | the report could not be delivered to the tax authority | `retry`; `operator` when its access point has refused it and an earlier attempt had no answer |

Instead of `retry` it is `operator` where only your service provider has the document [sent again](#sending-it-again): its
report was refused as well, or it went out anew too often. A later version may know more codes: go by `repair` then. What an
older version made fail has a `message` that names its events instead of the reasons. In the sandbox a document for
`0235:1999999902`, `…903` or `…905` fails ([SANDBOX.md](SANDBOX.md#5-force-the-failures-your-software-must-handle)).

### Sending it again

`POST /v1/documents/{id}/retry` (`documents:write`, no body) sends a document again that could not be delivered, or whose
report could not: under the same number, and with a new report where the first one was taken back. The document is tried for
another three days, its validation by MyInvois for more than a week, and its report for more than a year. It is also for
what your service provider has mended (`repair` `operator`), but for a refused report.

```sh
curl -sS -X POST $ASP_API/v1/documents/$ID/retry -H "Authorization: Bearer $ASP_KEY"   # 202: the document, `validated` again
```

* It answers `409`, with the reason, when nothing has failed; when the receiver has refused the document or you have
  cancelled it; when the tax authority has refused the report, as only your service provider sends another one (a Slovak
  document that could not be delivered goes again without); when it has gone out as another message too often (20 times at
  most, with its reports and their withdrawals); and while the report of a document that could not be delivered is being taken
  back. That one can be sent once `fta_state` is `withdrawn` or `not_required`; asking sooner does not hurry it.
* The receiver does not book it twice. It is another message only when their access point has refused every earlier one
  with a signed error; such an access point refuses a repeat of the same one for ever. After an attempt without an answer
  it stays the same message: an access point that has it already says so, and the document is `sent`.
* When the answer is lost, look at the document before you repeat the call: the repeat is `409` while the document is on
  its way or once it has arrived, and another retry when it has failed again meanwhile.
* Five times an hour for each document; then `429`. When it fails again for the same reason, more attempts do not help:
  tell the receiver, whose provider has to act.

### A document that does not arrive

In the UAE, Oman and Slovakia the report to the tax authority goes out beside the document, so it must not be left standing for a
sale that the buyer never got:

* **The buyer is not on Peppol.** In the UAE and Oman you hear it at once: `422 receiver_not_on_peppol`. Nothing is stored or
  reported, and no number is taken. Submit the document with the endpoint that the authority has for such a buyer (the message
  names it, if your service provider takes it): then the sale is only reported, and you give the buyer the document yourself. `GET /v1/lookup` asks beforehand.
  `422 receiver_unreachable` is another matter: the buyer is registered for the document, but with an entry that cannot be used.
  Their provider has to mend it; submit the document again then. (A certificate in that entry that has expired or was revoked is no
  reason to refuse the document: it is tried for three days, as when their access point does not answer.) In
  Slovakia the buyer's own identifier stays, and the document is only reported ([below](#oman-and-slovakia-reports-and-corrections)).
* **The buyer's access point does not answer.** The document is tried for three days (`state` `validated`, `fta_state` as the
  authority has answered), then it is `failed` and its report is withdrawn (`fta_state` `withdrawn`, or `not_required` when the
  authority has none; in Slovakia it stands until you decide). You can [send it again](#sending-it-again), under the same
  number: with a new report, or its first one when that has not been withdrawn yet.
* **You do not want to wait, or not have it sent any more:** in the UAE, Oman and Slovakia `POST /v1/documents/{id}/cancel` with a
  `reason`, also when it is `failed` already. Nobody can send it again then, and its report is withdrawn: do that before you
  invoice the same sale anew. (In Malaysia [MyInvois](#malaysia-myinvois-first) decides. Elsewhere it is tried until it is `sent` or
  `failed`, and your service provider may send it again after that: so the buyer may still get it, and you do not invoice the sale anew.)
  Between two companies in the UAE that also goes for a document whose receiver signed for it and has not said what became of it by
  `MLS_DEADLINE_MINUTES` (10). The receiver may have a cancelled document all the same: tell them. An event says so when their access point confirms it
  later. The number of a document cancelled in the UAE stays taken.

### Why JSON uses the same calls

A JSON document is one more representation of the same resource, so it keeps the same scope, idempotency key,
duplicate rules, answers and follow-up; the media type says which one you send. An `Idempotency-Key` repeat
compares the UBL written from the body, so a repeat of the same JSON is the same request. A JSON document that
cannot become UBL is `422 invalid_document` and nothing is stored; errors of a stored one also name the JSON field.

### Malaysia: MyInvois first

An invoice of a Malaysian company counts only once the tax authority's platform, MyInvois, has validated it. For a
participant with a `tax_id` (its TIN; [Participants](#participants)) the service does that before it sends a document: it
submits it as the company's intermediary, waits, writes the reference of the validation into the document (that is what the
receiver gets, and `GET /v1/documents/{id}/xml` shows) and sends it. `clearance` in `GET /v1/documents/{id}` has its state,
MyInvois's `uuid` and the public `link` that belongs in the QR code of a printed copy. What MyInvois refuses is `rejected`
with its reasons in `errors`, and its number is free for a corrected document.

MyInvois asks for more than PINT MY does. A document without it is refused at once (`422`, `asp-myinvois-…`), by
`POST /v1/documents` only (`/v1/validate` does not know for whom it would be):

* both parties' TIN, telephone number, address line, city and, in Malaysia, state (`CountrySubentity`: its name or IRBM code);
* the seller's MSIC code with its description (`Party/IndustryClassificationCode` and its `name`);
* a classification of every line (`ItemClassificationCode` with `listID="CG"`), and the reason of an exemption;
* the exchange rate to MYR (`TaxExchangeRate`) of a document in another currency;
* for a credit, debit or refund note: number and MyInvois `uuid` of the invoice (`InvoiceDocumentReference/ID` and `UUID`);
* at most 284 KiB in MyInvois's format (300 with the signature), and no issue date to come.

Two things PINT MY cannot say are query parameters: `myinvois_type` (`04` for a refund note, which PINT MY codes as a credit
note; `13`, `14` for self-billed ones) and `counterparty_id_type` (`NRIC`, `PASSPORT` or `ARMY` where the other party's
registration number is no `BRN`). The delivery details and Incoterms, optional at MyInvois, are not submitted.

`POST /v1/documents/{id}/cancel` with a `reason` has a validated document cancelled (MyInvois allows it for 72 hours). When the
event says that MyInvois has not answered, request it again: a document that was not sent yet waits until it is known. A
buyer's request to reject one comes from MyInvois to the seller by e-mail and in its portal, not through this API.

A validated document that the buyer's access point refuses (`state` `failed`) still counts at MyInvois: cancel it within the 72
hours, and once its `clearance.state` is `cancelled` submit the corrected one under the same number (`409` before). After that
time only a credit note takes it back, and the corrected one needs a new number.

Cancel here, not in MyInvois's own portal: once a document is validated the service does not ask MyInvois about it again. One that
you cancel in the portal while its buyer cannot be reached is still delivered, and its `clearance` still says `valid`.

### Singapore: IRAS afterwards

For a participant with a `tax_id` (its GST registration number; [Participants](#participants)) the service sends IRAS the same
envelope as the receiver, once the receiver's access point has signed for it. `fta_state` is `pending` until then, then
`accepted` (the event has IRAS's acknowledgement id), `rejected` (`failure` has its reasons) or `failed` (it was not submitted, for
the reason in `failure`: [send it again](#sending-it-again)). While IRAS cannot be reached it stays `pending`. Nothing goes to IRAS that did not reach the receiver. A document that the receiver's access point refused
is corrected by submitting it again under the same number **and the same UUID**: IRAS takes the last one (`409` with another
UUID or with `iras=false`, and for a moment while the refused one is on its way to IRAS).

IRAS wants a sale with at least one line of the tax categories it names (SR, SRCA-S, SRCA-C, SRLVG, ZR, NA) and takes others too.
That filter is yours: submit with the query parameter `iras=false` what is not to go there. The envelope may be 10 MB: a larger
document reaches the buyer, and its `fta_state` is `rejected` (`asp-iras-size` in the event). Submit its data to IRAS without the attachments, by another way
than this one, and do not send the document again. A sale to a participant of an [eDelivery
partner](CONFIGURATION.md#edelivery-partners-outside-peppol) needs `iras=false` (`403` otherwise).

What IRAS wants beside that (purchases, sales outside Peppol, petty cash, the correction of what it refused) does not come from
an access point alone and is not submitted here.

### Oman and Slovakia: reports and corrections

`fta_state` also follows the report to the Oman Tax Authority or the Slovak Financial Administration, with the same words.

| | Oman (`0248:`, PINT OM) | Slovakia (`0245:`, BIS Billing 3.0) |
| --- | --- | --- |
| Reported | every document issued, and every accepted one received from an Omani sender | what a seller with a VAT identifier issues to a Slovak buyer; nothing for the receiver |
| Buyer not on Peppol | the substitute identifiers of the authority (`REPORT_ONLY_ENDPOINTS`) as the buyer's endpoint | their own identifier: the report goes out at once; when the network has said three times in a row, 20 minutes apart, that he is not there, the document is only reported, and an event says that he has to get it another way |
| The receiver's access point refuses it (`state` `failed`) | the report is withdrawn, as soon as the authority has answered it or `MLS_DEADLINE_MINUTES` are over; one never sent is not (`not_required`) | the report stands until the document is corrected or cancelled |
| Correction | submit it again under the same number once `fta_state` is `withdrawn` or `not_required` (`409` before) | submit it again under the same number: its report replaces the refused one's (`409` until the authority has that one and has answered it, or the same time is over) |
| Its receiver cannot be reached for three days (`state` `failed`) | the report is withdrawn in the same way | the report stands until the document is [sent again](#sending-it-again), corrected or cancelled |
| Giving it up | `POST /v1/documents/{id}/cancel`, also once it is `failed`: it cannot be sent again then | `POST /v1/documents/{id}/cancel`: the report is withdrawn in the same way (`409` when you ask again) |

A corrected document takes the place of the refused one, which becomes `rejected` with an event that names it. A Slovak
correction that would not be reported (another buyer abroad, say) gets `409` until you have cancelled the refused document. What
reached its receiver is corrected by a credit note; between Slovak companies an error that changes neither amounts nor VAT is
corrected by an invoice of type 384 with a number of its own and a reference to the first.

An Omani document without `cbc:UUID` gets the one its country computes from seller, type, number, date and totals (UUIDv5). Write
its totals with three decimals: the authority's text and its samples agree on the UUID of such a document only
([ROADMAP.md](ROADMAP.md#open-questions)). A UUID that neither of them gives is refused (`asp-om-uuid`), as that of an invoice this one was
copied from: leave it out. The samples of PINT OM 1.0.1 have such ones; those of 1.0.2 are right.

## Retrying safely

Send an `Idempotency-Key` with every submission (ASCII, at most 200 bytes; Fiscenvo sends the document's UUID). A `503`, a
`408`, a `429`, a `502` or `504` from a load balancer, a timeout or a broken connection are temporary: repeat the request with the same key and
body, back off, and honour `Retry-After`. A repeat that reaches a stored submission gets `200` with that document,
never a second one (`422` with its view when it is `rejected` by then); concurrent repeats get
the same document. The same key with another body or other query parameters is `409`: a corrected document needs a key of its own, also where it keeps its
UUID. Other `4xx` answers are final, but for the `409` of a correction, a cancellation or a [retry](#sending-it-again) that comes too
early: its message says what it waits for.

## Receiving

Documents for your participants arrive with `direction` `inbound`. Poll
`GET /v1/documents?direction=inbound&acknowledged=false`, or wait for the `document.received` webhook. Both say who asks for
how much and by when: `seller_name`, `buyer_name`, `currency`, `amount_due` and `due_date`, as every view of a document
that you sent does (`null` for one that was refused when it came, and for one stored before the service kept them; an event
that was queued before the upgrade from 2.1 comes without them). Fetch the UBL, then
`POST /v1/documents/{id}/acknowledge`: the sender's access point then gets the MLS `AP` ("delivered, and the receiver has
it"). Without an acknowledgement it gets `AB` after 5 minutes (`MLS_GRACE_SECONDS`, default `300` s), and one that comes
later changes nothing about that.
The sender of a document of another specification than PINT AE gets neither unless it asked for them.

A sender can send the same document twice, each time in a new envelope: that is a valid transmission in Peppol, so you get both.
When an earlier document from the same seller has the same kind, number and UUID (without a UUID: the same issue date), the later
one has an event `note` with "the same document was received before" and the `id` of the first. Look for it before you book.
(Copies that arrive at the same moment do not see each other: compare the number too.)

## Participants

A company sends and receives as a Peppol participant: `0235:` and the first 10 digits of its TRN. Claim it with
`POST /v1/participants`; the operator checks that the company owns the TIN, then the participant is registered in
our SMP and the Peppol SML (in Malaysia, Oman, Singapore and Slovakia at the national SMP; `status_detail` says what a `pending`
one waits for). Only a `registered` participant sends and receives; one that a national SMP publishes receives as long as the
network finds it here, also while it is `pending` or `deleting`. `GET /v1/lookup` tells whether a
receiver can get a document of the operator's first specification over Peppol (PINT AE by default), and at which access
point; name another one the operator exchanges with `specification`.

Where the operator exchanges [other specifications](CONFIGURATION.md#country), a
company outside the UAE claims its own Peppol identifier with its country and specifications (left out: the operator's
country, and the specifications usual in the company's), and submits its invoices as UBL, or as JSON that names the
`specification` ([JSON-INVOICES.md](JSON-INVOICES.md)):

```sh
curl -sS $ASP_API/v1/participants -H "Authorization: Bearer $ASP_KEY" -H 'Content-Type: application/json' \
  -d '{"identifier":"0192:991825827","name":"Fjord AS","country":"NO","specifications":["bis-billing-3"]}'
curl -sS "$ASP_API/v1/lookup?participant=9914:ATU12345675&specification=bis-billing-3" -H "Authorization: Bearer $ASP_KEY"
```

A participant in Malaysia with `pint-my` also has a `tax_id`: its TIN at the tax authority (`TIN:registration number` where
one TIN has several businesses), or `exempt` when its documents need no validation by MyInvois or get it elsewhere. The
company first appoints the operator as its intermediary in the MyInvois portal. In Singapore with `pint-sg` the `tax_id` is
the GST registration number, or `exempt` when IRAS asks for no data of its sales or gets it elsewhere.

With `"directory": true` the participant's name and country are published once it is registered: as its business card in
our SMP, and in the [Peppol Directory](https://directory.peppol.eu), where anyone can find it. Ask the company before
you say so. Left out, nothing is published, except where the country's Peppol authority wants its participants in the
Directory (Belgium's `0208:`, Germany's public bodies `0204:`): there it is on, and `false` is refused. The operator can
change it later.

`DELETE /v1/participants/{id}` takes a participant off the network: nothing new is sent for it from then on, what was accepted before
still goes out, and in Singapore to IRAS. Its `status` goes `deleting`, then `deleted`; only then can another provider register the company, so do it on the day on which you change. Your partner can do it for
you, and the operator, whose reason `status_detail` then begins with. To change a participant's country or specifications, remove it
and claim it again.

### Who the company is

Peppol has the operator know everybody it serves, and an authority may ask for it: the company's legal identifier, name and
address, a contact, who signed for it and why they may, who stands between it and the operator, what it consented to, and the date
of its contract. Send that as `end_user` with the claim, or complete it afterwards, in as many calls as you like; each item given
takes the place of the stored one:

```sh
curl -sS -X PATCH $ASP_API/v1/participants/$PARTICIPANT_ID/end-user -H "Authorization: Bearer $ASP_KEY" \
  -H 'Content-Type: application/json' -d '{"contact":{"name":"Mariam Haddad","email":"finance@falcon.example"},"intermediaries":[]}'
```

A participant's `end_user_status` says what is still `missing`, by name: in production the operator verifies no claim before that is
empty (in the sandbox nothing waits for it). The items and a complete example are in the reference (`EndUser`).

When something of it changes, say so with the same call. The operator then checks it again, as it does every year (`check_due`); the
participant sends and receives meanwhile. `GET /v1/participants/{id}/end-user` is the whole record with the last 100 entries of its
history: each version, and what the operator compared it with. It is kept sealed.

## Webhooks

`PUT /v1/webhook` sets a public `https` URL and returns a signing secret, shown once. Every event of a
document (`document.updated`: a change of state, a `note`, or `delayed`) and every received document that passed validation
(`document.received`) is then posted to it; the reference
describes each payload under `webhooks`. `POST /v1/webhook/test` sends a test event now;
`GET /v1/webhook/deliveries` shows what was sent, failed or is waiting, to find what your endpoint missed.

Each delivery is signed:

```
X-ASP-Signature: t=<unix seconds>,v1=<hex HMAC-SHA256(secret, "<t>.<raw body>")>
```

Verify the HMAC over the exact bytes received, compare in constant time, and reject a `t` more than 5 minutes
from your clock (the replay window). In Python:

```python
import hmac, hashlib, time

def verify(secret: str, header: str, raw_body: bytes, window: int = 300) -> bool:
    parts = dict(p.split("=", 1) for p in header.split(",") if "=" in p)
    t, sig = parts.get("t"), parts.get("v1")
    if not t or not sig or not t.isdigit() or abs(time.time() - int(t)) > window:
        return False
    expected = hmac.new(secret.encode(), f"{t}.".encode() + raw_body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, sig)
```

In Node.js:

```js
const crypto = require("node:crypto");
function verify(secret, header, rawBody, windowSecs = 300) {
  const parts = Object.fromEntries(header.split(",").map((p) => p.split("=", 2)));
  const t = Number(parts.t);
  if (!parts.v1 || !Number.isInteger(t) || Math.abs(Date.now() / 1000 - t) > windowSecs) return false;
  const expected = crypto.createHmac("sha256", secret).update(`${t}.`).update(rawBody).digest();
  const given = Buffer.from(parts.v1, "hex");
  return given.length === expected.length && crypto.timingSafeEqual(given, expected);
}
```

(The service's own check is `fiscenvo_asp::crypto::verify_webhook`.) A delivery looks like:

```http
POST /hooks/asp HTTP/1.1
Content-Type: application/json
X-ASP-Event: document.updated
X-ASP-Delivery: 9a0b…
X-ASP-Signature: t=1765879200,v1=5d41…
traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-…-01

{"id":"9a0b…","type":"document.updated","created_at":"2026-12-16T10:00:03Z",
 "data":{"id":"0d8c…","event":"fta_accepted","state":"sent","fta_state":"accepted","status":"accepted","detail":"MLS AP","failure":null}}
```

Answer `2xx` within 15 seconds; anything else is retried with backoff (30 seconds doubling to 6 hours, up to 15
attempts: about a day and a half); a `Retry-After` (seconds or a date) with `429` or `503` is respected, up to an hour. When
your endpoint answers again after an outage, the waiting deliveries follow, a few at first and more with each success. Deliveries may arrive out of order and, rarely, twice: use `X-ASP-Delivery` (the body's `id`) to drop
repeats, and `GET /v1/documents/{id}` for the current state.

## Archive and usage

`GET /v1/archive/export?from=&to=` streams every document of a range as NDJSON, one line per document with the
UBL, the Tax Data Document, both receipts (base64), every event and where it went before: your own copy of the archive
the service keeps for at least `RETENTION_YEARS`. A range is at most 366 days. A transfer that fails, for example because the
service is restarted, has not brought all of it: export again. To be sure of a whole one (not every web server in front passes a break
on), count: an hour after a range is over its export has as many lines as the four figures under `total` in `GET /v1/usage` (`documents:read`) for
the same range add up to, before the export and after it. (Where the two differ, a document went in between that is not kept any longer,
as a refused submission after 30 days, or one was late: do both again.) `GET /v1/usage` counts documents sent, refused and received per
day, week or month.

## Errors and limits

Errors are JSON, `{"error": "<code>", "message": "<text>"}`, malformed bodies and query strings included; the
reference lists the codes and which answer can carry which. (Only `408` and `503` of a service that is overloaded are plain text, with
`Retry-After`.) Every answer has an `X-Request-Id` (and a W3C
`traceparent`; send your own to join our trace): quote it when you report a problem. Each key has a rate limit per
minute across every replica, each company a limit of requests in progress, each document one of retries, and bodies a
size limit; the reference's "Limits" gives the settings and their defaults.

## Not this API

Other access points reach the service over Peppol AS4 (at `/as4`; eDelivery partners at `/edelivery/as4`) and look up
our participants in our SMP; those listeners speak their protocols, not this API ([ARCHITECTURE.md](ARCHITECTURE.md),
[CONFIGURATION.md](CONFIGURATION.md)). Health, readiness and metrics are on an internal listener
([OPERATIONS.md](OPERATIONS.md)); the client API answers `GET /healthz` too, for load balancers.

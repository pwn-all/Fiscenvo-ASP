# Invoices and credit notes as JSON

Software that cannot write UBL can send our JSON document instead. We check it, calculate the line amounts, the VAT
breakdown and the totals, write the UBL 2.1 document of the specification that it names, and submit that UBL exactly
as if you had sent it: the same validation, idempotency, duplicate checks, archive, Peppol sending and reports to the
tax authority, with the same statuses and errors. The UBL is the tax record; the JSON is not kept.

`specification` says what the document is:

| `specification` | For | What is its own |
| --------------- | --- | --------------- |
| `pint-ae`, or left out | The UAE | [PINT AE](#pint-ae) |
| `bis-billing-3` | Peppol BIS Billing 3.0, the usual one between European companies; also self-billed | [EN 16931](#en-16931) |
| `xrechnung` | Germany, above all its public buyers | EN 16931, and [XRechnung](#xrechnung) |
| `nlcius` | The Netherlands (SI-UBL 2.0) | EN 16931, and [NLCIUS](#nlcius) |

The last three are uses of one European standard, EN 16931, and have the same fields. What every specification shares
comes first here: [the steps](#step-by-step), [the format](#rules-of-the-format),
[the totals](#how-the-totals-are-calculated) and [the errors](#errors). Then comes what is their own, then
[examples](#examples), and at the end [every field](#fields). The service has to exchange the specification and your
participant has to be registered for it ([CONFIGURATION.md](CONFIGURATION.md#country)). The other specifications (the PINT
ones of the EU, Singapore, Malaysia, Oman, Australia and New Zealand, and Japan) are submitted as UBL.

Endpoints (reference in [API.md](API.md)):

| Call | What it does |
| ---- | ------------ |
| `POST /v1/validate` with `Content-Type: application/json` | Checks the JSON and the UBL written from it. Answers with the UBL and our totals. Stores nothing. |
| `POST /v1/documents` with `Content-Type: application/json` | Submits it. The answer is the usual document answer. |
| `GET /v1/documents/{id}/xml` | The UBL we wrote (the tax record). |
| `GET /v1/schemas/document` | The JSON Schema of the document (also [json-document.schema.json](json-document.schema.json)). |

## Step by step

1. Build the document from your invoice: the parties, the lines, the VAT category of each line. You do not
   need to send any total: we calculate them. Start from one of the [examples](#examples).
2. Send it to `POST /v1/validate` while you develop. `valid: true` means the document itself would be accepted;
   whether the issuer is your participant, the receiver can be reached and the number is still free is checked at
   submission. The answer shows the UBL we wrote (`ubl`) and our totals (`totals`): compare them with your own figures.
3. Submit it to `POST /v1/documents` with an `Idempotency-Key` (your own system's id of the document is a good one).
   Retry a timeout, a `408` or a `503` with the same key and the same body.
4. Follow it exactly like an XML submission: `GET /v1/documents/{id}`, webhooks ([CONNECTING.md](CONNECTING.md)).
   With a sandbox key (`fasp_test_…`, [SANDBOX.md](SANDBOX.md)) the UBL goes to the simulated network, as an XML
   submission does.
5. If your software keeps its own totals, send them in `totals` (and `net_amount` on lines). Each one must equal
   ours; otherwise you get `422` with the expected value, and nothing is stored.

## Rules of the format

* **Strict.** Unknown fields are refused (a misspelt `isue_date` is an error, not a silently missing date), and so
  are duplicate keys, wrong types and empty or blank strings. Leave out a field you do not have; `null` is the same
  as leaving out a single value. A field that only PINT AE or only EN 16931 has ([Fields](#fields) says which) is
  refused in a document of the other, with the name of the one to use instead: `trn` and `vat_id`, for example.
* **Text** is trimmed, at most 4000 characters, without control characters (tab and line breaks are allowed).
* **Decimals** are JSON strings (`"1050.50"`) or JSON numbers (`1050.50`), in plain notation: no exponent, no
  thousands separators, no decimal comma. We read them from their text, never through a binary floating point
  number, so `0.1` stays `0.1` and a long number is either exact or refused. Amounts (`amount`, `base_amount`,
  `paid_amount`, `rounding_amount`, `net_amount`, totals) have at most 2 decimal places, in every currency:
  EN 16931 and PINT AE 1.0.4 accept no more, so a document in a currency with 3 minor digits (BHD, KWD, OMR) is
  written in 2. Quantities, prices, percentages and rates have at most 10. At most 28 significant digits.
* **Dates** are `YYYY-MM-DD`; `issue_time` is `HH:MM:SS` with an optional zone (`+04:00`).
* **Codes** are those of the specification: ISO 4217 currencies, ISO 3166 countries, UN/ECE units (`C62`, `H87`,
  `HUR`, `KGM`, …), UNCL 4461 payment means, UNCL 5189 / 7161 allowance and charge reasons.
* **Arrays** may be left out (empty). `lines` needs at least one line.
* **Self-billing** (`self_billing`): the buyer issues the document, so the buyer's endpoint must be a participant of
  your account. PINT AE and BIS Billing 3.0 have it.
* **Size.** The body is limited to `MAX_DOCUMENT_BYTES` (20 MiB by default), and so is the UBL we write from it
  (`413 payload_too_large` otherwise). The UBL takes about 1.5 KiB per line. A document holds at most 250 000
  values (objects, arrays and array elements; `json-schema` otherwise): far more than the lines its UBL can hold.

## How the totals are calculated

You can reproduce every figure. All arithmetic is exact decimal arithmetic. "Round" means to 2 decimals. Where a half
goes is the one difference between the specifications: in PINT AE up (towards +∞, as its checks do: 0.005 → 0.01,
−0.005 → 0.00); in EN 16931 away from zero (−0.005 → −0.01), so that a negative invoice takes back exactly what the
invoice asked for (BIS Billing 3.0, 5.6.2).

**Lines** (PINT AE 4.1.3; BIS Billing 3.0, 10.2):

1. Base quantity: `base_quantity`, 1 when left out. Gross price: `gross_price`, the price when left out. The price
   discount (IBT-147) is gross price − price; it must not be negative.
2. Line base = round(`quantity` × `price` ÷ `base_quantity`).
3. Each line allowance or charge: its `amount`, or round(`base_amount` × `percent` ÷ 100) when you give those (an
   `amount` given with them must equal that).
4. Line net amount (IBT-131) = line base + line charges − line allowances.

**Document allowances and charges**: each amount as in step 3.

**VAT breakdown** (IBG-23): one group per VAT category, and per rate for the categories with a rate of their own (`S`;
`N` in PINT AE; `L` and `M` in EN 16931): `5` and `5.00` are the same rate. For each group:

* Taxable amount (IBT-116) = the net amounts of its lines + its document charges − its document allowances.
* VAT (IBT-117): for `S`, `L` and `M`, round(|taxable amount| × rate ÷ 100), with the taxable amount's sign; 0 for
  every other category.

**Totals** (PINT AE 4.1.1; BIS Billing 3.0, 10.1):

| Total | Calculation |
| ----- | ----------- |
| `line_total` (IBT-106) | sum of the line net amounts |
| `allowance_total` (IBT-107) | sum of the document allowances |
| `charge_total` (IBT-108) | sum of the document charges |
| `total_without_vat` (IBT-109) | line total − allowance total + charge total |
| `vat_total` (IBT-110) | sum of the groups' VAT |
| `total_with_vat` (IBT-112) | total without VAT + VAT total |
| `amount_due` (IBT-115) | total with VAT − `paid_amount` + `rounding_amount` |

VAT is calculated per group, not per line: 100 lines of 0.10 at 5 % have VAT 0.50 (5 % of 10.00), not 1.00.

## Errors

A JSON document that cannot become UBL is refused with `422` and **nothing is stored** (the number and the
`Idempotency-Key` stay free):

```json
{"error": "invalid_document", "message": "the JSON document is not valid (1 error); nothing was stored",
 "errors": [{"rule": "json-total", "severity": "fatal", "path": "totals.amount_due",
             "message": "totals.amount_due is 1050.01, but it is 1050.00", "expected": "1050.00"}]}
```

A document whose UBL the rules of its specification refuse is stored as rejected, exactly as the same UBL sent as XML
(`422`, `status` `rejected`, kept 30 days); each error names the field:

```json
{"id": "…", "status": "rejected", "state": "rejected", "pint_version": null,
 "errors": [{"rule": "BR-CL-23", "severity": "fatal", "path": "lines[2].unit_code",
             "message": "[BR-CL-23]-Unit code MUST be coded according to the UN/ECE Recommendation 20 with Rec 21 extension"}], …}
```

`message` is the publisher's text; for PINT AE it is ours: what is wrong and what to write instead, with the UBL element that
we write for your field and the number of its business term, which most [fields](#fields) have too. There `link` is the
official page of the rule.

`path` names the field the rule is about: the first element of an array that raises it (`lines[21].unit_code`), or the
object when the fix is to add something to it (`seller.address`) or the rule is about several of its fields at once
(`payment_means[0]`: `message` says which). `[*]` means some element we could not single out: two that do not go together, or
a document over 512 KiB, which is not searched (on a large document the search may stop early, and where the operator has a
validation service of its own there is none for EN 16931). There is no `path` when the rule concerns no field of the JSON, or
could be about several and nothing told which.
`POST /v1/validate` answers `200` with the same `errors`, `valid: false`, and the UBL when there is one. `warnings` in both
answers refuse nothing ([API.md](API.md#what-is-wrong-and-what-will-be)).

| `rule` | Meaning | Fix |
| ------ | ------- | --- |
| `json-syntax` | Not JSON, or something after it. | Send one JSON object. |
| `json-schema` | Unknown, missing or duplicate field, one of another specification, wrong type, blank text, a decimal with an exponent, a comma or too many decimals, a date that does not exist, a field that does not go with another (`percent` without `base_amount`, both `uri` and `content` on an attachment), something that the specification requires, more than 250 000 values in the document. | See the [fields](#fields); the message names the specification's rule where there is one. |
| `json-value` | A value of the right form but impossible: `base_quantity` or `exchange_rate` 0, a negative price, a `gross_price` below the price, an endpoint without its scheme, `self_billing` where the specification has none, a `type_code` of self-billing without it, a `vat_accounting.vat_total` that is negative where the document's VAT is positive or the reverse, in EN 16931 a line `id` that another line has, amounts too large to calculate with. | Correct the value. |
| `json-total` | A figure you stated differs from ours. `expected` is ours. | Use our value, or fix your calculation (see above). |
| `asp-specification` | This service does not exchange the `specification`. | One of those that the message names, or UBL. |
| `asp-uae-issuer`, `asp-issuer`, `asp-sk-specification` | The issuer's country has a specification of its own, or a sale within Slovakia is not in BIS Billing 3.0. | `specification`. |
| `asp-ibt-034`, `asp-ibt-049` | The sender's or the receiver's address cannot be one: PINT AE wants a UAE `0235:` sender, and a `0235:` receiver, one of the MoF's predefined endpoints (`0235:9900000097`/`98`/`99`) or a receiver abroad (none for a self-billed document); the others a scheme of the Peppol list. | `seller.endpoint`, `buyer.endpoint`. |

Rules of PINT AE:

| `rule` | Meaning | Fix |
| ------ | ------- | --- |
| `ibr-132-ae` | A TRN is not 15 digits starting with 1 and ending with 03. | `seller.trn`, `buyer.trn`, … |
| `ibr-128-ae` | An address in the UAE without an emirate code. | `subdivision`: `AUH`, `DXB`, `SHJ`, `UAQ`, `FUJ`, `AJM` or `RAK`. |
| `ibr-143-ae`, `ibr-144-ae` | The seller's or buyer's address lacks street, city or emirate. | Complete `seller.address` / `buyer.address`. |
| `ibr-125-ae` | An item without a description. | `lines[].item.description`. |
| `ibr-167-ae` | An exempt line without an exemption reason code. | `lines[].vat.exemption_reason_code`. |
| `ibr-190-ae` | A standard-rated line or allowance not at 5 %. | `vat.rate` 5. |
| `ibr-184-ae`, `ibr-188-ae` | Goods without an HS classification. | `lines[].item.classifications` with `list_id` `HS`. |
| `ibr-166-ae`, `ibr-174-ae` | Reverse charge without the nature code or the GTIN. | `item.nature_code`, `item.standard_id`. |
| `ibr-cl-*` | A code not in its code list (currency, country, unit, payment means, reason). | The field `path` names. |

Rules of EN 16931 (`BR-…`) and of Peppol, Germany and the Netherlands (`PEPPOL-…`, `BR-DE-…`, `BR-NL-…`). The message is
the rule's own text:

| `rule` | Meaning | Fix |
| ------ | ------- | --- |
| `PEPPOL-EN16931-R003` | Neither the buyer's reference nor its order. | `buyer_reference` or `order_reference`. |
| `BR-S-02` and its like (`BR-Z-02`, `BR-E-02`, `BR-IC-02`, …) | VAT, or a reason for none, without the number that the category needs. | `seller.vat_id`, `buyer.vat_id`. |
| `BR-CO-09` | A VAT identifier without its country prefix. | `DE123456788`, not `123456788`. |
| `BR-IC-12` | An intra-community supply without the country it goes to. | `delivery.address`. |
| `BR-S-05` and its like | A rate that the category does not have. | `vat.rate`. |
| `PEPPOL-COMMON-R0…` | The check digit or form of an identifier is wrong (GLN, Belgian, Danish, Norwegian, … numbers). | The field `path` names. |
| `BR-CL-*`, `PEPPOL-EN16931-CL0…` | A code not in its code list. | The field `path` names. |
| `DE-R-…`, `DK-R-…`, `GR-R-…`, `IS-R-…`, `IT-R-…`, `NL-R-…`, `NO-R-…`, `SE-R-…` | BIS Billing 3.0 for a seller of that country, some only for a sale at home. | As the message says. |

`403` when the issuer's endpoint is not a registered participant of your account, `413` when the body or its UBL
is too large, `415` for another `Content-Type`: as for XML ([API.md](API.md)).

## PINT AE

### Document types

| `kind` | `self_billing` | `out_of_scope` | UBL type code |
| ------ | -------------- | -------------- | ------------- |
| `invoice` | | | 380 tax invoice |
| `invoice` | `true` | | 389 self-billed invoice (PINT AE Self-Billing; the buyer issues it) |
| `invoice` | | `true` | 480 commercial invoice out of scope of VAT |
| `credit_note` | | | 381 tax credit note |
| `credit_note` | `true` | | 261 self-billed credit note |
| `credit_note` | | `true` | 81 credit note out of scope of VAT |

A credit note needs `credit_note_reasons` (BTAE-03: `DL8.61.1.A` … `DL8.61.1.E`, or `VD` volume discount) and
`preceding_invoices`, except for a volume discount, which has none (PINT AE ibr-055-ae), and has no `due_date`. A
self-billed credit note (261) needs neither.

**The UUID** (BTAE-07) is optional. Without one we derive it from the issuer's endpoint, the kind and the number,
so a retry of the same invoice gets the same UUID and is caught as a duplicate even without an `Idempotency-Key`.

`transaction_type` lists the special transaction types (BTAE-02) that apply; each needs something more:

| Value | Needs |
| ----- | ----- |
| `free_trade_zone` | `beneficiary_id` (BTAE-01) |
| `deemed_supply` | the buyer endpoint `0235:9900000097` (PINT AE 1.5.3) |
| `margin_scheme` | every VAT category `N`, and so no `allowances` or `charges` of the document, which cannot have it: put them into the prices |
| `summary_invoice` | `billing_period` |
| `continuous_supply` | – |
| `disclosed_agent_billing` | `principal_id` (BTAE-14), a TRN other than the seller's |
| `ecommerce` | `delivery.address` with street, city and emirate |
| `exports` | `delivery.address` in the UAE or complete; buyer endpoint `0235:9900000099` when the buyer has no Peppol address |

### VAT categories

| `vat.category` | Meaning | `vat.rate` | Also needed |
| -------------- | ------- | ---------- | ----------- |
| `S` | Standard rate | `5` | – |
| `Z` | Zero rated | `0` (filled in when left out) | – |
| `E` | Exempt | none on a line; `0` on a document allowance or charge (filled in) | `exemption_reason_code` (and `exemption_reason`) |
| `O` | Outside the scope of VAT | none | – |
| `AE` | Reverse charge | the rate (`5`); a document allowance or charge: `0` under PINT AE 1.0.4, above 0 under 1.0.5 | `item.nature_code`, `item.standard_id` (scheme `0160`), the buyer's `trn` |
| `N` | Standard rate additional VAT (profit margin scheme) | the rate (`5`) | `transaction_type` `margin_scheme`; not on document allowances or charges |

A document out of scope of VAT (480, 81) has only `E` and `O`. A tax invoice or tax credit note needs at least
one line in another category than `E` and `O`.

### Amounts in AED

**Each line in AED** (BTAE-08 and BTAE-10, required by PINT AE for every line, in AED also for an invoice in
another currency): the line's VAT = round(|net amount| × rate ÷ 100) with its sign for `S` (0 for the other
categories, none for `E`); then BTAE-08 = round(line VAT × rate to AED) and BTAE-10 = round((net amount + line VAT)
× rate to AED). These figures are information for the FTA; they are not added up.

**Another currency than AED**: `exchange_rate` (BTAE-04) is AED per unit of the currency (at most 6 decimals). We
add the tax currency AED, the exchange rate, `vat_total_aed` (IBT-111) = round(VAT total × rate) and
`total_with_vat_aed` (BTAE-20) = round(total with VAT × rate).

### Versions

The UBL we write is checked against every PINT AE version this service accepts (`PINT_AE_VERSIONS`, current
first) and recorded with the first it satisfies, exactly as an XML submission (`pint_version` in the answer).
Nothing in the JSON names a version: what differs between 1.0.5 and 1.0.4 is in your data (the rate of a reverse
charge allowance or charge, more than one credit note reason, the service accounting code that 1.0.4 requires for
services, zero-rated lines on out-of-scope documents).

**A half cent and PINT AE 1.0.4.** The official checks of PINT AE 1.0.4 calculate a line net amount and a
percentage allowance or charge in binary floating point, so at an exact half cent they can round down where exact
arithmetic rounds up (for example 25 × 1881.5954 = 47039.885: exact 47039.89, PINT AE 1.0.4 47039.88). PINT AE
1.0.5 calculates exactly and accepts a difference of 0.02. So that receivers on either version accept the
document, we then write the 1.0.4 value, which is one cent lower. If you state your own figures (`net_amount`,
`amount` or `totals`) with exact rounding, we write yours instead.

## EN 16931

BIS Billing 3.0, XRechnung and NLCIUS. The UBL we write is checked against the official rules in force on the day, as an
XML submission is; `pint_version` stays `null`.

### Document types

| `kind` | `self_billing` | Type code (BT-3) |
| ------ | -------------- | ---------------- |
| `invoice` | | 380 commercial invoice |
| `credit_note` | | 381 credit note |
| `invoice` | `true` | 389 self-billed invoice (BIS Billing 3.0) |
| `credit_note` | `true` | 261 self-billed credit note (BIS Billing 3.0) |

`type_code` says more where the specification has a code for it: 386 for a prepayment invoice, 393 for a factored one,
396 for a factored credit note, and so on. 326 (partial invoice) and 384 (corrected invoice) are for sales within Germany
in BIS Billing 3.0, 384 also within Slovakia. XRechnung has 326, 380, 381, 384, 875, 876 and 877, a Dutch seller in
NLCIUS 380, 381 and 384.

The codes of a document that the buyer issues instead of the seller (389, 261, and 471, 473, 500, 501, 502 and 527) go with
`self_billing` only, so that it is sent in the buyer's name. XRechnung and NLCIUS know the code 389, but have no self-billed
document of their own on Peppol: send it in BIS Billing 3.0.

A document may take back another one in two ways: a credit note with positive amounts, or an invoice with negative
quantities (prices are never negative). `preceding_invoices` names what it corrects.

### VAT categories

| `vat.category` | Meaning | `vat.rate` | Also needed |
| -------------- | ------- | ---------- | ----------- |
| `S` | Any rate above 0, also a reduced one | the rate, such as `21` or `5.5` | `seller.vat_id` |
| `Z` | Zero rated | 0 | `seller.vat_id` |
| `E` | Exempt | 0 | `exemption_reason_code` (VATEX, such as `VATEX-EU-132-1I`) or `exemption_reason`; `seller.vat_id` |
| `AE` | Reverse charge | 0 | `seller.vat_id`, and `buyer.vat_id` or `buyer.legal_registration` |
| `K` | Intra-community supply | 0 | both `vat_id`, `delivery.date` or a `billing_period` (a `tax_point_date_code` is no date), and `delivery.address` |
| `G` | Export outside the EU | 0 | `seller.vat_id` |
| `O` | Outside the scope of VAT | none | nothing else than `O` in the document, and neither party's `vat_id` |
| `L`, `M` | IGIC (Canary Islands), IPSI (Ceuta and Melilla) | the rate | `seller.vat_id` |

A rate of 0 is filled in when you leave it out. Instead of its `vat_id` a seller may have a `tax_registration_id` (not
for `K` and `G`) or a `tax_representative`; it then needs its `legal_registration` or one of `identifiers` too
(BR-CO-26).

**Why there is no VAT** stands once for each category, in the VAT breakdown. Give the reason with any of its lines,
allowances or charges: `exemption_reason_code`, `exemption_reason`, or both. Two different reasons in one category do not
fit into one invoice and are refused. Two are one when they have the code or the words in common and differ in nothing: the
breakdown then has all that either of them says. For `AE`, `K`, `G` and `O` you may leave it out: we then write the
category's own (`VATEX-EU-AE`, `VATEX-EU-IC`, `VATEX-EU-G`, `VATEX-EU-O`; in NLCIUS, which advises against codes, its words).
No other category takes these four codes, and each of the four takes beside its own only what a country has for it:
`VATEX-FR-AE` for `AE`; `VATEX-ES-IVA25` for `K`; `VATEX-ES-IVA21`, `VATEX-ES-IVA22`, `VATEX-ES-IGIC11`, `VATEX-ES-IGIC12`
and `VATEX-ES-IPSI8` for `G`; `VATEX-ES-N1` and `VATEX-ES-N2` for `O` (Spain's are new in the code list of BIS Billing 3.0
that is in force from 22 February 2027). If your law wants certain words on the invoice, such as "Steuerschuldnerschaft des
Leistungsempfängers", give them.

### Parties

| Field | What | Examples |
| ----- | ---- | -------- |
| `endpoint` | The Peppol address (BT-34, BT-49), with a [scheme](https://docs.peppol.eu/edelivery/codelists/) of the Peppol list. | `0208:0123456749`, `9930:DE123456788`, `0088:4006381333931` |
| `vat_id` | The VAT identifier with its country prefix (BT-31, BT-48). | `BE0123456749`, `NO991825827MVA` |
| `tax_registration_id` | The seller's other tax number (BT-32), or what its country wants there. | a Steuernummer `29/815/08152`; `Foretaksregisteret` in Norway, `Godkänd för F-skatt` in Sweden |
| `legal_registration` | The number in the commercial register (BT-30, BT-47) and its `scheme`. | `0106` KvK, `0190` OIN, `0184` CVR, `0208` KBO/BCE, `0192` Norway, `0007` Sweden |
| `legal_form` | Anything else that the law wants from the seller (BT-33). | `Amtsgericht Hamburg, HRB 12345` |

### Order, payment and VAT in another currency

* The buyer's reference or its order: `buyer_reference` or `order_reference` is required.
* `payment_means`: 30 or 58 (credit transfer) with `account`, 48 (card) with `card`, 59 (direct debit) with `mandate`,
  and `creditor_id` where the bank has given you one. Several entries offer several accounts for one way to pay: the same
  `code`, and the same `payment_id`. An identifier of the seller or the payee with the `scheme` `SEPA` is a `creditor_id`
  too: leave out the mandate's then, or give the same, as an invoice has one.
* UBL has the due date of a credit note with its payment: `due_date` needs `payment_means` there.
* An invoice in another currency than that of the seller's VAT return names the VAT total in both (BT-6, BT-111):
  `vat_accounting: { "currency": "NOK", "vat_total": "2510.42" }`. EN 16931 has no exchange rate, unlike PINT AE, so the
  amount is yours, at the rate that your law prescribes; only its currency and its sign are checked.
* An entry of `attachments` with neither `uri` nor `content` refers to a document that the buyer has. A Greek seller
  gives its MARK number so: `{ "id": "400001234567890", "description": "##M.AR.K##" }`.

### XRechnung

What the German rules want beyond EN 16931 is checked first, because their own messages are in German. All of it is said
at once, at the field:

| Field | Rule |
| ----- | ---- |
| `buyer_reference` | Always. For a public buyer it is the Leitweg-ID that it has given you, such as `04011000-12345-03` (BR-DE-15). |
| `seller.contact` | With `name`, `telephone` and `email` (BR-DE-2, 5, 6, 7). |
| `seller.vat_id` | Or `seller.tax_registration_id`, or a `tax_representative`, unless everything is `O` (BR-DE-16). |
| `seller.address`, `buyer.address`, `delivery.address` | With `city` and `postal_code` (BR-DE-3, 4, 8 to 11). |
| `payment_means` | Always (BR-DE-1), and each with the group of its code only: 30 and 58 `account`; 48, 54 and 55 `card`; 59 `mandate` with `payer_account` and `creditor_id`, which may be an identifier of the seller or the payee instead (BR-DE-23 to 25, 30, 31). |
| `payment_terms` | A cash discount on a line of its own, `#SKONTO#TAGE=14#PROZENT=2.00#`, or with the part of the amount that it is for, `#SKONTO#TAGE=14#PROZENT=2.00#BASISBETRAG=357.93#` (BR-DE-18). |
| `attachments` | Each `filename` once (BR-DE-22); an absolute `uri` (BR-TMP-2). |

### NLCIUS

What the Dutch rules want from a seller in the Netherlands (their messages are in English):

| Field | Rule |
| ----- | ---- |
| `seller.legal_registration` | The KvK number (`scheme` `0106`) or the OIN (`0190`); a Dutch buyer's too (BR-NL-1, 10). |
| `seller.address` | With `street`, `city` and `postal_code`; a Dutch buyer's too (BR-NL-3, 4). |
| `payment_means` | When there is something to pay, with code 30, 48, 49, 57, 58 or 59 (BR-NL-11, 12). |
| `order_reference` | With any `lines[].order_line_reference` (BR-NL-13). |
| `preceding_invoices` | With `type_code` 384 (BR-NL-9). |

They advise against some fields, which are accepted all the same, each with a warning that names it: `vat_accounting`,
`tax_point_date`, `tax_point_date_code`, `line` and `subdivision` of an address, the reason codes of allowances, charges and
exemptions, and a few more.

## Examples

### A standard tax invoice

PINT AE. One line of 4 hours at 250.00 AED, 5 % VAT; the totals are stated, so we check them. Its UBL is
[standard-invoice.xml](../crates/asp/tests/json/standard-invoice.xml).

```json
{
  "kind": "invoice",
  "number": "INV-2026-0001",
  "uuid": "6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d",
  "issue_date": "2026-12-15",
  "issue_time": "10:30:00+04:00",
  "due_date": "2027-01-14",
  "currency": "AED",
  "buyer_reference": "PO-7781",
  "seller": {
    "name": "Falcon Trading L.L.C",
    "trade_name": "Falcon Trading",
    "endpoint": "0235:1001234567",
    "trn": "100123456700003",
    "legal_registration": { "id": "1234567", "type": "TL", "authority": "Dubai Department of Economy and Tourism" },
    "address": {
      "street": "Sheikh Zayed Road",
      "city": "Dubai",
      "subdivision": "DXB",
      "line": "Tower 1, Office 1203",
      "country": "AE"
    },
    "contact": { "telephone": "+97143001234", "email": "billing@falcon.example" }
  },
  "buyer": {
    "name": "Oasis Retail LLC",
    "trade_name": "Oasis Retail",
    "endpoint": "0235:1007654321",
    "trn": "100765432100003",
    "legal_registration": { "id": "CN-998877", "type": "TL", "authority": "Abu Dhabi DED" },
    "address": { "street": "Corniche Road", "city": "Abu Dhabi", "subdivision": "AUH", "country": "AE" }
  },
  "payment_means": [{ "code": "30", "account": { "id": "AE070331234567890123456" } }],
  "lines": [
    {
      "quantity": 4,
      "unit_code": "HUR",
      "price": "250",
      "item": {
        "name": "Installation service",
        "description": "Installation service",
        "type": "S",
        "service_accounting_code": "998313"
      },
      "vat": { "category": "S", "rate": 5 }
    }
  ],
  "totals": { "total_without_vat": "1000.00", "vat_total": "50.00", "amount_due": "1050.00" }
}
```

Totals: line total 1000.00, VAT 50.00 (5 % of 1000.00), total with VAT and amount due 1050.00.

### A tax credit note

PINT AE. It credits invoice INV-2026-0001 in full (reason `DL8.61.1.E`). UBL:
[credit-note.xml](../crates/asp/tests/json/credit-note.xml).

```json
{
  "kind": "credit_note",
  "number": "CN-2026-0001",
  "uuid": "0c8e5a2b-7d41-4f6e-9a3b-5e2d1c0b9a87",
  "issue_date": "2026-12-15",
  "issue_time": "10:30:00+04:00",
  "currency": "AED",
  "buyer_reference": "PO-7781",
  "credit_note_reasons": ["DL8.61.1.E"],
  "preceding_invoices": [{ "number": "INV-2026-0001", "issue_date": "2026-12-15" }],
  "seller": {
    "name": "Falcon Trading L.L.C",
    "trade_name": "Falcon Trading",
    "endpoint": "0235:1001234567",
    "trn": "100123456700003",
    "legal_registration": { "id": "1234567", "type": "TL", "authority": "Dubai Department of Economy and Tourism" },
    "address": { "street": "Sheikh Zayed Road", "city": "Dubai", "subdivision": "DXB", "country": "AE" }
  },
  "buyer": {
    "name": "Oasis Retail LLC",
    "endpoint": "0235:1007654321",
    "trn": "100765432100003",
    "legal_registration": { "id": "CN-998877", "type": "TL", "authority": "Abu Dhabi DED" },
    "address": { "street": "Corniche Road", "city": "Abu Dhabi", "subdivision": "AUH", "country": "AE" }
  },
  "payment_means": [{ "code": "30", "account": { "id": "AE070331234567890123456" } }],
  "lines": [
    {
      "quantity": "4",
      "unit_code": "HUR",
      "price": "250",
      "item": {
        "name": "Installation service",
        "description": "Installation service (credited)",
        "type": "S",
        "service_accounting_code": "998313"
      },
      "vat": { "category": "S", "rate": "5" }
    }
  ]
}
```

### An invoice in US dollars with allowances and charges

PINT AE. Three lines (a discounted pump with a line allowance, commissioning with a 10 % weekend charge, zero-rated
export paperwork), a 2.5 % volume discount and a freight charge on the document. UBL:
[foreign-currency.xml](../crates/asp/tests/json/foreign-currency.xml).

```json
{
  "kind": "invoice",
  "number": "INV-2026-0042",
  "uuid": "3e9b1f7a-2c4d-4e6f-8a1b-5c7d9e0f2a3b",
  "issue_date": "2026-12-15",
  "due_date": "2027-01-14",
  "currency": "USD",
  "exchange_rate": "3.6725",
  "order_reference": "PO-5521",
  "seller": {
    "name": "Falcon Trading L.L.C",
    "endpoint": "0235:1001234567",
    "trn": "100123456700003",
    "legal_registration": { "id": "1234567", "type": "TL", "authority": "Dubai Department of Economy and Tourism" },
    "address": { "street": "Sheikh Zayed Road", "city": "Dubai", "subdivision": "DXB", "country": "AE" }
  },
  "buyer": {
    "name": "Oasis Retail LLC",
    "endpoint": "0235:1007654321",
    "trn": "100765432100003",
    "legal_registration": { "id": "CN-998877", "type": "TL", "authority": "Abu Dhabi DED" },
    "address": { "street": "Corniche Road", "city": "Abu Dhabi", "subdivision": "AUH", "country": "AE" }
  },
  "payment_means": [{ "code": "30", "account": { "id": "AE070331234567890123456", "name": "Falcon Trading" } }],
  "payment_terms": "30 days net",
  "allowances": [
    { "base_amount": "1520.00", "percent": "2.5", "reason": "Volume discount", "reason_code": "95", "vat": { "category": "S", "rate": "5" } }
  ],
  "charges": [
    { "amount": "45.00", "reason": "Freight", "reason_code": "FC", "vat": { "category": "S", "rate": "5" } }
  ],
  "lines": [
    {
      "quantity": "12",
      "unit_code": "H87",
      "price": "95.50",
      "gross_price": "100.00",
      "allowances": [{ "amount": "26.00", "reason": "Damaged packaging", "reason_code": "95" }],
      "item": {
        "name": "Hydraulic pump",
        "description": "Hydraulic pump, 2 kW",
        "type": "G",
        "sellers_id": "HP-2K",
        "classifications": [{ "code": "841360", "list_id": "HS" }],
        "origin_country": "DE"
      },
      "vat": { "category": "S", "rate": "5" }
    },
    {
      "quantity": "3.5",
      "unit_code": "HUR",
      "price": "120",
      "charges": [{ "base_amount": "420.00", "percent": "10", "reason": "Weekend work", "reason_code": "AAV" }],
      "item": { "name": "Commissioning", "description": "On-site commissioning", "type": "S", "service_accounting_code": "998313" },
      "vat": { "category": "S", "rate": "5" }
    },
    {
      "quantity": "1",
      "unit_code": "C62",
      "price": "250",
      "item": { "name": "Export documentation", "description": "Certificate of origin", "type": "S", "service_accounting_code": "998599" },
      "vat": { "category": "Z" }
    }
  ]
}
```

The calculation:

| | |
| - | - |
| Line 1 | 12 × 95.50 = 1146.00 − allowance 26.00 = **1120.00** (`S` 5 %) |
| Line 2 | 3.5 × 120 = 420.00 + charge round(420.00 × 10 ÷ 100) = 42.00 → **462.00** (`S` 5 %) |
| Line 3 | 1 × 250 = **250.00** (`Z`) |
| Line total | 1832.00 |
| Allowance | round(1520.00 × 2.5 ÷ 100) = 38.00 (`S`) |
| Charge | 45.00 (`S`) |
| VAT group `S` 5 % | taxable 1120.00 + 462.00 − 38.00 + 45.00 = 1589.00; VAT round(1589.00 × 5 ÷ 100) = 79.45 |
| VAT group `Z` | taxable 250.00; VAT 0.00 |
| Total without VAT | 1832.00 − 38.00 + 45.00 = 1839.00 |
| Total with VAT, amount due | 1839.00 + 79.45 = 1918.45 USD |
| In AED (× 3.6725) | VAT 291.78, total with VAT 7045.51 |

### A Belgian invoice in BIS Billing 3.0

Two rates, a line that is exempt, a price discount and a volume discount on the document. UBL:
[bis-billing-3.xml](../crates/asp/tests/json/bis-billing-3.xml).

```json
{
  "specification": "bis-billing-3",
  "kind": "invoice",
  "number": "2026-0417",
  "issue_date": "2026-12-15",
  "due_date": "2027-01-14",
  "currency": "EUR",
  "order_reference": "PO-5521",
  "seller": {
    "name": "Kantoor Plus BV",
    "endpoint": "0208:0123456749",
    "vat_id": "BE0123456749",
    "legal_registration": { "id": "0123456749", "scheme": "0208" },
    "address": { "street": "Kerkstraat 12", "city": "Gent", "postal_code": "9000", "country": "BE" }
  },
  "buyer": {
    "name": "Het Anker NV",
    "endpoint": "0208:0987654394",
    "vat_id": "BE0987654394",
    "address": { "street": "Grote Markt 3", "city": "Mechelen", "postal_code": "2800", "country": "BE" }
  },
  "delivery": { "date": "2026-12-11" },
  "payment_means": [
    { "code": "30", "payment_id": "+++090/9337/55493+++", "account": { "id": "BE71096123456769" } }
  ],
  "allowances": [
    { "base_amount": "742.00", "percent": "5", "reason": "Volume discount", "reason_code": "95", "vat": { "category": "S", "rate": "21" } }
  ],
  "lines": [
    {
      "quantity": "4",
      "unit_code": "H87",
      "price": "185.50",
      "gross_price": "199.00",
      "item": { "name": "Office chair", "sellers_id": "CH-204" },
      "vat": { "category": "S", "rate": "21" }
    },
    {
      "quantity": "30",
      "unit_code": "H87",
      "price": "12.95",
      "item": { "name": "Handbook of safety at work" },
      "vat": { "category": "S", "rate": "6" }
    },
    {
      "quantity": "1",
      "unit_code": "C62",
      "price": "250",
      "item": { "name": "Safety course", "description": "One day, given by a recognised school" },
      "vat": { "category": "E", "exemption_reason_code": "VATEX-EU-132-1I" }
    }
  ]
}
```

The calculation:

| | |
| - | - |
| Line 1 | 4 × 185.50 = **742.00** (`S` 21 %) |
| Line 2 | 30 × 12.95 = **388.50** (`S` 6 %) |
| Line 3 | 1 × 250 = **250.00** (`E`) |
| Allowance | round(742.00 × 5 ÷ 100) = 37.10 (`S` 21 %) |
| VAT group `S` 21 % | taxable 742.00 − 37.10 = 704.90; VAT round(704.90 × 21 ÷ 100) = 148.03 |
| VAT group `S` 6 % | taxable 388.50; VAT round(388.50 × 6 ÷ 100) = 23.31 |
| VAT group `E` | taxable 250.00; VAT 0.00 |
| Total without VAT | 1380.50 − 37.10 = 1343.40 |
| Total with VAT, amount due | 1343.40 + 171.34 = 1514.74 EUR |

More, each with its UBL beside it: [a credit note](../crates/asp/tests/json/bis-credit-note.json),
[a self-billed invoice in US dollars with its VAT in kroner](../crates/asp/tests/json/bis-self-billing.json) and
[an intra-community supply by direct debit to a factor](../crates/asp/tests/json/bis-intra-community.json).

### An XRechnung to a German town

With its Leitweg-ID, a cash discount and a file. UBL: [xrechnung.xml](../crates/asp/tests/json/xrechnung.xml).

```json
{
  "specification": "xrechnung",
  "kind": "invoice",
  "number": "R-2026-1182",
  "issue_date": "2026-12-15",
  "due_date": "2027-01-14",
  "currency": "EUR",
  "buyer_reference": "04011000-12345-03",
  "contract_reference": "V-2025-77",
  "seller": {
    "name": "Nordlicht Technik GmbH",
    "endpoint": "9930:DE123456788",
    "vat_id": "DE123456788",
    "legal_form": "Amtsgericht Hamburg, HRB 12345",
    "address": { "street": "Hafenstraße 1", "city": "Hamburg", "postal_code": "20095", "country": "DE" },
    "contact": { "name": "Rechnungswesen", "telephone": "+49 40 123456", "email": "rechnung@nordlicht.example" }
  },
  "buyer": {
    "name": "Stadt Musterhafen, Schulamt",
    "endpoint": "0204:04011000-12345-03",
    "address": { "street": "Rathausplatz 1", "city": "Musterhafen", "postal_code": "28195", "country": "DE" }
  },
  "billing_period": { "start_date": "2026-11-01", "end_date": "2026-11-30" },
  "payment_means": [
    { "code": "58", "account": { "id": "DE75512108001245126199", "name": "Nordlicht Technik GmbH" } }
  ],
  "payment_terms": "Zahlbar bis 14.01.2027\n#SKONTO#TAGE=14#PROZENT=2.00#",
  "lines": [
    {
      "quantity": "18.5",
      "unit_code": "HUR",
      "price": "96.50",
      "item": { "name": "Wartung der Schulserver", "description": "November 2026, vor Ort" },
      "vat": { "category": "S", "rate": "19" }
    },
    {
      "quantity": "24",
      "unit_code": "H87",
      "price": "18.90",
      "item": { "name": "Lehrbuch Informatik" },
      "vat": { "category": "S", "rate": "7" }
    }
  ],
  "attachments": [
    { "id": "Stundennachweis", "filename": "stunden.csv", "mime_code": "text/csv", "content": "RGF0dW07U3R1bmRlbgoyMDI2LTExLTAzOzE4LDUK" }
  ]
}
```

### An NLCIUS invoice to a Dutch town

UBL: [nlcius.xml](../crates/asp/tests/json/nlcius.xml).

```json
{
  "specification": "nlcius",
  "kind": "invoice",
  "number": "F2026-3305",
  "issue_date": "2026-12-15",
  "due_date": "2027-01-14",
  "currency": "EUR",
  "order_reference": "4500123456",
  "seller": {
    "name": "Polderbouw B.V.",
    "endpoint": "0106:12345678",
    "vat_id": "NL123456789B01",
    "legal_registration": { "id": "12345678", "scheme": "0106" },
    "address": { "street": "Dijkweg 8", "city": "Lelystad", "postal_code": "8242 AB", "country": "NL" }
  },
  "buyer": {
    "name": "Gemeente Voorbeeld",
    "endpoint": "0190:00000001234567890123",
    "legal_registration": { "id": "00000001234567890123", "scheme": "0190" },
    "address": { "street": "Raadhuisplein 1", "city": "Voorbeeld", "postal_code": "1234 AB", "country": "NL" }
  },
  "payment_means": [{ "code": "58", "account": { "id": "NL91ABNA0417164300" } }],
  "lines": [
    {
      "quantity": "160",
      "unit_code": "MTK",
      "price": "41.75",
      "order_line_reference": "10",
      "item": { "name": "Bestrating vervangen" },
      "vat": { "category": "S", "rate": "21" }
    },
    {
      "quantity": "1",
      "unit_code": "C62",
      "price": "1250",
      "order_line_reference": "20",
      "item": { "name": "Grondwerk door onderaannemer" },
      "vat": { "category": "S", "rate": "21" }
    }
  ]
}
```

## Trying it with `make quickstart`

After `make quickstart` (see the [README](../README.md)), from the repository:

```sh
source secrets/quickstart.env
# Check the example and see the UBL and totals we would submit (nothing is stored):
curl -s "$ASP_API/v1/validate" -H "Authorization: Bearer $SELLER_KEY" \
  -H 'Content-Type: application/json' --data-binary @crates/asp/tests/json/foreign-currency.json
# Submit it (again with the same key: 200, the same document; with another key: 409, the same invoice):
curl -s "$ASP_API/v1/documents" -H "Authorization: Bearer $SELLER_KEY" \
  -H 'Content-Type: application/json' -H 'Idempotency-Key: 3e9b1f7a-2c4d-4e6f-8a1b-5c7d9e0f2a3b' \
  --data-binary @crates/asp/tests/json/foreign-currency.json
# A mistake, named by its field (an exempt line without its reason):
sed 's/"category": "Z"/"category": "E"/' crates/asp/tests/json/foreign-currency.json |
  curl -s "$ASP_API/v1/validate" -H "Authorization: Bearer $SELLER_KEY" -H 'Content-Type: application/json' --data-binary @-
# The schema:
curl -s "$ASP_API/v1/schemas/document" -H "Authorization: Bearer $SELLER_KEY"
```

## Not covered

The JSON model covers what the specifications need and what their examples use. It does not cover: more than one VAT
category on a line (PINT AE 1.0.5 allows it on out-of-scope documents only, 1.0.4 on all others), line-level delivery and
document references (despatch lines, line objects), several notes, prepaid payment details (only `paid_amount`), per-unit
tax amounts, Italy's split payment (category `B`), XRechnung's extension, and the UBL extension points. Send UBL for
those. There is no JSON view of a received (inbound) document: `GET /v1/documents/{id}/xml` gives its UBL, and
the list of documents who sent it, how much it asks for and by when ([API.md](API.md#receiving)).

## Fields

Every field, generated from the schema. Paths: `lines[].item.name` is the `name` of the `item` of each line.
"(below)" points to the table of that object type. "PINT AE only" and "EN 16931 only" are refused in the other; what has
neither mark belongs to all. The numbers are PINT AE's: IBT-005 is BT-5 of EN 16931, and so on.

<!-- field reference: generated from the schema by crates/asp/tests/json_documents.rs -->
#### Document

| Field | Type | Rule | Example |
| ----- | ---- | ---- | ------- |
| `accounting_cost` | text | IBT-019 buyer accounting reference. | `"4025:123"` |
| `allowances` | array of Document allowance or charge (below) | IBG-20 document level allowances. |  |
| `attachments` | array of object | IBG-24 supporting documents. |  |
| `attachments[].content` | base64 | IBT-125 the file, base64. | `"ZGF0ZSxob3VycwoyMDI2LTEyLTAxLDQK"` |
| `attachments[].description` | text | IBT-123. | `"Timesheet"` |
| `attachments[].filename` | text | IBT-125-2, with content. | `"timesheet.csv"` |
| `attachments[].id` | text | IBT-122. EN 16931: alone it refers to a document that the buyer has. Required. | `"TIMESHEET-12"` |
| `attachments[].mime_code` | text | IBT-125-1, with content: application/pdf, image/png, image/jpeg, text/csv, .xlsx or .ods types, in PINT AE application/xml. | `"text/csv"` |
| `attachments[].uri` | text | IBT-124; either uri or content. | `"https://falcon.example/timesheets/12.pdf"` |
| `beneficiary_id` | text | PINT AE only: BTAE-01 beneficiary ID (free trade zone). | `"100555444300003"` |
| `billing_period` | object | IBG-14. |  |
| `billing_period.end_date` | date | IBT-074. | `"2026-12-31"` |
| `billing_period.frequency` | text | PINT AE only: IBT-008 frequency of billing: DLY, WKY, Q15, MTH, Q45, Q60, QTR, YRL, HYR or OTH. | `"MTH"` |
| `billing_period.start_date` | date | IBT-073. | `"2026-12-01"` |
| `buyer` | Party (below) | IBG-07. Required. |  |
| `buyer_reference` | text | IBT-010. EN 16931 wants it or order_reference; XRechnung wants it: for a public buyer its Leitweg-ID. | `"PO-7781"` |
| `charges` | array of Document allowance or charge (below) | IBG-21 document level charges. |  |
| `contract_reference` | text | IBT-012. | `"CT-2026-04"` |
| `contract_value` | text | PINT AE only: BTAE-05 contract value (text); needs contract_reference. | `"AED200000"` |
| `credit_note_reasons` | array of text | PINT AE only: BTAE-03 credit note reason codes (one in PINT AE 1.0.5), credit notes only. | `["DL8.61.1.E"]` |
| `currency` | text | IBT-005 ISO 4217 code, such as AED or EUR. Required. | `"AED"` |
| `customs_reference` | text | PINT AE only: BTAE-21 customs reference number (exports). | `"EXP010101234"` |
| `delivery` | object | IBG-13. |  |
| `delivery.address` | Address (below) | IBG-15 deliver-to address. |  |
| `delivery.date` | date | IBT-072 actual delivery date. | `"2026-12-14"` |
| `delivery.incoterms` | text | PINT AE only: BTAE-22. | `"DAP"` |
| `delivery.location` | Identifier (below) | IBT-071. |  |
| `delivery.party_id` | text | PINT AE only: BTAE-23 deliver-to party TRN or TIN. | `"100765432100003"` |
| `delivery.party_name` | text | IBT-070. | `"Oasis Retail Warehouse"` |
| `despatch_advice_reference` | text | IBT-016. | `"DA-77"` |
| `due_date` | date | IBT-009. PINT AE: invoices only. EN 16931: on a credit note with payment_means. | `"2027-01-14"` |
| `exchange_rate` | decimal | PINT AE only: BTAE-04 AED per unit of the currency; required when the currency is not AED (at most 6 decimals). | `"3.6725"` |
| `invoiced_object` | Identifier (below) | IBT-018 (scheme from UNCL 1153). |  |
| `issue_date` | date | IBT-002. Required. | `"2026-12-15"` |
| `issue_time` | time | PINT AE only: IBT-168. | `"10:30:00+04:00"` |
| `kind` | one of `invoice`, `credit_note` | Invoice (380) or credit note (381); with self_billing 389/261, in PINT AE with out_of_scope 480/81. Required. | `"invoice"` |
| `lines` | array of Line (below) | IBG-25. Required. |  |
| `note` | text | IBT-022. | `"Thank you for your business"` |
| `number` | text | IBT-001 invoice or credit note number. Required. | `"INV-2026-0100"` |
| `order_reference` | text | IBT-013 purchase order. | `"PO-7781"` |
| `out_of_scope` | boolean | PINT AE only: commercial document out of scope of VAT (480 / 81). | `false` |
| `paid_amount` | amount | IBT-113 amount already paid. | `"0.00"` |
| `payee` | object | IBG-10 payee other than the seller (factoring). |  |
| `payee.identifier` | Identifier (below) | IBT-060. |  |
| `payee.legal_registration_id` | text | IBT-061. | `"FC-1122"` |
| `payee.legal_registration_scheme` | text | EN 16931 only: BT-61-1 its scheme, an ISO 6523 ICD; needs legal_registration_id. | `"0060"` |
| `payee.name` | text | IBT-059, another one than the seller's. Required. | `"Gulf Factoring PJSC"` |
| `payment_means` | array of object | IBG-16. |  |
| `payment_means[].account` | object | IBG-17 credit transfer account. |  |
| `payment_means[].account.branch` | text | IBT-086 BIC. | `"EBILAEAD"` |
| `payment_means[].account.id` | text | IBT-084 IBAN or account number. Required. | `"AE070331234567890123456"` |
| `payment_means[].account.name` | text | IBT-085. | `"Falcon Trading"` |
| `payment_means[].card` | object | IBG-18 payment card (masked). |  |
| `payment_means[].card.holder` | text | IBT-088. | `"Falcon Trading"` |
| `payment_means[].card.network` | text | Card network, such as VISA. Required. | `"VISA"` |
| `payment_means[].card.number` | text | IBT-087 last digits only. Required. | `"XXXXXXXXXXXX1234"` |
| `payment_means[].code` | text | IBT-081 UNCL 4461 code, such as 30 (credit transfer), 58 (SEPA credit transfer) or 59 (SEPA direct debit). EN 16931: the same for all. Required. | `"30"` |
| `payment_means[].mandate` | object | IBG-19 direct debit mandate. |  |
| `payment_means[].mandate.creditor_id` | text | EN 16931 only: BT-90 the bank's identifier of who collects (SEPA creditor identifier). | `"DE98ZZZ09999999999"` |
| `payment_means[].mandate.id` | text | IBT-089. Required. | `"MD-1"` |
| `payment_means[].mandate.payer_account` | text | IBT-091. | `"AE460260001015202991401"` |
| `payment_means[].name` | text | IBT-082. | `"Credit transfer"` |
| `payment_means[].payment_id` | text | IBT-083 remittance information. | `"INV-2026-0100"` |
| `payment_terms` | text | IBT-020. In Germany a line for each cash discount: #SKONTO#TAGE=14#PROZENT=2.00#. | `"30 days net"` |
| `preceding_invoices` | array of object | IBG-03 the invoices a credit note corrects. |  |
| `preceding_invoices[].issue_date` | date | IBT-026. | `"2026-12-01"` |
| `preceding_invoices[].number` | text | IBT-025. Required. | `"INV-2026-0001"` |
| `principal_id` | text | PINT AE only: BTAE-14 principal ID, a TRN (disclosed agent billing). | `"100222333400003"` |
| `project_reference` | text | IBT-011. | `"PRJ-5"` |
| `receipt_advice_reference` | text | IBT-015. | `"RA-12"` |
| `rounding_amount` | amount | IBT-114 added to the amount due. | `"0.00"` |
| `sales_order_reference` | text | IBT-014; needs order_reference ("NA" when there is none). | `"SO-1200"` |
| `self_billing` | boolean | Self-billed document: the buyer issues it (PINT AE and BIS Billing 3.0). | `false` |
| `seller` | Party (below) | IBG-04. Required. |  |
| `specification` | one of `pint-ae`, `bis-billing-3`, `xrechnung`, `nlcius` | What the document is written in: PINT AE (the UAE), Peppol BIS Billing 3.0, XRechnung (Germany) or NLCIUS (the Netherlands), the last three being uses of EN 16931. The service has to exchange it. | `"pint-ae"` |
| `tax_point_date` | date | IBT-007 date of supply (PINT AE) or VAT point date, when it differs from the issue date (PINT AE: invoices only). | `"2026-12-14"` |
| `tax_point_date_code` | text | EN 16931 only: BT-8 instead of tax_point_date: 3 issue date, 35 delivery, 432 payment. | `"35"` |
| `tax_representative` | object | IBG-11 seller tax representative. |  |
| `tax_representative.address` | Address (below) | IBG-12. Required. |  |
| `tax_representative.name` | text | IBT-062. Required. | `"Emirates Tax Agents"` |
| `tax_representative.trn` | text | PINT AE only: IBT-063. Required there. | `"100999888700003"` |
| `tax_representative.vat_id` | text | EN 16931 only: BT-63 with its country prefix. Required there. | `"ATU12345675"` |
| `tender_reference` | text | IBT-017. | `"TN-2026-9"` |
| `totals` | Totals (below) | Optional: every total given must equal ours (422 with the expected value otherwise). |  |
| `transaction_type` | array of one of `free_trade_zone`, `deemed_supply`, `margin_scheme`, `summary_invoice`, `continuous_supply`, `disclosed_agent_billing`, `ecommerce`, `exports` | PINT AE only: BTAE-02 special transaction types that apply (none: a standard document). | `["continuous_supply"]` |
| `type_code` | text | EN 16931 only: BT-3, the UNCL 1001 code of an invoice or credit note that is more than 380 or 381 (389 or 261 with self_billing), such as 386 prepayment or 384 corrected. | `"380"` |
| `uuid` | UUID | PINT AE only: BTAE-07. Optional: derived from the issuer endpoint, kind and number when left out. | `"1d2c3b4a-5f6e-4d7c-8b9a-0f1e2d3c4b5a"` |
| `vat_accounting` | object | EN 16931 only: the VAT total in the currency of the seller's country, for a document in another one. |  |
| `vat_accounting.currency` | text | BT-6 the currency of VAT in the seller's country, another one than the document's. Required. | `"SEK"` |
| `vat_accounting.vat_total` | amount | BT-111 the VAT total in it, as your books have it (EN 16931 has no exchange rate), with the sign of the document's. Required. | `"2110.90"` |

#### Document allowance or charge

| Field | Type | Rule | Example |
| ----- | ---- | ---- | ------- |
| `amount` | amount | The amount; or leave it out and give base_amount and percent. | `"10.00"` |
| `base_amount` | amount | IBT-093/100/137/142 base for percent. | `"1000.00"` |
| `percent` | decimal | IBT-094/101/138/143 percentage of base_amount. | `"1"` |
| `reason` | text | Reason text (this or reason_code is required). | `"Discount"` |
| `reason_code` | text | Reason code: UNCL 5189 for allowances (95 discount, …), UNCL 7161 for charges (FC freight, …). | `"95"` |
| `vat` | VAT (below) | The VAT category of a document level allowance or charge. Required. |  |

#### Party

| Field | Type | Rule | Example |
| ----- | ---- | ---- | ------- |
| `address` | Address (below) | IBG-05 / IBG-08. Required. |  |
| `contact` | object | IBG-06 / IBG-09; at least one of its fields. XRechnung requires the seller's with all three. |  |
| `contact.email` | text | IBT-043. | `"ap@oasis.example"` |
| `contact.name` | text | IBT-041 contact name. | `"Purchasing"` |
| `contact.telephone` | text | IBT-042. | `"+97126001234"` |
| `endpoint` | text | IBT-034 / IBT-049 scheme:identifier, such as 0235:1001234567 or 9930:DE123456788. Required. | `"0235:1007654321"` |
| `identifiers` | array of Identifier (below) | IBT-029 / IBT-046 (EN 16931: one for the buyer). |  |
| `legal_form` | text | IBT-033 (the buyer's in PINT AE alone). | `"Limited Liability Company"` |
| `legal_registration` | object | IBT-030 / IBT-047 commercial registration. |  |
| `legal_registration.authority` | text | PINT AE only: BTAE-12 / BTAE-11 issuing authority (TL); BTAE-18 / BTAE-19 passport country (PAS). | `"Abu Dhabi DED"` |
| `legal_registration.id` | text | IBT-030 / IBT-047. Required. | `"CN-998877"` |
| `legal_registration.scheme` | text | EN 16931 only: BT-30-1 / BT-47-1 its scheme, an ISO 6523 ICD, such as 0106 (KvK), 0190 (OIN), 0184 (CVR) or 0208 (KBO). | `"0060"` |
| `legal_registration.type` | text | PINT AE only: BTAE-15 / BTAE-16: TL, EID, PAS or CD. | `"TL"` |
| `name` | text | IBT-027 / IBT-044 legal name. Required. | `"Oasis Retail LLC"` |
| `tax_registration_id` | text | EN 16931 only: BT-32, the seller's only: a tax number that is no VAT identifier (Steuernummer), or what a country asks for there (Norway: Foretaksregisteret). |  |
| `tin` | text | PINT AE only: IBT-032 tax identification number (10 digits). | `"1007654321"` |
| `trade_name` | text | IBT-028 / IBT-045. | `"Oasis Retail"` |
| `trn` | text | PINT AE only: IBT-031 / IBT-048 VAT registration number (15 digits). | `"100765432100003"` |
| `vat_id` | text | EN 16931 only: BT-31 / BT-48 VAT identifier with its country prefix, such as DE123456788. | `"ATU12345675"` |

#### Address

| Field | Type | Rule | Example |
| ----- | ---- | ---- | ------- |
| `additional_street` | text | IBT-036. | `"Gate 4"` |
| `city` | text | IBT-037. PINT AE and XRechnung require it for the seller and buyer. | `"Abu Dhabi"` |
| `country` | text | IBT-040, ISO 3166-1 alpha-2, such as AE or DE. Required. | `"AE"` |
| `line` | text | IBT-162, one more address line. | `"Loading bay 2"` |
| `postal_code` | text | IBT-038. XRechnung requires it for the seller and buyer. | `"00000"` |
| `street` | text | IBT-035 (and the same term of the other addresses). PINT AE requires it for the seller and buyer. | `"Khalifa Street"` |
| `subdivision` | text | IBT-039; for an AE address the emirate: AUH, DXB, SHJ, UAQ, FUJ, AJM or RAK (PINT AE requires it for the seller and buyer). | `"AUH"` |

#### Identifier

| Field | Type | Rule | Example |
| ----- | ---- | ---- | ------- |
| `id` | text | The identifier. Required. | `"4006381333931"` |
| `scheme` | text | Its scheme: an ISO 6523 ICD (0088 GLN, 0160 GTIN, …) or the code list the field names. | `"0088"` |

#### Line

| Field | Type | Rule | Example |
| ----- | ---- | ---- | ------- |
| `accounting_cost` | text | IBT-133. | `"CC-12"` |
| `allowances` | array of Line allowance or charge (below) | IBG-27. |  |
| `base_quantity` | decimal | IBT-149, default 1. | `"1"` |
| `charges` | array of Line allowance or charge (below) | IBG-28. |  |
| `gross_price` | decimal | IBT-148, default the price. | `"250"` |
| `id` | text | IBT-126; the position (1, 2, …) when left out. EN 16931: no two lines go out with the same. | `"1"` |
| `item` | Item (below) | IBG-31 the item. Required. |  |
| `net_amount` | amount | IBT-131 optional check: must equal ours. | `"1000.00"` |
| `note` | text | IBT-127. | `"Installed on site"` |
| `order_line_reference` | text | IBT-132. | `"3"` |
| `period` | object | IBG-26 line period: start_date, end_date or both. |  |
| `period.end_date` | date | IBT-135. | `"2026-12-31"` |
| `period.start_date` | date | IBT-134. | `"2026-12-01"` |
| `price` | decimal | IBT-146 net price. Required. | `"250"` |
| `quantity` | decimal | IBT-129. Required. | `"4"` |
| `unit_code` | text | IBT-130 UN/ECE Rec 20/21 code, such as C62, H87, HUR. Required. | `"HUR"` |
| `vat` | VAT (below) | IBG-30. Required. |  |

#### Totals

| Field | Type | Rule | Example |
| ----- | ---- | ---- | ------- |
| `allowance_total` | amount | IBT-107. | `"10.00"` |
| `amount_due` | amount | IBT-115. | `"1060.50"` |
| `charge_total` | amount | IBT-108. | `"20.00"` |
| `line_total` | amount | IBT-106. | `"1000.00"` |
| `total_with_vat` | amount | IBT-112. | `"1060.50"` |
| `total_with_vat_aed` | amount | PINT AE only: BTAE-20 (another currency only). | `"3894.69"` |
| `total_without_vat` | amount | IBT-109. | `"1010.00"` |
| `vat_breakdown` | array of object | IBG-23: when given, the same groups as ours, each once. |  |
| `vat_breakdown[].category` | one of `S`, `Z`, `E`, `O`, `AE`, `N`, `K`, `G`, `L`, `M` | The category. Required. | `"S"` |
| `vat_breakdown[].rate` | decimal | The rate (S, Z, L, M; AE and N in PINT AE); of the others 0, or left out. | `"5"` |
| `vat_breakdown[].tax_amount` | amount | IBT-117. Required. | `"50.50"` |
| `vat_breakdown[].taxable_amount` | amount | IBT-116. Required. | `"1010.00"` |
| `vat_total` | amount | IBT-110. | `"50.50"` |
| `vat_total_aed` | amount | PINT AE only: IBT-111 (another currency only). | `"185.46"` |

#### VAT

| Field | Type | Rule | Example |
| ----- | ---- | ---- | ------- |
| `category` | one of `S`, `Z`, `E`, `O`, `AE`, `N`, `K`, `G`, `L`, `M` | S standard, Z zero rated, E exempt, O outside the scope, AE reverse charge. PINT AE: N standard rate additional VAT (profit margin scheme). EN 16931: K intra-community supply, G export outside the EU, L IGIC (Canary Islands), M IPSI (Ceuta and Melilla). Required. | `"S"` |
| `exemption_reason` | text | Text of the exemption reason (EN 16931: BT-120). | `"Residential building"` |
| `exemption_reason_code` | text | Required for E (EN 16931: or the text). PINT AE: its list, such as DL8.46.2. EN 16931: BT-121 VATEX code, such as VATEX-EU-132-1I; one reason for all of a category. | `"DL8.46.2"` |
| `rate` | decimal | Percent. S, L and M: the rate. Z: 0 (filled in when left out). PINT AE: S 5, AE and N the rate, E and O on a line none. EN 16931: E, AE, K and G 0 (filled in), O none. | `"5"` |

#### Line allowance or charge

| Field | Type | Rule | Example |
| ----- | ---- | ---- | ------- |
| `amount` | amount | The amount; or leave it out and give base_amount and percent. | `"0.00"` |
| `base_amount` | amount | IBT-093/100/137/142 base for percent. | `"1000.00"` |
| `percent` | decimal | IBT-094/101/138/143 percentage of base_amount. | `"0"` |
| `reason` | text | Reason text (this or reason_code is required). | `"Discount"` |
| `reason_code` | text | Reason code: UNCL 5189 for allowances (95 discount, …), UNCL 7161 for charges (FC freight, …). | `"95"` |

#### Item

| Field | Type | Rule | Example |
| ----- | ---- | ---- | ------- |
| `batch_number` | text | PINT AE only: BTAE-24. | `"LOT-1"` |
| `buyers_id` | text | IBT-156. | `"B-998"` |
| `classifications` | array of object | IBT-158. |  |
| `classifications[].code` | text | The classification code. Required. | `"998313"` |
| `classifications[].list_id` | text | UNCL 7143 list: HS (customs tariff, which PINT AE asks for goods), STI (CPV), TST (UNSPSC). Required. | `"HS"` |
| `classifications[].list_version` | text | The list version. | `"2022"` |
| `description` | text | IBT-154 (PINT AE requires it). | `"Installation service"` |
| `name` | text | IBT-153. Required. | `"Installation service"` |
| `nature_code` | text | PINT AE only: BTAE-09 type of goods or services under reverse charge. | `"DL8.48.3.1"` |
| `origin_country` | text | IBT-159. | `"AE"` |
| `properties` | array of object | IBG-32. |  |
| `properties[].name` | text | IBT-160. Required. | `"Technician"` |
| `properties[].value` | text | IBT-161. Required. | `"Level 2"` |
| `sellers_id` | text | IBT-155. | `"SRV-INST"` |
| `service_accounting_code` | text | PINT AE only: BTAE-17. | `"998313"` |
| `standard_id` | Identifier (below) | IBT-157 (scheme 0160 for a GTIN). |  |
| `type` | one of `G`, `S`, `B` | PINT AE only: BTAE-13 goods, services or both. | `"S"` |

<!-- end of field reference -->

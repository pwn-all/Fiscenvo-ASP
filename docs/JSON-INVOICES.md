# Invoices and credit notes as JSON

Software that cannot write PINT AE UBL can send our JSON document instead. We check it, calculate the line
amounts, the VAT breakdown and the totals, write the PINT AE UBL 2.1 document, and submit that UBL exactly as
if you had sent it: the same validation, idempotency, duplicate checks, archive, Peppol sending and FTA
reporting, with the same statuses and errors. The UBL is the tax record; the JSON is not kept. The JSON document is
PINT AE only: other specifications ([CONFIGURATION.md](CONFIGURATION.md#country)) are
submitted as UBL, and a service that does not exchange PINT AE refuses the JSON document (`asp-specification`).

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
2. Send it to `POST /v1/validate` while you develop. `valid: true` means the document itself would be accepted; whether the issuer is your participant, the receiver can be reached and the number is still free is checked at submission. The
   answer shows the UBL we wrote (`ubl`) and our totals (`totals`): compare them with your own figures.
3. Submit it to `POST /v1/documents` with an `Idempotency-Key` (your document's UUID is a good one). Retry a
   timeout, a `408` or a `503` with the same key and the same body.
4. Follow it exactly like an XML submission: `GET /v1/documents/{id}`, webhooks ([CONNECTING.md](CONNECTING.md)).
   With a sandbox key (`fasp_test_…`, [SANDBOX.md](SANDBOX.md)) the UBL goes to the simulated network, as an XML
   submission does.
5. If your software keeps its own totals, send them in `totals` (and `net_amount` on lines). Each one must equal
   ours; otherwise you get `422` with the expected value, and nothing is stored.

## Rules of the format

* **Strict.** Unknown fields are refused (a misspelt `isue_date` is an error, not a silently missing date), and so
  are duplicate keys, wrong types and empty or blank strings. Leave out a field you do not have; `null` is the same
  as leaving out a single value.
* **Text** is trimmed, at most 4000 characters, without control characters (tab and line breaks are allowed).
* **Decimals** are JSON strings (`"1050.50"`) or JSON numbers (`1050.50`), in plain notation: no exponent, no
  thousands separators, no decimal comma. We read them from their text, never through a binary floating point
  number, so `0.1` stays `0.1` and a long number is either exact or refused. Amounts (`amount`, `base_amount`,
  `paid_amount`, `rounding_amount`, `net_amount`, totals) have at most 2 decimal places, in every currency:
  PINT AE 1.0.4's artefacts accept no more, so a document in a currency with 3 minor digits (BHD, KWD, OMR) is
  written in 2 and stays valid for receivers on either release. Quantities, prices, percentages and rates have
  at most 10. At most 28 significant digits.
* **Dates** are `YYYY-MM-DD`; `issue_time` is `HH:MM:SS` with an optional zone (`+04:00`).
* **Codes** are the PINT AE code lists: ISO 4217 currencies, ISO 3166 countries, UN/ECE units (`C62`, `H87`,
  `HUR`, `KGM`, …), UNCL 4461 payment means, UNCL 5189 / 7161 allowance and charge reasons.
* **Arrays** may be left out (empty). `lines` needs at least one line.
* **The UUID** (BTAE-07) is optional. Without one we derive it from the issuer's endpoint, the kind and the number,
  so a retry of the same invoice gets the same UUID and is caught as a duplicate even without an `Idempotency-Key`.
* **Size.** The body is limited to `MAX_DOCUMENT_BYTES` (20 MiB by default), and so is the UBL we write from it
  (`413 payload_too_large` otherwise). The UBL takes about 1.5 KiB per line. A document holds at most 250 000
  values (objects, arrays and array elements; `json-schema` otherwise): far more than the lines its UBL can hold.

## Document types

| `kind` | `self_billing` | `out_of_scope` | UBL type code |
| ------ | -------------- | -------------- | ------------- |
| `invoice` | | | 380 tax invoice |
| `invoice` | `true` | | 389 self-billed invoice (PINT AE Self-Billing; the buyer issues it) |
| `invoice` | | `true` | 480 commercial invoice out of scope of VAT |
| `credit_note` | | | 381 tax credit note |
| `credit_note` | `true` | | 261 self-billed credit note |
| `credit_note` | | `true` | 81 credit note out of scope of VAT |

A self-billed document is issued by the buyer: the buyer's endpoint must be a participant of your account. A
credit note needs `credit_note_reasons` (BTAE-03: `DL8.61.1.A` … `DL8.61.1.E`, or `VD` volume discount) and
`preceding_invoices`, except for a volume discount, which has none (PINT AE ibr-055-ae). A self-billed credit note (261) needs neither.

`transaction_type` lists the special transaction types (BTAE-02) that apply; each needs something more:

| Value | Needs |
| ----- | ----- |
| `free_trade_zone` | `beneficiary_id` (BTAE-01) |
| `deemed_supply` | the buyer endpoint `0235:9900000097` (PINT AE 1.5.3) |
| `margin_scheme` | every VAT category `N` |
| `summary_invoice` | `billing_period` |
| `continuous_supply` | – |
| `disclosed_agent_billing` | `principal_id` (BTAE-14), a TRN other than the seller's |
| `ecommerce` | `delivery.address` with street, city and emirate |
| `exports` | `delivery.address` in the UAE or complete; buyer endpoint `0235:9900000099` when the buyer has no Peppol address |

## VAT categories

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

## PINT AE versions

The UBL we write is checked against every PINT AE version this service accepts (`PINT_AE_VERSIONS`, current
first) and recorded with the first it satisfies, exactly as an XML submission (`pint_version` in the answer).
Nothing in the JSON names a version: what differs between 1.0.5 and 1.0.4 is in your data (the rate of a reverse
charge allowance or charge, more than one credit note reason, the service accounting code that 1.0.4 requires for
services, zero-rated lines on out-of-scope documents).

## Fields

Every field, generated from the schema. Paths: `lines[].item.name` is the `name` of the `item` of each line.
"(below)" points to the table of that object type.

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
| `attachments[].id` | text | IBT-122. Required. | `"TIMESHEET-12"` |
| `attachments[].mime_code` | text | IBT-125-1, with content: application/pdf, image/png, image/jpeg, text/csv, application/xml, .xlsx or .ods types. | `"text/csv"` |
| `attachments[].uri` | text | IBT-124; either uri or content. | `"https://falcon.example/timesheets/12.pdf"` |
| `beneficiary_id` | text | BTAE-01 beneficiary ID (free trade zone). | `"100555444300003"` |
| `billing_period` | object | IBG-14. |  |
| `billing_period.end_date` | date | IBT-074. | `"2026-12-31"` |
| `billing_period.frequency` | text | IBT-008 frequency of billing: DLY, WKY, Q15, MTH, Q45, Q60, QTR, YRL, HYR or OTH. | `"MTH"` |
| `billing_period.start_date` | date | IBT-073. | `"2026-12-01"` |
| `buyer` | Party (below) | IBG-07. Required. |  |
| `buyer_reference` | text | IBT-010. | `"PO-7781"` |
| `charges` | array of Document allowance or charge (below) | IBG-21 document level charges. |  |
| `contract_reference` | text | IBT-012. | `"CT-2026-04"` |
| `contract_value` | text | BTAE-05 contract value (text); needs contract_reference. | `"AED200000"` |
| `credit_note_reasons` | array of text | BTAE-03 credit note reason codes (one in PINT AE 1.0.5), credit notes only. | `["DL8.61.1.E"]` |
| `currency` | text | IBT-005 ISO 4217 code, such as AED or USD. Required. | `"AED"` |
| `customs_reference` | text | BTAE-21 customs reference number (exports). | `"EXP010101234"` |
| `delivery` | object | IBG-13. |  |
| `delivery.address` | Address (below) | IBG-15 deliver-to address. |  |
| `delivery.date` | date | IBT-072 actual delivery date. | `"2026-12-14"` |
| `delivery.incoterms` | text | BTAE-22. | `"DAP"` |
| `delivery.location` | Identifier (below) | IBT-071. |  |
| `delivery.party_id` | text | BTAE-23 deliver-to party TRN or TIN. | `"100765432100003"` |
| `delivery.party_name` | text | IBT-070. | `"Oasis Retail Warehouse"` |
| `despatch_advice_reference` | text | IBT-016. | `"DA-77"` |
| `due_date` | date | IBT-009, invoices only. | `"2027-01-14"` |
| `exchange_rate` | decimal | BTAE-04 AED per unit of the currency; required when the currency is not AED (at most 6 decimals). | `"3.6725"` |
| `invoiced_object` | Identifier (below) | IBT-018 (scheme from UNCL 1153). |  |
| `issue_date` | date | IBT-002. Required. | `"2026-12-15"` |
| `issue_time` | time | IBT-168. | `"10:30:00+04:00"` |
| `kind` | one of `invoice`, `credit_note` | Tax invoice (380) or tax credit note (381); with self_billing 389/261, with out_of_scope 480/81. Required. | `"invoice"` |
| `lines` | array of Line (below) | IBG-25. Required. |  |
| `note` | text | IBT-022. | `"Thank you for your business"` |
| `number` | text | IBT-001 invoice or credit note number. Required. | `"INV-2026-0100"` |
| `order_reference` | text | IBT-013 purchase order. | `"PO-7781"` |
| `out_of_scope` | boolean | Commercial document out of scope of VAT (480 / 81). | `false` |
| `paid_amount` | amount | IBT-113 amount already paid. | `"0.00"` |
| `payee` | object | IBG-10 payee other than the seller (factoring). |  |
| `payee.identifier` | Identifier (below) | IBT-060. |  |
| `payee.legal_registration_id` | text | IBT-061. | `"FC-1122"` |
| `payee.name` | text | IBT-059. Required. | `"Gulf Factoring PJSC"` |
| `payment_means` | array of object | IBG-16. |  |
| `payment_means[].account` | object | IBG-17 credit transfer account. |  |
| `payment_means[].account.branch` | text | IBT-086 BIC. | `"EBILAEAD"` |
| `payment_means[].account.id` | text | IBT-084 IBAN or account number. Required. | `"AE070331234567890123456"` |
| `payment_means[].account.name` | text | IBT-085. | `"Falcon Trading"` |
| `payment_means[].card` | object | IBG-18 payment card (masked). |  |
| `payment_means[].card.holder` | text | IBT-088. | `"Falcon Trading"` |
| `payment_means[].card.network` | text | Card network, such as VISA. Required. | `"VISA"` |
| `payment_means[].card.number` | text | IBT-087 last digits only. Required. | `"XXXXXXXXXXXX1234"` |
| `payment_means[].code` | text | IBT-081 UNCL 4461 code, such as 30 (credit transfer). Required. | `"30"` |
| `payment_means[].mandate` | object | IBG-19 direct debit mandate. |  |
| `payment_means[].mandate.id` | text | IBT-089. Required. | `"MD-1"` |
| `payment_means[].mandate.payer_account` | text | IBT-091. | `"AE460260001015202991401"` |
| `payment_means[].name` | text | IBT-082. | `"Credit transfer"` |
| `payment_means[].payment_id` | text | IBT-083 remittance information. | `"INV-2026-0100"` |
| `payment_terms` | text | IBT-020. | `"30 days net"` |
| `preceding_invoices` | array of object | IBG-03 the invoices a credit note corrects. |  |
| `preceding_invoices[].issue_date` | date | IBT-026. | `"2026-12-01"` |
| `preceding_invoices[].number` | text | IBT-025. Required. | `"INV-2026-0001"` |
| `principal_id` | text | BTAE-14 principal ID, a TRN (disclosed agent billing). | `"100222333400003"` |
| `project_reference` | text | IBT-011. | `"PRJ-5"` |
| `receipt_advice_reference` | text | IBT-015. | `"RA-12"` |
| `rounding_amount` | amount | IBT-114 added to the amount due. | `"0.00"` |
| `sales_order_reference` | text | IBT-014; needs order_reference. | `"SO-1200"` |
| `self_billing` | boolean | Self-billed document (PINT AE Self-Billing): the buyer issues it. | `false` |
| `seller` | Party (below) | IBG-04. Required. |  |
| `tax_point_date` | date | IBT-007 date of supply, when it differs from the issue date (invoices only). | `"2026-12-14"` |
| `tax_representative` | object | IBG-11 seller tax representative. |  |
| `tax_representative.address` | Address (below) | IBG-12. Required. |  |
| `tax_representative.name` | text | IBT-062. Required. | `"Emirates Tax Agents"` |
| `tax_representative.trn` | text | IBT-063. Required. | `"100999888700003"` |
| `tender_reference` | text | IBT-017. | `"TN-2026-9"` |
| `totals` | Totals (below) | Optional: every total given must equal ours (422 with the expected value otherwise). |  |
| `transaction_type` | array of one of `free_trade_zone`, `deemed_supply`, `margin_scheme`, `summary_invoice`, `continuous_supply`, `disclosed_agent_billing`, `ecommerce`, `exports` | BTAE-02 special transaction types that apply (none: a standard document). | `["continuous_supply"]` |
| `uuid` | UUID | BTAE-07. Optional: derived from the issuer endpoint, kind and number when left out. | `"1d2c3b4a-5f6e-4d7c-8b9a-0f1e2d3c4b5a"` |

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
| `contact` | object | IBG-06 / IBG-09; at least one of its fields. |  |
| `contact.email` | text | IBT-043. | `"ap@oasis.example"` |
| `contact.name` | text | IBT-041 contact name. | `"Purchasing"` |
| `contact.telephone` | text | IBT-042. | `"+97126001234"` |
| `endpoint` | text | IBT-034 / IBT-049 scheme:identifier, such as 0235:1001234567. Required. | `"0235:1007654321"` |
| `identifiers` | array of Identifier (below) | IBT-029 / IBT-046. |  |
| `legal_form` | text | IBT-033. | `"Limited Liability Company"` |
| `legal_registration` | object | IBT-030 / IBT-047 commercial registration (BTAE-15/16 type, BTAE-11/12 authority). |  |
| `legal_registration.authority` | text | BTAE-12 / BTAE-11 issuing authority (TL); BTAE-18 / BTAE-19 passport country (PAS). | `"Abu Dhabi DED"` |
| `legal_registration.id` | text | IBT-030 / IBT-047. Required. | `"CN-998877"` |
| `legal_registration.type` | text | BTAE-15 / BTAE-16: TL, EID, PAS or CD. | `"TL"` |
| `name` | text | IBT-027 / IBT-044 legal name. Required. | `"Oasis Retail LLC"` |
| `tin` | text | IBT-032 tax identification number (10 digits). | `"1007654321"` |
| `trade_name` | text | IBT-028 / IBT-045. | `"Oasis Retail"` |
| `trn` | text | IBT-031 / IBT-048 VAT registration number (15 digits). | `"100765432100003"` |

#### Address

| Field | Type | Rule | Example |
| ----- | ---- | ---- | ------- |
| `additional_street` | text | IBT-036. | `"Gate 4"` |
| `city` | text | IBT-037. Required for the seller and buyer. | `"Abu Dhabi"` |
| `country` | text | IBT-040, ISO 3166-1 alpha-2 (AE). Required. | `"AE"` |
| `line` | text | IBT-162, one more address line. | `"Loading bay 2"` |
| `postal_code` | text | IBT-038. | `"00000"` |
| `street` | text | IBT-035 (and the same term of the other addresses). PINT AE requires it for the seller and buyer. | `"Khalifa Street"` |
| `subdivision` | text | IBT-039; for an AE address the emirate: AUH, DXB, SHJ, UAQ, FUJ, AJM or RAK. Required for the seller and buyer. | `"AUH"` |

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
| `id` | text | IBT-126; the position (1, 2, …) when left out. | `"1"` |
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
| `total_with_vat_aed` | amount | BTAE-20 (another currency only). | `"3894.69"` |
| `total_without_vat` | amount | IBT-109. | `"1010.00"` |
| `vat_breakdown` | array of object | IBG-23: when given, the same groups as ours. |  |
| `vat_breakdown[].category` | one of `S`, `Z`, `E`, `O`, `AE`, `N` | The category. Required. | `"S"` |
| `vat_breakdown[].rate` | decimal | The rate (S, Z, AE, N). | `"5"` |
| `vat_breakdown[].tax_amount` | amount | IBT-117. Required. | `"50.50"` |
| `vat_breakdown[].taxable_amount` | amount | IBT-116. Required. | `"1010.00"` |
| `vat_total` | amount | IBT-110. | `"50.50"` |
| `vat_total_aed` | amount | IBT-111 (another currency only). | `"185.46"` |

#### VAT

| Field | Type | Rule | Example |
| ----- | ---- | ---- | ------- |
| `category` | one of `S`, `Z`, `E`, `O`, `AE`, `N` | S standard, Z zero rated, E exempt, O outside the scope, AE reverse charge, N standard rate additional VAT (profit margin scheme). Required. | `"S"` |
| `exemption_reason` | text | Text of the exemption reason. | `"Residential building"` |
| `exemption_reason_code` | text | Required for E (PINT AE ibr-167-ae, ibr-168-ae, ibr-169-ae). | `"DL8.46.2"` |
| `rate` | decimal | Percent. S: 5. Z: 0 (filled in when left out). AE and N: the rate. E and O on a line: none. | `"5"` |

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
| `batch_number` | text | BTAE-24. | `"LOT-1"` |
| `buyers_id` | text | IBT-156. | `"B-998"` |
| `classifications` | array of object | IBT-158. |  |
| `classifications[].code` | text | The classification code. Required. | `"998313"` |
| `classifications[].list_id` | text | UNCL 7143 list: HS (customs tariff) is what PINT AE asks for goods. Required. | `"HS"` |
| `classifications[].list_version` | text | The list version. | `"2022"` |
| `description` | text | IBT-154 (PINT AE requires it). | `"Installation service"` |
| `name` | text | IBT-153. Required. | `"Installation service"` |
| `nature_code` | text | BTAE-09 type of goods or services under reverse charge. | `"DL8.48.3.1"` |
| `origin_country` | text | IBT-159. | `"AE"` |
| `properties` | array of object | IBG-32. |  |
| `properties[].name` | text | IBT-160. Required. | `"Technician"` |
| `properties[].value` | text | IBT-161. Required. | `"Level 2"` |
| `sellers_id` | text | IBT-155. | `"SRV-INST"` |
| `service_accounting_code` | text | BTAE-17. | `"998313"` |
| `standard_id` | Identifier (below) | IBT-157 (scheme 0160 for a GTIN). |  |
| `type` | one of `G`, `S`, `B` | BTAE-13 goods, services or both. | `"S"` |

<!-- end of field reference -->

## How the totals are calculated

You can reproduce every figure. All arithmetic is exact decimal arithmetic. "Round" means to 2 decimals, a half
going up (towards +∞, as PINT AE's checks do: 0.005 → 0.01, −0.005 → 0.00).

**Lines** (PINT AE 4.1.3):

1. Base quantity: `base_quantity`, 1 when left out. Gross price: `gross_price`, the price when left out. The price
   discount (IBT-147) is gross price − price; it must not be negative.
2. Line base = round(`quantity` × `price` ÷ `base_quantity`).
3. Each line allowance or charge: its `amount`, or round(`base_amount` × `percent` ÷ 100) when you give those (an
   `amount` given with them must equal that).
4. Line net amount (IBT-131) = line base + line charges − line allowances.

**Document allowances and charges**: each amount as in step 3.

**VAT breakdown** (IBG-23, PINT AE 4.3): one group per VAT category, and per rate for `S` and `N` (`5` and `5.00`
are the same rate). For each group:

* Taxable amount (IBT-116) = the net amounts of its lines + its document charges − its document allowances.
* VAT (IBT-117): for `S`, round(|taxable amount| × rate ÷ 100), with the taxable amount's sign; 0 for every
  other category (`Z`, `E`, `O`, `AE` and `N` carry no VAT on the invoice).

**Totals** (PINT AE 4.1.1):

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

**Each line in AED** (BTAE-08 and BTAE-10, required by PINT AE for every line, in AED also for an invoice in
another currency): the line's VAT = round(|net amount| × rate ÷ 100) with its sign for `S` (0 for the other
categories, none for `E`); then BTAE-08 = round(line VAT × rate to AED) and BTAE-10 = round((net amount + line VAT)
× rate to AED). These figures are information for the FTA; they are not added up.

**Another currency than AED**: `exchange_rate` (BTAE-04) is AED per unit of the currency (at most 6 decimals). We
add the tax currency AED, the exchange rate, `vat_total_aed` (IBT-111) = round(VAT total × rate) and
`total_with_vat_aed` (BTAE-20) = round(total with VAT × rate).

**A half cent and PINT AE 1.0.4.** The official checks of PINT AE 1.0.4 calculate a line net amount and a
percentage allowance or charge in binary floating point, so at an exact half cent they can round down where exact
arithmetic rounds up (for example 25 × 1881.5954 = 47039.885: exact 47039.89, PINT AE 1.0.4 47039.88). PINT AE
1.0.5 calculates exactly and accepts a difference of 0.02. So that receivers on either version accept the
document, we then write the 1.0.4 value, which is one cent lower. If you state your own figures (`net_amount`,
`amount` or `totals`) with exact rounding, we write yours instead.

## Examples

### A standard tax invoice

One line of 4 hours at 250.00 AED, 5 % VAT; the totals are stated, so we check them. Its UBL is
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

It credits invoice INV-2026-0001 in full (reason `DL8.61.1.E`). UBL:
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

Three lines (a discounted pump with a line allowance, commissioning with a 10 % weekend charge, zero-rated export
paperwork), a 2.5 % volume discount and a freight charge on the document. UBL:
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

## Errors

A JSON document that cannot become UBL is refused with `422` and **nothing is stored** (the number and the
`Idempotency-Key` stay free):

```json
{"error": "invalid_document", "message": "the JSON document is not valid (1 error); nothing was stored",
 "errors": [{"rule": "json-total", "severity": "fatal", "path": "totals.amount_due",
             "message": "totals.amount_due is 1050.01, but it is 1050.00", "expected": "1050.00"}]}
```

A document whose UBL the PINT AE rules refuse is stored as rejected, exactly as the same UBL sent as XML (`422`,
`status` `rejected`, kept 30 days); each error names the field:

```json
{"id": "…", "status": "rejected", "state": "rejected", "pint_version": null,
 "errors": [{"rule": "ibr-167-ae", "severity": "fatal", "path": "lines[0].vat.exemption_reason_code",
             "message": "An exempt line has no exemption reason: add cbc:TaxExemptionReasonCode (IBT-186) to its cac:ClassifiedTaxCategory, like DL8.46.1 for financial services",
             "link": "https://docs.peppol.eu/poac/ae/v1.0.5/pint-ae/trn-invoice/rule/ibr-167-ae/"}], …}
```

`message` names the UBL element that we write for your field, with the number of its business term, which most
[fields](#fields) have too. `link` is the official page of the rule.

`path` names the field the rule is about: the first element of an array that raises it (`lines[21].unit_code`),
or the object when the fix is to add something to it (`seller.address`). `[*]` means some element we could not
single out (documents over 512 KiB are not searched; on a large document the search may stop early). A rule that concerns no field of the JSON has no `path`.
`POST /v1/validate` answers `200` with the same `errors`, `valid: false`, and the UBL when there is one. `warnings` in both answers
refuse nothing ([API.md](API.md#what-is-wrong-and-what-will-be)).

| `rule` | Meaning | Fix |
| ------ | ------- | --- |
| `json-syntax` | Not JSON, or something after it. | Send one JSON object. |
| `json-schema` | Unknown, missing or duplicate field, wrong type, blank text, a decimal with an exponent, a comma or too many decimals, a date that does not exist, a field that does not go with another (`due_date` on a credit note, `percent` without `base_amount`, both `uri` and `content` on an attachment), more than 250 000 values in the document. | See the field reference. |
| `json-value` | A value of the right form but impossible: `base_quantity` or `exchange_rate` 0, a negative price, a `gross_price` below the price, an endpoint without its scheme, amounts too large to calculate with. | Correct the value. |
| `json-total` | A figure you stated differs from ours. `expected` is ours. | Use our value, or fix your calculation (see above). |
| `ibr-132-ae` | A TRN is not 15 digits starting with 1 and ending with 03. | `seller.trn`, `buyer.trn`, … |
| `ibr-128-ae` | An address in the UAE without an emirate code. | `subdivision`: `AUH`, `DXB`, `SHJ`, `UAQ`, `FUJ`, `AJM` or `RAK`. |
| `ibr-143-ae`, `ibr-144-ae` | The seller's or buyer's address lacks street, city or emirate. | Complete `seller.address` / `buyer.address`. |
| `ibr-125-ae` | An item without a description. | `lines[].item.description`. |
| `ibr-167-ae` | An exempt line without an exemption reason code. | `lines[].vat.exemption_reason_code`. |
| `ibr-190-ae` | A standard-rated line or allowance not at 5 %. | `vat.rate` 5. |
| `ibr-184-ae`, `ibr-188-ae` | Goods without an HS classification. | `lines[].item.classifications` with `list_id` `HS`. |
| `ibr-166-ae`, `ibr-174-ae` | Reverse charge without the nature code or the GTIN. | `item.nature_code`, `item.standard_id`. |
| `ibr-cl-*` | A code not in its code list (currency, country, unit, payment means, reason). | The field `path` names. |
| `asp-ibt-034`, `asp-ibt-049` | Submission requires a registered UAE `0235:` sender and a valid UAE `0235:` receiver, published MoF predefined buyer endpoint (`0235:9900000097`/`98`/`99`), or cross-border Peppol EAS receiver (for a self-billed document a UAE receiver only). | `seller.endpoint`, `buyer.endpoint`. |

`403` when the issuer's endpoint is not a registered participant of your account, `413` when the body or its UBL
is too large, `415` for another `Content-Type`: as for XML ([API.md](API.md)).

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

The JSON model covers what PINT AE needs and what its examples use. It does not cover: more than one VAT
category on a line (1.0.5 allows it on out-of-scope documents only, 1.0.4 on all others), line-level delivery and document
references (despatch lines, line objects), prepaid payment details (only `paid_amount`), per-unit tax amounts, and
the UBL extension points. Send UBL for those. There is no JSON view of a received (inbound) document:
`GET /v1/documents/{id}/xml` gives its UBL.

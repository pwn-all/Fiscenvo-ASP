# Real-world errors

Mistakes and failures that occur in practice in Peppol and e-invoicing integrations, each turned into a test
with the behaviour the service must show: a clear error to the client, the right ebMS error to a peer, the
right retry decision, or acceptance when the variant is legitimate. Each row cites the specification or public
source it comes from and names its test.

Tests: `crates/asp/tests/real_world.rs` (`rwNN_…`), `crates/asp/tests/official_real_world.rs` (the PINT AE
mistakes against the official artefacts,
`cargo test -p fiscenvo-asp --test official_real_world -- --ignored`), and the outage suites (`chaos.rs`, `discovery.rs`,
`revocation.rs`, `user_cases_faults.rs`, `chaos_nodes.rs`, `chaos_docker.rs`) for failures of the network and of
our own infrastructure (docs/SECURITY-TESTS.md, "Outages"). The fuzz corpus is seeded from this catalogue
(`fuzz/examples/seeds.rs`).

Sources used below:

* [ebMS3] OASIS ebXML Messaging Services 3.0 Core, §6.7 (error codes EBMS:0001–0011, 0101–0103, 0201–0202):
  <https://docs.oasis-open.org/ebxml-msg/ebms/v3.0/core/os/ebms_core-3.0-spec-os.html>
* [AS4] OASIS AS4 Profile of ebMS 3.0, v1.0 (EBMS:0301 MissingReceipt, 0302 InvalidReceipt, 0303
  DecompressionFailure): <https://docs.oasis-open.org/ebxml-msg/ebms/v3.0/profiles/AS4-profile/v1.0/os/AS4-profile-v1.0-os.html>
* [P-AS4] Peppol AS4 Profile 2.0.3 (`PEPPOL:NOT_SERVICED`): <https://docs.peppol.eu/edelivery/as4/specification/>
* [phase4-402] phase4 pull request 402 (30 September 2026): phase4 answers a repeated MessageId with
  `EBMS:4001 DuplicateDetected`, also after its own backend failed and it had answered with an ebMS error:
  <https://github.com/phax/phase4/pull/402>; phoss-ap pull request 135 reports the same EBMS:4001 for resends:
  <https://github.com/phax/phoss-ap/pull/135>
* [SMP] Peppol SMP 1.4.0 and SML 1.3.0: <https://docs.peppol.eu/edelivery/>
* [RFC2045/2046/2387] MIME (base64 lines of at most 76 characters, boundary syntax, quoting, header case),
  multipart/related.
* [XML] W3C XML 1.0 (Fifth Edition) §2.11 (line ends), §4.3.3 and Appendix F (encodings, byte order mark);
  W3C XML Schema 1.1 Part 2 §3.3.3 (`xs:decimal` lexical space: no grouping separators, a period only).
* [PINT AE] PINT AE 1.0.5 (2026-11-17) and the official XSD/Schematron artefacts: <https://docs.peppol.eu/poac/ae/v1.0.5/>
* [ICD] Peppol code list ICD 0235 (UAE TIN, 10 digits; the 15-digit TRN is no participant identifier).
* [VAT-ER] UAE VAT Executive Regulation (Cabinet Decision 52 of 2017, as amended), Art. 59: a tax invoice
  carries a sequential or otherwise unique number identifying it.

## ERP exports (the client API)

| Id | Real-world mistake | Expected behaviour | Test |
| -- | ------------------ | ------------------ | ---- |
| RW-01 | UTF-8 byte order mark at the start (.NET `UTF8Encoding(true)`, Excel) [XML] | accepted | `rw01_to_rw07_…` |
| RW-02 | UTF-16 LE or BE ("Unicode" export on Windows) | `400`, "the document must be UTF-8" | `rw01_to_rw07_…` |
| RW-03 | `encoding="ISO-8859-1"` or `windows-1252` declared, even with ASCII content | `422`, rule `asp-xml` naming UTF-8 | `rw01_to_rw07_…` |
| RW-04 | windows-1252 bytes (é = 0xE9) in a document that claims UTF-8 | `400`, not UTF-8 | `rw01_to_rw07_…` |
| RW-05 | CRLF line ends throughout [XML §2.11] | accepted; the stored document is byte for byte what was sent | `rw01_to_rw07_…` |
| RW-06 | other namespace prefixes (`ns0:Invoice`, `b:` for cbc) | accepted (namespace-aware reading) | `rw01_to_rw07_…` |
| RW-07 | UBL namespace missing or misspelt (`…Invoice-2.1`) | `422`, rule `asp-root` | `rw01_to_rw07_…` |
| RW-08 | `charset` parameter, `text/xml`, mixed-case media type; UBL labelled `application/json`, octet-stream, form posts | XML variants accepted; our JSON document is `application/json` ([JSON-INVOICES.md](JSON-INVOICES.md)), so UBL labelled JSON gets `415` naming `application/xml`, as do the others | `rw08_to_rw10_…`, `client_api_extras::validate_answers_what_a_submission_would_and_stores_nothing` |
| RW-09 | empty body, a proxy's HTML error page, a PDF | `400`/`422`, never `5xx` | `rw08_to_rw10_…` |
| RW-10 | document above `MAX_DOCUMENT_BYTES` (an embedded scan) | `413 payload_too_large` **readable by the client**: the body is read and dropped before the answer, however large it is, so HTTP/1.1 clients get the 413, not a broken pipe (or a proxy's `502`) that they would retry for ever | `rw08_to_rw10_…` |
| RW-11 | the receiver's TIN under another scheme (GLN `0088`), the 15-digit TRN instead of the 10-digit TIN [ICD], spaces or dashes | `422` endpoint rule (stricter than the official rules on the TRN on purpose, `official_real_world`) | `rw11_to_rw15_…` |
| RW-12 | amounts like `1,050.00`, `1050,00`, `AED 1050.00` [XML Schema] | `422`, rule `asp-amount`, for every amount element (`PayableAmount` included), not only the totals | `rw11_to_rw15_…`, `ubl::tests::amounts_in_spreadsheet_formats_are_refused` |
| RW-13 | totals that do not add up after line-by-line rounding | `422`, `ibr-co-15` | `rw11_to_rw15_…` |
| RW-14 | `DocumentCurrencyCode` USD with amounts in AED (a template left unchanged) | `422`, `ibr-126` (amounts in another currency) | `rw11_to_rw15_…` |
| RW-15 | the same invoice number exported again under a new UUID after a timeout [VAT-ER] | `409` naming the first document (unique per issuer, kind and number: migration 0007); the idempotent repeat (same key and body) is `200` | `rw11_to_rw15_…` |

## PINT AE mistakes (official artefacts)

`official_real_world.rs` runs each against the official PINT AE 1.0.5 XSD and Schematron (all fail there, the
unchanged fixture passes) and checks our own validator never refuses what the official rules accept, except
RW-11's TRN-as-endpoint, which submission refuses on purpose (`ubl::submission_endpoints`).

| Id | Mistake | Caught by our Rust checks | Caught by the official artefacts |
| -- | ------- | ------------------------- | -------------------------------- |
| RW-50 | seller TRN missing | yes | yes |
| RW-51 | seller TRN with 14 digits | yes | yes |
| RW-53 | VAT rate 10 % on a standard-rated line | yes | yes |
| RW-54 | a tax category code from another country (`K`) | yes | yes |
| RW-55 | issue date as `15/12/2026` | yes | yes (XSD) |
| RW-56 | invoice type code not in the code list | yes | yes |
| RW-57 | UUID (BTAE-07) missing | yes | yes |
| RW-58 | currency code in lower case | yes | yes |
| RW-59 | three decimals in an AED amount | yes | yes |
| RW-60 | specification identifier of another country | yes | yes |
| RW-12/13 | see above | yes | yes |
| RW-61 | a credit note whose VAT breakdown does not add up to its VAT total (a duplicated `TaxSubtotal`) | yes, in both releases | 1.0.5 yes; 1.0.4 no (its credit-note selector misses `TaxTotal`) |

The PINT AE rules in Rust agree with the official artefacts (`crates/asp/tests/pint_differential.rs`), so the
service's own checks catch every one of them; the test fails if one is caught only by the official artefacts.

## Other access points sending to us (AS4)

| Id | Real-world case | Expected behaviour | Test |
| -- | --------------- | ------------------ | ---- |
| RW-20 | MIME as other stacks write it: unquoted `uuid:` boundaries (CXF), `----=_Part_…` with `=` and `.` (JavaMail), lower-case header names, a base64 attachment in 76-character lines [RFC2045], bare LF line breaks, preamble and epilogue, `start` parameter | accepted with a receipt | `rw20_…` |
| RW-21 | broken MIME: no closing delimiter, a boundary not in the body, no boundary | ebMS error **EBMS:0007 MimeInconsistency** [ebMS3], nothing stored | `rw20_…` |
| RW-22 | a sender whose certificate expired | EBMS:0101, unsigned (it is a stranger now) | `rw22_to_rw26_…` |
| RW-23 | a certificate from another CA (pilot PKI in production, self-signed) | EBMS:0101 | `rw22_to_rw26_…` |
| RW-24 | a receiver we do not serve (stale SMP entry at the sender) | EBMS:0004 `PEPPOL:NOT_SERVICED` [P-AS4] | `rw22_to_rw26_…` |
| RW-25 | SBDH receiver and invoice buyer differ (sender's mapping error) | receipt, then rejected as a business document (MLS RE), never stored for the wrong client | `rw22_to_rw26_…` |
| RW-26 | a retry after a lost receipt (same MessageId, signed and encrypted again) | a receipt each time, each a message of its own; one stored copy | `rw22_to_rw26_…` |

## What receiving access points answer us (the retry decision)

| Id | Answer | Expected behaviour | Test |
| -- | ------ | ------------------ | ---- |
| RW-30 | signed EBMS:0001, 0003, 0007, 0009, 0010, 0101, 0103, 0303, and 0004 with `PEPPOL:NOT_SERVICED` | final: the document `failed`, the code in the reason | `rw30_…` |
| RW-30 | signed EBMS:0004 without `PEPPOL:NOT_SERVICED` (the receiver's backend failed), 0005, 0006, 0201, 0202, 0301; EBMS:0102 (usually our cached copy of its certificate after it rotated keys) | retried with backoff | `rw30_…` |
| RW-31 | signed **EBMS:4001 DuplicateDetected** for our repeat [phase4-402] | after an attempt without an answer (the receipt was lost) or with an unsigned error: `sent`, the signed notice kept as evidence; after an attempt the receiver refused with a signed error: final, with the reason. The refusal is recorded by message when it arrives, or once the database takes it again: it holds after the database failed at that moment or before the attempt was recorded, after a `document-retry` once the job history is gone, and for each monthly report apart. What was refused each time that it went out goes as another message when it is sent again by hand | `rw30_…`, `rw31_…`, `undelivered::a_document_refused_each_time_goes_again_as_another_message` |
| RW-32 | unsigned errors, HTTP 5xx pages, HTML with 200, half answers, resets, hangs | retried with backoff, never final, never evidence | `chaos::a_receiving_access_point_that_is_down_…`, `owasp_api_top10::api10_…` |
| RW-33 | the receiver's certificate expired, was revoked, or is of a CA no longer trusted (its SMP still publishes it) | retried until it is replaced (3 days of attempts), not failed at once | `chaos::a_receivers_expired_certificate_…`, `discovery::a_receiver_whose_certificate_is_no_longer_trusted_…`, `revocation::a_receiver_whose_certificate_was_revoked_…` |
| RW-34 | the receiver renewed or rotated its certificate before our cached SMP answer expired: EBMS:0102, or answers signed with its new key | retried; the cached SMP answer is dropped on EBMS:0102 and marked due for refresh on unreadable or unsigned answers (preserving stale-if-error during an SMP outage) | `rw34_…`, `discovery::a_receiver_whose_cached_certificate_expired_…` |

## SMP and SML answers

| Id | Real-world case | Expected behaviour | Test |
| -- | --------------- | ------------------ | ---- |
| RW-40 | the SMP's `Certificate` with PEM armour or line breaks (SMPs storing what operators uploaded) | read | `rw40_…` |
| RW-41 | participant not in the SML (NXDOMAIN), unknown to its SMP (404), document type not registered | final for a document, told apart ("not registered", "unknown to its SMP", "cannot receive"); reports to a tax authority or to OpenPeppol, which exist, are retried | `discovery::unknown_unserved_and_unreachable_receivers_are_told_apart` |
| RW-42 | SML DNS failing (SERVFAIL) or silent, also with a resolver that has search domains (every Kubernetes pod) | retried | `discovery::a_failing_or_silent_sml_dns_…` |
| RW-43 | SMP down, hung, 500, half an answer, an HTML maintenance page with 200 | retried; a cached signed answer keeps traffic flowing meanwhile | `discovery::an_smp_that_is_down_…`, `discovery::while_the_receivers_smp_is_down_…` |
| RW-44 | SMP answer signed outside the Peppol SMP CA; by a certificate of that CA that has expired or was revoked | final; retried until it is renewed | `discovery::an_smp_answer_signed_outside_…`, `discovery::an_smp_whose_certificate_ran_out_…` |
| RW-45 | PINT AE registered under `peppol-doctype-wildcard` with and without the `*` (both in production registrations of UAE access points) | found either way; a starred pattern matches whole `@` parts only (`…@ae-1*` does not match `…@ae-10`) | `peppol::smp::tests::urls_and_wildcards`, `discovery_live` (opt-in) |
| RW-46 | the AE Tax Data Document registered under `peppol-doctype-wildcard` instead of the code list's `busdox-docid-qns` (one UAE access point) | not the identifier we look up for corner 5 | `peppol::smp::tests::urls_and_wildcards` |

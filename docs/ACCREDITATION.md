# Accreditation pack

What the UAE requires of an e-invoicing Accredited Service Provider, what this code provides, and what the
operator must do. Checked on **16 December 2026**.

**The governing decision is Ministerial Decision No. 168 of 2026** on the Eligibility Criteria and Accreditation
Procedure for Service Providers under the Electronic Invoicing System, in force from 1 October 2026 (Art. 20),
announced by the MoF on 9 October 2026. Its Art. 18 repeals Ministerial Decision No. 64 of 2025 "and its
amendments" (MD 56/2026 had amended it in May 2026). **Pre-approval no longer exists**: pre-approved providers had
30 days from 1 October 2026 to complete accreditation (Art. 19). The MoF service page still quotes MD 64 article
numbers in places; MD 168 governs.

Status column: **verified** = read in the primary source on the date above; **verified (secondary)** = only in a
reputable secondary source; **unverified** = inferred or not found.

## Sources

| Ref | Source | Date |
| --- | ------ | ---- |
| [MD168] | [Ministerial Decision No. 168 of 2026 (EN)](https://mof.gov.ae/wp-content/uploads/2026/10/Ministerial-Decision-No-168-of-2026-on-Eligibility-criteria-and-Accreditation-Procedure-EN-FINAL.pdf) | Oct 2026 |
| [MoF-news] | [MoF news: decision on accreditation of e-invoicing service providers](https://mof.gov.ae/en/news/ministry-of-finance-issues-decision-on-accreditation-of-einvoicing-service-providers-under-updated-regulatory-framework/) | 9 Oct 2026 |
| [MoF-service] | [MoF service: Accreditation of eInvoicing Service Providers](https://mof.gov.ae/en/services/accreditation-of-einvoicing-service-providers/) | page as of 16 Dec 2026 |
| [MoF-list] | [MoF list of accredited ASPs](https://mof.gov.ae/en/about-us/initiatives/einvoicing/einvoicing-accredited-service-providers-asps/) (92 ASPs) | 16 Dec 2026 |
| [MD243] | [MD 243/2025 on the Electronic Invoicing System](https://mof.gov.ae/wp-content/uploads/2025/10/Ministerial-Decision-no.-243-of-2025-on-the-Electronic-Invoicing-System.pdf), amended by [MD 197/2026](https://mof.gov.ae/wp-content/uploads/2026/10/Ministerial-Decision-No.-197-of-2026-–-Amending-Certain-Provisions-of-Ministerial-Decision-No.-243-of-2025-on-the-Electronic-Invoicing-System_En.pdf) | Sep/Oct 2025; Oct 2026 |
| [MD244] | [MD 244/2025 implementation timeline](https://mof.gov.ae/wp-content/uploads/2025/10/Ministerial-Decision-No.-244-of-2025-on-the-Implementation-of-the-Electronic-Invoicing-System.pdf), amended by [MD 66/2026](https://mof.gov.ae/wp-content/uploads/2026/05/Ministerial-Resolution-No.-66-of-2026-Amending-Certain-Provisions-of-Ministerial-Resolution-No.-244-of-2025-Regarding-the-Implementation-of-the-Electronic-Invoicing-System-En-20260514.pdf) | Sep/Oct 2025; 14 May 2026 |
| [Guidelines] | [UAE Electronic Invoicing Guidelines V2.1](https://mof.gov.ae/wp-content/uploads/2026/10/UAE-Electronic-Invoicing-Guidelines_En.pdf) | 25 Nov 2026 |
| [FTA] | [FTA: UAE e-Invoicing](https://tax.gov.ae/en/content/uae.einvoicing.aspx) | updated 27 Nov 2026 |
| [PA] | [OpenPeppol: Peppol Authorities](https://peppol.org/about/peppol-authorities/) (UAE: Ministry of Finance) | undated, read 16 Dec 2026 |
| [TDD] | [Peppol AE Tax Data Document 1.0.5](https://docs.peppol.eu/poac/ae/v1.0.5/ae-tdd/) | 17 Nov 2026 |
| [KPMG] | [KPMG TaxNewsFlash on ASP accreditation rules](https://kpmg.com/us/en/taxnewsflash/news/2026/12/uae-e-invoicing-rules-service-provider-accreditation.html) (secondary) | 11 Dec 2026 |

## Requirements mapped

| # | Requirement | Source | Status | This code provides | The operator must |
| - | ----------- | ------ | ------ | ------------------ | ----------------- |
| 1 | Provide e-invoicing services only after obtaining Accreditation | MD168 Art. 3(1) | verified | – | Apply through the MoF portal (UAE PASS login, [portal](https://einvoicing.mof.gov.ae/SelfService/mycases/show/portal)); no fee; MoF decides within 90 business days (Art. 11). |
| 2 | Be an active **Peppol-certified Service Provider** that completed the OpenPeppol conformance tests; keep that status; comply with the Peppol Interoperability Framework, the **PASR** and **PINT AE** per the Data Dictionary | MD168 Art. 4(1)(a), 6(1)–(4) | verified | A complete Peppol AS4 access point, SMP, MLS and Peppol Reporting in Rust; PINT AE 1.0.5 checks; interoperability tests with Oxalis-NG (docs/ARCHITECTURE.md) | Sign the Peppol Service Provider Agreement (with the MoF as UAE Peppol Authority [PA]); pass the Peppol Testbed with test certificates; obtain production certificates; obtain and implement the PASR (not public). |
| 3 | Signed Service Provider Agreement with OpenPeppol or another Peppol Authority (application document) | MoF-service | verified | – | Upload it with the application. |
| 4 | The PSP Product has been in operation for at least **2 years**; the SP or a third party has relevant experience; third-party products and outsourcing allowed, SP keeps full responsibility | MD168 Art. 4(2)(b)–(c) | verified | – | **This is a new product.** Either rely on a third party's product/experience as Art. 4(2) allows, or ask for a waiver under Art. 4(3). Discuss with the MoF before applying. |
| 5 | UAE-incorporated entity, or foreign entity licensed to do business in the State | MD168 Art. 5(1) | verified | – | Trade licence (document 1). |
| 6 | Paid-up capital ≥ AED 50,000; audited financial statements | MD168 Art. 5(2)–(3) | verified | – | Documents 2 and audited accounts. |
| 7 | **ISO 22301** business continuity (or within 3 months after financial year end) | MD168 Art. 5(4) | verified | Stateless replicas, PostgreSQL as the only state, retried jobs, backup and restore runbook (docs/OPERATIONS.md) | Certify the organisation; run DR tests. |
| 8 | Corporate Tax registration, and VAT registration where mandatory | MD168 Art. 7 | verified | – | Certificates. |
| 9 | **Multi-factor authentication** | MD168 Art. 8 | verified | API access by per-client API keys (hashed, scoped, revocable, rate-limited); no interactive users in this service; operator commands only on the host | MFA for every operator and administrator account (cloud console, bastion, database, secrets manager); describe it (document 9). |
| 10 | **Encryption in transit and at rest** | MD168 Art. 8 | verified | AS4 message signing and encryption (AES-128-GCM / RSA-OAEP); outbound TLS (rustls); every document, TDD, receipt, event detail and webhook payload sealed with XChaCha20-Poly1305 under keys from the environment; API keys hashed | TLS on every public listener; disk and backup encryption; keys in a KMS; describe it (document 10). |
| 11 | Regular **security monitoring** | MD168 Art. 8 | verified | JSON logs without document contents or secrets; Prometheus metrics; health endpoints | SIEM, alerting, vulnerability management; describe it (document 11). |
| 12 | Valid **ISO/IEC 27001** certification for the PSP Product | MD168 Art. 8 | verified | Security design notes (docs/ARCHITECTURE.md) and tests usable as ISMS evidence | Certify the ISMS covering this product (document 12). |
| 13 | Comply with end-user-specific hosting, storage, archival and **residency** requirements (national cloud security policy, CII protection policy) | MD168 Art. 8(5) | verified | Retention setting, archive export, no external services needed at run time besides Peppol peers | Host in a UAE region (docs/OPERATIONS.md); per-client residency in contracts. There is no blanket UAE-hosting rule for every client, and MD 197/2026 removed "within the State" from the storage rule [MD243]. |
| 14 | **SOC 2 Type II** | – | unverified (not required) | – | Not in MD 168 or the MoF document list; optional for customers who ask. |
| 15 | Self-declaration: no liquidation, litigation or blacklisting; **100 free e-invoice exchange and reporting services per year per end user**; confidentiality | MD168 Art. 9, Schedule 1 | verified | Per-client accounts and per-document records make the free allowance measurable | Sign Schedule 1; implement billing that honours the free 100. |
| 16 | Insurance with a UAE insurer: professional indemnity ≥ AED 2.5m, crime ≥ AED 5m, cyber ≥ AED 5m | MD168 Art. 10 | verified | – | Policies (document 15). |
| 17 | **Testing**: OpenPeppol interoperability (PINT AE) and FTA end-user verification testing; then Tax Data reporting testing, OpenPeppol services testing, production PKI certificate, EmaraTax production end-user verification API, trial onboarding, production Peppol trial, production trial run with the FTA | MD168 Art. 12 | verified | PINT AE validation, TDD generation and reporting over Peppol (TDDs pass the official AE TDD 1.0.5 Schematron), MLS, Peppol Reporting | Run each test with the MoF/FTA; get `FTA_C5_PARTICIPANT` and test data. **EmaraTax end-user verification API is not implemented** (not publicly specified). |
| 18 | Accreditation valid **2 years**; renewal applied for ≥ 70 business days before expiry; MoF may use an independent third party | MD168 Art. 13, 15 | verified | – | Calendar renewal; keep evidence current. |
| 19 | MoF may request any relevant information or records | MD168 Art. 14 | verified | Event history per document, sealed archive, export | Respond within the timeline set. |
| 20 | Termination: voluntary exit only after offboarding all end users; notify end users within 5 business days | MD168 Art. 16 | verified | Client archive export (`/v1/archive/export`) for offboarding | Offboarding plan. |
| 21 | Application documents (15): trade licence, capital, CT certificate, legal representative authorisation, e-invoicing experience, signed Peppol SP Agreement, ISO 22301, **technical environment design**, MFA details, encryption details, security monitoring details, ISO 27001, support and maintenance, **update/upgrade procedures**, insurance | MoF-service | verified | docs/ARCHITECTURE.md (environment design, encryption), docs/OPERATIONS.md (operations, upgrades via rolling restart and migrations) as a base | Complete and adapt to the real deployment. |
| 22 | Report the Tax Data Document to corner 5; C2 reports in parallel with the exchange; C3 reports after successful validation, and if validation fails notifies C2 and C5 | Guidelines; FTA; TDD | verified | TDD role 01 on send, role 02 on valid receipt, type `F` (TDS) plus MLS `RE` on failed validation; retried until delivered | Confirm corner-5 details in the PASR. |
| 23 | Reporting **deadline** | MD243 Art. 6(6) ("within the timeline prescribed by the Minister") | unverified | Reports immediately, retries for days | Watch for the ministerial instrument; none found. |
| 24 | Issue and transmit invoices within **14 business days** of the transaction | MD243 (as amended by MD 197/2026) | verified | Immediate processing | Inform clients. |
| 25 | Notify clients and the FTA of disruptions (e-invoicingsupport@tax.gov.ae) and send delayed documents after restoration | Guidelines §15.4; FTA | verified | Durable job queue with retries; metrics to detect | Incident procedure (docs/OPERATIONS.md). |
| 26 | Keep transaction logs per the OpenPeppol agreement and PASR; tell clients without undue delay when FTA transmission succeeds | Guidelines §16.2 | verified | Per-document events; webhook on `fta_state` changes | – |
| 27 | Each business uses the **same ASP for sending and receiving** | FTA | verified | Participants registered per client for both directions | – |
| 28 | Participant identifier `0235:<TIN>` (first 10 digits of the TRN); MoF predefined endpoints `0235:9900000097` (deemed supply), `…98` (buyer outside the system), `…99` (export); the ASP registers the participant after the client onboards through EmaraTax | Guidelines; Peppol code list 9.8 | verified | `POST /v1/participants` (scheme 0235 checked); report-only handling of the predefined endpoints | Verify each client in EmaraTax before registering (API not implemented, see 17). |
| 29 | Retention: Tax Procedures period (5 years; 7 or **15 years** for real estate) | Cabinet Decision 74/2023 Art. 3; VAT Executive Regulation Art. 71(2); MD243 Art. 11 | verified (15-year precedence for VAT: unverified, inferred) | `RETENTION_YEARS`, purge off by default | Set retention per client and sector. |
| 30 | Implementation timeline: revenue ≥ AED 50m appoint an ASP by 30 Oct 2026, live 1 Jan 2027; < AED 50m by 31 Mar 2027, live 1 Jul 2027; government 31 Mar 2027 / 1 Oct 2027 | MD244 as amended by MD 66/2026 | verified | – | Plan onboarding capacity. |
| 31 | Peppol MLS: receive in production by 2027-02-28, send mandatory with SLA from 2027-03-31 | Oxalis-NG wiki and vendor blogs | verified (secondary) | MLS sending and receiving, 10-minute AB/AP policy inside the 20-minute SLA | Confirm dates with OpenPeppol. |
| 32 | Peppol Reporting (TSR, EUSR) monthly within 15 days | Peppol Reporting SP Operational Guideline 1.0.2 (2024-01-15) | verified | Monthly job; reports pass the official Schematron | Testbed "Reporting Specification Conformance" self-assessment. |

## Gaps this code does not close

* EmaraTax end-user verification API (requirement 17, 28).
* The PASR's UAE-specific rules (requirement 2): obtain the document from the MoF and review this implementation
  against it.
* Run-time official Schematron validation (docs/ARCHITECTURE.md, open question 1).
* Two years of operation (requirement 4).

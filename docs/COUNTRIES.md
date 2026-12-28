# Countries

What `COUNTRY` presets, what the operator has to obtain, and what this release does not do. Written from
`asp::country`; `fiscenvo-asp country <code>` prints the same. The plan for the rest is [ROADMAP.md](ROADMAP.md), the
settings are in [CONFIGURATION.md](CONFIGURATION.md#country), the way through the Testbed is [TESTBED.md](TESTBED.md).

Everywhere: OpenPeppol membership, a service provider agreement with the country's Peppol authority, the OpenPeppol testbed (docs/TESTBED.md), production certificates, ISO/IEC 27001 or a recognised equivalent (from 2027-01-01 before the first production certificate, for everyone by 2027-10-01), and a checked record of every company you serve, checked again every year (docs/OPERATIONS.md, "Who your end users are").

Documents come in as UBL; those of `pint-ae`, `bis-billing-3`, `xrechnung` and `nlcius` also as JSON
([JSON-INVOICES.md](JSON-INVOICES.md)).

## United Arab Emirates (`AE`)

* Specifications: `pint-ae`. MLS: `ALWAYS_SEND`.
* Participants: `0235` only.
* The operator obtains or does:
  * accreditation by the Ministry of Finance and the FTA (docs/ACCREDITATION.md)
  * every client's explicit consent before it is registered, and a check of its TIN in EmaraTax
* Not in this release:
  * the EmaraTax end-user verification API of MD 168/2026 (it is not public yet): you check by hand who owns a TIN

## Australia (`AU`)

* Specifications: `pint-aunz`. MLS: `ALWAYS_SEND`.
* Participants: `0151`.
* The operator obtains or does:
  * the ATO's accreditation: due diligence, insurance, security questionnaire, yearly review
  * an entry in the Peppol Directory for every client that agrees (A-NZ Guidance Note 09): "directory": true in its claim
  * a documented process of identifying clients (A-NZ Guidance Note 10): the ABN active in the Australian Business Register, e-mail and phone, checked yearly
* Not in this release:
  * the registration date on a business card, beside name and country (A-NZ Guidance Note 09)

## Austria (`AT`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `9914`, `9915`.

## Belgium (`BE`)

* Specifications: `bis-billing-3`. MLS: `FAILURE_ONLY`.
* Participants: `0208`, `9925`. In the Peppol Directory: `0208`.
* The operator obtains or does:
  * a service provider agreement with FPS Finance (Peppol authority from 2027-01-01)
  * registration with the Centre for Cybersecurity Belgium (NIS2)
* Not in this release:
  * a company's other identifiers on its business card (PASR V2, a release candidate, wants one card for all of them)
  * tax reporting from 2028: no specification is published yet

## Denmark (`DK`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `0184`, `0198`, `0096`, `0088`.
* The operator obtains or does:
  * the Danish register of access points where bookkeeping systems need Nemhandel
* Not in this release:
  * Nemhandel (OIOUBL 2.1 over its own eDelivery network)

## Estonia (`EE`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `0191`, `9931`.

## Finland (`FI`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `0216` only.
* The operator obtains or does:
  * public bodies: the Finnish ACL register
  * a check of every business ID in the YTJ register, and of the signatory's right to represent the company by the trade register's extract or an equivalent document

## Germany (`DE`)

* Specifications: `xrechnung`, `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `9930`, `0204`, `0246`. In the Peppol Directory: `0204`.
* Not in this release:
  * XRechnung in the CII syntax, the XRechnung Extension and ZUGFeRD
  * the contact data that the authority recommends on a public body's business card, beside name and country

## Iceland (`IS`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `0196`.

## Ireland (`IE`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `9935`.
* Not in this release:
  * reporting to Revenue from 2028-11-01: no specification is published yet

## Japan (`JP`)

* Specifications: `pint-jp`, `pint-jp-nontax`. MLS: `ALWAYS_SEND`.
* Participants: `0221`, `0188`.
* The operator obtains or does:
  * the Digital Agency's interview and agreement

## Latvia (`LV`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `0218`, `9939`.
* Not in this release:
  * filing invoice data with the tax service VID within 5 working days (its API description needs an account)

## Lithuania (`LT`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `0200`, `9937`.

## Luxembourg (`LU`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `0240`, `9938`, `9918`.

## Malaysia (`MY`)

* Specifications: `pint-my`. MLS: `ALWAYS_SEND`.
* Participants: `0230`.
* The operator obtains or does:
  * MDEC's accreditation (a company of at least a year, paid-up capital, ISO/IEC 27001)
  * an account at the Malaysian SMP: you register identifiers there, not at your own SMP; the service sees when one is published
  * for MyInvois (MYINVOIS_CLIENT_ID): an ERP client id, every client's appointment of you as intermediary, a signing certificate of a licensed Malaysian CA
* Not in this release:
  * registration at the Malaysian SMP from here (its interface is not public)

## Netherlands (`NL`)

* Specifications: `nlcius`, `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `0106`, `0190`, `9944`.
* The operator obtains or does:
  * ISO/IEC 27001 or a registered IT auditor's memorandum, already required

## New Zealand (`NZ`)

* Specifications: `pint-aunz`. MLS: `ALWAYS_SEND`.
* Participants: `0088`.
* The operator obtains or does:
  * MBIE's agreement and tests (shorter for a provider accredited in Australia)
  * a documented process of identifying clients (A-NZ Guidance Note 10): the NZBN registered, e-mail and phone, checked yearly
  * an entry in the Peppol Directory for every client that agrees (A-NZ Guidance Note 09): "directory": true in its claim
* Not in this release:
  * the registration date on a business card, beside name and country (A-NZ Guidance Note 09)

## Norway (`NO`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `0192`.
* The operator obtains or does:
  * public bodies: the central SMP ELMA
  * a check of every organisation number in the Brønnøysund register, again and again: who is deleted there has to be removed
  * a power of attorney of whoever signs for a company

## Oman (`OM`)

* Specifications: `pint-om`. MLS: `ALWAYS_SEND`.
* Participants: `0248` only.
* The operator obtains or does:
  * the OTA's accreditation: an Omani commercial registration with an IT activity, two years of operation, paid-up capital of OMR 6,000, ISO/IEC 27001, the Omani test suite
  * the participant identifier of the OTA's corner 5, for OM_C5_PARTICIPANT (reports are mandatory from 2027-04-01 for annual supplies above OMR 5 million, from 2027-10-01 for the others)
  * every client connects its account to you in the Fawtara portal, which is its consent: only then can the service register it at the OTA's SMP
* Not in this release:
  * the QR code and the seller's UUID of a consumer's receipt: your client's system makes them

## Singapore (`SG`)

* Specifications: `pint-sg`. MLS: `ALWAYS_SEND`.
* Participants: `0195`.
* The operator obtains or does:
  * IMDA's accreditation, renewed yearly
  * every client's explicit consent, and its Corppass check at the national SMP, before it is registered
  * an account at the national SMP: you register identifiers there, not at your own SMP; the service sees when one is published
  * for IRAS (IRAS_REPORTING): an API key of APEX, IRAS's admission to its API, and every client's activation of the submission at the national SMP
* Not in this release:
  * the data that IRAS wants beside the sales sent here over Peppol: purchases, sales to buyers outside Peppol, petty cash, and the correction of what IRAS refused
  * registration at the national SMP from here (it has an API)
  * SG Peppol BIS Billing 3.0, Invoice Response, Advanced Ordering and Order Balance, which IMDA tests

## Slovakia (`SK`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `0245` only.
* The operator obtains or does:
  * the Slovak accreditation as a digital postman: a company established in the EU, the Slovak testbed
  * the participant identifier of the Financial Administration's corner 5, for SK_C5_PARTICIPANT (reports are mandatory from 2027-01-01)
* Not in this release:
  * registration at the national SMP from here (its interface and token are not public): you do it there, the service sees when an identifier is published

## Slovenia (`SI`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `9949`.
* Not in this release:
  * e-SLOG 2.0 and the duties of listed providers (from 2027-04-01)

## Sweden (`SE`)

* Specifications: `bis-billing-3`. MLS: `ALWAYS_SEND`.
* Participants: `0007`, `0088`.

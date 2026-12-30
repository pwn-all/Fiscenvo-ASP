# Roadmap: one ASP, any country

The goal: the operator sets `COUNTRY`, and the service takes that country's specifications, identifiers and defaults,
starts the tax authority connection the country needs, and says what the operator still has to obtain.

Facts checked on 2026-12-26 in the primary sources linked below. The status words are used strictly:

| Word | Meaning |
| ---- | ------- |
| **Supported** | Built, tested here against the official artefacts and a local stand-in for every remote party |
| **Planned** | Specified from public primary sources; not built |
| **Blocked** | A document, account or certificate we do not have is needed first; the tables or "Open questions" name it |

Nothing here means *accredited*: a tax or Peppol authority accredits an operator, never software
([ACCREDITATION.md](ACCREDITATION.md)). Products can earn an
[eDelivery conformance certificate](https://ec.europa.eu/digital-building-blocks/sites/spaces/DIGITAL/pages/467110150/eDelivery+AS4+conformant+solutions)
from the European Commission; this one has none yet.

## Principles

1. **One switch.** `COUNTRY` is a preset: it sets the defaults of the other settings, each of which can still be set by
   hand. One installation can serve participants of several countries. `COUNTRY=AE` (the default) exchanges and
   reports what the UAE service did before.
2. **A duty follows the participant we serve**: its country, the direction and the kind of document, not the
   specification alone (the same BIS invoice is reported in Slovakia and only delivered in Belgium). What a country
   requires cannot be left out by mistake in production.
3. **Official rules, never an imitation of them.** Documents are checked for the structure of the UBL 2.1 XSD and by the published Schematron. Only PINT AE's rules are our own code, held to the published ones by a differential test. A rule set
   that did not run accepts nothing.
4. **What we could not confirm is not in the code.** It is a setting without a default, or it is in "Open questions".
5. **One network profile per endpoint.** Peppol stays strict; a looser eDelivery profile is never reachable there.

## Waves

| Wave | Content | Tested by |
| ---- | ------- | --------- |
| 1. Country (built) | `COUNTRY`, `fiscenvo-asp country`, participant identifier checks, BIS Billing 3.0, XRechnung, NLCIUS, the PINT specifications of the EU, Singapore, Malaysia, Australia, New Zealand and Japan | code list 9.8 and the check-digit functions of the official Schematron |
| 2. Official rules (built) | The published validation rules of every specification but PINT AE (its rules are built in), fetched by version and checksum, run in the service itself | the same verdicts as Saxon-HE, valid and invalid documents |
| 3. Malaysia (built) | MyInvois clearance before the Peppol delivery: conversion, signature (JSON 1.1), submission, polling, cancellation; the validated reference in PINT MY | the signature of the official JSON samples reproduced (by hand); an emulator of the public API contract |
| 4. eDelivery (built) | The EC eDelivery AS4 1.x profile on an endpoint of its own, between configured partners: agreements, party types, one payload with or without SBDH, compressed or not, the three key references | Domibus and phase4, both directions |
| 5. Corner 5 beyond the UAE (built) | Tax Data Documents of Oman and Slovakia, PINT OM, corrections, withdrawals and cancellations; registration at the national SMPs (Oman's over its API, the others seen in the network) | official Schematron, examples and UUID test vectors, the official XSD (by hand); stand-ins for corner 5 and the SMPs |
| 6. Singapore (built) | The invoice data submission to IRAS after delivery (flow 1A: sales sent over the network) | an emulator of the IRAS API v2.0 contract |
| 7. National platforms | See "After that" | per platform |

Message Level Status, statistics reporting (TSR, EUSR), revocation checks and the SML are part of the access point
already. Interoperability with Oxalis-NG and phase4 (phoss-ap) is tested after every wave, with Domibus since wave 4.

What takes longest is not software. Accreditation, certificates and national SMP access should be applied for before the
first wave is installed: Slovakia requires a company established in the EU and its accreditation, Oman a local presence,
Australia evidence of its own, Singapore's accreditation also tests documents this software does not have (Invoice
Response, Advanced Ordering, Order Balance).

## Next releases

2.1 has what Peppol and the tax authorities ask of an accredited provider, 2.2 what somebody needs who connects software
([RELEASES.md](RELEASES.md)). No further release is scheduled: these wait for somebody who needs them, or for a text that is not
published.

| What | Begins with |
| ---- | ----------- |
| The page that EmaraTax sends a UAE company to | the FTA's description of the interface |
| Usage counted for bills, with the UAE's 100 free documents a year | the first operator who bills by it |
| Cancellations and rejections that are made in the MyInvois portal | the first Malaysian operator |
| A check that every stored document still opens, and sealing old ones with a new key | the first restore in production |
| Events of all companies of a partner in one feed | software that cannot take webhooks |
| `deploy/k8s` and the Compose file without an SMP of one's own (until then: [DEPLOYMENT.md](DEPLOYMENT.md#the-services)) | the first operator for Malaysia, Oman, Singapore or Slovakia alone |
| Strictly the oldest first, also when thousands of reports wait for a slow corner 5 (now about every second one; tried with 7 489, of which 24 came later than 15 minutes for that reason) | an authority whose access point takes many seconds for each report |
| Invoice Response | an operator in Singapore, or bookkeeping software in Denmark |
| ZUGFeRD and CII | a German operator |
| EN 16931:2026 | CEN's and KoSIT's files; accepted beside the 2017 edition from 2027-10-01 |

## Countries

Every Peppol operator also needs
OpenPeppol membership, a service provider agreement and certificates; from 2027-01-01 the first production certificate
needs ISO/IEC 27001 or a recognised equivalent, and every provider needs it by 2027-10-01.

| Country | Duty | Specifications | Beyond the exchange | Wave |
| ------- | ---- | -------------- | ------------------- | ---- |
| United Arab Emirates | from 2027 in phases | PINT AE | FTA corner 5; end-user verification at EmaraTax: its API is not public | Supported, EmaraTax blocked |
| Belgium | B2B since 2026-01-01 | BIS Billing 3.0 | end users in the Peppol Directory (reporting 2028: format not published) | 1–2 |
| Germany | B2B: receiving since 2025; issuing from 2027 (prior-year turnover above EUR 800,000, except agreed EDI), all from 2028; small businesses exempt from issuing | XRechnung 3.0, BIS Billing 3.0 | public bodies are addressed by Leitweg-ID, and in the Peppol Directory | 1–2 (UBL; CII later) |
| Netherlands | B2G | NLCIUS and BIS Billing 3.0 | every receiver must be registered for NLCIUS | 1–2 |
| Norway | B2B issuing from 2027-01-01, to buyers registered in ELMA or another Peppol SMP; receiving from 2030 | BIS Billing and Self-Billing 3.0 | public bodies are in the ELMA SMP | 1–2 |
| Austria, Denmark (Peppol), Estonia, Finland, Iceland, Ireland, Lithuania, Luxembourg, Slovenia, Sweden | B2G; B2B dates differ | BIS Billing 3.0 | – (Ireland: reporting 2028, format not published; Slovenia: e-SLOG 2.0 and the duties of listed providers from 2027-04-01, not built) | 1–2 |
| Latvia | B2G; B2B 2028 | BIS Billing 3.0 | filing with VID within 5 working days: API description is behind a login | 1–2, filing blocked |
| Australia, New Zealand | government | PINT A-NZ | – | 1–2 |
| Japan | voluntary | PINT JP (standard, self-billing, non-registered) | – | 1–2 |
| Malaysia | MyInvois: the last phase began 2026-01-01, later dates for newer businesses, exempt below RM 3 million | PINT MY | IRBM validation, before the delivery in the PINT MY process; the national SMP | 3; registering at the SMP from here blocked |
| Singapore | GST InvoiceNow, in phases | PINT SG | IRAS submission; the national SMP. Purchases, sales off the network and petty cash are reported too, from the accounts: not by an access point alone | 6 (sales sent over the network); the SMP's API planned |
| Oman | from 2027-04-01 (supplies above OMR 5 million), all from 2027-10-01 | PINT OM | OTA corner 5; the authority's SMP | 5 |
| Slovakia | from 2027-01-01 | BIS Billing 3.0 | FS SR corner 5; the national SMP and its token | 5; registering at the SMP from here blocked |

## eDelivery and its networks

| Network | Differs from Peppol AS4 in | Wave |
| ------- | -------------------------- | ---- |
| EC eDelivery AS4 1.x (Domibus and phase4 with their own configurations) | agreement, party types, `SubjectKeyIdentifier` and `IssuerSerial` key references; one payload in a message (several only when a network needs them: not built) | 4 |
| Croatia, eRačun | signed but not encrypted; other agreement, SBDH values, SMP dialect; its certificates | 7, with the fiscalisation it is useless without |
| Denmark, Nemhandel | XAdES in the SBDH, OIOUBL 2.1, MitID certificates | 7 |
| United States, DBNAlliance | AES-256, XHE envelope, SMP 2.0 | 7, no duty |
| EC eDelivery AS4 2.0 | Ed25519 and X25519, two certificates | when a target network sets a date; Peppol has set none |

## After that: national platforms

Ordered by duty in force, public specification, and what can be proven without an account.

| Country | Platform | Public | Blocked by |
| ------- | -------- | ------ | ---------- |
| Croatia | fiscalisation (SOAP, XAdES), eRačun AS4 | yes | a qualified certificate with the OIB (EU trust service provider); conformance with the tax administration |
| Poland | KSeF 2.0, FA(3) | yes; the test system takes self-signed certificates | – |
| Romania | RO e-Factura (ANAF REST, OAuth) | yes | a qualified certificate registered with ANAF |
| Saudi Arabia | ZATCA phase 2 | yes, with an integration sandbox | onboarding per taxpayer |
| Italy | SdI | yes | accreditation of the channel |
| France | approved platforms (PA), Peppol with national rules | yes | registration as a PA |
| Spain | B2B: Order HAC/1028/2026 in force since 2026-10-06; from 2027-10-06 (turnover above EUR 8 million) and 2028-10-06 | yes, some technical files are drafts | the final technical files |
| Bulgaria | decentralised exchange over eDelivery AS4, UBL and CII, by law | not yet | implementing rules, due 2027-07-01 |
| Greece, Hungary, Serbia, Portugal, Turkey, Egypt, Jordan, Kenya, Nigeria, Taiwan | own APIs | varies | a decision that somebody needs them |

## Dates the software must follow

| Date | What |
| ---- | ---- |
| 2027-02-22 | BIS Billing 3.1.0 and NLCIUS 2.0.3.14 mandatory |
| 2027-02-28 | Message Level Status: every access point receives it, and every provider has passed the Testbed's MLS suite ([TESTBED.md](TESTBED.md#the-mls-suite-due-by-28-february-2027)) |
| 2027-03-08 | PINT A-NZ 1.1.4, PINT EU 1.1.2, PINT JP 1.2.0, PINT MY 1.3.2, PINT SG 1.5.0 mandatory |
| 2027-03-31 | Message Level Status: sending mandatory; Message Level Response ends 2027-05-01 |
| 2027-07-31 | XRechnung 3.0 stays in force at least until then; 4.0 is a draft |

## Open questions

What would settle each is a document or an account, not more code.

| Question | Settled by |
| -------- | ---------- |
| The corner 5 participants of Oman and Slovakia: a pattern is published, the exact value is not confirmed by a second source | the authority, when it onboards the operator (`OM_C5_PARTICIPANT` and `SK_C5_PARTICIPANT` have no default) |
| The UUID of an Omani invoice: the architecture (1.0.5, §11.2.3, with a test vector) takes the totals as they are written, the 72 samples of PINT OM and the Tax Data Document 1.0.2 take them with three decimals. The rules check neither. We compute it by the text, only where the client gave none; with three decimals both agree | the Oman Tax Authority |
| Oman: from when the authority takes the Tax Data Document 1.0.2. It wants both registrations of a seller who has two; 1.0.1, in force, refuses the second. We send the one of VAT | OpenPeppol, the Oman Tax Authority |
| Slovakia: whether the report of a corrected invoice (`R`) repeats the UUID of the report it replaces. We repeat it, as Oman's text asks for its own | the Financial Administration; the Slovak architecture 1.2.2 awaits its final approval |
| Interfaces of the Malaysian and Slovak national SMPs | MDEC; the Financial Administration of Slovakia |
| MyInvois itself: our submissions are proven against an emulator and the SDK's samples only; an intermediary's certificate of a foreign operator; rejection on behalf of a buyer | an account in the MyInvois sandbox, a certificate of a licensed Malaysian CA |
| IRAS itself: our submissions are proven against an emulator only. After a lost answer we take `DUPLICATE_RECORD` for "it has it" and ask for the acknowledgement; the text does not say it so. Rate limits are not published | the IRAS sandbox |
| UAE: whether the number of an invoice that was refused, withdrawn or cancelled may be used again (it stays taken here), and until when its report has to be withdrawn | the Ministry of Finance, the FTA |
| UAE: an invoice whose report was refused, that could then not be delivered, and that goes out again. The architecture (1.0.5, table 16.3) wants a corrected report (`R`) when the invoice was valid, and a new beginning (`S`) when its receiver has refused it too. We begin anew with `S` | the FTA |
| UAE: a document for a buyer whom nobody serves here. The architecture (1.0.5, §7.1.2) wants a negative MLS and a report `F`, Peppol's AS4 profile (§4.4) a refusal of the message at once, which is what we do | the Ministry of Finance, OpenPeppol |
| Whether the receiver's access point may wait for the receiver's acknowledgement before its positive MLS (`MLS_GRACE_SECONDS`, 5 minutes): rule MLS-4 of the Network Policy forbids intentional delays | OpenPeppol |
| MLS policies: Germany asks for `ALWAYS_SEND`; Luxembourg's and Belgium's texts are release candidates | the approved PASRs |
| The Peppol Directory: the texts that want participants there, Belgium's PASR V2 (a card with all identifiers of a company; ours has the one it is registered under) and Germany's 1.1.1, are release candidates; A-NZ Guidance Note 09 takes it for mandatory, Australia's and New Zealand's PASRs of 2025-03-20 do not. Its indexer has seen no certificate of ours that it knows | the approved PASRs; the ATO and MBIE; a Peppol test SMP certificate |
| Croatia: whether `eb:AgreementRef` is required, and other contradictions between text and samples | the test portal of the tax administration |
| Consent to redistribute the OpenPeppol Schematron files (they are fetched, never shipped) | OpenPeppol |

## Sources

OpenPeppol: [specifications and dates](https://peppol.org/documentation/technical-documentation/post-award-documentation/),
[code lists](https://docs.peppol.eu/edelivery/codelists/),
[authority specific requirements](https://peppol.org/documentation/governance-documentation/peppol-authority-specific-requirements/),
[Slovak Tax Data Document](https://docs.peppol.eu/tdd/sk/v1.1.0/).
Oman: [PINT OM and Tax Data Document](https://docs.peppol.eu/poac/om/), [Decision 189/2026](https://qanoon.om/p/2026/ta20260189/).
Malaysia: [MyInvois SDK](https://sdk.myinvois.hasil.gov.my/), [PINT MY](https://docs.peppol.eu/poac/my/).
Singapore: [IMDA InvoiceNow](https://www.imda.gov.sg/how-we-can-help/nationwide-e-invoicing-framework),
[IRAS GST InvoiceNow Requirement](https://www.iras.gov.sg/taxes/goods-services-tax-(gst)/gst-invoicenow-requirement).
eDelivery: [AS4 1.16](https://ec.europa.eu/digital-building-blocks/sites/display/DIGITAL/eDelivery+AS4+-+1.16),
[AS4 2.0](https://ec.europa.eu/digital-building-blocks/sites/display/DIGITAL/eDelivery+AS4+-+2.0),
[Domibus](https://docs.edelivery.tech.ec.europa.eu/domibus/5.2.2/).
Germany: [XRechnung](https://xeinkauf.de/xrechnung/versionen-und-bundles/). Norway:
[Regulation 1913](https://lovdata.no/dokument/LTI/forskrift/2026-09-25-1913). Poland:
[KSeF API](https://github.com/CIRFMF/ksef-docs). Croatia: [Porezna uprava](https://porezna.gov.hr/).

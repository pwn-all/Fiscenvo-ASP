# Architecture

Fiscenvo ASP is the software of an e-invoicing service provider: it takes invoices and credit notes from client software
(corner 1), validates them, delivers them over Peppol as corner 2, receives documents for its clients as corner 3, and does
what the tax authority of the country asks for. In the UAE, for which it was made, that is a report to the FTA's corner 5,
a Peppol AE Tax Data Document (TDD); `COUNTRY` sets it up for 22 other countries ([COUNTRIES.md](COUNTRIES.md)).
[Fiscenvo](https://github.com/pwn-all/Fiscenvo) connects to it with its generic `http` ASP connector; any ERP can use
the same API ([API.md](API.md)).

Everything is Rust: the service core (`crates/asp`), four service binaries that scale independently on it
(`asp-api`, `asp-ap`, `asp-smp`, `asp-worker`; "Scaling" below), the operator's tool (`fiscenvo-asp`, which also
runs everything in one process for development), one library with the whole Peppol stack (`crates/peppol`) and the
engine that runs the official rules of every specification but PINT AE (`third_party/`, MIT, with our changes).
`asp-load` and `asp-link` are test tools. There is no third-party access point, SMP or validation service in a deployment.

```mermaid
flowchart LR
  ERP["client software<br/>(Fiscenvo, ERPs)"] -- "/v1" --> API
  IN["other access points,<br/>eDelivery partners"] -- "/as4<br/>/edelivery/as4" --> AS4
  LOOK["senders' lookups,<br/>the Peppol Directory"] -- "/{participant}…<br/>/businesscard/…" --> SMP
  subgraph ASP["crates/asp"]
    API["client API:<br/>validate, store, queue"] --> DB
    AS4["AS4 endpoints:<br/>verify, store, queue"] --> DB
    SMP["SMP read API"] --> DB
    DB[("PostgreSQL,<br/>object store")] --> JOBS["jobs"]
  end
  JOBS -- "webhooks" --> HOOK["client software"]
  JOBS -- "crates/peppol: SML and<br/>SMP lookup, AS4" --> OUT["receivers' access points,<br/>eDelivery partners"]
  JOBS -- "Tax Data Documents, AS4" --> C5["corner 5: UAE, Oman, Slovakia"]
  JOBS -- "HTTPS" --> TAX["MyInvois, IRAS, Oman's SMP"]
  JOBS -- "registrations,<br/>monthly statistics" --> NET["SML, Peppol Directory,<br/>OpenPeppol"]
```

## Specifications implemented

| Area | Specification | Where |
| ---- | ------------- | ----- |
| Invoice format | [PINT AE Billing 1.0.5 and Self-Billing 1.0.5](https://docs.peppol.eu/poac/ae/v1.0.5/), released 2026-11-17 ([index](https://docs.peppol.eu/poac/ae/)); 1.0.4 (2026-07-29) is accepted as the previous release; [MoF Mandatory Field Requirements](https://mof.gov.ae/wp-content/uploads/2026/10/UAE-Electronic-Invoice-Mandatory-Field-Requirements.pdf) | `asp::ubl`, `asp::pint` |
| FTA reporting | [Peppol AE Tax Data Document 1.0.5](https://docs.peppol.eu/poac/ae/v1.0.5/ae-tdd/), Final, 2026-11-17 ([release notes](https://docs.peppol.eu/poac/ae/v1.0.5/ae-tdd/release-notes/)); [UAE – Peppol DCTCE Enterprise Interoperability Architecture 1.0.0 & Solution Architecture 1.0.5](https://openpeppol.atlassian.net/wiki/spaces/PAE/pages/4267835414/Peppol+UAE+DCTCE); [UAE PASR (2025.06.10)](https://peppol.org/documentation/governance-documentation/peppol-authority-specific-requirements/) | `asp::tdd`, `asp::jobs`, `asp::ap` |
| Invoice formats of other countries | Peppol BIS Billing 3.0 with self-billing, XRechnung 3.0 and NLCIUS 1.0 (UBL), PINT for the EU, Singapore, Malaysia, Oman, Australia and New Zealand, and Japan, by the official Schematron of the releases pinned in `asp::rules` | `asp::spec`, `asp::rules` |
| Reports in Oman and Slovakia | [OM Tax Data Document](https://docs.peppol.eu/poac/om/) 1.0.1, Solution Architecture 1.0.5 (the second registration that 1.0.2 adds is not built: [ROADMAP.md](ROADMAP.md#open-questions)); [SK Tax Data Document 1.1.0](https://docs.peppol.eu/tdd/sk/v1.1.0/), Solution Architecture 1.2.2 | `asp::corner5` |
| Clearance in Malaysia | [MyInvois SDK](https://sdk.myinvois.hasil.gov.my/), documents of version 1.1 in JSON, signed; PINT MY | `asp::myinvois` |
| Submission in Singapore | IRAS API 2.0; IMDA's InvoiceNow technical playbook 1.4.3, flow 1A | `asp::iras` |
| Registration in Oman | Oman SMP API Specifications 1.3 (2026-11-18) | `asp::national_smp` |
| Transport | Peppol AS4 Profile 2.0.3, 2024-04-22, on CEF eDelivery AS4 1.14 ([spec](https://docs.peppol.eu/edelivery/as4/specification/), [eDEC index](https://docs.peppol.eu/edelivery/)) | `peppol::as4`, `dsig`, `xenc`, `mime` |
| Transport outside Peppol | European Commission [eDelivery AS4 1.15/1.16](https://ec.europa.eu/digital-building-blocks/sites/spaces/DIGITAL/pages/943227070/eDelivery+AS4+-+1.16), common profile with the four corner enhancement, one-way push, one payload ([CONFIGURATION.md](CONFIGURATION.md#edelivery-partners-outside-peppol)) | `peppol::as4::Pmode`, `asp::edelivery` |
| Envelope | [Peppol Business Message Envelope (SBDH) 2.0.2](https://docs.peppol.eu/edelivery/) (2026-07-02), with `COUNTRY_C1`, `MLS_TO`, `MLS_TYPE` | `peppol::sbdh`, `asp::pipeline` |
| Discovery | [Peppol SMP 1.4.0, SML 1.3.0, Policy for use of Identifiers 4.4.0, OpenPeppol SPIS 1.0.0](https://docs.peppol.eu/edelivery/) (BDXL U-NAPTR, SHA-256 + base32 names; PINT: `peppol-doctype-wildcard`), [eDEC Code Lists 9.8](https://docs.peppol.eu/edelivery/codelists/) (2026-11-26); an SMP's redirect is followed once (SMP 1.4.0, §4.3) | `peppol::smp`, `asp::transport`, `asp::ap` |
| Business cards | [Peppol Directory 1.1.1](https://docs.peppol.eu/edelivery/directory/PEPPOL-EDN-Directory-1.1.1-2020-10-15.pdf), [card of 2018-06-21](https://docs.peppol.eu/edelivery/directory/peppol-directory-business-card-20180621.xsd) (version 3): name and country | `peppol::smp`, `asp::ap`, `asp::directory` |
| PKI | Peppol PKI G3 (RSA-2048, SHA-256), chain to the AP or SMP CA; revocation by OCSP (RFC 6960) and CRL | `peppol::pki`, `peppol::ocsp`, `asp::revocation` |
| Delivery status | [Peppol MLS 1.1.0, Peppol Network Policy 1.0.0, and SPOG on MLS 1.0.0](https://docs.peppol.eu/edelivery/) (2026-07-02) | `peppol::mls`, `asp::ap`, `asp::jobs` |
| Network reporting | [Peppol TSR 1.0, EUSR 1.1, Peppol Reporting SPOG 1.0.2, and SPOG on MLS 1.0.0 §10](https://docs.peppol.eu/edelivery/) (to `9925:be0848934496`, monthly) | `peppol::reporting`, `asp::peppol_reporting` |

Identifiers used in the UAE: participants `iso6523-actorid-upis::0235:<10-digit TIN>` (code list 9.8: `0235` = AE:TIN, issued by
the FTA); PINT AE document types `peppol-doctype-wildcard::urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1`
(and CreditNote, and `selfbilling-1@ae-1`), process `cenbii-procid-ubl::urn:peppol:bis:billing`; TDD
`busdox-docid-qns::urn:peppol:schema:taxdata:1.0::TaxData##urn:peppol:taxdata:ae-1::1.0`, process
`urn:peppol:taxreporting`; MLS `…ApplicationResponse##urn:peppol:edec:mls:1.0::2.1`; service providers `0242:<SPID>`. The document types of the other
specifications are in `asp::spec`, the participant schemes of each country in [COUNTRIES.md](COUNTRIES.md).

## Own AS4 access point and SMP, in Rust

The whole project is Rust and depends on no third-party access point or SMP. Oxalis-NG and phoss-ap (phase4) are
used **only as test peers**, in Docker; so is Domibus.

The Peppol layer implemented here is deliberately narrow: at `/as4` exactly what the Peppol AS4 profile uses, refusing
everything else. What the eDelivery common profile has beside it (`peppol::as4::Pmode`: agreements, roles, party types, two
more ways to name a key, payloads not encrypted or not compressed) is for configured partners only, at `/edelivery/as4`.
It implements no cryptographic primitive and no certificate arithmetic; those come from the crates below.

| Concern | Built on |
| ------- | -------- |
| XML parsing | `quick-xml` as tokenizer only; our strict layer (`peppol::xml`) does namespaces, attribute normalisation and the five predefined entities, and refuses DOCTYPE (so no external entities, no entity expansion), processing instructions, non-UTF-8 and nesting deeper than 128 |
| Canonicalisation | our exclusive C14N and C14N 1.0 (`peppol::c14n`), without comments, over the node-sets the profiles produce (an element subtree; a document minus an enveloped signature) |
| XML-DSig | our subset (`peppol::dsig`): RSA-SHA256 over SignedInfo, SHA-256 digests, per reference exactly one transform from {exclusive C14N for `#id`, the SwA attachment-content transform for `cid:`, enveloped-signature for the SMP's `""`} |
| XML-Enc | our subset (`peppol::xenc`): AES-128-GCM content encryption of attachments, RSA-OAEP (SHA-256, MGF1-SHA-256) key transport |
| RSA, AES-GCM, SHA-2 | RustCrypto `rsa` 0.10 (constant-time `crypto-bigint`), `aes-gcm`, `sha2` |
| X.509 parsing | RustCrypto `x509-cert`, `der` |
| Chain building, signature checks on certificates, CRLs | `rustls-webpki` |
| OCSP requests and answers (DER) | RustCrypto `x509-ocsp`; answer signatures checked with the `rustls-webpki` / aws-lc algorithms |
| TLS (outbound) | `rustls` via `reqwest`; for the Peppol Directory `s2n-tls`, on the same aws-lc: its servers ask for our certificate by a TLS 1.2 renegotiation, which `rustls` does not do. Inbound TLS is terminated in front of the service (docs/OPERATIONS.md) |
| DNS NAPTR | `hickory-resolver` |

### Security reasoning

* **Signature wrapping.** A reference is accepted only if its id occurs exactly once in the whole document (any
  `Id`/`ID`/`id`/`wsu:Id` attribute counts), and the element it names is checked *positionally*: it must be the
  SOAP `Body` (child of the `Envelope`) or the `eb:Messaging` header (child of `Header`). The signature must cover
  exactly the Body, eb:Messaging and every MIME attachment, each once. After verification only those nodes are read.
  The SMP response's signature must be the enveloped signature of the whole document, the single child after
  `ServiceMetadata`. Tests: `crates/peppol/tests/as4_loopback.rs` (moved and duplicated elements, extra attachments).
* **Algorithm agility attacks.** Exactly one algorithm per role is accepted (RSA-SHA256, SHA-256, exclusive C14N,
  AES-128-GCM, RSA-OAEP with SHA-256 and MGF1-SHA-256); SHA-1, CBC, other transforms, XPath/XSLT transforms and
  external references are refused before any cryptography runs.
* **XXE and entity expansion.** No DTD is ever processed; a DOCTYPE is an error. Only `&lt; &gt; &amp; &apos; &quot;`
  and character references are expanded.
* **Decryption oracle.** Nothing is decrypted for a sender that has not proved it holds a trusted key: the RSA-OAEP
  unwrap runs only after the signer's chain, its signature over SignedInfo, the signed Body and eb:Messaging and
  the party ids have been checked, and after every XML-Enc structure check, so the unwrap is the last thing that can
  fail. All key and content decryption failures give one error (`EBMS:0102`). RSA decryption uses the constant-time
  `rsa` 0.10, which is not affected by the Marvin attack.
* **Trust before work.** Order inbound: certificate (Peppol AP CA, OCSP or CRL) → SignatureValue over SignedInfo → Body and
  eb:Messaging digests → `From` PartyId = signer's CN, `To` = us → decrypt → attachment digest → decompress. The same at
  `/edelivery/as4`, with the partner's configured certificate and party ids in place of the CA and the CN. While our
  certificate is being renewed we hold two pairs: the certificate that a message names, not verified yet, decides only which of
  them is tried and signs the answer. A stranger's refusal is answered unsigned (no RSA work for unauthenticated callers).
  SMP answers: signer under the Peppol SMP CA → SignatureValue → digest of the whole document, off the async runtime. A
  redirect too, before the address in it is asked; there only the SMP whose certificate it names may answer, and not with another
  redirect. The receipt must be signed by the certificate the receiver's SMP published; a signed ebMS error counts as final only when it
  refers to the message we sent.
* **Resource limits.** Body size limits on every listener; concurrent requests and time per request limited per
  listener; the SOAP envelope at most 1 MiB and 10 000 nodes, SMP answers 1 MiB and 50 000 nodes, documents 1 000 000
  nodes, an attribute being one too; a document's codes and identifiers 4 096 bytes; XML depth 128, 256
  attributes per element, 256 namespace declarations per document, namespace URIs at most
  512 bytes (shared, not copied per element); canonicalisation linear in the document; at most 18 references and 32
  PrefixList entries per signature; the signature value is checked *before* any referenced content is digested;
  exactly one encrypted payload; on every listener (our own HTTP/1.1 accept loop, `asp::server`, not only a TLS
  terminator in front): request heads and idle kept-alive connections within `HEADER_READ_TIMEOUT_SECS`, request
  bodies at `BODY_MIN_RATE` bytes a second (and at least half their own pace once a large body has burst in), never more than that time behind (a burst buys neither silence nor a trickle after it), a peer that takes none of an answer for
  `HEADER_READ_TIMEOUT_SECS`, or takes it below `BODY_MIN_RATE` (counting only the time we wait on it, never more
  than `HEADER_READ_TIMEOUT_SECS` ahead, each answer on a kept-alive connection afresh) cut off,
  request bodies in memory at once within `MAX_BODY_BYTES_IN_FLIGHT` per listener (reserved as they arrive, before
  authentication), and as many bytes of answers over 64 KiB waiting for their readers (an account's first answer whatever
  its size, more of them within a quarter; held until taken: handed to the connection 64 KiB at a time); as many bytes of
  stored documents that a process has in hand to send, report, export or hand out (`AppState::room`; without room a job comes back
  some seconds later, and one that is older than a minute stands in line, so that smaller ones do not pass it over; a reader gets
  `503`, an export waits; once a message is built and on its way it takes a quarter, so that a
  receiver that hangs does not hold up what goes to others), and of received ones from before they are unpacked until they are
  answered (the next ones wait: a message of one megabyte may unpack to a hundred, and an uncompressed one of a
  partner is parsed whole to check its signature, and counts as what that takes), documents up to 64 KiB not counted; oversized
  bodies drained outside the request slots
  and for a bounded time, at most `MAX_CONNECTIONS` connections and
  `MAX_CONNECTIONS_PER_IP` from one address, heads of 64 KiB (`crates/asp/tests/slow_clients.rs`: slowloris, slow
  POST, idle and excess connections on /v1, /as4 and the SMP; `crates/asp/tests/resource_bounds.rs`: bytes in
  memory, request slots, connections and database rows each measured); the AS4 payload is decompressed with a cap of `MAX_DOCUMENT_BYTES` and a ratio cap
  of 1000 (gzip bombs); every outbound answer is read with a cap (AS4 1 MiB, SMP and SML 1 MiB, CRLs 20 MiB,
  validator and MyInvois 4 MiB, IRAS and Oman's SMP 1 MiB); at most `CACHE_LOCAL_ENTRIES` cached answers of all kinds in
  a process; at most 16 MIME parts, each with 64 KiB of headers; signed SMP answers cached ten minutes; archive exports
  streamed.
* **No server-side request forgery.** Every outbound call to an address someone else chose (SMP and AS4 endpoints
  from DNS and SMP answers, redirects among them, CRL distribution points, webhook URLs, the SML) uses one client whose resolver drops
  non-public addresses at connection time, and literal-IP URLs are checked before the call (IPv4 and IPv6, IPv6 as
  an allow-list of global unicast, including addresses embedded in NAT64 and 6to4); no credentials in URLs; no
  HTTP redirects; never through a proxy from the environment (a proxy would resolve the target itself). A peer certificate's CRL URLs are
  fetched only after the certificate chained to a Peppol CA, and the peer only learns "not trusted", never why.
* **Revocation without self-inflicted outages.** OCSP first, the CRL as fallback (`PEPPOL_REVOCATION_METHODS`):
  the first method with an answer decides, and "revoked" is final whichever says it (nothing is sent to such a
  receiver, and its documents wait for a new certificate as they do for an expired one). An OCSP answer counts only
  when it is signed by the issuing CA or by a responder that CA authorised (its certificate issued by that CA,
  with id-kp-OCSPSigning and id-pkix-ocsp-nocheck), for exactly our certificate (CertID), fresh
  (`thisUpdate`/`nextUpdate`, skew 5 min, `OCSP_MAX_AGE_SECS`; without `nextUpdate`, five minutes after
  `thisUpdate`, so an old answer replayed over plain HTTP cannot hide a revocation) and, when it carries one, with
  our nonce; it is cached until its `nextUpdate` (five minutes without one) and checked again on every use, at the time of use; a
  cached answer that no longer verifies is fetched again once. "Unknown" (kept a minute, and replacing a cached
  "good"), an unusable answer or an unreachable responder go to the CRL; a responder that failed is skipped for a
  minute; a failed refresh of any cached answer is tried again a minute later, not by every request. A downloaded CRL replaces the cached one only after it verifies against the
  issuer and is current (CRLs travel over plain HTTP); a cached CRL that no longer verifies is fetched again once; a failed refresh keeps the cached CRL until its
  `nextUpdate`. No answer from any method is a temporary failure (retry) under hard-fail, the only mode allowed in
  production; soft-fail (accept with a warning) is a test-stage setting. Responders and distribution points are
  fetched only for certificates that already chained to a Peppol CA, through the SSRF-safe client, with size
  (64 KiB, 20 MiB) and time limits.
* **Who may say what.** An MLS changes a document only when it comes from the access point the transmission went
  to (recorded before sending), and a verdict on a report only from the corner 5 configured for its country. One that an
  earlier transmission went to may only confirm it (`jobs::confirmed_earlier_in`). A client's
  participant is usable only after the operator verified the client owns the identifier (in the UAE the TIN); only registered
  participants send and receive (one that its country's SMP publishes receives from the verification on).
* **Nothing half-done.** A submission or an inbound document is stored with its events, webhooks, duplicate marker
  and jobs in one transaction: a receipt always means a stored document, an accepted submission is on its way (in Malaysia
  to MyInvois first, a report-only one to corner 5 alone) and ends sent and reported, or with a state that says why not. Temporary trouble (database,
  validation service, CRLs) is a retry (HTTP 503), never a rejection, and never shows internal detail to a peer.
* **Retries are idempotent on the wire.** Every transmission's ebMS MessageId is derived from the document and
  what is sent, so a retry after a lost receipt is a duplicate the receiver drops, not a second invoice. Only a
  *signed* ebMS error about our message is taken as a final refusal, and only when resending cannot help
  (EBMS:0004 other than `PEPPOL:NOT_SERVICED`, 0005, 0006, 0102, 0201, 0202 and 0301 are retried). A signed
  EBMS:4001 DuplicateDetected (phase4's answer to a repeat) counts as delivery when our earlier attempt got no
  answer, and as final when the receiver had refused it with a signed error (docs/REAL-WORLD-ERRORS.md). Such a
  refusal is recorded when it arrives, by message (`peer_refusals`: the document or report and what was sent,
  as the MessageId is made), so it holds across the job's failures, the operator's retries and the job history's
  retention, and for each of the two monthly reports apart. What was refused each time that it went out is not there:
  sent again by hand it is another message (["Exactly once"](#work-queue)).
* **Consistency.** ebMS `originalSender`/`finalRecipient`, Service and Action must equal the SBDH, and the SBDH
  sender, receiver, document type and process must equal the invoice's (otherwise it is rejected: MLS `RE`, in the UAE also
  a TDD of type `F`); duplicates are detected per sending access point and ebMS MessageId (with a digest of the envelope's
  identifiers and the document) and answered with a receipt without reprocessing; the same MessageId with other content, or
  an SBDH instance id reused for another document, is refused.

### How correctness is shown

Each defence above has a test: the resource limits before any cryptography
(`resource_limits_hold_before_any_cryptography`), integrity and authorisation (`crates/asp/tests/regressions.rs`),
and the threat-by-threat map in [SECURITY-TESTS.md](SECURITY-TESTS.md). Beyond those:

* W3C vectors for C14N 1.0 (§3.2–3.4, 3.6) and Exclusive C14N (§2.2) — `crates/peppol/src/c14n.rs`.
* A differential test against libxml2 (`xmllint --c14n` / `--exc-c14n`) on 400 generated documents full of
  namespace and escaping corner cases — `crates/peppol/tests/c14n_differential.rs`.
* Mutation fuzzing (20 000 mutated documents; canonical form must be a fixed point; no reader may panic) —
  `crates/peppol/tests/fuzz.rs`. Deterministic so it runs in CI without nightly.
* **Interoperability with Oxalis-NG 1.5.1** (Apache CXF + WSS4J + Santuario, a completely independent XML-DSig/Enc
  implementation), both directions, in Docker: our signed and encrypted message is accepted, stored, and its WSS4J
  receipt verifies in our code (`crates/peppol/tests/interop_oxalis.rs`); Oxalis's message to our endpoint is
  verified, decrypted, stored and validated, and Oxalis accepts our receipt (`crates/asp/tests/interop_oxalis_inbound.rs`).
  Self-signed certificates, Oxalis "LOCAL" mode: `tests/interop/oxalis-env.sh`.
* **Interoperability with phoss AP 0.15.1** (phase4), the Peppol profile, both directions, in Docker: a document each way with its
  receipt and its MLS. It finds us through a DNS zone of the test's own and our SMP (`crates/asp/tests/interop_phoss.rs`,
  `make interop-phoss`).
* **Interoperability of eDelivery partners** (`make interop-edelivery`), both directions, in Docker: Domibus 5.2.2.1 with each of the three
  key references and signed only (`crates/asp/tests/interop_domibus.rs`); phase4 4.9.3 under its CEF profile, compressed and not
  (`crates/asp/tests/interop_phase4.rs`; the peer is a small program on phase4's libraries, `tests/interop/phase4/Peer.java`).
  Not tried with a real partner. Not supported: TLS client certificates, pull, more than one payload.
* The SML naming example of the SML 1.3.0 specification (`0010:5798000000001` →
  `XUKHFQABQZIKI3YKVR2FHR4SNFA3PF5VPQ6K4TONV3LMVSY5ARVQ`) — `peppol::smp` tests.

* **The live Peppol network, read only** (`crates/asp/tests/ocsp_live.rs`, opt-in): a production participant found
  through the production SML (BDXL U-NAPTR) and its SMP (another implementation), whose answer the verifier accepts
  under PEPPOL SERVICE METADATA PUBLISHER CA - G3 with OCSP on the SMP certificate; the access point certificate it
  names (PEPPOL ACCESS POINT CA - G3) is good by OCSP (`ocsp.one.nl.digicert.com`) and by CRL; DigiCert's
  demonstration chain: valid good, revoked refused (OCSP), expired refused. The NAPTR regexp is read in both forms
  the SML writes (`!.*!<url>!` and `!^.*$!<url>!`), nothing else.
* **Discovery across the production network** (`crates/asp/tests/discovery_live.rs`, opt-in): 20 participants of 6
  countries (5 UAE), 72 registrations on 11 SMPs: every one resolves to a verified AS4 endpoint and equals another
  access point's lookup service on SMP, document types and certificate ([SECURITY-TESTS.md](SECURITY-TESTS.md));
  wildcard registrations match whole `@` parts, not string prefixes.
* **The SML's management interface** against an emulator of the official WSDL (`crates/asp/tests/sml_emulator.rs`,
  mutual TLS, DNS): see "Open questions" 6.

Not covered yet, needed before production (see "Open questions"): the Peppol Testbed suites with a Peppol test
certificate ([TESTBED.md](TESTBED.md) says how to run them); the SML client against the live SMK/SML, and the Peppol Directory beyond
the refusal of a certificate that is not Peppol's (both need the operator's Peppol SMP certificate); the tax authorities themselves (corner 5, MyInvois, IRAS, Oman's SMP), for which the
tests have stand-ins ([ROADMAP.md](ROADMAP.md#open-questions)).

## PINT AE versions

The current PINT AE release and the previous one are both accepted, because senders, public validators and
other service providers move to a release at their own pace. `asp::pint::VERSIONS` names them, current first
(today `1.0.5`, then `1.0.4`); it is the one place to change on the next release (and the pinned artefacts in
`scripts/official-validate.sh`). `PINT_AE_VERSIONS` limits what an installation accepts (default: both).

A document is checked against the accepted versions, current first, and recorded with the first one it satisfies
(`pint_version`); it is refused only when it fails every accepted version, with the violations of the first one
tried. Both versions use the same document type identifiers, so nothing changes in the SMP. Our own Tax Data
Documents, MLS and Peppol Reporting messages follow the current specifications only (AE TDD 1.0.5: a TDD can never
satisfy both 1.0.4 and 1.0.5, which differ on the seller and buyer names); a TDD built from a 1.0.4 invoice passes
AE TDD 1.0.5 (`crates/asp/tests/official.rs`, which also runs every fixture through the official artefacts of both
versions).

What changed from 1.0.4 to 1.0.5 (the Schematron of both releases compared rule by rule; identical for billing
and self-billing, invoice and credit note):

| Rule | 1.0.4 (legacy) | 1.0.5 (current) | Checked in Rust |
| ---- | -------------- | --------------- | --------------- |
| ibr-185-ae | BTAE-17 required for 'S' items | removed | yes |
| ibr-186-ae | 'B' items: ibt-158 and BTAE-17 | ibt-158 only | yes |
| ibr-180-ae / ibr-101-ae / ibr-183-ae | apply to every 0235 buyer | not for 9900000098/99 | yes |
| ibr-177-ae | seller tax id only with the disclosed-agent flag | always | yes |
| ibr-122-ae (480/81) | categories E, O, Z | E, O | yes |
| ibr-198-ae | – | at most one credit note reason code (BTAE-03) | yes |
| aligned-ibrp-ae-06/07 | reverse-charge allowance/charge rate = 0 | rate > 0 | yes |
| ibr-123-ae | one line VAT category for 480/81 | for every other type | yes |
| ibr-168/169-ae | allowance/charge reason code for E | tax exemption reason code for E | yes |
| ibr-145/149/128/132-ae | looser | stricter (category id required; `^[19][0-9]{9}$`; delivery address; TRN format of the tax representative and BTAE-14) | yes |
| ibr-056; ibr-sr-64…70 | ibr-056 present | ibr-056 removed; ibr-sr-64…70 (at most one of several elements) added | yes |
| ibr-091, 121–125, co-10…16 | at most 2 decimals, 2-decimal rounding | the currency's precision | yes |
| Code lists | – | ICD +0249/0250/0251, EAS +9960, ISO 4217 +XXX (only in the code list file: the 1.0.4 Schematron already accepts it), goods type +DL8.48.8.3 | yes |
| ibr-079 (empty element) | late in its pattern: an empty element an earlier rule matches (supplier and customer endpoints, addresses and parties, periods, payee, payment terms, billing reference, representative, root lines' classification and standard ids, binary objects, identifiers with a checked scheme) gets that rule instead | first in its pattern: an empty element gets only ibr-079 | yes |
| ibr-131/146/147-ae | `number()`, IEEE doubles, `round(x * 100) div 100` (1.15 × 50 % is 0.57; 25 × 1881.5954 is 47039.88, not .89) | decimals, 0.02 slack | yes |
| ibr-089 | a line document reference's type code compared with the number 130 (one that is no number stops the validation) | compared with the string '130' | yes |
| ibr-128-ae, ibr-sr-57, ibr-132-ae | every postal address but the seller's and buyer's; every tax scheme; every `cac:Party` in the UAE | also the delivery address; not the representative's tax scheme; also the representative and the agent | yes |

Every fatal rule of both releases is enforced in Rust at run time (`asp::pint`, `asp::ubl`) as the official
XPath reads it: in every place its context matches (a rule on `cac:TaxSubtotal`, `cac:Item`, `cac:Price`,
`cbc:CalculationRate` or `cac:PartyTaxScheme` also checks a line's VAT breakdown, a sub-line's item and price, a
pricing or payment exchange rate, a payee's or beneficiary's tax scheme), with the first matching rule of a pattern
only (XSLT template priority), comparing values as written where the XPath does (`cbc:DocumentCurrencyCode = "AED"`,
type codes, category codes: ` AED` is not AED) and trimming only XML white space where it normalises
(`normalize-space`, never U+00A0). The differential test below shows they agree with the official artefacts, with
two deliberate exceptions. Stricter than both releases: their aligned-ibrp-s-08 has a second branch that sums the
other document kind's lines, so as soon as a standard rated allowance or charge is anywhere (a line's will do), a
standard rated breakdown that leaves out every line passes; the service keeps the breakdown equal to the lines and
document level adjustments (`pint/vat.rs`; the test pins it to those cases). And the 1.0.4 Schematron's
credit-note selector misses the `TaxTotal`, so it never checked that a credit note's VAT breakdown adds up to its
VAT total (ibr-co-14, EN 16931 BR-CO-14; 1.0.5 checks it). The service checks it in both releases, so a credit
note with a duplicated breakdown is refused as 1.0.4 too, as an EN 16931 validator refuses it
(`pint::tests::a_credit_notes_vat_breakdown_adds_up_in_every_release`; the differential test pins the exception to
the cases the current release refuses for ibr-co-14).

## Validation

1. **Structure** (`asp::ubl`), always: well-formed, safe XML (`peppol::xml`: no DTD, limits); UBL Invoice or
   CreditNote; then the UBL 2.1 XSD itself: the content model of every aggregate reachable from the two documents
   (element order, cardinality, no unknown element, attribute or text), generated from the OASIS schemas into
   `ubl/model.txt` by `scripts/ubl-model.py` (a test compares the two whenever the schemas are cached), and every
   leaf's lexical type and attributes (`xs:date` with negative years but no year 0000, `xs:time` with 24:00:00 and
   zones within ±14:00, no white space around either, decimals, booleans, base64 as libxml2 reads it, required
   `currencyID`/`unitCode`/`mimeCode`, `xs:language`). Extension content is checked as the XSD's lax wildcard
   does: one element of a namespace other than the extension components', and inside it every element the model
   knows (a UBL aggregate or field) checked as declared, so a field nested in a field is refused before any rule
   copies its text once per level; other elements only through their children. A document the XSD would
   refuse is refused as `asp-ubl` (`asp-singleton` for a repeated element); amounts that are no decimal numbers
   (`1,050.00`, `1050,00`, `AED 1050.00`) first, as `asp-amount` naming each (docs/REAL-WORLD-ERRORS.md).
2. **The PINT AE rules** (`asp::pint`: `rules`, `codes`, `parties`, `money`, `vat`, `groups`), always for a PINT AE
   document (another specification: 5 below), for each accepted release: every fatal assertion of the official PINT AE
   and PINT AE Self-Billing Schematron of 1.0.5 and 1.0.4 (shared PINT rules `ibr-*`, `ibr-co-*`, `ibr-cl-*`,
   `ibr-sr-*`, the UAE rules `ibr-*-ae`, the aligned rules `aligned-ibrp-*`), reported with the official rule ids;
   arithmetic in checked `Decimal` (no overflow, no panic), rounding to the currency's precision where 1.0.5 asks for
   it. What a client reads is `pint/texts.txt`: for each of the 294 rules one sentence of ours (what is wrong, what to write
   instead) and the way to the element that it is about. OpenPeppol's own texts are not shipped: the specification says that it
   "may not be modified, re-distribute, sold or repackaged in any other way without the prior consent of OpenPEPPOL AISBL"
   (PINT AE 1.0.5, "Statement of copyright"). `ubl::place` turns the element into a path and a line, once a rule has failed and in
   one walk over the siblings, so a valid document pays nothing for it. The page of each rule (`link`) is
   `https://docs.peppol.eu/poac/ae/v1.0.5/<pint-ae or pint-ae-sb>/<trn-invoice or trn-creditnote>/rule/<id>/`, that of 1.0.4 the
   same without a version; every rule that a release can raise answered there on 2026-12-28.
3. **Proof of equivalence: differential testing** (`crates/asp/tests/pint_differential.rs`, generator
   `crates/asp/tests/pint_corpus`): a seeded generator derives from our fixtures 23 042 documents for 1.0.5 and
   23 030 for 1.0.4 (billing and self-billing, invoice and credit note; 5 902 and 6 140 of them valid): every VAT
   category and mixtures, document- and line-level allowances and charges, foreign currencies with the AED tax
   total and every ISO 4217 precision, MoF predefined buyers, optional groups present and absent, and mutations
   aimed at each rule. Three documents are swept element by element: the fixture, a foreign-currency invoice, and
   a full document with every optional group the rules read in every place UBL allows it (payee, beneficiary,
   agent, tax representative and delivery parties with tax schemes, billing-reference attachments, document and
   line periods with times, despatch and document references, line and price allowances, line VAT breakdowns, a
   sub-line with its own item, price and breakdown, pricing and payment exchange rates, an attachment). Each element
   is dropped, doubled, swapped with its neighbour, given an unknown child element and text; each value emptied,
   made invalid, padded with XML white space and with a no-break space, replaced by a no-break space, lowercased (codes,
   identifiers) and set to the edges of its schema type (dates, times, booleans, base64, numbers); each attribute
   removed, changed, padded, and an unknown one added. The official UBL 2.1 XSD (xmllint) and Schematron (Saxon-HE,
   one JVM per stylesheet per directory: `scripts/official-batch.py`) judge every document. Result, both releases:
   **no verdict disagreement and no rule-id disagreement**. A stylesheet that stops with a dynamic error on a
   document (the aligned 1.0.5 rules on a credit note line without a net amount; the 1.0.4 rules on a line document
   reference whose type code is no number) gives no verdict: the official validation fails, so the service refuses
   it, with every rule the other stylesheet reported. Rules triggered at least once: 289 of 308 listed for
   1.0.5, 278 of 302 for 1.0.4; the rest (e.g. `ibr-003`, `ibr-015`, `ibr-016`: elements the XSD already requires,
   so the Schematron never sees them missing) are listed in `coverage-<version>.tsv`.
4. **Keeping them in sync** (CI without Java): the expected official verdicts and rule ids of every generated
   document are committed (`expected-<version>.jsonl`, with a hash of each document) and
   `replay_official_verdicts` checks our validator against them on every `cargo test`. `make pint-diff` (Java,
   the cached artefacts pinned by SHA-256 in `scripts/official-validate.sh`) runs the official artefacts again and
   fails on any disagreement or stale expectation (`UPDATE_PINT=1` rewrites them). On a new PINT AE release: add it
   to `asp::pint::VERSIONS` (with `CURRENT_FROM`, and `pages` when its rules are published elsewhere) and the script's
   pins, run `make pint-diff`, implement the differences until it passes; `pint/texts.txt` gets a sentence for each new rule
   (a test names those that have none).
5. **Residual risk, and the other specifications** (below): a rule the corpus never triggers could be implemented wrongly
   (the untriggered list above);
   XPath subtleties outside the generated shapes; code lists that change between releases (pinned with the
   release). The official artefacts also run on our fixtures, every variant of the UAE's Tax Data Document, our MLS messages
   and TSR/EUSR reports (`crates/asp/tests/official.rs`), and on the reports to Oman and Slovakia (`official_rules.rs`).
   They are **downloaded, never committed** (OpenPeppol's BIS terms forbid redistribution without consent); only our
   generated documents and the verdicts are. An optional external validation service can still be configured
   (`VALIDATOR_URL`, contract in `asp::validator`).

   **Every other specification** (`asp::spec`) is checked by its official Schematron itself, compiled to XSLT and run in
   this process (`asp::rules`) by the Rust engine of `third_party/` (MIT, with patches that are described there), after the
   same UBL structure check. The files are those of [phive-rules](https://github.com/phax/phive-rules), pinned by SHA-256.
   What stands behind it:
   * `scripts/compare-rules.py` compares each of the 52 rule files in use with the publisher's own of the same release (82
     there: most PINT have each file twice, for invoices and for credit notes): every assertion's context, severity, test and
     text, and every helper definition. Run it when a release is added.
   * `crates/asp/tests/official_rules.rs` (`make official`) compares the engine with Saxon-HE on the same stylesheets:
     for each specification and release a valid document and every one-step damage of it, 47,318 documents and 1,087
     different rules on 2026-12-28. The same rules refuse (19,763 documents), the same warn (15,750), and each at the same
     element. It also exchanges documents of every specification end to end.
   * **Where, at a bounded cost.** The published stylesheets write a location to each finding by counting the siblings
     before its element, minutes of work for one mistake on thousands of lines. `rules::with_offsets` writes instead at which
     byte the element begins, which the engine knows (`source-offset()`, `third_party/README.md`); for the at most 100 errors
     and 100 warnings that are answered our own reading of the document gives path and line afterwards.
   * **Warnings** (severity `warning`; `information` is left out: PINT OM sends its version with every document) go into the answer
     to the client and refuse nothing. They are not stored.
   * **The next release.** `rules::releases` names the first day of each. A client's document that passes is run through the
     next release as well, in the same turn (`Rules::ahead`), and `POST /v1/validate?on=` takes today or any later day,
     which is then the current one for the stylesheets too (`rules::now_on`; only PINT OM's ask). For the weeks until its
     day the next release doubles what the rules cost: on one core, 1 to 3 ms more for an invoice of two lines, 10 to 35 ms
     for one of 100, by specification. It is bounded: at a fiftieth of `MAX_WORK` a stylesheet stops, which 1 250 lines of
     BIS Billing 3 do not reach nor 2 500 of PINT SG, and the client is told to ask with `on`. A received document is judged
     by today's rules only. PINT AE has nothing to run ahead: a document that satisfies only the release before the current
     one was tried with that one first, and gets its refusals as warnings.
   * Rules that stop with a type error on a document of a valid structure (Saxon-HE does too) refuse it
     (`asp-rules`), and so do those that take more work than twice that of the largest invoice of ordinary lines (some rules
     compare each element, or each digit of a number, with each other one; `rules::MAX_WORK` counts work, not time, so the
     verdict is the same on every machine); a failure of the engine itself is no verdict (`503`).
6. **Submission policy** (`ubl::submission_endpoints`, outbound only), stricter than the profile on purpose. PINT AE:
   the sender is a registered UAE participant (`0235:` and the 10-digit TIN); the receiver is one too, a Peppol
   participant of another country, or a MoF predefined endpoint (the last two not for self-billing). Any other
   specification: the sender is a registered participant of another scheme (active and registrable in Peppol code list
   9.8, so not `0205`; never `0242`), the receiver one of such a scheme too, or of the UAE as the buyer of ordinary
   billing; a Slovak seller and a Slovak buyer exchange BIS Billing 3.0 only (`asp-sk-specification`). A 15-digit TRN or a
   TIN with spaces or dashes is no Peppol participant, so it is refused at once (`asp-ibt-034`/`asp-ibt-049`) instead of
   failing the SML lookup later.

## JSON documents

Clients without a UBL writer send a JSON model of the invoice or credit note (`crates/asp/src/json_doc`,
docs/JSON-INVOICES.md): of PINT AE, or of EN 16931 as BIS Billing 3.0, XRechnung or NLCIUS, which `specification` names. It
is a front end to the existing pipeline, not a second one:

1. **Read** (`json_doc::model`): serde structs with `deny_unknown_fields`; duplicate keys refused (serde); text
   trimmed, non-blank, without control characters; decimals read from their JSON text (`RawValue`), never through
   a float, at most 28 significant digits; dates and times in their lexical forms. `serde_path_to_error` gives the
   path of the first error. Field combinations the schema cannot express are checked next (`json_doc::check`). The model
   is one for all specifications: a field that the document's does not have is refused by its name, and what sets
   EN 16931 and XRechnung apart is in one place (`json_doc::en16931`).
2. **Calculate** (`json_doc::calc`): line net amounts, allowances and charges, the VAT breakdown and the totals as
   PINT AE 4.1 and 4.3 and BIS Billing 3.0 chapter 10 define them, in checked `Decimal`. PINT AE rounds half up as its
   rules' XPath `round()`, EN 16931 half away from zero: a negative invoice has to take back what the invoice asked for. One
   deliberate deviation for interoperability: at an exact half cent where PINT AE 1.0.4's official artefacts
   (XPath doubles) round a line net amount or a percentage allowance down, their value is written (1.0.5 accepts
   0.02 either way); totals a client states with exact rounding win (`calc::legacy_round`). Totals a client states
   must equal ours, else `422` with the expected value.
3. **Write** (`json_doc::write`): UBL 2.1 in the schema's element order (Invoice and CreditNote differ), escaped
   with `peppol::xml::esc`, deterministic (golden files), capped at `MAX_DOCUMENT_BYTES` while it is written. A PINT AE
   UUID left out is derived (UUID v5 of the issuer's endpoint, kind and number), so retries meet the duplicate checks.
4. **Submit**: the UBL goes to `pipeline::submit_with` / `pipeline::check`, the same code as an XML submission:
   validation against every accepted version, idempotency (the digest is the UBL's), duplicate UUID and number,
   storage, sending, reporting. The JSON is not stored.
5. **Name the field** (`json_doc::locate`): the validator names places in the UBL, which the client did not write. A table
   maps each rule a client can cause to the JSON fields it may concern (`locate/official.rs`: those of the official
   rules); where there are several, or the field is in an array, the rule is reproduced on variants of the client's
   document (other candidates swapped for known-good values from `json_doc/fields.json` or `fields.en16931.json`, arrays
   halved down to the first element that still raises it), at most 120 validations and 32 MiB of UBL written per request (so
   the search never costs more than checking one and a half of the largest documents), for bodies up to 512 KiB. The
   official rules get 100 million units of work for it, a fifth of what one of their stylesheets may take on a document
   (`rules::MAX_WORK`), in one of the turns that every check waits for (`AppState::compute`). A warning of what the next
   release will refuse is looked for by the rules of that release. Which of several fields an official rule is about is not
   guessed when the search does not decide it: the error then has no `path`.

Proof: golden UBL for the guide's examples; 800 generated documents (every document type, VAT category,
allowances and charges at both levels, foreign currency, special transaction types, self-billing) accepted by our
rules in the versions they target, and with `make official`, 240 of them and 750 mutated ones judged by the
official XSD and Schematron of both versions with the same verdict and rule ids as ours (the half cents above
included: our 1.0.4 rules compute in doubles like its artefacts); 43 mutations each refused at its field; the schema,
the serde model and the guide's field reference kept equal by a test; an end-to-end test from JSON to AS4 and the
corner-5 report. For EN 16931 (`tests/official_rules.rs`, `make official`): the guide's examples and 900 generated documents
(every category, allowances and charges at both levels, foreign currency, exemptions, credit notes, self-billing, negative
invoices, half cents) accepted by the UBL 2.1 XSD and by every release of their specification's rules, BIS Billing 3.1.0
among them, their amounts calculated once more in the test; 70 defects refused at their field under each release, and
what the rules only advise said at its field; every rule of the releases either in the table or on a list of those that are
about no one field or that our UBL cannot break; the examples sent as JSON and delivered.

## Document life cycle

`state`: `received` → `validated` | `rejected` → `sent` (signed AS4 receipt from the receiving AP: delivery
evidence, kept sealed; the last state with an eDelivery partner, which sends no MLS) → `delivered` (MLS AP/AB from the
receiving AP) | `failed` (permanent AS4 error, MLS RE, or retries exhausted). Outside the UAE a corrected document can take
the number of one that the receiver refused, which then becomes `rejected`. A document that a tax authority hears of at once
(`Authority::withdraws_refused`) is refused with the request when the network says that its receiver is not there: later its number
would be taken and its report out (`pipeline::not_on_peppol`; no answer within 5 s is no such word).

Whatever makes a document or its report fail keeps the reason with it for the client (`asp::failure`; `failure` and
`fta_failure`, sealed): a code, a sentence and the other side's own words. What helps is not kept: it depends on what has
become of the document since, and is worked out when somebody asks. The events say more, addresses and errors of this
service among it.

Report-only receivers (the three UAE DCTCE SA 1.0.5 §13.4 predefined endpoints:
`0235:9900000097` deemed supply, `0235:9900000098` buyer not subject to UAE e-invoicing, `0235:9900000099`
non-Peppol exports) stay `validated` and report to corner 5 with `TDT-011=INP`. So do Oman's five (`0248:997770000095` to
`…99`; `INP` for exports and imports, `D` for the others) and a Slovak invoice whose buyer is not on Peppol (`D`).

Where a tax authority has to validate a document before it is exchanged (`asp::myinvois`, Malaysia), a `clear` job stands
between `validated` and the `send` job, with its own record in `clearances` (`queued` → `submitted` → `valid` | `invalid`,
then perhaps `cancelled`). The conversion to MyInvois's JSON runs at submission, so that what it would miss is refused with
the request; the job signs it, stores the signed bytes before it sends them, polls, then in one transaction replaces the
payload by the one with the validated reference and queues the `send`. A lost answer makes no second document: a repeat
sends the same bytes, after a search for what MyInvois itself tells a duplicate by (type, number, time of issue). When it calls
an attempt a repeat (DV302) the document that it names is looked at, also at the first attempt: a database that failed over may
have lost the record of the one before. Either counts as this one only when the source that MyInvois keeps has the same parties,
lines and total: another system of the taxpayer may have given another sale the same number and time. A repeat of which neither
the answer nor the search names the first one is not refused, which would free its number: the job goes on until its attempts run out.
Only the authority's own answer decides about a document or a participant, here as at IRAS and at Oman's SMP: a page of a firewall
or a proxy, whatever its status, is a failed attempt.

`fta_state`: `pending` → `reported` (AS4 receipt from corner 5, official SPIS `0242:000773`) → `accepted` | `rejected`
(corner 5's MLS for the TDD's SBDH instance id) | `withdrawn` (after a Withdraw TDD `TDT-006=W` is confirmed by corner
5) | `failed`; `not_required` for documents of a country without such reports, rejected submissions, international
(non-`0235:*`) inbound senders (SA 1.0.5 §8, EIA 1.0.0 §5.4), outbound documents rejected by C3 before TDD submission,
and when reporting is off. Every TDD sent to corner 5 sets SBDH `MLS_TYPE=ALWAYS_SEND` and dynamic `TDT-011` (`D`
domestic, `IP` cross-border Peppol, `INP` predefined/report-only). When C3 rejects an outbound document after its TDD
was submitted, or the document cannot be delivered for good (SA 1.0.5 table 16.3, rows 3, 7 and 8), C2 automatically queues a
Withdraw TDD (`TDT-006=W`) with a fresh SBDH `InstanceIdentifier` (`pipeline::unsent_in`); so does a cancellation by the
client (`pipeline::cancel`). A report that never went out or that C5 refused is not withdrawn (row 6; `not_required`,
`jobs::report_withdraw`). A document that was only not delivered (`undelivered`) can be sent again until it is cancelled, and gets
a new `S` (`tdd_kind`); so does one that its receiver confirms after all. Its first report counts again as long as no withdrawal of
it has gone out (`pipeline::keep_report_in`; `tdd_attempts` knows). Each `S` after a withdrawal begins another report of the
document (`tdd_report_no`): what corner 5 says about the one before has no bearing on it, and it begins only when the job of the
withdrawal is over. The UAE's report names the transmission of its document (SA 1.0.5 §2.2, `pxs:TransportHeaderID`): where the
next one will be another message, its first report is not kept, but taken back and made anew. When C5
rejects a TDD (`fta_state=rejected`), `fiscenvo-asp document-retry` queues a Resubmit TDD (`TDT-006=R`) with a fresh
SBDH `InstanceIdentifier` and a distinct transmission key; one that C5 never answers it sends again as what it was
(§3.2.2, §7.2.2). One answer counts for all attempts at a report (`pipeline::answer_in`): that C5 has one of them (of several, one
that has a receipt to show), or else that it refuses the last that it may have; a repeat that its access point refused each time is
not there. Of a withdrawal, a refusal of an earlier attempt never counts.

Oman and Slovakia (`asp::corner5`) use the same jobs, columns and states with a report of their own and these differences:
what is exempt (`Authority::exempt`), the code that takes a report back (`D`), and what a refusal by C3 means. In Oman the report is
withdrawn, as in the UAE. In Slovakia it stands (`report_stands`) until the client submits the corrected document under the
same number, whose report is then an `R` with the `UUID` of the first (`tdd_uuid`), or cancels it (or, where it was only not
delivered, until it is sent again). In both countries a
withdrawal or replacement waits for corner 5's answer to the report before it, until `MLS_DEADLINE_MINUTES`: whatever corner 5
processes last stands. Their reports take the
fields over from the invoice as they are written there; the UAE's is built from the parsed invoice (`asp::tdd`).

### National SMPs

A participant of a country with an SMP of its own (`asp::national_smp`) never reaches our SMP's records in the SML: the
`smp_register` job tells Oman's over its API, or looks the participant up in the network until it is published at our access
point. While somebody has something to do first, the job is deferred and not counted as a failure.

### The Peppol Directory

Once a participant is registered, removed or switched (`participants.directory`), a `directory` job tells the
Directory's indexer that it has a business card in our SMP, or none (`asp::directory`). The job says what is the case
when it runs, whatever it was queued for, and ends only if that is still so: what the Directory hears last is right. The
registration does not wait for it and does not fail with it. Participants that a national SMP publishes are for that SMP
to announce.

The job is only the messenger. What the Directory has confirmed is kept with the participant (`in_directory`; NULL when it
may have done what it was told without an answer that reached us, and so from before it is asked for the first entry: the
worker may not live to hear the answer), and what it still has to hear follows from that,
`directory` and `status` (`directory::untold`): an entry or a deletion. So nothing is lost with a job that was given up, ended
for a rollback or run where the Directory is off, nor with a change that a node of the release before has made.
`directory-retry` queues what is open. The Directory deletes an entry whoever has made it: a deletion goes only while the SML
names no other SMP for the participant, and `participant-migrate-out` has the entry deleted itself before it prepares the key
for the next SMP, or prepares none.

### IRAS

Singapore's IRAS (`asp::iras`) is no Peppol participant. The transaction that records the receiver's receipt (or, once the
attempts to get one ran out, its positive MLS) queues an `iras` job; it
sends the same envelope over HTTPS and gets the verdict in the answer. A lost answer makes no second submission: IRAS tells one by
its sender and transmission id, both of which stay.

### Received documents, status and retries

Inbound (we are corner 3; the TDDs below for a UAE `0235:*` receiver, with `pint-ae` enabled, and in the same way for an
Omani one, with `pint-om`, but only about valid documents of Omani senders; elsewhere corner 3 reports nothing):
`received` → `validated` (for UAE `0235:*` senders, TDD role 02 with `TDT-011=D` is
reported to corner 5; MLS `AP` once the client acknowledges, else `AB` after `MLS_GRACE_SECONDS`, default 300 s,
inside the 10-minute UAE PASR MLS SLA; positive MLS is always sent for PINT AE documents per PASR §6, for
others when their envelope asks for it (`MLS_TYPE=ALWAYS_SEND`; without it `FAILURE_ONLY`, Peppol Network Policy 1.0.0 Rule MLS-3);
an eDelivery partner gets no MLS) | `rejected` (for
UAE `0235:*` senders, a TDD of type `F` — the "TDS" — is reported, and MLS `RE` with the rule ids goes back to
corner 2 immediately). Inbound `MLS_TO` values are validated against SPIS 1.0.0 §3.4 and correlated to the signing
C2 certificate's 6-digit SPID (SBDH 2.0.2 §2.6.1, SPOG on MLS 1.0.0 §5.1); invalid, uncorrelated, or unregistered
values fall back to `0242:<c2_spid>`.

The API's `status` maps this onto the vocabulary of Fiscenvo's `http` connector: `submitted`, `accepted` (sent),
`delivered`, `rejected`, `failed`.

Every change is an event (sealed detail) and a webhook. Jobs live in PostgreSQL (see "Scaling", "Work queue") and
are retried with exponential backoff (30 s, an MLS 3 minutes, doubling to 6 h, with jitter), each kind with its own
attempt budget. An MLS (Service Provider Operational Guideline on MLS 1.0.0, 5.5 and 8), a report to a tax authority and its
withdrawal (UAE DCTCE solution architecture 1.0.5, 16.3, case 9) and a submission to IRAS are tried until they arrive: the
budget lasts more than a year, and only a refusal ends them sooner. A clearance has about eight days.

## Partners and the sandbox

**Partners** ([PARTNERS.md](PARTNERS.md)) are resellers that onboard their customers through `/v1/partner`
(`asp::partner`). A partner owns client companies (`clients.partner_id`, fixed once set); every partner query is
scoped by its id, so another partner's client is `404`, never `403`. Partner keys are a third kind of key
(`fasp_partner_`) in their own table, with their own scopes, rate limit and concurrency quota; client keys never
reach partner routes and partner keys never reach client routes, and a partner has no route to documents. A
partner issues client keys only with scopes the operator allowed it (`partners.grantable_scopes`), and creates
production companies only when the operator allowed it (`partners.production_allowed`). It can submit
and remove participants, never verify them: verification stays the operator's (`participant-verify`), because whoever holds a
participant sends tax invoices and reports to the tax authority in that company's name, and the SML and SMP name us as its
provider.
Every change by a partner key is in the audit log (below); a partner webhook (the same signed delivery and retries as client
webhooks, `webhook_events.partner_id`) tells it about keys, suspensions, participant verification and SML outcomes, and quota use.

**End users** ([OPERATIONS.md](OPERATIONS.md#who-your-end-users-are), `asp::end_user`): what the operator has to know of the company
behind a participant (OpenPeppol Internal Regulations Part II, §3.3.1). `end_user_history` has a sealed row for every version of the
record and every check of it, the last version is the record; `participants` has in clear only the names of the items that are
there, the last check and when the next is due, so lists and gauges open nothing. In production `end_user::check_in` stands in the
transaction that takes somebody on (`participant-verify`, `participant-migrate-in`), with the participant locked: it refuses an
incomplete record, a check that names no source, and one of another version of the record than the last (`end_user_history.n`), which
nobody would have looked at. A change sets the check due and touches neither the status nor the network; those who were there before the
register are due without ever having been checked.

**The audit log** ([OPERATIONS.md](OPERATIONS.md#who-did-what), `asp::audit`) has an entry for each change by an
operator command, under a name that `cli::actor` asks for in one place for all of them, by a partner key, and by a
client's key. `partner::audit` writes it in the transaction that makes the change, and `audit::commit` ends that
transaction: it locks the end of the chain (`audit_head`, one row), gives the entry its number and a MAC (HMAC-SHA256
over the MAC before it, the number and every column, with a key derived from the current one of `ARCHIVE_KEYS`, whose id
stands beside it) and commits. The lock is the last that a transaction takes, so nobody who holds it waits for anybody,
and it is held for two statements and the COMMIT, never during a call to somebody else; whoever does not get it within
five seconds has changed nothing (`503`), and has nothing locked any more. A change takes about a millisecond longer for
that (0.6 and 1.7 ms, median), and the whole cluster makes some 360 of them in a second, one after the other
(`audit::sealed_changes_a_second`, PostgreSQL 18 on the same 8 vCPUs, busy with other work); 200 000 entries are checked
in less than a second. Submitting, receiving, acknowledging and reporting documents writes no entry.

The seals are in a table of their own, `audit_chain`, to which a trigger adds a row for each entry. So `audit_log`
itself is never updated (another trigger refuses that), and a node of the release before, which knows nothing of all
this, writes as it did. What it has written, or somebody by hand, is sealed by the next transaction that seals or by the
leader's hourly housekeeping, and marked as sealed by another; `audit-verify` names those entries, since nobody can tell
the two apart. (A third trigger keeps of a webhook's address the host only: that release wrote all of it, and what comes after the
host may be a secret.) The retention purge takes a piece from the beginning of the chain, once it has checked it and its age,
and leaves an entry with the last MAC that went, sealed as documents are: nobody else can say that something is gone
after its time. There the check begins from then on.

**Sandbox accounts** ([SANDBOX.md](SANDBOX.md), `asp::sandbox`) are client companies with `clients.sandbox`, fixed
when created (a trigger refuses a change). Their keys start `fasp_test_` and must match the account's kind. Their
documents (`documents.sandbox`) take the real path through the API, validation, the sealed store, events, webhooks
and the job queue; the worker sends their jobs (`Job.sandbox`, from the job's client at claim time) to the
simulated network instead: delivery, then the receiver's MLS (`sim_mls`), the Tax Data Document built and kept,
then corner 5's verdict (`sim_fta`), each a job like the real ones. Three receiver ids stand for a receiver who is not on
Peppol (refused at once in the UAE and Oman, elsewhere a failed delivery), a rejection by the receiver and a refusal by the FTA. `POST /v1/sandbox/inbound` stores a document through the same
code as a received AS4 message (`pipeline::receive_for`), without a Peppol Reporting record. Sandbox participants
have the status `sandbox` (shown as `registered`): the SMP read API, inbound routing and the uniqueness of verified
participants leave them out, so they are never published and hold no TIN. Production invoice numbers
are unique per issuer among production documents only (migration 0010), sandbox ones per account.

Defence in depth, each layer on its own: a sandbox account's API requests and jobs run inside a task-local scope
(`net::sandboxed`); inside it the Peppol HTTP client (`net::Peppol::client`), the transport's lookup and SML DNS,
the AS4 sender, the clients of the SML and the Peppol Directory and the corner-5 sender refuse. Outside it, the AS4 sender and the corner-5 sender
refuse any sandbox document (`sandbox::guard`), and the jobs of the SML and the Directory and the migration commands any participant of a
sandbox account (`sandbox::sml_guard`, decided on the participant's own account, so a sandbox account holding a
company's TIN never blocks that company). Webhooks and the validation service are not Peppol and stay real. Sandbox data is kept
`SANDBOX_RETENTION_DAYS` and removed by the leader's `sandbox_cleanup` task; separate rate limits and a daily
document quota bound it.

## Scaling

Production runs every part as its own service with its own replicas; any instance can disappear at any moment
(deploy, crash, node loss) without losing or doubling work. Nothing that must agree lives in a process: sessions
do not exist (API keys), and idempotency keys, rate limits, concurrency quotas, duplicate detection, receipts,
caches that are shared, leases and the queue are rows in PostgreSQL; documents and evidence are in the object
store. What stays in a process is either a copy that is checked on use (caches) or a pre-check that is never
looser than the shared one (the rate-limit pre-check).

```mermaid
flowchart LR
  S["senders' lookups"] --> LB["TLS terminator<br/>or ingress (443)"]
  C["client software"] --> LB
  O["other access points"] --> LB
  LB -- "/{participant}…" --> SMP["asp-smp ×N"]
  LB -- "/v1" --> API["asp-api ×N"]
  LB -- "/as4<br/>/edelivery/as4" --> AP["asp-ap ×N"]
  SMP --> PG[("PostgreSQL")]
  API --> PG
  API --> S3[("object store")]
  AP --> PG
  AP --> S3
  PG <--> W["asp-worker ×N"]
  S3 <--> W
  W --> OUT["access points, corner 5,<br/>MyInvois, IRAS, SMPs, SML,<br/>Peppol Directory, webhooks"]
```

PostgreSQL (a primary; a read replica and PgBouncer are optional) holds the documents' records, events, jobs, leases, rate
buckets, quota slots, the shared cache and the validation rules; the S3-compatible object store the sealed documents, reports and receipts. The
workers' jobs: `clear` (MyInvois), `send` (AS4), `delay` (a client hears that its document has not arrived yet), `report` (Tax Data Documents to corner 5), `iras`, MLS, webhooks, registrations
at the SML and the national SMPs, the Peppol Directory, Peppol Reporting. The leader, one worker at a time, runs the periodic tasks: the monthly
TSR and EUSR, retention purge, revocation refresh, comparison with the SML's DNS, sandbox clean-up, partitions, housekeeping.

| Service | Does | Scales on | When an instance dies |
| ------- | ---- | --------- | --------------------- |
| `asp-api` | client API `/v1` | CPU, request rate (HPA on CPU) | the load balancer retries elsewhere; a submission either committed (document, events, jobs in one transaction) or not; a client retrying with its `Idempotency-Key` gets the first answer from any replica |
| `asp-ap` | AS4 receiving endpoint | CPU (signature checks, decryption) | the sender gets no receipt and retries (AS4); duplicates are found by `(sending AP, MessageId)` and the envelope in PostgreSQL, on any replica |
| `asp-smp` | SMP read API | CPU (signing, cached in the shared cache: one signature per answer for all replicas) | the next lookup goes to another replica |
| `asp-worker` | the job queue; the leader runs the periodic tasks | queue depth and age (`asp_jobs_ready`, `asp_jobs_oldest_ready_seconds`), CPU | its jobs are taken over when their leases expire (`JOB_LEASE_SECS`); its leadership after `LEADER_LEASE_SECS` |

One image holds every binary and the command picks the service: the services share one schema and must be
deployed at the same version, so one artefact per release (built, scanned and signed once) is simpler and safer
than four; the binaries share almost all their code, so per-service images would save little.

### Work queue

Jobs are rows (`jobs`): kind, object, priority, client lane, attempts, `run_at`, a lease (`lease` UUID, the fencing
token of a claim, and `locked_until`). A claim is one statement: the distinct (priority, client) lanes with a due
job are found with a loose index scan, each lane gets at most its share of the batch (so one client's flood of
ten thousand invoices does not delay another client's one), and the rows are locked with `FOR UPDATE SKIP LOCKED`
(concurrent workers never claim the same job). Its cost grows with the number of lanes that have work queued at the same
moment (two index probes each), not with the number of jobs: with 50 000 queued jobs, a claim of 16 takes 1 to 2 ms
in 4 lanes and 3 to 6 ms in 200.

None of this depends on PostgreSQL's statistics, which say after a quiet time that no job is open, nor on the plans that a
session keeps from then. By those every index of the open jobs is equally good, also one that has to be read to its end,
for each lane or for each job. So the claim runs in a transaction that forbids PostgreSQL to sort (`jobs::IN_INDEX_ORDER`;
only the lanes' index has the order that it asks for), and a statement about one job names it in a form that only the
primary key, or the index by kind and object, can serve (`jobs::open_job`). A new statement that runs for every job has to do
the same; `partitions::a_backlog_after_a_quiet_time_…` counts the blocks that they read. (Those of a single request, such as a
retry or a cancellation, ask for `done_at IS NULL` plainly: some milliseconds with 20 000 open jobs. A table of a few pages is
read whole instead, until it has grown and autovacuum has analyzed it: about a minute.)

A running job's lease is renewed every third of `JOB_LEASE_SECS`; when the renewal finds the lease gone (another
worker took the job after it expired), the job is cancelled; so is one that runs for five leases (or five `HTTP_TIMEOUT_SECS`,
if longer), as a failed attempt. A result is recorded only `WHERE lease = <ours>`, and
a job's effects (a receipt, a transmission record, a state change) are recorded in a transaction that first locks
its job row and checks the lease (`jobs::fence`). Failures retry with exponential backoff (30 s, an MLS 3 minutes, doubling
to 6 h, jitter), or sooner, once whoever did not answer has answered another job ("Failures and recovery" below), until the
kind's attempt budget is spent (22 attempts for a document: three days; more than a year for an MLS, a report, its withdrawal
and IRAS). An answer that says
"not yet" (a national SMP, MyInvois) is no failure and ends a row of them. A job whose worker dies during its last
attempt is failed when its lease expires; a poison job therefore stops at its budget, its document or its report becomes `failed` (a withdrawal or an MLS that was given up is a note; until the operator retries it, or a positive
MLS comes after all), and the job stays as a dead letter with its last error (`asp_jobs_dead`). Priorities: MLS (10-minute UAE PASR SLA) and the
word to a client that its document is delayed before sending
and MyInvois's clearance, before reporting (IRAS too), before webhooks and registrations, before monthly statistics. A worker that is stopped claims
nothing more, lets running jobs finish within `SHUTDOWN_DRAIN_SECS`, then hands the others back (the attempt not
counted) so another worker takes them at once.

**A delay is told in time.** Peppol gives ten minutes from the first attempt to telling a client that its document has no receipt
(Service Level Requirements 1.0.1, 7), and the `send` job may be asleep for hours by then, or hang in an attempt, or its worker is
dead. So another job watches (`asp::delay`): queued after the first attempt that failed, or when a sending is not looked at again
before its eighth minute is over, due at the ninth. It tells the client once for each sending, unless the document has arrived,
failed or been given up meanwhile. A document that gets through at the first attempt, as nearly all do, costs nothing.

**Exactly once.** Delivery is at least once (a worker can die after sending and before recording); every effect is
idempotent so that the outcome is exactly once:

* the AS4 MessageId of a transmission is derived from the document and what is sent, and the envelope (SBDH
  instance id) is stored before the first attempt: a retry is the same message again, which the receiver drops
  as a duplicate and receipts again (ebMS3 duplicate elimination). Our receiver recognises a retry by its envelope,
  not by its signature digests, which change every time a message is signed and encrypted again;
* what an access point has refused with a signed error it may remember by its MessageId, and then refuses each repeat.
  How often a document, a report or its withdrawal went out is counted before it goes, and each signed refusal takes one
  off, as does an attempt that found no connection (`documents.send_unanswered`, `tdd_attempts.unanswered`): at none it is
  nowhere, and what was refused goes as another message when it is wanted again: a document at a retry by hand
  (`documents.send_no`), a report and a withdrawal also when the document arrives or is cancelled after all
  (`pipeline::refused_each_time_in`, the next attempt). After one attempt without an answer it stays the same;
* where a document went before is kept (`earlier_transmissions`): it was refused there, or the receiver has left that
  access point while our receipt was lost. When that one confirms it, its transmission counts, and no other goes out;
* a document's Tax Data Document is built and stored once (a second worker that loses the race uses the stored
  one), so corner 5 always gets the same report under the same MessageId;
* MLS messages have stable ids per document and status, and the same content on every attempt (issued when the
  document was received, or acknowledged for AP), so a receiver that compares a repeat's content takes it as the
  same message;
* the receipt, the Peppol Reporting transmission record and the state change are recorded once, by the lease
  holder, in the transaction that also ends the job: a worker that dies after that COMMIT, or whose COMMIT
  answer is lost, leaves nothing to repeat or to give up; a job is done only once its receipt is recorded (a
  confirmation from corner 5 or the receiver may arrive first, when a worker died after sending);
* an SML job's new participant state and the partner's `participant.registered` are recorded the same way, so a
  worker that dies or loses the database after the SML answered leaves the job to run again (the SML call is
  idempotent), never a registration the partner is not told about;
* what a job records before sending (the access point it sends to) is written under the same lease check, so a
  worker that lost its lease cannot overwrite it; a receiver's signed refusal is recorded by message when it
  arrives (`peer_refusals`; while the database is away, as soon as it is back), so a later EBMS:4001 after a refusal is
  not taken as delivery (unless the database was away for longer than the lease, and the worker ended or another one sent
  the message again before the refusal was recorded);
* an object uploaded for a row (a document, a receipt) is deleted again only when the row surely was not stored:
  after an error from COMMIT it stays (an orphan at worst), never the only copy of a stored document.

`crates/asp/tests/cluster.rs` proves it: three workers on one database, a slow corner 5, a worker killed in the
middle of its leases and started again: every invoice is sent and both Tax Data Documents reported, each recorded
once (one `sent` event, one transmission record, one TDD and one corner-5 receipt per document), the killed
worker's leases were taken over (`reclaims`), and corner 5 got repeats that it dropped by MessageId.
`crates/asp/tests/integrity.rs` injects the faults between those steps: a lost COMMIT answer (the fault proxy
forwards the COMMIT and drops its answer) for a submission, an inbound document, a receipt, corner 5's receipt
and an MLS; a worker stalled until its lease is taken over; a database failure while a job is given up.

### Leader election

The periodic singletons (queuing the monthly TSR/EUSR, the retention purge, the sandbox cleanup, creating the next months'
partitions, refreshing cached revocation answers before they expire, comparing our registrations with the SML's DNS,
housekeeping of the shared tables) run in the workers, in whichever holds the lease row
`leader_leases('periodic')`. The holder renews it every third of `LEADER_LEASE_SECS` counted from its last renewal,
also while a task runs and across tasks (a purge or a slow revocation fetch can outlast the lease, and so can a
run of short tasks); the renewal runs beside the task, which may hold the lease row until it commits. When a
renewal finds the lease lost, none succeeds for a whole lease, or the running task takes more than an hour, the task is
cancelled, so a stale leader
does not purge or change partitions next to a new one; on shutdown the running task is cancelled and the lease
handed back at once. A takeover after expiry increases its `token`. Every run of a task records `(task, period)` in `singleton_runs` in the transaction that
first checks, with `FOR SHARE`, that the holder still has the lease with that token (a takeover waits for that
transaction). A period therefore runs once, and a leader that was paused and wakes up after losing the lease can
run nothing; the Peppol Reporting period is queued inside that same transaction. Work done after that
transaction (the purge, partition maintenance, refreshes, housekeeping) that fails, or is cancelled because the
lease was lost, clears its period's record, so it runs again at the next tick instead of waiting for the next
period. Advisory locks are not used: they
are session state, which PgBouncer's transaction mode cannot keep. A gracefully stopped leader hands the lease over
at once. Tested in `cluster.rs` (failover, stale leader with its old token, graceful handover).

### Storage

`BLOB_STORE=s3` keeps document payloads, Tax Data Documents (withdrawals too) and their AS4 receipts (the record of each transmission's receipt, `peer_acceptances`, stays in PostgreSQL) in an S3-compatible object
store (AWS S3 in `me-central-1` for UAE residency, MinIO, others); `db` keeps them in PostgreSQL (development, small
installations). Either way the data is sealed first (XChaCha20-Poly1305, `ARCHIVE_KEYS`, the object's name
authenticated, so a swapped object does not open); the store never sees a document. Requests are signed with AWS
Signature V4 over RustCrypto HMAC-SHA256 (the AWS documentation's examples are unit tests). Each write gets its own
object name, so two workers racing on a document never overwrite each other's object; the database column holds
the sealed value or a pointer, and both can coexist. A row is read without a sealed value of more than 64 KiB, which
follows once there is room for it (`blob::unless_large`). The retention purge deletes a document's objects before its
row (an interrupted purge finishes on its next run); `fiscenvo-asp migrate` creates the bucket when missing.

### Database

* **Connections**: `DATABASE_MAX_CONNECTIONS` per process; size PostgreSQL (or PgBouncer) for the sum.
* **PgBouncer** (transaction pooling, 1.21+; `deploy/pgbouncer/pgbouncer.ini`): with `DATABASE_PGBOUNCER=on`
  the services hold no session state (no `SET`, `LISTEN`, advisory locks, temporary tables). Their statements are named and cached: sqlx
  prepares a statement (Parse, Describe, Sync) and runs it (Bind, Execute, Sync) in two round trips, and between
  them PgBouncer may hand the server connection to another client, so an unnamed statement can meet another
  client's parameters; PgBouncer tracks named statements (`max_prepared_statements` > 0) and prepares them again on
  whichever server connection a client gets. Migrations take a session lock: they go to PostgreSQL itself
  (`fiscenvo-asp migrate` against the database, or `DATABASE_DIRECT_URL` with `DATABASE_PGBOUNCER=on`); the
  services refuse to start on an older schema. `make test-pgbouncer` runs every suite through a real PgBouncer
  (each test in a database of its own: a `search_path` does not survive transaction pooling either);
  `crates/asp/tests/pgbouncer.rs` holds the interleaving case (with unnamed statements, 1 933 of 3 600 of its
  queries fail).
* **Read replica**: `DATABASE_READ_URL` serves document lists, archive exports, usage counts, a partner's list of clients, the SMP read API and the
  `service-report`; everything a
  client must read back at once after writing (a submission's answer, a document by id, the list of what is not
  acknowledged) uses the primary, the SMP asks it before it says that a participant is not here, and so
  does the monthly Peppol Reporting (a lagging replica would miss the month's last transmissions; the month is
  counted, grouped by the database, two hours into the next month by the database's clock).
* **Service levels** (`asp::levels`): the times that they are measured from stand on the document (migration 0049) and on each of its
  reports (0054), written by the statements that change them anyway, so that no message costs a write more; only a receipt that took too
  long is written down afterwards. The report reads the month through the index on client and time, a day per statement: a longer one
  would keep the primary from cleaning up behind its queue, and a replica would cancel it.
* **Hot queries are indexed**: the claim (`jobs (priority, client_id, run_at) WHERE done_at IS NULL`), job lookups
  by object and by whom they wait for, open-job uniqueness, finished-job purge; documents by client, idempotency key,
  invoice UUID and number, SBDH and TDD instance ids, retention date; events by document; duplicate markers by (peer, MessageId); transmissions by
  time; the shared cache by key and expiry. State that is cheap to lose (rate buckets, quota slots, the shared
  cache) is in UNLOGGED tables: no WAL, emptied after a crash or failover, which only resets limits and caches.
* **Time partitioning** (migration 0005, `asp::partitions`): the append-only tables that grow with traffic are
  monthly range partitions on their time column: `document_events` (`created_at`; every state change: the audit
  trail), `transmissions` (`at`; the Peppol Reporting data), `webhook_events` (`created_at`) and `job_history`
  (`done_at`; finished jobs leave the queue a week after they finished, the window of `asp_jobs_dead`, so `jobs`
  holds open work and recent history only; one whose month was already dropped just goes). The primary keys include the time column; the migration converted
  the existing tables without copying a row: each became the partition `<table>_legacy` (everything before the
  following month) and is dropped like any other month once all of it is past retention; the sequences stay owned
  by the parent. The leader's hourly task "partitions" (and `fiscenvo-asp migrate`) creates three months ahead
  (`asp_partitions_ahead_days`, alert below 31: an insert without a partition fails). The retention purge drops
  whole months: webhook events and job history after `RETENTION_OPERATIONAL_DAYS` always, and with `PURGE_EXPIRED`
  events and transmissions after `RETENTION_YEARS` (366 days a year, the arithmetic of a document's
  `retain_until`). Expired documents are taken in `(retain_until, id)` order, so one whose objects cannot be
  deleted yet does not hold up the rest.
  A month of events goes only once none of its documents is left; events have no foreign key to `documents`, so
  purging a document does not delete its events row by row (they go with their month, at most a month
  after the document). DDL runs with `lock_timeout = 500ms`, so a long transaction delays the maintenance of its table
  (tried again every few seconds) instead of queueing every insert behind it. A document's events are read with its creation date as lower bound, so only
  the months from then on are searched. Not partitioned, on purpose: `documents` (each has its own retention date,
  30 days for refused submissions; unique keys over all time: idempotency key, invoice UUID, SBDH ids),
  `as4_received` (duplicate detection needs `(peer, MessageId)` unique over all time; kept 400 days, purged in
  batches by its index), `audit_log` and `audit_chain` (one chain; changes are few), `singleton_runs`
  (`(task, period)` fences the leader; small), `jobs` (the queue, updated in place).
  `crates/asp/tests/partitions.rs`: conversion of populated tables, rows in their month, months ahead, retention
  (a month holding a retained document's events stays), EXPLAIN: the hot queries use indexes and touch only their
  months.

### Caches

Outbound SMP lookups (the receiver's signed answer, with the redirect that led to it, `SMP_LOOKUP_CACHE_SECS`), OCSP answers and CRLs (until their
`nextUpdate`), MyInvois's access tokens (sealed) and our own signed SMP answers are cached in two levels: each replica's memory with a time to live,
in front of a table every replica shares. A missing or expired key is fetched once at a time per replica (single
flight; when that fetch fails, those that waited for it get its failure), so a burst of messages to one receiver is one
lookup. Correctness never depends on a cache: every value
is checked when it is used (the SMP signature and signer, the OCSP signature, responder, CertID and freshness,
the CRL's issuer and dates), so a stale, foreign or tampered entry is refused, never trusted; a value whose refresh
fails is used until it expires (an SMP or responder outage does not stop traffic). A cached SMP answer is dropped
and read again when the certificate it names is refused, has expired or cannot decrypt our message (EBMS:0102), and
marked due for a refresh on an unreadable or unsigned answer (so a rotated certificate is fetched at once when the
SMP answers, while stale-if-error still serves the cached answer if the SMP is down too). The leader refreshes revocation answers ten minutes before they are due.

### Limits across replicas

The rate limit per API key is a token bucket row updated by one atomic statement per request, behind a per-replica
pre-check (a replica never lets a key past the limit on its own, so a key hammering past its limit costs the
database nothing). Only requests that prove the key's secret are counted: the key id is not secret, so a request
with a wrong secret costs one indexed read, no write and nothing of the key's limit, and an unknown id leaves no
state. Archive exports are a quota too (two per client), held for the whole export.
Concurrency quotas — API requests per client (`CLIENT_MAX_CONCURRENT`), inbound AS4 messages per sending access
point (`PEER_MAX_CONCURRENT`, counted only after the signature verified, so nobody can use up another's share),
outbound messages per receiving access point (`PEER_SEND_MAX_CONCURRENT`) — are slot rows with an expiry: a replica
that dies holding slots frees them when they expire. Jobs that find an access point's slots taken stand in line
(`limits::Lines`): a worker that gives a slot back wakes the job that has waited longest there, as far as it knows them. One that asks
in the same moment may be quicker: with corner 5 at 30 s a report, 91 % of the slots went to one of the sixteen oldest with 480 in line,
45 % with 2 700. For the slots of other workers they ask by themselves, spread so that each slot is asked for some four times while a
message there takes its time, however many wait, and each job once a minute at least. PostgreSQL is enough at the target rate (measured in
docs/BENCHMARK.md on PostgreSQL 18.7 with 32 concurrent tasks: 17 678 rate-limit decisions/s on a single hot key and
24 404/s spread over 1 000 keys, 6 389 quota slot acquire-and-release cycles/s, and 272 batch job claims/s = 4 352
jobs/s from a single claimer — 20× to 231× headroom on rate/quota operations and ~5× single-claimer headroom on jobs
after accounting for per-invoice operation multiplicity), so an optional Redis backend is not needed and not built.

### Operations

Each service drains on SIGTERM: readiness fails at once, and workers let running jobs finish and hand back the others and the leader
lease. Requests are served meanwhile, for `SHUTDOWN_DELAY_SECS` at least, as a job may be sending to this very process; then the
listeners stop accepting and finish. `/readyz` checks
that the database takes writes and, where used, the read replica and the object store. Metrics per service on the ops listener: counters per process,
queue depth and age from the database (`asp_jobs_ready`, `asp_jobs_oldest_ready_seconds`, `asp_jobs_running`,
`asp_jobs_dead`; `asp_documents_oldest_open_seconds` and `asp_mls_oldest_open_seconds`, also while a document or an MLS only
waits), overdue reports and status messages,
lease expiries and losses, retries, deferrals, rate-limit and quota refusals, leadership, and
latency histograms (validation, AS4 build, send, inbound verification, job duration per kind). The person on call has commands
([OPERATIONS.md](OPERATIONS.md#operator-commands), `asp::ops`): PostgreSQL answers in JSON, shown as a table to people, by its indexes
and never through all documents (`tests/ops.rs` counts the scans), but for an AS4 message id that nobody has answered yet: ours are
made from the document's id and stored with the answer. Logs are JSON lines
on stderr with the `trace_id` and `span_id` of the request or job; the W3C `traceparent` is read from requests,
stored with the jobs they queue, continued by the worker and sent on AS4 and webhook calls, so one trace follows a
document through every service; with `OTEL_EXPORTER_OTLP_ENDPOINT` the spans are exported over OTLP/HTTP.
Deployment: docs/DEPLOYMENT.md.

### Failures and recovery

The service assumes every dependency fails, and each failure has one tested behaviour
(docs/SECURITY-TESTS.md, "Outages"):

| Failure | Behaviour |
| ------- | --------- |
| PostgreSQL unreachable, restarting, failing over, full, or its host gone without closing a connection | client API `503 unavailable` with `Retry-After` (`error::db_unavailable`), AS4 `503`, readiness fails; jobs retry, and no statement of the queue waits longer than a lease (`asp::answered`); transactions make every write all or nothing |
| A worker or node dies, or loses the database (partition) | its leases expire and other workers take the jobs over; its late results are fenced; the leader lease moves |
| Object store down, slow, failing, full, or answering with other bytes | submissions and inbound `503` (nothing half-stored); jobs retry, also when the store says `NoSuchKey` (a copy may lag behind the database) |
| A receiver (access point, corner 5, MyInvois, IRAS, webhook endpoint, SMP, DNS, OCSP/CRL) down, hung, slow, failing, half-answering | bounded by timeouts, retried with backoff (30 s, an MLS 3 minutes, doubling to 6 h; per-kind budgets, more than a year for an MLS and reports), never a final refusal; a job remembers who did not answer it (`jobs.waits_for`), and whenever that one answers, or another job gets past it with what the cache kept of its answer, the next two are due, as an extra attempt (`jobs::answers`), so a backlog drains in a few doublings and does not knock a weak receiver over |
| Certificates expired (ours), or expired, revoked or of a CA no longer trusted (a receiver's, its SMP's) | what needs them is not sent, and retried with the reason; an expiry gauge of ours for alerts |
| Clock skew between replicas | leases, leadership, rate limits and quotas use the database's clock; AS4 does not check timestamps |
| Logs cannot be written | lines dropped and counted; the service goes on |

## Data at rest

Document payloads, what lists show of them (names, amount, due date: `documents.overview`), Tax Data Documents, what
MyInvois gets, AS4 receipts (ours and corner 5's), validation errors, why a document has failed, event details, the records
of end users, a partner's evidence, webhook payloads and webhook secrets are sealed with XChaCha20-Poly1305 under
`ARCHIVE_KEYS`; the row id and column are authenticated, so a ciphertext cannot be moved to another row. Identifiers, states and dates stay in clear for
queries. API keys are stored as HMAC-SHA256 with a pepper. Retention is `RETENTION_YEARS` (default 7; with `pint-ae` at
least 7, per UAE PASR Annexure Item 5).

## Open questions and resolved specifications

Those of Peppol and the UAE; the other countries' are in [ROADMAP.md](ROADMAP.md#open-questions).

1. **Run-time official validation.** Every specification but PINT AE has it (`asp::rules`). PINT AE does not need it: the
   Rust rules agree with the official XSD and Schematron of both releases on the generated corpus, two deliberate stricter checks aside ("PINT AE versions"), and
   the official artefacts run in CI (`make pint-diff`). No Java at run time. What remains is the residual risk listed there.
2. **FTA corner 5 (resolved by UAE DCTCE SA 1.0.5 & EIA 1.0.0).** SA 1.0.5 §13.5 publishes `0242:000773` as the
   FTA corner-5 participant identifier (`FTA_C5_PARTICIPANT` remains configurable for testbed/sandbox overrides),
   SA 1.0.5 §3.2/§4.2/§5.2/§7.2/§15.5 mandate `MLS_TYPE=ALWAYS_SEND` on every TDD and confirm TDDs by MLS
   (`FTA_C5_CONFIRMATION=mls`, default; `receipt` remains available for test peers), and SA 1.0.5 specifies TDD
   Withdraw (`TDT-006=W`) on C3 rejection, Resubmit (`TDT-006=R`) on C5 rejection, dynamic `TDT-011` (`D`/`IP`/`INP`),
   the three predefined endpoints (`0235:9900000097`/`98`/`99`), and skipping C3 TDD reporting for non-UAE senders (§8).
3. **Reporting and MLS deadlines (resolved by UAE PASR 2025.06.10 Annexure).** UAE PASR Annexure mandates:
   10-minute MLS receipt SLA (`MLS_DEADLINE_MINUTES=10`, `MLS_GRACE_SECONDS=300`, gauge `asp_mls_overdue`),
   15-minute C2→C5 TDD submission SLA (`FTA_REPORTING_DEADLINE_MINUTES=15`, gauge `asp_fta_reports_overdue`), and
   7-year transaction log and archive retention (`RETENTION_YEARS=7`, minimum 7). The published 14-Business-Day
   issuance and transmission deadline (MD 197/2026, `TRANSMISSION_DEADLINE_BUSINESS_DAYS=14`, `BUSINESS_HOLIDAYS`)
   remains recorded as an audit note on late submissions (`asp::deadlines`, `crates/asp/tests/fta_deadlines.rs`).
4. **MLS default and `MLS_TO` routing (resolved by OpenPeppol eDEC 2026-07-02 & UAE PASR §6).** Peppol Network
   Policy 1.0.0 Rule MLS-3 sets the network default when `MLS_TYPE` is absent/invalid to `FAILURE_ONLY`, while UAE
   PASR §6 mandates both positive and negative MLS for all UAE PINT AE business documents. Inbound `MLS_TO` is
   validated against SPIS 1.0.0 §3.4 and correlated to C2's certificate SPID (SBDH 2.0.2 §2.6.1, SPOG on MLS
   1.0.0 §5.1) with SMP fallback to `0242:<c2_spid>`.
5. **Peppol Reporting scope (resolved by SPOG on MLS 1.0.0 §10–10.1).** MLS messages are Peppol Dataset exchanges
   and are counted in TSR as a distinct Dataset Type (with `SenderCountry = COUNTRY_C1` and
   `COUNTRY`, `AE` by default, as `ReceiverCountry` for inbound MLS, and `ReceiverCountry` omitted for
   outbound MLS), and excluded from EUSR because MLS is an SP-to-SP exchange with no end-user participation. TDDs are
   counted in TSR and (with the reporting taxable person as end user) in EUSR.
6. **SML client.** Tested against a loopback emulator of the official SML 1.3.0 management WSDLs and
   schemas (v1.2.0), including mutual TLS, SMP records, participant jobs, migration and BDXL DNS, and of the change of the SMP's
   certificate as the SML's own software (DomiSML 4.3 to 5.1) does it. The registration of an SMP and of an address, and that
   change with its nightly job, also ran against DomiSML 5.0.1 and 5.1.0.4 themselves, the European Commission's builds.
   With a Peppol test SMP certificate, verify the live SMK server certificate chain, certificate-to-SMP
   mapping, Read input, fault responses and DNS propagation delays. Production SML onboarding and checks
   with the production SMP certificate remain separate. See [SML management](OPERATIONS.md#sml-management).
7. **EmaraTax end-user verification API** (MD 168/2026 Art. 12, UAE PASR §1): not specified publicly; not
   implemented. Until it is, the operator verifies every production participant by hand, partners' too, and must
   obtain explicit end-user consent before SMP/SML registration (it is an item of the end user's record). There is no
   "trusted to verify" partner flag: it would delegate the ASP's verification and let a leaked partner key publish any TIN.

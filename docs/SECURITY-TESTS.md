# Security tests

What the test suites prove about the service's security, and where each defence lives in the code. Every row
names the tests; `cargo test` runs them (integration suites need `DATABASE_URL_TEST` pointing at an
`asp_test_*` database and are skipped without it).

`make test` (scripts/test.sh) runs everything below with throw-away PostgreSQL and MinIO containers. By hand:

```sh
export DATABASE_URL_TEST=postgres://USER:PASS@localhost/asp_test_x     # never a production database
export S3_TEST_ENDPOINT=http://127.0.0.1:19000 S3_TEST_ACCESS_KEY=… S3_TEST_SECRET=…   # MinIO, for object_store.rs
cargo test -j 3 --workspace -- --test-threads=3
cargo test -j 3 -p fiscenvo-asp --test official -- --ignored           # official OpenPeppol artefacts (Java, network)
tests/interop/oxalis-env.sh up && cargo test -p peppol --test interop_oxalis -- --ignored \
  && cargo test -p fiscenvo-asp --test interop_oxalis_inbound -- --ignored; tests/interop/oxalis-env.sh down
```

| Suite | File | What it covers |
| ----- | ---- | -------------- |
| Integrity and authorisation | `crates/asp/tests/regressions.rs` | MLS sender authorisation, AS4 duplicates and atomic storage, validator and CRL outages, jobs ending on their last attempt, SSRF through directory endpoints, body and answer size limits, envelope against invoice, the status state machine, SML faults, participant states, scopes, retention of refused submissions, listener limits |
| User cases | `crates/asp/tests/user_cases.rs`, `crates/asp/tests/startup.rs` | Every client API flow end to end; start-up validation of the configuration through the real binary |
| Injection | `crates/asp/tests/injection.rs` | SQL, header, log, XML, identifier, path, JSON, Unicode, MIME and WS-Security injection |
| OWASP API Top 10 (2023) | `crates/asp/tests/owasp_api_top10.rs` | API1..API10 |
| MITRE ATT&CK | `crates/asp/tests/mitre_attack.rs` | Techniques that apply to an internet-facing message gateway |
| Fuzzing | `crates/peppol/tests/props.rs`, `crates/peppol/tests/fuzz.rs`, `crates/asp/tests/fuzz_inputs.rs` | Parsers and API inputs: never panic, bounded time and memory |
| AS4 attacks | `crates/peppol/tests/as4_loopback.rs` | Wrapping, downgrades, tampering, decryption order, receipts |
| C14N | `crates/peppol/src/c14n.rs` tests, `crates/peppol/tests/c14n_differential.rs` | W3C vectors, 400-document differential against libxml2, linear cost |
| Discovery | `crates/asp/tests/discovery.rs` | SML DNS (fake NAPTR server) → SMP → signed metadata under a test SMP CA; untrusted SMP signers; SML ownership |
| SML management | `crates/asp/tests/sml_emulator.rs` | Mutual TLS, certificate mapping, WSDL actions and XML order, SMP lifecycle, participant jobs, list operations, migration and BDXL ownership, malformed answers, size cap and timeout retries |
| PINT AE differential | `crates/asp/tests/pint_differential.rs` (replay on every run; `make pint-diff` with Java) | The service's Rust rules against the official UBL XSD and PINT AE Schematron of 1.0.5 and 1.0.4 on 5 238 / 5 226 generated documents: no verdict and no rule-id disagreement (docs/ARCHITECTURE.md, "Validation") |
| Partitions | `crates/asp/tests/partitions.rs` | Conversion of populated tables without moving rows, rows in their month, months created ahead, retention drops whole months only (never one holding a retained document's events), job history, EXPLAIN: indexes used and months pruned |
| Slow clients | `crates/asp/tests/slow_clients.rs`, `crates/asp/src/server.rs` tests | Deliberately slow raw TCP clients on /v1, /as4 and the SMP: slowloris heads, idle and silent connections, slow POST bodies (their request slot comes back), connection limits per listener and per address, a slow but steady upload accepted |
| Resource bounds | `crates/asp/tests/resource_bounds.rs` | What one request may cost, each resource measured: bytes allocated per parse (nested amounts, UBL fields nested in extension content), UBL written from JSON stopping at the size limit, request body bytes in memory per listener, request slots while oversized bodies drain (the partner tree's too), a peer that stops reading cut off and its connection freed, answers waiting for slow readers within their budget and without a request slot, archive exports holding no database connection while the client reads and two per account, wrong secrets and unknown key ids leaving no rows or memory and locking no key out, no outbound call through an environment proxy, a 9999-12-31 issue date answered |
| PgBouncer | `make test-pgbouncer` (every suite through PgBouncer 1.26 in transaction pooling), `crates/asp/tests/pgbouncer.rs` | Prepared statements across server connections, leader election, leases, quotas and idempotency through transaction pooling ("PgBouncer and transaction pooling" below) |
| Corner 5 and deadlines | `crates/asp/tests/fta_deadlines.rs`, `crates/asp/src/deadlines.rs` tests | 14 Business Days (MD 197/2026), corner 5 confirmation by MLS or receipt, overdue reports |
| Live network (opt-in) | `crates/asp/tests/ocsp_live.rs` | Real OCSP responders (DigiCert demo chain: valid, revoked, expired), the production Peppol SML and an SMP's signed answer, a production Peppol AP certificate by OCSP and CRL |
| Live network (opt-in) | `crates/asp/tests/discovery_live.rs` | Participants of the production network through the production SML and their SMPs: every registered document type resolved to a verified AS4 endpoint (results below) |
| Multi-instance | `crates/asp/tests/cluster.rs` | Two API, two AP replicas and three workers on one database: exactly-once sending and reporting with a worker killed mid-lease, lease hand-back, leader failover and fencing, cluster-wide limits, idempotency and duplicates across replicas |
| OCSP | `crates/peppol/tests/ocsp.rs`, `crates/asp/tests/revocation.rs` | RFC 6960 answers (status, responder authority incl. id-pkix-ocsp-nocheck and key rollover, signature, CertID, freshness, nonce, garbage, 3 000 mutations); in the service: OCSP before CRL, an "unknown" overriding a cached "good", answers without nextUpdate kept minutes, a cached answer that no longer verifies fetched again, hard/soft-fail, shared cache re-checked, leader refresh of each method's answers, no private addresses |
| Object storage | `crates/asp/tests/object_store.rs` (needs `S3_TEST_ENDPOINT`, e.g. MinIO) | Sealed objects, moved or altered objects never open, outages store nothing, purge, bucket creation; SigV4 against the AWS documentation's examples (`s3::tests`) |
| PINT AE versions | `crates/asp/src/pint.rs` tests, `user_cases::the_current_and_the_previous_pint_ae_versions_are_accepted_and_recorded`, `crates/asp/tests/official.rs` | Rules that differ between 1.0.4 and 1.0.5; recorded version; refusal with the current rules; official artefacts of both versions |
| Integrity under faults | `crates/asp/tests/integrity.rs` | A lost COMMIT answer (the proxy forwards the COMMIT and drops its answer), a worker stalled until its lease is taken over, database failures between steps: no document, report, MLS or webhook lost or recorded twice ("Integrity" below) |
| Outages (in process) | `crates/asp/tests/chaos.rs`, the outage tests in `discovery.rs` and `revocation.rs`, `user_cases_faults.rs` | Every dependency behind a fault proxy (`tests/common/fault.rs`): down, hung, slow, 5xx, half answers, resets, partitions; exactly once, no stuck job, statuses, backoff, metrics, recovery ("Outages" below) |
| Outages (processes, Docker) | `crates/asp/tests/chaos_nodes.rs`, `crates/asp/tests/chaos_docker.rs` (`scripts/chaos.sh`) | Nodes as real processes: SIGKILL under load, a full log disk, a clock two hours ahead; PostgreSQL killed and frozen under load; MinIO filling up |
| Real-world errors | `crates/asp/tests/real_world.rs`, `crates/asp/tests/official_real_world.rs` | The catalogue in [REAL-WORLD-ERRORS.md](REAL-WORLD-ERRORS.md) |
| Security breadth, ASVS | `crates/asp/tests/security_breadth.rs` | The object store, the job queue and PgBouncer under OWASP API / MITRE ATT&CK; OWASP ASVS 4.0.3 V2, V3, V6, V7, V13, V14 |
| Container hardening | `crates/asp/tests/hardening.rs`, `scripts/check-image.sh` | Image non-root, distroless, no shell; compose and Kubernetes restricted (read-only, no capabilities, no privilege escalation, seccomp, no token) |
| Coverage-guided fuzzing | `fuzz/` (cargo-fuzz, `scripts/fuzz.sh`) | Twelve libFuzzer targets, seeded from the fixtures and the catalogue ("Fuzzing" below) |
| Partners | `crates/asp/tests/partners.rs`, `sml_emulator::a_partners_participant_reaches_the_sml_only_after_the_operators_verification` | Every partner endpoint and operator command; key life cycle; suspension; participant verification; usage; partner webhook; audit log; the production flow through the SML emulator ("Partners and the sandbox" below) |
| Sandbox | `crates/asp/tests/sandbox.rs` | A sandbox account end to end on the simulated network, test triggers, simulated inbound, quota, cleanup, publication, and the no-network proofs ("Partners and the sandbox" below) |
| API reference | `crates/asp/tests/openapi.rs`, `owasp_api_top10::api9_every_route_is_documented_and_every_documented_route_exists`, `owasp_api_top10::api5_each_operation_needs_the_key_kind_and_scope_its_openapi_operation_names` | docs/openapi.yaml against the service: the served JSON is the YAML, every route an operation and the reverse, each operation's key kind and scope enforced, every example valid, the error codes the code's, real answers of every operation and real webhook deliveries valid against the documented schemas with undocumented fields refused |
| Dependencies | `deny.toml`, `scripts/audit.sh`, `.github/workflows/ci.yml`, `.github/dependabot.yml` | `cargo audit` (RustSec) and `cargo deny` (advisories, licences, bans, sources) in CI; weekly update proposals for both Cargo workspaces, the actions and the images (PostgreSQL majors by hand) |
| Static analysis | `.github/workflows/security.yml`, `.github/codeql/codeql-config.yml` | CodeQL with the security-extended queries on the Rust code (tests excluded: their fixed keys are fixtures) and on the workflows |

## AS4 receiving

| Threat | Defence | Test |
| ------ | ------- | ---- |
| A payload decrypted before its signature is verified; RSA-OAEP unwrap errors told apart from structure errors (a decryption oracle) | `peppol::as4::receive`: signer trust → SignatureValue → Body/Messaging digests → party ids → decrypt; `decrypt` checks every structure before `xenc::unwrap_key`; strangers get unsigned errors | `as4_loopback::nothing_is_decrypted_before_the_signature_verifies`, `regressions::a_stranger_gets_an_unsigned_error` |
| A control character in a MIME header breaking the error builder | `peppol::xml::esc`/`esc_attr` replace characters XML cannot carry; a build failure answers 500, never an empty 200 | `as4_loopback::error_details_with_control_characters_still_make_a_valid_signal`, `xml::tests::escaped_text_always_parses_back`, `regressions::control_characters_in_a_mime_header_get_a_well_formed_error` |
| Small inputs that take gigabytes: unbounded node counts, a namespace URI copied per element | `peppol::xml`: `MAX_NODES` (500 000; envelopes 10 000, SMP answers 50 000), start tags counted before any node is built (the `<` inside comments, CDATA sections and the XML declaration are no nodes, so a valid document within the limit is never refused), namespaces shared as `Arc<str>` | `xml::tests::node_count_is_capped`, `xml::tests::markup_inside_cdata_comments_and_the_declaration_is_no_node`, `as4_loopback::envelopes_with_too_many_nodes_are_refused_while_parsing` |
| An invoice for someone else inside an envelope addressed to one of the service's participants | `pipeline::envelope_matches` (sender, receiver, document type, process); otherwise rejected, with MLS RE and TDD F | `regressions::an_invoice_for_someone_else_inside_an_envelope_for_our_participant_is_rejected` |
| Broken MIME: no closing delimiter, a boundary not in the body, no boundary | ebMS error EBMS:0007 MimeInconsistency, nothing stored | `real_world::rw20_…` |
| A name that is not an XML NCName (`<a//>` read as an element named `a/`), whose canonical form does not parse again | Names must be XML NCNames (`xml::ncname`) | `xml::tests::names_are_xml_names` |
| A CR in text or attributes, or a tab or line break in attributes, written raw and read back changed (an SBDH InstanceIdentifier with `&#13;` read back with LF, so an MLS would reference another id) | `xml::escape` writes them as character references | `xml::tests::escaped_values_read_back_the_same` |

## AS4 sending and receivers' answers

| Threat | Defence | Test |
| ------ | ------- | ---- |
| A receiving access point's answer (or the SML's, or the validator's) read without a size cap | `net::capped` on every answer (AS4 1 MiB + 64 KiB, SML 1 MiB, validator 4 MiB) | `regressions::an_endless_answer_from_a_receiving_access_point_is_cut_off` |
| A signed ebMS error about another message taken as final | `as4::read_response`: signed and final only if `RefToMessageId` (and `refToMessageInError`) names the message sent | `as4_loopback::a_signed_error_about_another_message_is_not_final` |
| A receiver's passing failure (a signed ebMS error that a resend can cure) taken as final | `EbmsError::retriable` | `real_world::rw30_…` |
| A repeat answered with a signed EBMS:4001 DuplicateDetected | `jobs::duplicate`: delivered when the earlier attempt got no answer (the signed notice is kept as evidence), final when that attempt was refused | `real_world::rw30_…` |

## MLS and corner 5

| Threat | Defence | Test |
| ------ | ------- | ---- |
| Any trusted access point sending an MLS that changes a document or its FTA state | `asp::ap::on_mls`: the sender must be the access point the transmission went to (`documents.peer_ap` / `tdd_peer_ap`, recorded by `jobs::send`/`jobs::report` before posting); FTA verdicts only from `FTA_C5_PARTICIPANT`; the MLS receiver's SPID checked | `regressions::an_mls_from_another_access_point_changes_nothing`, `regressions::an_mls_for_another_service_provider_is_refused` |
| Statuses that say what did not happen: "delivered" before delivery, a late failure overwriting delivered, events for no change, a report sent twice | `pipeline::bridge_status` with `report_only`; delivered is final; no event without a change; `jobs::report` only from `pending`; receipt, Peppol Reporting row and transition in one transaction; SIGTERM drains (`serve`) | `regressions::a_report_confirmed_before_delivery_does_not_say_delivered`, `…::a_repeated_or_late_mls_does_not_rewrite_a_delivered_document`, `…::a_reported_document_is_not_reported_again`, `pipeline::tests::a_failed_fta_report_shows_and_delivered_is_final`, `startup::…` (SIGTERM) |
| Nested attachment elements crashing the Tax Data Document builder | `tdd::source_without_attachments` skips nested cuts | `tdd::tests::nested_attachment_elements_do_not_panic_the_source_copy` |

## Document validation

| Threat | Defence | Test |
| ------ | ------- | ---- |
| A validator outage turning valid invoices into rejections (MLS RE and TDD F sent) | `pipeline::validate` returns `Unavailable`: a submission gets `503`, an inbound message HTTP `503` (the sender retries); the validator URL never appears in a message | `regressions::a_validator_outage_is_a_retry_not_a_rejection` |
| `Decimal` overflow in the totals check | `ubl::read` adds with `checked_add` | `ubl::tests::amounts_at_the_decimal_limit_are_a_violation_not_a_panic` |
| Incomplete totals: no IBT-112, totals in another currency, an element that must appear once given twice | `ubl::read`: rules `asp-ibt-112`, `asp-currency`, `asp-singleton` | `ubl::tests::totals_are_complete_in_the_document_currency_and_given_once` |
| Amounts like `1,050.00`, `1050,00`, `AED 1050.00` | `ubl::not_decimal`, rule `asp-amount` | `real_world::rw11_to_rw15_…` |

## PINT AE validation as the official artefacts read it

A document the service's rules accept but the official artefacts refuse is sent and reported, and later rejected
by the receiver or corner 5; one they accept but the service refuses is a client's valid invoice turned away. The
differential test (docs/ARCHITECTURE.md, "Validation") replays the official verdicts of about 23 000 generated
documents per release on every `cargo test`.

| Threat | Defence | Test |
| ------ | ------- | ---- |
| A code with surrounding white space read as the bare code: `AED ` as the AED currency (official: no exchange rate, wrong amount currencies), `480 ` as out of scope (official: an ordinary invoice) | Codes compared as written where the official XPath compares them (`Rules::type_code`, `Rules::currency`); only `normalize-space` rules trim | `pint::tests::the_official_rules_as_their_xpath_reads_them`, `pint_differential::replay_official_verdicts` (`-ws*` mutations of every value) |
| A no-break space (or other Unicode white space) taken for white space: `S&#xA0;` accepted as category S, `VAT&#xA0;` as the VAT scheme | Only XML white space is trimmed (`ubl::WS`), never `str::trim` | the same |
| A rule checked at fixed places while its official context matches anywhere: tax schemes of the payee, beneficiary, agent and delivery parties; TRNs of any UAE party; pricing and payment exchange rates; a line's or an item price's VAT breakdown; a sub-line's item, price and properties; attachments in a billing reference; reason codes on credit note lines and on prices; the VAT scheme of a document allowance's category | Each rule runs on every element its context matches (`Rules::all`), and only the first matching rule of a pattern, as XSLT does (an empty element gets only ibr-079 in 1.0.5; 1.0.4's earlier rules first) | the same (the full document's sweep) |
| 1.0.4 decides differently: double arithmetic (1.15 × 50 % is 0.57), a line document reference's type code compared as a number (a non-number stops the validation) | Emulated for 1.0.4 only | `pint_differential` (`double-*`, `line-double-*`, `DocumentTypeCode` mutations) |
| A standard rated invoice with an empty standard rated breakdown: both releases' aligned-ibrp-s-08 let it pass when a standard rated allowance or charge is anywhere | Refused on purpose: the breakdown must equal the lines and document adjustments | `pint_differential` (pinned to those cases) |
| A structure the UBL 2.1 XSD refuses (unknown or foreign elements, wrong order in nested groups, an Invoice element in a credit note, unknown attributes, text in an aggregate, a second document reference in a despatch line reference, a time like `25:00:00` outside the issue time, a malformed date or base64 value) | The XSD's content model and leaf types, generated from the OASIS schemas (`ubl/model.txt`) | `ubl::shape::the_model_is_generated_from_the_ubl_schemas`, `ubl::shape::*`, `pint_differential` (`-swap`, `-alien`, `-text`, `-alien-attr`, `-lexical*`) |
| A rule that compares two repeated fields as XPath does (some pair differs, some pair is equal) run pair by pair: 60 000 × 80 000 ids in an 11 MiB invoice keep a blocking thread busy for minutes after the request has timed out | Both sides read once into sets (ibr-176-ae: the seller's tax ids and the agent's ids; ibr-017: the payee's names against the seller's trading and legal names) | `resource_bounds::rules_comparing_repeated_identifiers_read_each_once_not_once_per_pair` (3 000 × 3 000: 300 MiB and 4 s before, 25 MiB and 0.3 s now) |
| UBL fields nested in each other inside extension content (which the rules match anywhere), each read as all the text below it: 20 MiB of XML read as gigabytes | Extension content checked as the XSD's `processContents="lax"` wildcard (`ubl::shape::lax`): one element of another namespace, every UBL aggregate and field in it checked as declared; base64 values counted without a copy | `resource_bounds::ubl_fields_nested_in_an_extension_are_refused_before_any_rule_copies_their_text` (1 MiB of text 60 levels deep: 124 MiB allocated before, under 16 MiB now) |

## Participants, SMP and SML

| Threat | Defence | Test |
| ------ | ------- | ---- |
| A client claiming a TIN it does not own | Participants start `unverified`; the operator verifies ownership (`fiscenvo-asp participant-verify`, `cli::verify_participant`); uniqueness among verified claims only | `regressions::a_claimed_tin_does_nothing_until_the_operator_verifies_it`, `e2e::invoice_round_trip_over_peppol_with_fta_reporting` |
| Failed or deleting participants sending and receiving; a registration racing a deletion | Only `registered` participants send (`pipeline::submit`) and receive (`pipeline::receive`); `jobs::smp` acts only from `pending`/`deleting` with conditional updates; one deletion; `delete_failed` visible | `regressions::a_participant_that_is_not_registered_cannot_send_or_receive`, `…::a_late_registration_does_not_bring_back_a_deleted_participant` |
| An SMP answer canonicalised before its signer is checked; quadratic C14N on the async runtime | `peppol::c14n` without per-element scope copies (inclusive: own declarations below the apex); `smp::read_signed_metadata` checks trust → SignatureValue → digest; `transport::lookup` verifies in `spawn_blocking` | `c14n::tests::cost_stays_linear_with_many_namespaces_in_scope`, `pki::smp_signature_value_is_checked_before_the_document_is_digested`, `c14n_differential` |
| SMP activation and expiration compared as text | `smp::instant`/`active` compare instants | `pki::smp_activation_and_expiration_are_compared_as_instants` |
| A receiver unreachable because the SML publishes its SMP with the NAPTR regexp `!.*!<url>!` (the production SML's form) | `peppol::smp::naptr_target` accepts both whole-string forms, `!^.*$!<url>!` and `!.*!<url>!`, and nothing else | `smp::tests::naptr_targets`, `ocsp_live` |
| SMP certificates with PEM armour or line breaks | `Cert::from_base64` reads PEM armour | `real_world::rw40_…` |
| An SML request whose SOAPAction differs from the WSDL's; faults matched by substring | `sml::ACTION_BASE` is the WSDL's SOAPAction as written (phax/peppol-commons ManageBusinessIdentifierService-1.0.wsdl: nine blanks before `:createIn`, "implemented like this in CEF SML"); `sml::fault` parses the SOAP fault detail; "already exists" accepted only when DNS points the participant at this SMP | `sml::tests::soap_action_is_the_one_the_sml_wsdl_names`, `regressions::sml_faults_are_read_not_guessed_from_words` |
| SML requests the SML misreads, and answers misread: the participant before the SMP id (the WSDL's XSD has the publisher first), an HTTP 200 without a SOAP envelope taken as success, foreign-namespace faults, duplicates detected by English wording, private or non-https SML URLs | `asp::sml` (docs/OPERATIONS.md, "SML management") | `sml_emulator::*`, `regressions::sml_id_without_credentials_cannot_silently_register_locally` |

## Storage, duplicates and atomicity

| Threat | Defence | Test |
| ------ | ------- | ---- |
| A signed receipt for an inbound document that was never stored; MessageIds deduplicated across all senders | `asp::pipeline::receive`: a duplicate marker per (sending AP, MessageId) with a digest of the signed references; document, events, webhook and jobs in one transaction | `regressions::a_leftover_duplicate_marker_never_earns_a_receipt_without_a_stored_document`, `…::the_same_message_id_with_other_content_is_refused`, `…::an_inbound_document_is_stored_completely_or_not_at_all` |
| A submission stored in part; two concurrent submissions of one invoice both sent | `pipeline::submit` in one transaction; unique index `documents_outbound_uuid`; idempotency races answered from the first row (migration 0002) | `regressions::a_submission_is_stored_completely_or_not_at_all`, `…::concurrent_submissions_of_one_invoice_are_accepted_once` |
| The same invoice number exported again under a new UUID (after a timeout) and sent and reported twice | Unique index `documents_outbound_number` (migration 0007); `409` naming the first document | `real_world::rw11_to_rw15_…` |
| Database error text sent to peers and written into events | Inbound: plain HTTP 503, no detail; `jobs::db` logs the error and records "database unavailable"; a stored SBD sent again is a duplicate, not a constraint violation | `regressions::a_document_resent_under_a_new_message_id_gets_a_receipt_not_a_database_error`, `…::an_inbound_document_is_stored_completely_or_not_at_all` |
| Invalid submissions archived for years | Refused submissions kept 30 days | `regressions::a_refused_non_invoice_is_kept_for_days_not_years` |
| A purge that leaves delivery records; a reporting period without its job | `archive::purge_expired` (setting `PURGE_EXPIRED`), `peppol_reporting::schedule` in one transaction | `regressions::purging_also_removes_old_delivery_records`, `…::a_reporting_period_is_queued_with_its_job_or_not_at_all` |

## PKI and revocation

| Threat | Defence | Test |
| ------ | ------- | ---- |
| A CRL fetch failure failing deliveries for good; a bad CRL over HTTP poisoning the cache | `transport::trust`/`crl`: a CRL is cached only after it verifies against the issuer and is current, kept until `nextUpdate` when a refresh fails, any distribution point; `TrustError::Unavailable` is a retry (`503` inbound) | `regressions::a_crl_outage_delays_delivery_instead_of_failing_it`, `…::a_bad_crl_answer_is_never_cached`, `…::a_sender_whose_crl_cannot_be_fetched_is_asked_to_retry_not_refused` |
| A default stage that trusts every certificate | `PEPPOL_STAGE` required; `PEPPOL_TRUST_ANY=true` explicit, test stage only | `config::tests::a_stage_must_be_chosen_and_trusting_everyone_must_be_explicit` |
| World-readable private keys (MITRE T1552) | `config::Env::secret_file` refuses keys readable by others (`o+r`) in production | `config::tests::a_world_readable_private_key_is_refused_in_production` |

OCSP threats are in the MITRE ATT&CK table (T1557 and T1499, revocation).

## Network, DNS and webhooks

| Threat | Defence | Test |
| ------ | ------- | ---- |
| SSRF through SMP, SML, AS4 and CRL URLs; private, reserved or embedded IPv4 ranges passing as public; credentials in URLs | `asp::net`: one public-only resolver for every outbound client, literal-IP check (`net::is_public`: IPv4/IPv6, IPv6 an allow-list of global unicast, NAT64, 6to4, multicast, benchmarking), no credentials, no redirects, no environment proxies | `net::tests::targets`, `webhooks::tests::urls`, `resource_bounds::outbound_calls_never_go_through_a_proxy_from_the_environment`, `regressions::a_private_address_from_the_directory_is_never_called` |
| An SML DNS server on a non-standard port queried on port 53 | `transport::Lookup::from_config` keeps the port | `discovery::a_receiver_is_found_through_the_sml_dns_and_its_signed_smp_answer` (fake DNS server on a non-standard port) |
| An arithmetic overflow on a hostile webhook timestamp in the receiver-side helper | `crypto::verify_webhook` compares with `abs_diff` | `crypto::tests::webhook_signatures` |

## Limits and slow clients

| Threat | Defence | Test |
| ------ | ------- | ---- |
| No concurrency or time limit on the public listeners; an RSA signature per unauthenticated request and per SMP GET | `asp::limit` (semaphore, `503`; a timeout including the body, `408`) on /v1, /as4 and the SMP; unsigned errors for strangers; SMP answers cached; a key's rate limit charged only once its secret is proven (a wrong secret costs one indexed read, no write) | `regressions::a_saturated_listener_answers_busy_and_a_stalled_sender_is_cut_off`, `…::smp_answers_are_signed_once_and_served_from_the_cache`, `…::a_stranger_gets_an_unsigned_error` |
| Slowloris heads, idle keep-alive connections, slow POST bodies, connection floods | `asp::server`, the service's own accept loop: a header read timeout (also for idle keep-alive), a minimum body rate after a grace period, connection caps per listener and per address, 64 KiB heads, HTTP/1.1 only | `slow_clients::*`, `server::tests::*` |
| A burst then silence: 32 MiB of an AS4 message at once, then nothing, holding half the listener's body budget for the whole request timeout (on average the burst bought an hour) | `server::MinRate`: each byte buys `1 / BODY_MIN_RATE` s, never more than `HEADER_READ_TIMEOUT_SECS` beyond now, so a body that stops is cut a grace period later and its bytes come back. Holding the budget takes a steady stream at the minimum rate for at most `REQUEST_TIMEOUT_SECS`; a terminator that buffers request bodies (ingress-nginx does by default) forwards only whole bodies | `server::tests::a_burst_then_a_trickle_fails_a_grace_period_after_the_burst` (338 s before, 10 s now), `resource_bounds::a_body_that_stops_after_a_burst_gives_its_budget_back_after_the_grace_period` |
| Slow reads: a reader taking a few KiB of each 20 MiB answer now and then, on 64 connections, holds 1.3 GB (the connection had queued each answer whole and dropped what it held) | `server::WriteStall`: the waits on a peer may add up to `HEADER_READ_TIMEOUT_SECS` plus what it took at `BODY_MIN_RATE`; `server::holding` hands answers over 64 KiB at a time, so what an answer holds lasts until it is taken; `lib::limit`: answers over 64 KiB held against `MAX_BODY_BYTES_IN_FLIGHT` for answers, without a request slot (`503` for one that does not fit and stored nothing; static files such as the OpenAPI document hold no memory of their own and take no room, so readers without a key cannot fill it) | `server::tests::a_peer_taking_the_answer_below_the_rate_is_cut_off_though_it_never_stalls` (cut after 40 s instead of 2 000 s), `server::tests::a_peer_taking_the_answer_at_the_rate_gets_all_of_it`, `resource_bounds::answers_waiting_for_their_readers_stay_within_the_answer_budget_and_hold_no_request_slot` (a second 16 MiB answer was sent before) |
| Documents up to `MAX_DOCUMENT_BYTES` refused by the framework's default 2 MiB body limit | `DefaultBodyLimit::disable()` on documents and /as4; 64 KiB for JSON | `regressions::documents_up_to_max_document_bytes_are_accepted` |
| An oversized body answered with a broken pipe, which clients retry for ever | `api::refuse_oversized`: the body is read and dropped (up to 4× the limit), then a readable `413`; a body that fails while it is dropped closes the connection | `real_world::rw08_to_rw10_…` |
| Bodies drained before authentication inside the request slots: 64 senders without a key declaring a body over a sub-tree's smaller limit hold every slot | Only the listener's own check drains, outside the slots; the partner tree's 64 KiB is `DefaultBodyLimit`, after authentication | `resource_bounds::partner_bodies_over_their_limit_hold_no_request_slot_before_authentication` (a client's request got `503` before) |
| An archive export built whole in memory | `archive::export` streams NDJSON from a cursor | `regressions::the_archive_export_is_streamed` |
| A usage or export range with a year PostgreSQL cannot hold (`-5000-01-01`) answered with a server error, or a signed year echoed as given | `archive::date`: `YYYY-MM-DD` of the years 1 to 9999 only (`400`) | `client_api_extras::usage_counts_the_accounts_documents_per_period` (`500` before) |

## PgBouncer and transaction pooling

`make test-pgbouncer` runs every suite through PgBouncer 1.26 in transaction pooling
(`deploy/pgbouncer/pgbouncer.ini`).

| Threat | Defence | Test |
| ------ | ------- | ---- |
| A statement prepared on one server connection and run on another: another client's statement gets this one's parameters ("bind message supplies 2 parameters, but prepared statement \"\" requires 0") | Statements stay named, also with `DATABASE_PGBOUNCER=on`; PgBouncer 1.21+ tracks them (`max_prepared_statements = 200`) | `pgbouncer::concurrent_parameterised_queries_survive_transaction_pooling` (3 600 parameterised queries from 12 concurrent tasks), the whole suite through PgBouncer |
| The migration lock, a session advisory lock, left held on a server connection by transaction pooling | With `DATABASE_PGBOUNCER=on`, migrations go to `DATABASE_DIRECT_URL`, or the process refuses to start | `services::services_start_only_on_a_current_schema_and_production_refuses_development_certificates` |
| Session state that breaks transaction pooling: a lock or setting on one server connection, the next transaction on another (OWASP API8, MITRE T1499) | No `LISTEN`/`NOTIFY`, advisory locks, session `SET`, `PREPARE`, temporary tables or held cursors in the service | `security_breadth::api8_no_session_state_so_pgbouncer_transaction_pooling_stays_correct` |

## OWASP API Security Top 10 (2023)

`crates/asp/tests/owasp_api_top10.rs` (prefix `api1_` … `api10_`), with the related tests of other suites.

| Item | Threat | Defence | Tests |
| ---- | ------ | ------- | ----- |
| API1 Broken Object Level Authorization | Client B reads, acknowledges or deletes client A's documents (incl. inbound copies), participants or archive | Every query carries `client_id` (`pipeline::view`, `api::sealed_field`, `api::acknowledge`, `api::participant`, `api::remove_participant`, `archive::write_lines`); sealed columns bound to row and field (`crypto::Vault`) | `api1_no_document_route_serves_another_clients_document`, `api1_no_participant_route_serves_or_deletes_another_clients_participant`, `api1_the_archive_export_holds_only_the_callers_documents`, `api1_lookup_reveals_reachability_not_ownership`, `mitre_attack::t1213_the_archive_gives_each_client_its_own_documents_only` |
| API2 Broken Authentication | Missing, malformed, guessed, revoked or another client's keys; timing leaks | `auth::Caller` (peppered HMAC, `crypto::ct_eq`, revoked/disabled checks, one 401 body), `cli` key-create/key-revoke | `api2_every_kind_of_bad_credential_gets_the_same_401`, `api2_revoked_keys_and_disabled_clients_are_locked_out_and_rotation_works`, `api2_key_secrets_are_stored_hashed_and_compared_in_constant_time`, `user_cases::requests_without_a_valid_key_are_refused` |
| API3 Broken Object Property Level Authorization | Mass assignment of status/owner/id; answers exposing hashes, secrets, sealed blobs or internal errors | Typed serde structs (`api::NewParticipant`, `api::Webhook`), explicit answer shapes (`api::participant_json`, `pipeline::view`), secret shown once, `jobs::db` sanitiser | `api3_extra_properties_cannot_set_status_owner_or_id`, `api3_answers_expose_only_documented_properties`, `api3_database_errors_never_reach_events_or_webhooks` |
| API4 Unrestricted Resource Consumption | Request floods, huge bodies, slow uploads, unbounded exports and lists; a flood spread over replicas; one client or one peer exhausting shared capacity; a hung dependency tying up workers; a backlog nobody sees | `limits::allow` (cluster-wide token bucket behind `limits::LocalLimiter`, charged only once the key's secret is proven; unknown ids leave no state), `limits::acquire` quotas per client (`auth::Caller`), per sending AP (`ap::peer_slot`), per receiving AP (`transport::post`) and two exports per client, fair job lanes (`jobs::claim`), `DefaultBodyLimit` + `RequestBodyLimitLayer`, `lib::limit` (503/408; oversized bodies drained outside the slots; request body bytes in memory per listener, `MAX_BODY_BYTES_IN_FLIGHT`, and as many of answers waiting for their readers; a streamed answer holds its slot until it is sent), `server::WriteStall` (a peer that stops reading, or reads below `BODY_MIN_RATE`, is cut off), `archive::export` (keyset queries holding no connection while the client reads, minimum read rate, an hour at most, 366-day cap), `api::list` limit clamp; timeouts on every dependency; queue gauges and alerts | `api4_each_key_is_rate_limited_and_wrong_secrets_never_count`, `resource_bounds.rs` (each resource measured: bytes allocated and buffered, request slots, connections, database rows and pool connections), `api4_bodies_are_limited_per_kind`, `api4_the_client_api_sheds_load_and_cuts_slow_uploads`, `api4_exports_and_lists_are_bounded`, `regressions::a_saturated_listener_answers_busy_and_a_stalled_sender_is_cut_off`, `cluster::rate_limits_and_concurrency_quotas_hold_across_replicas`, `user_cases_faults::one_access_point_flooding_us_…`, `security_breadth::t1499_a_hung_receiver_…`, `security_breadth::t1499_a_backlog_shows_in_the_queue_gauges_and_drains` |
| API5 Broken Function Level Authorization | A key used for a function its scope does not allow (e.g. a read-only key acknowledging, i.e. sending MLS `AP`); a key of another kind; a call that needs a key answering without one; a scope documented other than the one enforced | `Caller::require` in every handler; acknowledge needs `documents:write`; key kinds by prefix (`auth::Caller`, `partner::Partner`) | `api5_every_route_needs_its_scope_and_nothing_else_will_do`, `api5_a_read_only_key_changes_nothing`, `api5_each_operation_needs_the_key_kind_and_scope_its_openapi_operation_names` (every operation of docs/openapi.yaml: `401` without a key except the three public ones, a key of a kind it does not name refused, `403` without its documented scope, its scope alone enough), `regressions::a_read_only_key_cannot_acknowledge` |
| API6 Unrestricted Access to Sensitive Business Flows | Claiming another company's TIN to send under it and receive its invoices; flooding one invoice | Unverified participants + `cli::verify_participant`; `participants_value` unique among verified; `documents_outbound_uuid`; rate limit | `api6_claiming_a_tin_registers_nothing_and_a_verified_tin_cannot_be_hijacked`, `api6_a_submission_flood_sends_one_invoice_once`, `regressions::a_claimed_tin_does_nothing_until_the_operator_verifies_it` |
| API7 Server Side Request Forgery | Webhook, SMP, AS4, CRL and OCSP responder URLs aimed at internal hosts or cloud metadata | `net::check_target` (literal IPs incl. IPv6/NAT64/6to4; IPv6 an allow-list), `net::PublicOnly` resolver (DNS rebinding), no environment proxies, `webhooks::check_url` (also before every delivery), `transport::post`, chain before any CRL or OCSP fetch in `revocation::trust` | `api7_webhook_urls_to_internal_addresses_are_refused`, `api7_webhook_delivery_never_reaches_internal_hosts_even_by_name`, `api7_private_endpoints_from_the_directory_are_never_called`, `api7_crl_urls_of_unchained_certificates_are_never_fetched`, `mitre_attack::t1046_webhooks_cannot_reach_the_private_network_even_through_dns`, `revocation::responder_urls_on_private_addresses_are_never_called` |
| API8 Security Misconfiguration | Internals in errors, CORS, banners, ops endpoints on public listeners, test-stage flags in production; session state under PgBouncer | `error::ApiError` (generic JSON, also for malformed bodies and queries: `error::JsonBody`, `error::Params`, and documents over the limit without a declared length or cut off as too slow: `error::RawBody`), `lib::api_app` headers (nosniff, deny-all CSP, no-store except the public documents, no-referrer), `ops_router` separate, `config::Config::from_lookup` production rules; no session state ("PgBouncer and transaction pooling") | `api8_errors_are_generic_json_without_internals`, `api8_no_cors_no_banner_and_no_ops_endpoints_on_public_listeners`, `fuzz_inputs::client_errors_are_json_as_documented`, `config::tests::missing_invalid_or_dangerous_settings_refuse_to_start_with_a_clear_message`, `startup::missing_invalid_or_dangerous_settings_stop_startup_with_a_message_naming_the_setting` |
| API9 Improper Inventory Management | Undocumented or legacy routes; a reference that differs from the service | The routers (`api::router`, `partner::router`, `sandbox::router`, `lib::api_app`) compared with the operations of docs/openapi.yaml (served as built, `GET /v1/openapi.json`); the guides (API.md, PARTNERS.md, SANDBOX.md) may name only routes that exist | `api9_every_route_is_documented_and_every_documented_route_exists`, `api9_undocumented_and_legacy_paths_do_not_exist`, `openapi::the_served_json_is_docs_openapi_yaml`, `openapi::every_example_validates_against_its_schema`, `openapi::the_error_codes_are_the_codes_of_the_code`, `openapi::every_operation_documents_the_answers_any_request_can_get`, `openapi::real_answers_and_webhooks_match_the_document` (every operation's real answer and every webhook delivery validated against the documented status, media type, headers and schema, with undocumented fields refused) |
| API10 Unsafe Consumption of APIs | Malicious SMP, SML, receiving AP, corner 5, validator, OCSP responder or object store answers; an object store (or a proxy in front of it) serving other bytes | `smp::read_signed_metadata` (SMP CA, order of checks), `as4::read_response` (signer, RefToMessageId, digests), `net::capped`, `validator::official` (unavailable ≠ invalid), `sml::manage`/`sml::fault`; sealed, name-bound objects never open elsewhere and are retried, never sent (`blob::Blobs::get`) | `api10_malicious_smp_answers_are_refused`, `api10_a_receiving_access_points_answer_is_evidence_only_when_it_proves_delivery`, `api10_a_fake_corner_5_answer_does_not_count_as_reported`, `api10_a_misbehaving_validator_never_rejects_a_document`, `api10_a_misbehaving_sml_never_counts_as_registered`, `discovery::an_smp_answer_signed_outside_the_peppol_smp_ca_is_refused`, `revocation::unusable_ocsp_answers_are_never_trusted_or_cached_and_the_crl_takes_over`, `object_store::an_object_moved_or_altered_in_the_store_never_opens`, `security_breadth::api10_an_object_store_answering_with_wrong_bytes_…` |

## OWASP ASVS 4.0.3

`crates/asp/tests/security_breadth.rs` (prefix `asvs_`).

| Requirement | Threat | Defence | Test |
| ----------- | ------ | ------- | ---- |
| V2.1 / V13.1 | API keys leaking through URLs, cookies or other headers | Keys only from `Authorization: Bearer` | `security_breadth::asvs_v2_api_keys_only_in_the_authorization_header` |
| V3 | Session fixation, cookie theft | No sessions, no cookie on any answer | `security_breadth::asvs_v3_no_answer_sets_a_cookie` |
| V6.2 / V6.4 | Key rotation losing old archives | Old keys still open, new data under the new key, a removed key opens nothing | `security_breadth::asvs_v6_archive_keys_rotate_without_losing_old_documents` |
| V7.1 / V7.2 (7.2.1) | Unlogged authentication decisions; secrets in logs | Every refusal logged with the key id and the reason, never the secret (`auth::refused`) | `security_breadth::asvs_v7_authentication_failures_are_logged_without_the_secret`, `mitre_attack::t1020_…` |
| V13.1.3 / V14.5 | Methods and CORS beyond what is documented | `405`, no CORS headers | `security_breadth::asvs_v13_only_documented_methods_are_served` |
| V14.2 | Vulnerable or unlicensed dependencies | `cargo audit` and `cargo deny` in CI | `security_breadth::asvs_v14_dependencies_are_audited` |

## MITRE ATT&CK

`crates/asp/tests/mitre_attack.rs` (test names start with the technique id). The module documentation repeats this
table.

| Technique | Applies? | Threat | Defence | Tests |
| --------- | -------- | ------ | ------- | ----- |
| T1190 Exploit Public-Facing Application | Yes: `/as4`, `/v1` and the SMP are public | Parser, protocol or handler bugs reached with hostile input | `peppol::xml` strict parser and caps, `as4::receive`, `ap::receive`, `error::ApiError`, `lib::limit` | `t1190_malformed_input_at_every_public_listener_gets_a_plain_refusal`, the injection and fuzzing suites |
| T1078 / T1133 Valid Accounts, External Remote Services | Yes: API keys are the only client credential | A stolen or revoked key reused | `auth::Caller` scopes and client-scoped SQL, `cli` key-revoke, `clients.disabled` | `t1078_a_stolen_key_reaches_only_its_own_client_and_scopes`, `t1078_a_revoked_key_or_a_disabled_client_is_refused_at_once` |
| T1110 Brute Force | Yes | Guessing key ids or secrets, also spread over replicas; using up somebody's limit with their (public) key id | 256-bit secrets, peppered HMAC, `crypto::ct_eq`, one 401 body; a failed guess costs one indexed read and no write; only requests that prove the secret count against a key's limit (`auth::Caller`, `limits::allow`) | `t1110_every_wrong_key_gets_the_same_answer`, `t1110_guessing_a_keys_secret_never_locks_its_owner_out`, `resource_bounds::wrong_secrets_and_unknown_key_ids_neither_lock_a_key_out_nor_leave_state`, `cluster::rate_limits_and_concurrency_quotas_hold_across_replicas` |
| T1557 Adversary-in-the-Middle (and T1040 sniffing) | Yes | Forged or replayed receipts and errors; plain http; reading invoices on the wire | `as4::read_response` (receiver's certificate, RefToMessageId, NRI digests), production config (https AP URL, trust roots, revocation), rustls with certificate validation (`net::builder`), AS4 encryption | `t1557_only_a_receipt_signed_by_the_receiver_for_this_message_is_delivery_evidence`, `t1557_production_refuses_plain_http_and_unchecked_peers`, `t1557_outbound_tls_certificates_are_always_validated`, `t1040_documents_cross_the_network_encrypted`, `as4_loopback::a_signed_error_about_another_message_is_not_final` |
| T1565 Data Manipulation | Yes | Tampered documents, receipts, MLS, TDDs; sealed rows moved in the database | `as4::receive` (signature before decryption, digests, AES-GCM), `crypto::Vault` (row and column bound) | `t1565_a_message_altered_in_transit_is_refused_and_nothing_is_stored`, `t1565_sealed_rows_cannot_be_moved_or_edited_in_the_database`, `as4_loopback::tampered_header_is_refused` |
| T1499 / T1498 Endpoint and Network DoS | Yes (volumetric network floods are the edge's job) | Request floods, slow uploads, large bodies, decompression bombs, repeated SMP signing | `lib::limit`, body limits, `as4::gunzip` caps, SMP answer cache | `t1499_a_flood_is_shed_at_once_and_stalled_uploads_are_cut_off`, `t1499_oversized_bodies_are_refused`, `t1499_a_decompression_bomb_at_the_access_point_is_refused`, `t1499_signed_smp_answers_are_served_from_the_cache` |
| T1499 (dependencies) | Yes | One peer flooding; a hung dependency tying up workers; a backlog nobody sees | Per-peer quotas, fair lanes, timeouts, queue gauges and alerts | `user_cases_faults::one_access_point_flooding_us_…`, `security_breadth::t1499_a_hung_receiver_…`, `security_breadth::t1499_a_backlog_shows_in_the_queue_gauges_and_drains` |
| T1499.004 Application or System Exploitation | Yes | XML bombs, deep nesting, node and namespace floods, C14N blow-ups, MIME boundary scans, regex blow-ups | DOCTYPE refused, depth/node/namespace caps (`peppol::xml`), linear `peppol::c14n`, no regular expressions | `t1499_004_xml_bombs_are_refused_before_any_expansion`, `t1499_004_nesting_node_and_namespace_floods_are_refused_quickly`, `t1499_004_canonicalisation_stays_linear_with_hostile_namespaces`, `t1499_004_mime_boundary_search_stays_fast_on_adversarial_bodies` (20 MB in 0.3 s), `t1499_004_no_regular_expressions_run_on_input` |
| T1020 / T1041 Exfiltration (and T1213) | Yes | Secrets or other tenants' data in responses, logs, webhooks, events | Log call sites without content (structured fields only), per-client webhook secrets, client-scoped exports | `t1020_no_secret_or_document_content_reaches_the_logs_or_another_client` (global log capture of a full flow), `t1213_the_archive_gives_each_client_its_own_documents_only` |
| T1552 Unsecured Credentials | Yes | Keys in clear at rest, in logs, in the repository, world-readable key files | HMAC-only API keys, sealed webhook secrets, redacted `Debug` of `Config` and `Credentials`, `config::Env::secret_file`, env-only secrets | `t1552_api_keys_and_webhook_secrets_are_not_stored_in_clear`, `t1552_documents_are_sealed_at_rest`, `t1552_key_files_and_debug_output_keep_secrets`, `t1552_no_secrets_are_committed`, `config::tests::a_world_readable_private_key_is_refused_in_production` |
| T1071 Application Layer Protocol | Yes | AS4 replays and duplicates, also sent to different AP replicas at once; replayed webhooks | `pipeline::seen_before`/`mark_received` (per AP, with the envelope digest, in the transaction that stores the document), instance-id duplicates, `crypto::verify_webhook` window | `t1071_a_replayed_message_is_stored_once_and_answered_with_the_same_receipt`, `t1071_a_replayed_webhook_is_refused_outside_the_window`, `cluster::the_same_inbound_message_on_two_ap_replicas_is_stored_once` |
| T1046 Network Service Discovery (through SSRF) | Yes | Scanning the internal network through webhooks or SMP endpoints | `net` public-only resolver and literal-IP checks | `t1046_webhooks_cannot_reach_the_private_network_even_through_dns` |
| T1059 Command and Scripting Interpreter | Partly: XML-DSig transforms are programs (XPath, XSLT) | Code execution through signature transforms | `peppol::dsig::reference` accepts three fixed transforms; nothing is evaluated or executed | `t1059_signatures_cannot_carry_xpath_or_xslt_programs` |
| T1583 / T1584 rogue infrastructure (SMP) | Yes | A rogue SMP or spoofed DNS answer redirects documents | SMP signer under the Peppol SMP CA, receipts bound to the SMP-published certificate | `discovery::an_smp_answer_signed_outside_the_peppol_smp_ca_is_refused`, `api10_malicious_smp_answers_are_refused`, `props::sbdh_smp_and_mls_readers_never_panic` |
| T1036 Masquerading (look-alike identifiers) | Yes | Homoglyph or control-character participant ids | `ubl::valid_uae_participant` (ASCII digits only), registered-only routing | `injection::wildcards_and_lookalikes_in_identifiers_match_nothing`, `injection::lookalike_receivers_are_not_served_and_lookalike_sellers_fail_validation` |
| T1530 Data from Cloud Storage | Yes, with `BLOB_STORE=s3`: the services hold object store credentials | Someone with access to the bucket (or its backups) reads invoices or receipts; moves or replaces objects | Everything is sealed before upload (`blob::Blobs::put`, XChaCha20-Poly1305 under `ARCHIVE_KEYS`, the object's name authenticated), a unique name per write, the pointer kept in PostgreSQL; S3 credentials only from the environment and scoped to the bucket (docs/DEPLOYMENT.md), never logged (`S3Config` redacted `Debug`) | `object_store::documents_and_evidence_live_sealed_in_the_object_store`, `object_store::an_object_moved_or_altered_in_the_store_never_opens`, `s3::tests::urls_path_and_virtual_host_style`, `security_breadth::api10_an_object_store_answering_with_wrong_bytes_…` |
| T1078.004 Cloud Accounts | Partly: an S3 access key is a cloud credential | A leaked S3 key | Least privilege (one bucket), rotation by replacing the Secret; data still sealed | as T1530 |
| T1557 (revocation) Adversary-in-the-Middle on OCSP/CRL | Yes: OCSP and CRLs travel over plain HTTP | A forged "good" answer for a revoked certificate; a replayed old answer; another certificate's answer | `peppol::ocsp::verify_response` (issuer or an authorised delegated responder, signature, CertID, freshness, nonce), CRLs verified against the issuer and current, cached answers re-checked on every use (`revocation::ocsp_status`) | `ocsp::only_the_issuer_or_a_responder_it_authorised_may_answer`, `ocsp::a_bad_signature_is_refused`, `ocsp::stale_answers_are_refused`, `ocsp::an_answer_about_another_certificate_is_not_ours`, `revocation::answers_are_shared_by_replicas_checked_again_on_use_and_refreshed_by_the_leader` (a poisoned shared answer) |
| T1499 (revocation) Responder outage | Yes | OCSP responders and CRL points down or slow, to block traffic or to make the service accept anything | OCSP → CRL fallback, a failed responder skipped for a minute, size and time limits, cached answers until their `nextUpdate`, hard-fail (retry, never acceptance) in production | `revocation::no_answer_at_all_is_a_retry_under_hard_fail_and_an_acceptance_under_soft_fail`, `revocation::unusable_ocsp_answers_are_never_trusted_or_cached_and_the_crl_takes_over` |
| T1489 Service Stop, T1565 via a stale leader | Yes: periodic singletons (monthly Peppol Reporting, purge) and jobs run in several workers | A paused or partitioned worker running a monthly report or a job a second time after another took over | Lease rows with fencing tokens (`leader`, `periodic::run_task`: the period is recorded in the transaction that checks the lease `FOR SHARE`); job results recorded only under the current lease (`jobs::fence`); stable MessageIds so a repeat on the wire is dropped by the receiver | `cluster::leader_failover_never_runs_a_periodic_task_twice_and_fences_a_stale_leader`, `cluster::every_document_is_sent_and_reported_once_with_concurrent_workers_and_a_crash`, `regressions::a_retry_under_the_same_message_id_is_a_duplicate_even_though_it_is_signed_again` |
| T1105 Ingress Tool Transfer | No: payloads are stored sealed and never executed | — | — | — |

## Partners and the sandbox

Partner tests are in `crates/asp/tests/partners.rs` and, against other partners and attackers, in
`owasp_api_top10.rs`, `mitre_attack.rs`, `injection.rs` and `fuzz_inputs.rs`; sandbox tests in
`crates/asp/tests/sandbox.rs`.

| Threat | Defence | Tests |
| ------ | ------- | ----- |
| API1: a partner reads or changes another partner's client, its keys, participants or usage | Every partner query carries `partner_id` (`partner::owned`, `partner::list_clients`, `partner::usage`); key routes also carry the client; a foreign id answers like a missing one | `api1_a_partner_never_reaches_another_partners_clients_or_keys`, `mitre_attack::t1110_partner_enumerating_keys_learns_nothing` |
| API2: a client key on partner routes, a partner key on client routes, an edited key kind, a revoked or disabled partner | Separate key tables, prefixes and extractors (`partner::Partner`, `auth::Caller` with the account's kind), one 401 body, keyed hashes at rest | `api2_partner_keys_and_client_keys_never_cross_and_fail_alike`, `sandbox::sandbox_and_production_keys_never_cross` |
| API3: mass assignment (`sandbox`, `partner_id`, `status`, `client_id`, a chosen secret) and answers that leak hashes or secrets | `#[serde(deny_unknown_fields)]` on every partner body (`422`), explicit answer shapes, a key's secret only when issued, sealed evidence | `api3_partner_bodies_cannot_set_what_they_do_not_name_and_answers_hold_no_secrets` |
| API4: floods with a partner key, large bodies and evidence, unbounded lists; a sandbox flood; clients and keys created without bound, each with its own quotas and rate limit | `PARTNER_RATE_LIMIT_PER_MINUTE` per key, charged once the secret is proven, a concurrency quota per partner, 64 KiB bodies, 8 KiB evidence, list clamp; at most 10 000 clients per partner and 100 live keys per client (`partner::MAX_CLIENTS`, `MAX_LIVE_KEYS`, counted under the owner's row lock); `SANDBOX_RATE_LIMIT_PER_MINUTE`, `SANDBOX_DAILY_DOCUMENTS` | `api4_partner_keys_are_rate_limited_and_partner_bodies_are_bounded`, `api4_partner_lists_and_evidence_are_bounded`, `resource_bounds::a_partners_clients_and_their_live_keys_are_capped`, `sandbox::the_daily_quota_refuses_and_tells_the_partner_once` |
| API5: a partner key used beyond its scopes; a suspended company's keys | `Partner::require` in every handler; every client request checks the account (`clients.disabled`) | `api5_every_partner_route_needs_its_scope`, `api5_a_suspended_client_is_locked_out_at_once_and_only_its_partner_brings_it_back` |
| API6: scope escalation through issued keys; a partner making a production participant live; production companies without the operator's permission | `partner::grantable` (issue and rotation), no verification route, `participant-verify` the only way to `pending`, `partners.production_allowed` | `api6_issued_keys_never_exceed_what_the_partner_may_grant`, `api6_no_partner_or_client_can_make_a_production_participant_live`, `partners::a_partner_manages_its_clients`, `sml_emulator::a_partners_participant_reaches_the_sml_only_after_the_operators_verification` |
| A leaked partner key (T1078) | Sandbox only until allowed, no document routes, `key.created` to the partner's webhook, audit with the key id, operator revocation at once | `mitre_attack::t1078_partner_a_leaked_partner_key_cannot_go_live_read_documents_or_hide` |
| Key enumeration (T1110, T1589) | Random ids, one 401 and no state for them, one indexed read each; another partner's key id answers like a made-up one | `mitre_attack::t1110_partner_enumerating_keys_learns_nothing` |
| Injection through partner inputs | Bound parameters, known values only for filters, ids parsed as UUIDs, verbatim text | `injection::sql_in_partner_inputs_is_plain_data_and_stays_in_its_partner`, `injection::a_simulated_inbound_document_is_refused_like_a_submission_when_it_is_hostile` |
| Hostile partner bodies and queries | Never a server error, JSON errors | `fuzz_inputs::partner_bodies_and_query_strings_never_get_a_server_error`, `fuzz_inputs::partner_client_errors_are_json_as_documented`, `fuzz/fuzz_targets/api_inputs.rs` (partner bodies, every key kind parses as one kind at most) |
| A sandbox document or participant reaching the network, the SML or the FTA | Each layer on its own: the sandbox scope (`net::sandboxed`) for the account's requests and jobs, in which the Peppol client (`net::Peppol::client`), the lookup and SML DNS (`transport::lookup`, `transport::smp_of`), the AS4 sender, the SML client and the corner-5 sender refuse; outside it the AS4 and corner-5 senders refuse sandbox documents (`sandbox::guard`) and the SML client identifiers only sandbox accounts hold (`sandbox::sml_guard`) | `sandbox::nothing_of_the_sandbox_reaches_the_network_even_when_routed_to_the_real_senders` (send, report, MLS and SML jobs routed to the real senders, then each layer called directly, with a listener standing in for every Peppol target: no connection; a production invoice does reach it), `sandbox::a_sandbox_invoice_goes_the_whole_way_and_nothing_leaves`, `net::tests::the_peppol_client_is_out_of_reach_inside_a_sandbox_scope` |
| A sandbox account squatting a TIN or blocking a company's invoice numbers | Sandbox participants (status `sandbox`) are out of the uniqueness of verified participants, the SMP and inbound routing; production numbers unique among production documents (migration 0010) | `sandbox::sandbox_participants_are_never_published_and_block_no_real_company` |
| An unverified claim or a sandbox participant giving its country to the real company's envelope and Peppol Reporting record | `jobs::send` reads the sender's country only from participants that are neither `unverified`, `sandbox` nor `deleted` | `sandbox::a_sandbox_participant_never_stands_in_for_the_real_company` |
| A sandbox account turned into a production one | `clients_fixed` trigger, no field to change it | `sandbox::sandbox_and_production_keys_never_cross` |
| Sandbox data kept as if tax records; tax records removed as sandbox data | `sandbox::cleanup` deletes `sandbox` documents only | `sandbox::the_cleanup_removes_expired_sandbox_data_and_nothing_else` |

## JSON documents

`POST /v1/documents` and `POST /v1/validate` take a JSON document (docs/JSON-INVOICES.md). Its own suites:
`crates/asp/tests/json_documents.rs` (no database) and `crates/asp/tests/json_api.rs` (HTTP), plus JSON cases in the
OWASP, injection and fuzzing suites. The JSON is read strictly and turned into UBL before anything else; the UBL
then meets every check above.

| Threat | Defence | Tests |
| ------ | ------- | ----- |
| API1: another client's document or participant | The UBL goes through `pipeline::submit_with`: the issuer must be the caller's registered participant (`403`); views are client-scoped as for XML; a sandbox key's document takes the sandbox path; partner keys are refused (`401`) | `json_api::json_submissions_keep_tenants_scopes_and_media_types`, `json_api::json_invoice_end_to_end_over_as4_with_fta_reporting`, `sandbox::a_sandbox_json_invoice_goes_the_whole_way_and_nothing_leaves` |
| API3: mass assignment (`status`, `id`, `client_id`, `fta_state` in the body) | `deny_unknown_fields` on every struct of `json_doc::model` | `owasp_api_top10::api3_extra_properties_cannot_set_status_owner_or_id`, `json_api::json_submissions_keep_tenants_scopes_and_media_types` |
| API4: huge bodies, huge UBL, deep nesting, huge arrays, number precision | `RequestBodyLimitLayer` (`MAX_DOCUMENT_BYTES`); at most 250 000 values per document, counted in one scan before any model is built (`json_doc::MAX_VALUES`: a 20 MiB array of small lines would be a model of 250 MB); the UBL writer writes nothing more once past the limit, inside any array (`413`); typed fields stop at the first wrong token (a million-element array of the wrong type, 100 000 levels of nesting where text goes); decimals from their text, at most 28 digits, no exponent; checked arithmetic; the field search is capped (120 validations and 32 MiB of UBL written in all, so it costs no more than checking one and a half of the largest documents however large the body; bodies up to 512 KiB) | `json_documents::hostile_json_is_refused_quickly_with_a_path`, `json_doc::locate::tests::the_search_writes_at_most_its_ubl_budget_however_large_the_document` (1 200 lines: 120 validations and 45 s of CPU before, 19 now), `json_documents::the_generated_ubl_is_capped_while_it_is_written`, `resource_bounds::a_json_array_that_writes_large_ubl_stops_at_the_size_limit` (100 000 credit reasons: 10 MB written before, 256 KiB now), `resource_bounds::a_json_document_with_too_many_values_is_refused_before_any_model_is_built`, `json_documents::amounts_too_large_to_calculate_are_refused_not_a_panic`, `json_api::json_bodies_and_their_ubl_are_limited`, `owasp_api_top10::api4_bodies_are_limited_per_kind` |
| API5: a key without `documents:write`; the schema | `Caller::require` before the body is read; `GET /v1/schemas/document` needs a valid key, no scope | `owasp_api_top10::api5_every_route_needs_its_scope_and_nothing_else_will_do` (JSON variants), `json_api::the_schema_is_served_to_any_key_and_only_to_keys` |
| API8: framework errors | Every JSON refusal is the API's JSON (`422 invalid_document` with `errors[].path`), never serde's text alone | `json_api::refused_json_stores_nothing_and_names_the_field`, `fuzz_inputs::client_errors_are_json_as_documented` |
| Duplicate keys, unknown fields (strict: a typo must not drop a tax field silently) | serde refuses duplicates in structs; `deny_unknown_fields` | `json_documents::a_duplicate_key_is_refused_at_the_field`, `json_documents::every_mutation_is_refused_with_the_field_named` |
| XML injection through text | `peppol::xml::esc`/`esc_attr` on every value; control characters refused (`model::Text`) | `json_documents::text_reaches_the_ubl_escaped_and_never_as_markup`, `injection::sql_and_markup_in_json_documents_stay_data` |
| SQL injection, NUL | bind parameters only; NUL refused as a control character | `injection::sql_and_markup_in_json_documents_stay_data` |
| UBL labelled as JSON (a misconfigured export) | `api::is_json`: an XML body under `application/json` is `415` naming `application/xml` | `real_world::rw08_to_rw10_content_types_empty_and_non_xml_bodies`, `client_api_extras::validate_answers_what_a_submission_would_and_stores_nothing` |
| Wrong amounts, rounding | `json_doc::calc` (decimal, PINT AE 4.1/4.3); stated totals compared | `json_documents::line_amounts_round_half_up_at_the_boundary`, `…::vat_is_computed_per_category_not_per_line`, `…::foreign_currency_with_allowances_and_charges`, `…::the_aed_amounts_of_a_foreign_document_round_half_up`, `…::many_lines_add_up_exactly`, `…::half_cents_are_written_as_both_releases_artefacts_accept` |
| Generated UBL the official rules refuse | The generator is checked against the official XSD and Schematron of both versions | `json_documents::generated_documents_pass_the_official_artefacts_of_both_versions` (`make official`: 240 generated, 2 half-cent and about 750 mutated documents, the same verdicts and rule ids as the service's rules) |

Fuzzing: `fuzz_inputs::mutated_json_documents_never_panic_and_what_is_written_reads_back` (3 000 byte-level
mutations), `fuzz_inputs::any_value_in_any_field_of_a_json_document` (2 000 random values in random fields),
`fuzz_inputs::json_bodies_and_query_strings_never_get_a_server_error` (JSON bodies to both document calls); the
cargo-fuzz target `json_document` (reader, calculation, writer, field search: never panics, every UBL written is
read back with its totals adding up, the same input writes the same bytes), seeded with the guide's examples.

## Injection

`crates/asp/tests/injection.rs`. No SQL is built from input: sqlx bind parameters only.

| Kind | Threat | Defence | Tests |
| ---- | ------ | ------- | ----- |
| SQL | SQL in query parameters, path ids, JSON fields, headers and invoice fields; NUL bytes (U+0000) reaching PostgreSQL | Bind parameters only; filters and identifiers checked against fixed forms; text stored verbatim; NUL refused as a client error | `sql_in_query_parameters_is_plain_data`, `sql_in_path_ids_finds_nothing`, `sql_in_json_fields_and_headers_is_stored_verbatim`, `sql_in_invoice_fields_is_stored_verbatim`, `nul_bytes_in_text_inputs_are_a_client_error_not_a_crash` |
| Headers | CRLF in headers and URLs; a webhook URL that differs from the one checked; extra headers on webhook requests | `net::check_target` normalisation; the stored webhook URL is the checked one; webhook requests carry only the service's headers | `crlf_in_headers_and_urls_injects_no_header`, `the_stored_webhook_url_is_the_one_that_was_checked`, `webhook_requests_carry_only_our_headers` |
| Logs | Line breaks and escape codes forging log lines | Structured logging: input is a field value, never part of the line | `line_breaks_and_escape_codes_cannot_forge_log_lines` |
| XML | DTDs, entities and processing instructions; markup in text | `peppol::xml` (no DTD, no PI, five entities); `peppol::xml::esc` on output | `dtds_entities_and_processing_instructions_are_refused_in_submissions`, `markup_in_text_stays_text_from_cdata_to_the_tax_data_document`, `dtds_in_inbound_business_documents_are_refused` |
| Identifiers and Unicode | Wildcards, look-alike characters and traversal in identifiers | Identifiers checked against fixed forms | `wildcards_and_lookalikes_in_identifiers_match_nothing`, `lookalike_receivers_are_not_served_and_lookalike_sellers_fail_validation`, `smp_paths_with_wildcards_or_traversal_find_nothing` |
| Paths | Traversal in ids and dates | Ids and dates checked against fixed forms; no input becomes a file path | `traversal_in_ids_and_dates_is_never_a_path` |
| JSON and size | Bodies of the wrong shape; oversized and deeply nested documents | Typed bodies with JSON errors for malformed input; body limits and parser caps | `json_of_the_wrong_shape_is_a_client_error`, `oversized_and_deeply_nested_documents_are_refused_quickly` |
| MIME | Boundary and header tricks | `peppol::mime` limits | `mime_tricks_get_a_well_formed_refusal_and_store_nothing` |
| SOAP / WS-Security | Signature wrapping, comments inside signed content, namespace redefinition, algorithm downgrades, a foreign signing token, unsigned attachments, replays | `peppol::as4` positional signature checks | `signature_wrapping_variants_are_refused`, `comments_change_nothing_that_is_read`, `namespace_redefinition_and_algorithm_downgrades_are_refused`, `the_signing_token_must_be_the_signers_own_in_this_header`, `unsigned_attachments_and_replays_get_nothing_new_in` |

## Integrity under faults: the queue, the pipeline, the leader and retention

Faults injected between the steps of a job, a submission and the periodic tasks: a lost COMMIT answer
(`common::fault::Fault::LoseCommitAfter`: the COMMIT reaches PostgreSQL, its answer is dropped), a stalled
connection (`StallAt`), a database failure at a chosen statement. Tests in `crates/asp/tests/integrity.rs` unless
named.

| Threat | Defence | Test |
| ------ | ------- | ---- |
| A worker dies, or the answer to its COMMIT is lost, after a job's effects are recorded: the job runs again (a second MLS and transmission record) or, on its last attempt, is given up and turns a `sent` document into `failed`; a give-up interrupted half-way leaves a job ended without its final state | `jobs::fence_done` ends the job in the transaction that records its effects; every later job update applies to open jobs only; `abandoned` ends the job and sets its final state in one transaction | `a_lost_commit_answer_on_the_last_send_attempt_leaves_the_document_sent`, `a_lost_commit_answer_after_an_mls_was_recorded_sends_and_counts_it_once`, `a_job_given_up_by_another_worker_gets_its_final_state_with_its_end_or_not_at_all` |
| A job whose worker dies on its last attempt left without a final state | `jobs::run_due` runs each job in its own task (a panic is a retry) and fails abandoned exhausted jobs | `regressions::a_job_whose_worker_died_on_the_last_attempt_still_gets_its_final_state` |
| An error from COMMIT taken as "not stored" deletes the uploaded object of a stored row: the invoice is gone (for inbound, after its receipt was signed), or a receipt is | Objects are deleted only when the write surely did not commit (`pipeline::surely_unwritten`, errors before COMMIT); otherwise they stay, an orphan at worst | `a_lost_commit_answer_never_deletes_the_stored_document_or_its_evidence`, `a_json_submission_whose_commit_answer_is_lost_is_stored_once_and_kept` (MinIO) |
| A receiver that refused a message answers a repeat with EBMS:4001 after other errors in between: taken as delivery although it does not have the document | `jobs.peer_refused`, set by every refusal and never cleared; an unreadable flag is a retry | `real_world::rw30_…` (refusal, 502, duplicate notice) |
| A worker that lost its lease overwrites the access point the document went to (`peer_ap`): the MLS of the access point that has it is ignored | Written under the lease check (`jobs::record_peer`) | `a_worker_that_lost_its_lease_never_overwrites_where_the_document_went` |
| A document whose attempts ran out stays `failed` although it can be sent | `fiscenvo-asp document-retry` (`pipeline::retry`) moves it back with an event and a job, keeping the receiver's refusals | `a_document_whose_attempts_ran_out_is_sent_and_reported_once_the_operator_retries_it`, `a_retried_document_keeps_the_receivers_earlier_refusal` |
| With `FTA_C5_CONFIRMATION=receipt`, corner 5's MLS RE after its receipt is lost (accepted is final) | In receipt mode an MLS RE turns `accepted` into `rejected` | `corner_5_rejecting_a_report_its_receipt_already_confirmed_is_never_lost`, `chaos::corner_5_confirming_twice_or_late_records_one_acceptance` (MLS mode: final) |
| A database error while sending the monthly Peppol reports ends the job as done: the month is never reported | The error is a retry; the period is marked sent in the job's final transaction | `a_database_error_while_sending_the_monthly_reports_is_retried_not_taken_as_sent` |
| Transmissions still committing at midnight, a lagging replica or a fast worker clock leave messages out of the month's reports; a busy month loaded into memory | The period by the database's clock, built two hours into the next month, on the primary, grouped by the database | `the_monthly_reports_wait_for_the_months_last_transmissions_and_count_every_one` |
| Two workers deliver one webhook event; the slower one fails after the other delivered and marks it undelivered; driver errors in the delivery history | A delivered event stays delivered with its last error; "database unavailable" | `a_slower_attempt_that_fails_never_undoes_a_delivered_webhook` |
| A periodic task outlasts the leader lease: a second leader starts while the first purges or changes partitions; a failed or cancelled task waits for its next period | The lease is renewed during tasks and the task cancelled when it is lost; a failed or cancelled period runs again at the next tick | `a_leader_busy_with_a_long_task_keeps_its_lease_and_stops_the_task_once_it_loses_it`, `a_periodic_task_that_fails_runs_again_at_the_next_tick` |
| A finished job whose `job_history` month is already dropped can never be moved: the queue stops draining | Such jobs are deleted instead | `finished_jobs_older_than_the_kept_history_never_stop_the_queue_from_draining` |
| Operational records grow for ever when documents are kept; documents whose objects cannot be deleted block the purge (or the sandbox cleanup) of all later ones | Operational retention regardless of `PURGE_EXPIRED`; the purge and the sandbox cleanup walk `(retain_until, id)`; AS4 markers deleted in batches | `operational_records_go_after_their_retention_even_when_documents_are_kept`, `documents_whose_objects_cannot_be_deleted_yet_do_not_hold_up_the_purge_of_the_others`, `sandbox_documents_whose_objects_cannot_be_deleted_yet_do_not_hold_up_the_cleanup` |
| A 404 from a missing bucket or a proxy taken as "object deleted": rows purged, objects left in the real bucket | A delete is harmless only on 2xx or `NoSuchKey` | `s3::tests::only_the_store_saying_the_object_is_not_there_makes_a_delete_harmless` |
| An `S3_PREFIX` or `S3_ENDPOINT` that the URL normalises: signed for one path, sent to another | Refused at start; a key whose path changes on the wire is refused | `config::tests::scaling_settings_and_their_refusals`, `s3::tests::urls_path_and_virtual_host_style` |
| A Tax Data Document that corner 5 refuses: a TDS whose ReportedDocument comes from a failed invoice, repeated tax totals per currency | A TDS carries the source only; one tax total per currency | `tdd::tests::*`, `official::fixtures_and_tax_data_documents_pass_the_official_validation` |
| A participant left `deleting` without its deregistration job; a 409 naming another client's document | One transaction; only the client's own document is named | `removing_a_participant_queues_its_deregistration_with_it_or_changes_nothing`, `an_invoice_number_used_under_a_previous_owner_of_the_identifier_does_not_name_its_document` |
| A database error reading the sender's country puts a wrong country into the envelope and the statistics | A retry | `a_database_error_while_reading_the_senders_country_is_a_retry_not_a_guess` |
| A migration holds strong locks on a live database (index builds, foreign key validation, no `lock_timeout`) | From 0009 on every file is checked: `lock_timeout` (files of single concurrent builds excepted), indexes `CONCURRENTLY`, keys `NOT VALID` / `USING INDEX` | `partitions::new_migrations_never_hold_strong_locks_for_long_on_a_live_database` |
| The sandbox's simulated receiver and corner 5 record a step twice, or give a recorded step up, after a lost COMMIT answer; a retried simulated inbound document is stored twice | Each simulated step ends its job in the transaction that records it (`sandbox::step`, `jobs::fence_done`); `POST /v1/sandbox/inbound` with an `Idempotency-Key` takes the simulated sender's ids from the key (a repeat is a duplicate, another body `409`) | `a_lost_commit_answer_in_the_sandbox_records_each_simulated_step_once`, `a_retried_simulated_inbound_document_is_stored_once` |

## Outages and failover

Faults are injected by an in-process TCP fault proxy (`crates/asp/tests/common/fault.rs`: what toxiproxy does,
without a container, so it runs in every `cargo test`): `Down` (connections reset, open ones cut), `Hang`
(nothing more arrives either way: a partition or a hung server), `Latency`, `Truncate` (half an answer, then the
connection closes), `Respond` (a canned answer: 5xx pages, S3 error XML, HTML with 200). With several upstreams
it is the load balancer in front of real node processes. `scripts/chaos.sh` adds the faults that need the real
thing (Docker).

Every case checks: no document lost or doubled (one stored copy on each side, one `sent` event, one transmission
record, one report and one corner-5 receipt per document, corner 5 holding each report once), no job left open
or dead, the right statuses, retries with growing backoff (first delay over 25 s, the second over 55 s), the
metrics an alert reads, readiness where it applies, and delivery once the fault is gone.

| Fault | Behaviour and defence | Test |
| ----- | --------------------- | ---- |
| Receiving access point down, hung, slower than the timeout, 500/502/503 pages, half an answer | Retried with backoff, `validated` meanwhile; `transport::post` counts every failed attempt in `asp_as4_send_failed_total` (so the alert fires for a dead peer) and `asp_jobs_retried_total` counts the retries; delivered once after | `chaos::a_receiving_access_point_that_is_down_hung_slow_failing_or_cut_off_gets_each_invoice_once` |
| Receiving access point slow within the timeout | Delivered at the first attempt | `chaos::a_slow_receiving_access_point_within_the_timeout_just_takes_longer` |
| Corner 5 down, hung, maintenance page, half an answer | Sending goes on; reports retried (a half answer may still be confirmed by corner 5's MLS; the report is resent until its receipt is recorded) | `chaos::corner_5_down_slow_or_failing_delays_reporting_but_never_sending` |
| Corner 5 confirming three times, then a late contradicting RE | One `fta_accepted`; accepted is final | `chaos::corner_5_confirming_twice_or_late_records_one_acceptance` |
| Corner 5 rejecting reports (MLS RE) | `fta_state rejected`, the invoice still delivered | `chaos::corner_5_rejecting_reports_is_shown_to_the_client` |
| PostgreSQL down while clients submit | `503` with `Retry-After` (`error::db_unavailable`: connection loss, shutdown, failover to a standby, full disk, timeouts, serialisation; `Retry-After` on every 503), readiness `503 database unavailable`; the client's retries with its Idempotency-Key store each invoice once | `chaos::submissions_during_a_database_outage_get_503_and_retries_store_each_invoice_once` |
| PostgreSQL restarted while workers wait for answers and record results | Nothing lost or doubled | `chaos::a_database_restart_in_the_middle_of_recording_results_loses_and_doubles_nothing` |
| Network partition between one worker and PostgreSQL | Another worker takes the jobs over when the leases expire (`asp_job_lease_expiries_total`); the partitioned worker's late results are fenced | `chaos::a_worker_cut_off_from_the_database_is_replaced_and_its_late_results_are_fenced` |
| PostgreSQL killed (SIGKILL) and started again under load; frozen (`docker pause`) longer than a lease | Exactly once; clients get `503`/connection errors and retry | `chaos_docker::postgres_killed_and_restarted_under_load_…`, `chaos_docker::postgres_frozen_longer_than_a_lease_…` |
| Object store down, hung, 500 InternalError, 503 SlowDown, 507 XMinioStorageFull, half an answer | Submissions `503 storage_unavailable` with `Retry-After`, readiness `503`, inbound AS4 `503`, nothing half-stored; retries accepted after | `chaos::an_object_store_that_is_down_failing_or_full_stores_nothing_and_submissions_are_retried` |
| Object store failing while documents are sent: down, SlowDown, `NoSuchBucket`, a wrong region, a proxy's 404 page | Retried, never failed: only `NoSuchKey` means a missing object (`s3::Bucket::get`) | `chaos::an_object_store_failing_while_documents_are_sent_delays_them_and_never_fails_them` |
| Object store answering 200 with other bytes | Never trusted, retried (`blob::Blobs::get`) | `security_breadth::api10_an_object_store_answering_with_wrong_bytes_is_never_trusted_and_is_retried` |
| Object store really full (MinIO on a 96 MiB tmpfs), then freed | `503 storage_unavailable`, then accepted | `chaos_docker::an_object_store_that_fills_up_…` |
| Slow object store | Slower, no retry | `chaos::a_slow_object_store_only_slows_things_down` |
| SMP down, hung, 500, half an answer, HTML with 200 | Retried; an unusable answer is reported as "unusable SMP answer: …", naming the SMP | `discovery::an_smp_that_is_down_hung_failing_or_cut_off_delays_sending_and_never_fails_it` |
| SMP down with a cached signed answer | Invoices keep flowing, no SMP call | `discovery::while_the_receivers_smp_is_down_its_cached_signed_answer_keeps_invoices_flowing` |
| SML DNS SERVFAIL or silent | Retried, bounded time | `discovery::a_failing_or_silent_sml_dns_delays_sending_and_never_fails_it` |
| OCSP responder hung or half-answering; OCSP and CRL point both hung | The CRL decides within the OCSP timeout; both hung: a retry (hard-fail), bounded | `revocation::hung_or_half_answering_responders_cost_bounded_time_then_the_crl_or_a_retry` |
| This access point's certificate expiring during a run | Sending waits (a retry with the reason, `transport::outside_validity`), `asp_certificate_expiry_seconds` goes negative (alert); no refusals collected | `chaos::our_certificate_expiring_during_a_run_delays_sending_instead_of_failing_documents` |
| The receiver's certificate expired (its SMP still publishes it) | Retried with the reason until it renews (`transport::outside_validity`) | `chaos::a_receivers_expired_certificate_delays_sending_instead_of_failing_the_invoice` |
| A node killed (SIGKILL) under load behind load balancers, a new one joining | 60 invoices accepted once, sent once, reported once per side; a live leader | `chaos_nodes::a_node_killed_under_load_…` |
| Logs to a full disk (`/dev/full`), no usable TMPDIR | The node keeps working: `LossyStderr` drops the lines stderr refuses (a failed stderr would make tracing-subscriber's `eprintln!` panic) and `asp_log_lines_dropped_total` counts them | `chaos_nodes::…` |
| Clock skew: a node two hours ahead (libfaketime) | Works alongside the others: leases, leadership, rate limits and quotas use the database's clock; AS4 does not check timestamps | `chaos_nodes::…` (with `CHAOS_FAKETIME_LIB`) |
| A client's webhook endpoint down for hours | Every event kept, nothing given up; once it answers, the backlog follows at once (`jobs::recovered`: a retry that succeeds makes the other jobs waiting for the same receiver due) | `user_cases_faults::a_webhook_endpoint_down_for_hours_…` |
| Receiving access point and corner 5 down for hours | Nothing given up; the backlog is sent and reported as soon as they answer (`jobs::recovered`) | `user_cases_faults::a_receiving_access_point_and_corner_5_down_for_hours_…`, `…_receivers_down_for_hours_…` |
| One access point flooding the service | The flood is shed (`503`, it retries), another access point's messages pass, other clients' jobs run in the first batches the workers claim | `user_cases_faults::one_access_point_flooding_us_…` |
| A hung receiver | Ties up only its own transmissions for the HTTP timeout; reports go on | `security_breadth::t1499_a_hung_receiver_does_not_hold_up_other_work` |

## Deployment and configuration

| Threat | Defence | Test |
| ------ | ------- | ---- |
| Kubernetes mounts Secret files `0644` by default: a private key every user of the node can read, and in production every pod refuses to start | `fsGroup: 65532` and `defaultMode: 0440` on every Secret volume | `config::tests::a_world_readable_private_key_is_refused_in_production`; deploy/k8s on a kind cluster in production (docs/DEPLOYMENT.md) |
| A service holding secrets it never uses: one compromised SMP pod (unauthenticated, internet facing) leaking the archive keys, the API key pepper and the object store credentials | Each service reads only its own secrets (`config::Service::seals`, `stores`, `checks_api_keys`, `needs_smp_key`, `needs_ap_key`); the manifests give only those | `config::tests::each_service_reads_only_the_secrets_it_uses`, `startup::missing_invalid_or_dangerous_settings_…` |
| Egress to a whole private range (the cluster's API server, internal services) from every service that uses an object store | No private range in the base policies but the database's; a private object store gets an overlay naming its pods | kind (server-side dry run) |
| Credentials in `Debug` output (OTLP headers, database URLs including `DATABASE_READ_URL`) | `config::Secret`; database URLs redacted in `Config`'s `Debug` | `config::tests::debug_output_carries_no_database_password_and_no_telemetry_credential` |
| `ARCHIVE_KEYS` entries whose ids cannot be used | `Config::from_lookup` checks the key ids | `config::tests::archive_key_ids_are_usable` |
| Client data (search terms in query strings) in debug logs | Request spans name the route, never the URI | `mitre_attack::t1020_no_secret_or_document_content_reaches_the_logs_or_another_client` |
| Production settings that fail open: FTA reporting off, a misspelt switch read as its default, participants recorded as registered without SML registration, an SMP without its URL, certificate or key passing readiness, an unusable `VALIDATOR_URL`, limits that overflow | Refused at start with a message naming the variable |
| Numbers past their range: `RETENTION_OPERATIONAL_DAYS` over 2³¹ wrapped negative drops every partition of job history and webhook events; `RETENTION_YEARS=8000` panics past the year 9999; a semaphore limit over its maximum or a duration that overflows the clock panics; a misspelt `PEPPOL_DIRECTORY` silently means the SML; credentials or tokens in a public URL or the telemetry endpoint published or logged | Upper bounds at start (`config.rs`: retention, `secs` at most a year, leases a day, semaphore counts, deadlines); URLs parsed (`checked_url`), https for `AP_PUBLIC_URL` and `SMP_PUBLIC_URL` in production; unknown directory values refused | `config::tests::missing_invalid_or_dangerous_settings_refuse_to_start_with_a_clear_message` (20 such values, every one accepted before) | `config::tests::missing_invalid_or_dangerous_settings_refuse_to_start_with_a_clear_message`, `startup::missing_invalid_or_dangerous_settings_stop_startup_with_a_message_naming_the_setting` |
| An operator command (an emergency `key-revoke`) taking the migration lock or needing the direct database address | Only `migrate` and `serve` migrate; the other commands check the schema | `services::services_start_only_on_a_current_schema_and_production_refuses_development_certificates` |
| A proxy from `HTTP_PROXY`/`HTTPS_PROXY` resolving a webhook or SMP host to a private address past the public-only resolver | Outbound clients use no proxy | `proxy_env::outbound_clients_never_use_a_proxy_from_the_environment` |
| A container escape or tampering helped by root, capabilities, a writable root file system or a shell (CIS Docker 4.1/5.3/5.12/5.25, Pod Security "restricted") | Non-root distroless image without a shell; every compose container (the development corner 5 included) read-only, `cap_drop: ALL`, `no-new-privileges`; Kubernetes `runAsNonRoot`, `readOnlyRootFilesystem`, drop ALL, seccomp `RuntimeDefault`, no service account token, resource limits | `hardening::*`, `hardening::every_container_of_ours_in_compose_…`, `scripts/check-image.sh` |
| The multi-host test tunnel (`asp-link`) as a relay: an `--in` end without an allow list open to any holder of a test CA certificate; plain ends on any address; IPv4 peers on a dual-stack listener missing the allow list; unbounded connections and buffers; hung connects; a delay that overflows the clock | `--allow` required with `--in`, plain ends on loopback only, canonical addresses, 512 connections, 16 chunks in flight per direction, connect timeout, TCP keepalives, delays capped at 60 s | `asp-link` tests `refuses_open_relays_and_a_missing_allow_list`, `an_ipv4_peer_on_a_dual_stack_listener_is_matched_by_its_ipv4_address`, `faults_delay_and_break_connections` |
| Scaling and shutdown hazards: a worker autoscaler multiplying replicas on one delayed job; Deployments' replica counts fighting the autoscalers; ingress timeouts below the request timeout; a shutdown delay shorter than readiness detection; the per-address connection cap refusing the ingress controller; the compose production profile on the development image or killing jobs on stop; an alert that matches no series | `AverageValue` targets, no `replicas`, 130 s ingress timeouts and class, a 15 s delay, `MAX_CONNECTIONS_PER_IP=4096`, `ASP_IMAGE` required, `stop_grace_period: 90s`, the alert also on the pod label | kind (server-side dry run), `docker compose config` |
| Test scripts: a load generator that already exited stopping the safety watchdog before it shuts everything down; fault values interpolated into a root shell on a host; an environment file with secrets readable before `chmod`; a downloaded artefact in place before its checksum | `kill … \|\| true`; fault arguments checked; the file created `0600`; the checksum before the move | – (shell) |

## Dependencies and static analysis

`cargo audit` (RustSec) and `cargo deny check` (advisories, licences, bans, sources) run in CI on every push and
nightly (`scripts/audit.sh`, `.github/workflows/ci.yml`); CodeQL runs the security-extended queries on the Rust
code and the workflows (`.github/workflows/security.yml`).

Checked on 17 December 2026: `cargo audit` (1654 RustSec advisories): none affects the 404 crates in Cargo.lock
or the 363 in fuzz/Cargo.lock; `cargo deny check`: advisories, licences (permissive only), bans (no OpenSSL) and
sources pass; duplicate versions only as warnings.

## Fuzzing

### Property tests

Deterministic, in CI time (about 60 s in a debug build):

| Target | Tests | Property |
| ------ | ----- | -------- |
| XML parser, C14N | `props::well_formed_documents_parse_and_canonicalise_to_a_fixed_point`, `props::mutated_documents_never_panic_and_stay_canonicalisable`, `props::arbitrary_text_never_panics_the_parser`, `props::adversarial_shapes_stay_within_the_memory_bound`, `fuzz::*` | Never panic; canonical form is a fixed point (inclusive, exclusive, PrefixList) |
| MIME | `props::mime_parsing_never_panics` | Never panic on mutated messages, random bodies and boundaries |
| AS4 envelope and receiver | `props::the_real_message_is_received`, `props::mutated_as4_messages_never_panic_and_are_refused`, `props::arbitrary_bodies_and_content_types_never_panic_the_receiver` | Never panic; a mutated message is refused or carries exactly the signed payload |
| SBDH, SMP, MLS readers | `props::sbdh_smp_and_mls_readers_never_panic`, `props::smp_identifier_segments_round_trip_and_never_panic` | Never panic; an SMP answer only yields the signed endpoint |
| UBL reader, TDD builder | `fuzz_inputs::generated_invoices_are_read_or_refused_and_accepted_totals_add_up`, `fuzz_inputs::mutated_invoices_never_panic_the_reader_or_the_report_builder`, `fuzz_inputs::totals_at_the_decimal_limit_are_violations_not_panics` | Never panic; accepted totals add up exactly; every TDD is well-formed XML |
| Client API JSON and query inputs | `fuzz_inputs::json_bodies_and_query_strings_never_get_a_server_error`, `fuzz_inputs::client_errors_are_json_as_documented` | Never 5xx; client errors are the documented JSON |

Bounds, measured with a counting global allocator in `props.rs` (debug build): every case under 2 s; peak allocation
at most 100 × input bytes + 4 MiB. Worst case is a flood of empty elements (about 85 bytes allocated per input
byte); AS4 receive about 15, C14N 15, MIME 3. The node caps bound the absolute size: about 170 MB for a document at
500 000 nodes, 3.4 MB for an envelope, 17 MB for an SMP answer.

### Coverage-guided fuzzing (cargo-fuzz)

`fuzz/` holds twelve libFuzzer targets (nightly toolchain, `cargo install cargo-fuzz`); `scripts/fuzz.sh`
generates the seed corpus (`fuzz/examples/seeds.rs`: fixtures, the real-world catalogue's variants, real AS4
messages, receipts, errors, MLS, SMP answers, OCSP answers) and runs each target for `FUZZ_SECONDS`;
`scripts/fuzz.sh short` (15 s each) is the CI mode, the nightly CI run gives each ten minutes. Two targets are
structure-aware: they edit a valid signed and encrypted message (or a signed OCSP answer, or a signed receipt)
with the fuzzer's bytes, so the code behind the signature and decryption checks is reached, and they assert the
security property, not only "no panic".

| Target | Property |
| ------ | -------- |
| `xml` | strict parser and both canonicalisations never panic; the canonical form is a fixed point; names are XML NCNames (`xml::tests::names_are_xml_names`) |
| `mime` | never panics; at most 16 parts |
| `as4_receive` | raw content type and body: never panics |
| `as4_mutate` | an edited valid message is refused, or carries exactly the signed invoice and MessageId |
| `as4_response` | an answer (raw or an edited real receipt) counts as a receipt only for the MessageId sent |
| `sbdh` | read, written again, read the same, control characters included (`xml::tests::escaped_values_read_back_the_same`) |
| `smp` | service groups, signed metadata, NAPTR (only http(s) targets), identifier segments |
| `mls` | read, built again, read the same |
| `ocsp` | an edited answer the CA signed as "revoked" is never accepted as "good" |
| `cert` | DER, PEM, base64 (with armour); the service's own base64 reads back |
| `ubl` | UBL reader, PINT AE rules of both versions, the Tax Data Document builder: every TDD is well-formed |
| `api_inputs` | API key parsing, webhook signature header, webhook URLs (only https without credentials; an `@` in a URL path is not a credential), outbound targets (only public addresses), identifiers, JSON bodies of participants and webhooks, SML faults, PINT version lists |

Results, one core per target, two minutes each: 54 million executions in total (from 57 000 for `as4_mutate`,
which signs and decrypts, to 11.6 million for `ocsp`), peak memory 73 MB. Failing inputs are kept as unit tests
(named in the table above).

## OCSP against real responders (opt-in, `crates/asp/tests/ocsp_live.rs`)

Checked on 16 December 2026 through `asp::revocation::trust` (OCSP only, hard-fail, the SSRF-safe client):

| Certificate | Responder | Result |
| ----------- | --------- | ------ |
| `global-root-g2.chain-demos.digicert.com` (DigiCert Global G2 TLS RSA SHA256 2020 CA1) | ocsp.digicert.com | good |
| `global-root-g2-revoked.chain-demos.digicert.com` | ocsp.digicert.com | refused: revoked (OCSP) |
| `global-root-g2-expired.chain-demos.digicert.com` | – | refused: expired (chain check, before OCSP) |
| The SMP certificate signing the answer for `0192:991825827` (PEPPOL SERVICE METADATA PUBLISHER CA - G3), found through `participant.sml.prod.tech.peppol.org` | ocsp.one.nl.digicert.com | good; the SMP signature verified by the service |
| That participant's access point certificate `PNO000685` (PEPPOL ACCESS POINT CA - G3, production) | ocsp.one.nl.digicert.com | good; by CRL (`crl.one.nl.digicert.com`) also good |

The fake responder suites (`crates/peppol/tests/ocsp.rs`, `crates/asp/tests/revocation.rs`) are the CI tests.

## Discovery against the production network (opt-in, `crates/asp/tests/discovery_live.rs`)

Checked on 17 December 2026 with 20 participants taken from the Peppol Directory (9 Belgian 0208/9925, 5 UAE
0235, and 3 Norwegian (one by GLN), the Netherlands, Germany and Singapore), resolved by the service's client
through the production SML (`participant.sml.prod.tech.peppol.org`, BDXL U-NAPTR) and their SMPs, every
SignedServiceMetadata verified under PEPPOL SERVICE METADATA PUBLISHER CA - G3 with OCSP on the SMP certificate,
and compared with another access point's public lookup service for the same participants:

| What | Result |
| ---- | ------ |
| SMP named by the SML | 19 of 19 registered participants equal (for one SMP the other service shows the host only; this service shows the URL with its path `/peppol`); the 20th unregistered in both |
| Document types in the ServiceGroup | equal for all 19 (72 registrations on 11 SMPs, 13 access points) |
| Access point certificate (subject, serial, expiry) | equal for all 19 |
| AS4 endpoint URL and transport profile | 72 of 72 found and verified (`peppol-transport-as4-v2_0`); the other service does not publish them |

Registrations observed in production, each a case of `peppol::smp::tests::urls_and_wildcards`: UAE participants
register PINT AE under `peppol-doctype-wildcard` both without the `*` (the code list's identifier) and with it,
and both are found; one UAE access point registers the AE Tax Data Document under `peppol-doctype-wildcard`
instead of the code list's `busdox-docid-qns` (only corner 5 receives TDDs, so this affects no lookup by this
service); UAE participants use the processes `urn:peppol:bis:billing`, `urn:peppol:bis:selfbilling`,
`urn:peppol:edec:mls` and `urn:peppol:taxreporting` (scheme `cenbii-procid-ubl`), the same as this service.

## Known limits

* The MIME parser copies each part once; the body limit and the concurrency limit bound the cost.
* `jobs::run_due` treats a job that panics as a retry; no test covers that path, because no known input makes a
  job panic.

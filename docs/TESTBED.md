# Passing the Peppol Testbed

OpenPeppol issues a production certificate to an access point that has passed the eDelivery suite of its
[Testbed](https://www.testbed.peppol.org) with a test certificate. This is how to do it with the released binaries or
image: what to set, the command or setting that passes each test case, and where its evidence is.

**This software has not been run against the Testbed itself**, which lets in only holders of a Peppol certificate. What
is written here comes from the documents below, read on 27 December 2026, and from tests between two installations of
this service (`crates/asp/tests/testbed.rs`). What stays open is under
[What only the Testbed sees](#what-only-the-testbed-sees).

| Ref | Source |
| --- | ------ |
| [Guide] | [Testbed and onboarding guide 1.4](https://peppol.org/wp-content/uploads/2024/03/Peppol_TestbedAndOnboarding_v1.4.pdf), June 2023: before you begin, the six cases, the report |
| [Cases] | [eDelivery environment description 1.0](https://peppol.org/wp-content/uploads/2023/06/Peppol-Testbed-eDelivery-Environment-Description-v1.0-1.pdf), June 2023: what each case does, TC2A.1 to TC2A.6 |
| [Reports] | [Reporting user guide 1.0](https://peppol.org/wp-content/uploads/2023/06/Reporting-Testing-User-Guide-v1.0.pdf) and [environment description 1.0](https://peppol.org/wp-content/uploads/2023/06/Reporting-Test-Suite-Environment-Description-v1.0.pdf), June 2023; [OpenPeppol's page on the Testbed](https://peppol.org/tools-support/testbed/) |
| [News] | The [Testbed](https://www.testbed.peppol.org)'s own pages and release notes, up to 2.33.0 of 23 December 2026: what has changed since those documents |
| [MLS] | [Peppol MLS phase-in plan 1.0.0](https://docs.peppol.eu/edelivery/changelog/2026-07/Peppol%20MLS%20Phase-In%201.0.0%202026-07-02.pdf), July 2026 |

## Before you begin

1. **An installation for the test network**, apart from the production one and with a database of its own; one process
   is enough ([INSTALL.md](INSTALL.md)). With containers start the image itself, as the Compose profile `prod` and
   `deploy/k8s` are set to production:

   ```sh
   docker run -d --name asp-test --env-file asp.env -v "$PWD/secrets:/run/secrets/asp:ro" \
     -p 127.0.0.1:8080-8082:8080-8082 ghcr.io/pwn-all/fiscenvo-asp:<version> serve
   ```

2. **Certificates.** The access point's **test** certificate (Peppol PKI G3) is used twice, and it has to be the same
   one [Guide]: by the service (`PEPPOL_AP_CERT_PATH`, `PEPPOL_AP_KEY_PATH`), and by your browser (Chrome, Firefox or
   Edge), where the Testbed knows you by it:

   ```sh
   openssl pkcs12 -export -in ap.pem -inkey ap.key -out ap-browser.p12   # import it, then delete it
   ```

3. **Settings.** What matters here, beside what every installation has ([CONFIGURATION.md](CONFIGURATION.md)):

   ```sh
   PEPPOL_STAGE=test
   PEPPOL_AP_TRUST_ROOTS_PATH=…     # the TEST access point CA: neither the root nor the production CA
   PEPPOL_SMP_TRUST_ROOTS_PATH=…    # the TEST SMP CA
   AP_PUBLIC_URL=https://ap-test.example.ae/as4
   PEPPOL_SPECIFICATIONS=pint-ae,bis-billing-3
   ```

   The Testbed sends BIS Billing 3.0 invoices, which an installation with `COUNTRY` `AE`, `AU`, `JP`, `MY`, `NZ`, `OM`
   or `SG` refuses until `bis-billing-3` is listed after the specifications of the country (`fiscenvo-asp country`
   prints them). Then run `fiscenvo-asp migrate`, which stores the rules of BIS Billing, and restart.

   Leave `PEPPOL_TRUST_ANY` and `PEPPOL_REVOCATION_SOFT_FAIL` unset and `PEPPOL_REVOCATION_CHECK` `on`: otherwise the
   service may send to the revoked certificate of TC2A.4, which fails the case. OCSP responder and CRL of the CA must be
   reachable. Leave `PEPPOL_DIRECTORY` and `PEPPOL_SML_ZONE` unset too: the SML that the [Guide] names is the old one,
   the Testbed has moved to OpenPeppol's (2.24.0 [News]), and so has this service.
4. **The address.** `AP_PUBLIC_URL` on port 443 with a certificate of a public CA and grade A at
   [SSL Labs](https://www.ssllabs.com/ssltest/) [Guide]: that is the work of the TLS terminator in front of the service.
   It has to let bodies of 41 MiB pass (nginx: `client_max_body_size 41m;`, by default it refuses more than 1 MiB).
5. **Your SMP in the test SML, and a participant in it.** Register the SMP and your own address
   ([SML management](OPERATIONS.md#sml-management)), then a participant of your own, the one that you enrol at the
   Testbed. Not a UAE one, as `0235:` exchanges PINT AE only, nor one that a national SMP publishes (Malaysia, Oman,
   Singapore, Slovakia). Take another identifier of your company, such as its GLN (`0088`), LEI (`0199`) or DUNS number
   (`0060`), and name a `country` other than that of the installation:

   ```sh
   fiscenvo-asp client-create "Peppol Testbed"       # prints the client's id (container: docker exec asp-test …)
   fiscenvo-asp key-create <client-id>               # prints its API key
   curl https://<api host>/v1/participants -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
     -d '{"identifier":"0088:<GLN>","name":"<your company>","country":"BE","specifications":["bis-billing-3"]}'
   fiscenvo-asp participant-verify <participant-id>
   ```

   Go on once `GET /v1/participants/<participant-id>` says `registered`. The eDelivery suite does not look you up in the
   SML [Guide], so for it alone a participant that is "recorded locally only" (no `SML_SMP_ID`) does; for the MLS suite
   and those of the countries it does not.
6. **Enrol** at the Testbed, in the eDelivery suite: scheme and participant id (`0088`, `<GLN>`), the endpoint URL
   (`AP_PUBLIC_URL`), name and version of the software (`fiscenvo-asp --version`). Some suites offer to publish the
   participant to the test SML for you [News]: leave that off, your SMP has done it.

The cases can be run in any order, one at a time [Guide].

## Sending what the Testbed hands out

Three cases give you a ZIP with envelopes that are ready to be sent: "Before sending the file, do not alter it in any
way" [Guide]. The API writes envelopes of its own, so there is a command for these:

```sh
fiscenvo-asp testbed-send <file> [evidence directory]      # default: testbed-evidence
```

It takes the ZIP as you downloaded it, or one envelope (XML), and sends each file byte for byte, in the order of the
names. The receiver that the envelope names is looked up in the SML and at its SMP, the certificate of its access point
is checked (CA, validity, revocation), the message is signed and encrypted: all as for any document. What it finds out
is printed, and kept in a folder for each file (`<evidence directory>/<time>-<number>-<name>/`):

| File | What it is |
| ---- | ---------- |
| `envelope.xml` | The envelope, byte for byte as it was sent |
| `access-point.cer` | The certificate of the receiving access point, from its SMP (`openssl x509 -inform der -noout -text -in access-point.cer`) |
| `receipt.xml` | The signed AS4 receipt, the SOAP message that was verified; or `refusal.xml`, the ebMS error of the other side |
| `answer.txt` | The answer as it came, when it is neither of the two, or one of them inside a MIME message |
| `summary.txt` | What was printed: the SHA-256 of the envelope, sender, receiver, document type, process, instance identifier, access point, its certificate and issuer, message id, time, result |

The exit code is 0 when every file has its receipt. The command works with `PEPPOL_STAGE=test` only: in production
documents go through the API, which sends each once, reports it and keeps it. What the command sends is neither in the
archive nor in the monthly Peppol reports.

It needs the settings of `serve` or `asp-worker` (it signs with the access point's key) and a directory that it can
write to:

```sh
# systemd (INSTALL.md); put the downloaded files into the new directory
sudo install -d -o fiscenvo-asp -g fiscenvo-asp -m 0750 /var/lib/asp-testbed
sudo systemd-run --pipe --wait -p User=fiscenvo-asp -p Group=fiscenvo-asp -p WorkingDirectory=/var/lib/asp-testbed \
  -p EnvironmentFile=/etc/fiscenvo-asp/asp.env /usr/local/bin/fiscenvo-asp testbed-send submission.zip evidence/TC2A.3

# Container: the image runs as user 65532
sudo install -d -o 65532 -m 0750 testbed
docker run --rm --env-file asp.env -v "$PWD/secrets:/run/secrets/asp:ro" -v "$PWD/testbed:/testbed" -w /testbed \
  ghcr.io/pwn-all/fiscenvo-asp:<version> testbed-send submission.zip evidence/TC2A.3
```

## The eDelivery suite

| Case | What passes it | Evidence on your side |
| ---- | -------------- | --------------------- |
| **TC2A.1** TLS grading verification | Nothing to run. The TLS terminator needs grade A or better: ask SSL Labs before the Testbed does. The case may take 15 minutes | The report of SSL Labs |
| **TC2A.2B** AS4 message reception | Nothing to run. The Testbed sends an invoice to the enrolled URL, without asking an SMP: the service is up, the participant is `registered` with `bis-billing-3` | The row of the query below; `GET /v1/documents?direction=inbound` with the client's key |
| **TC2A.3** AS4 message submission | `testbed-send <ZIP> evidence/TC2A.3` | The folder, with `result receipt` |
| **TC2A.4** Invalid certificate handling | `testbed-send <ZIP> evidence/TC2A.4`: three envelopes, one of them for an access point with a revoked certificate, which must not get it [Cases]. **It is right that the command ends with** `1 of 3 files without a receipt` and exit code 1 | Three folders, two with a receipt. In the other one `access-point.cer` is the revoked certificate, and the result is `not sent: the access point's certificate: certificate … is revoked` |
| **TC2A.5B** Large AS4 message reception | Nothing to run: TC2A.2B with 10 MB ([Large files](#large-files)) | As for TC2A.2B |
| **TC2A.6** Large AS4 message submission | `testbed-send <ZIP> evidence/TC2A.6`: TC2A.3 with 10 MB | The folder, with `result receipt` |
| **Invalid certificate message reception**, not in the documents of 2023 (2.29.2 [News]) | Nothing to run. A message signed with a revoked certificate is answered with the ebMS error `EBMS:0101`, and nothing is stored | The log lines `untrusted AS4 signer`, with the reason, and `AS4 message refused` |

The files of TC2A.4 have to go "in the same sequence as their naming suggests" [Guide], which is how the command sends
them. To see the Testbed take one before the next goes, unpack the ZIP and send them one by one. When you restart a
case, download its file again.

What the Testbed has sent to you, newest first. `state` may be `rejected`: this suite asks for the receipt, not for what
the rules of BIS Billing say about its invoice.

```sh
psql "$DATABASE_URL" -c "SELECT created_at, peer_ap, sbdh_instance_id, as4_message_id, state FROM documents
  WHERE direction = 'inbound' ORDER BY created_at DESC LIMIT 10"
```

When all cases are passed the Testbed offers a report (PDF). Attach it to a request "Test and Onboarding" at the
[OpenPeppol service desk](https://openpeppol.atlassian.net/servicedesk/customer/portal/1); your Peppol authority then
asks you to request the production certificate [Guide]. Keep the evidence folders with the report, and go on with step 7
of [Peppol onboarding](OPERATIONS.md#peppol-onboarding-test-network-then-production).

## The reporting suite

It takes the monthly statistics, TSR and EUSR, and "does not lead to accreditation" [Reports]: it shows you that
OpenPeppol will take your reports. Some authorities ask for it, Singapore's for one.

Enrol with scheme `0242` and your SPID (the digits of the certificate's name: `000123` for `PAE000123`): the enrolled
participant has to be the sender, and that is the sender of your reports. The log of a case that you have started names
the receiver and the **instance identifier** that the Testbed waits for. Send it the reports of a month, each in the
envelope that the monthly job writes:

```sh
fiscenvo-asp report-preview 2026-11 | awk '/^<\?xml/ { n++ } { print > ("report-" n ".xml") }'
# In the settings of these two: PEPPOL_REPORTING_RECEIVER=<the receiver of the case>
# (systemd-run: -p Environment=PEPPOL_REPORTING_RECEIVER=…, docker run: -e PEPPOL_REPORTING_RECEIVER=…)
fiscenvo-asp testbed-send report-1.xml evidence/TSR  <instance identifier of the TSR case>
fiscenvo-asp testbed-send report-2.xml evidence/EUSR <instance identifier of the EUSR case>
```

Take a month in which documents were exchanged: one without has reports that hold only zeros. A report that you have
written by hand goes the same way.

## The MLS suite, due by 28 February 2027

By that day every service provider "MUST have passed the respective Peppol Testbed MLS Test Suite" and have MLS
receiving registered in an SMP; sending is mandatory from 31 March 2027 on [MLS]. This release does both. On 27 December
2026 the Testbed's release notes name no suite of that name; those of the UAE, Oman and Slovakia have cases with MLS
[News]. **Ask the OpenPeppol service desk or your authority now which suite counts for you.**

| What a suite can ask for | What does it |
| ------------------------ | ------------ |
| Your address for MLS is registered | `fiscenvo-asp sml-address-register`, once, answers `registered in the SML`; without an SMP of your own, at the [national one](OPERATIONS.md#national-smps-and-your-own-address). `curl $SMP_PUBLIC_URL/iso6523-actorid-upis%3A%3A0242%3A<SPID>` lists the document type of the MLS |
| `RE` for a document that breaks the rules | Nothing to run: it goes at once |
| `AP` for a document that its receiver has | `POST /v1/documents/{id}/acknowledge` with the client's key, within `MLS_GRACE_SECONDS` (5 minutes) |
| `AB` for one whose receiver has not said so | Nothing to run: it goes when that time is over |
| Your documents ask for a status | `MLS_TYPE=ALWAYS_SEND`, which is the default but in Belgium; submit them through the API |

`asp-worker` (or `serve`) sends the statuses. `AP` and `AB` go to a sender who asks for them (`MLS_TYPE` in its
envelope), and to every sender of PINT AE.

The evidence for what you sent is `GET /v1/documents/{id}`: `state` is `delivered` or `failed`, and an event has the
status that came back. For what you received:

```sh
psql "$DATABASE_URL" -c "SELECT created_at, sbdh_instance_id, mls_outcome, mls_target, mls_sent_at FROM documents
  WHERE direction = 'inbound' ORDER BY created_at DESC LIMIT 10"
```

## Suites of a country

Your authority says which it asks for ([COUNTRIES.md](COUNTRIES.md)). The Testbed itself says [News]:

* **United Arab Emirates: twice.** The PINT AE suites have to be passed with the **production** certificate. A new
  provider passes them with the test certificate first, and again when it has the production one. Some of them also wait
  for the Tax Data Document and the status (MLS), which `testbed-send` does not send; and in production it refuses. So
  take the invoice out of its envelope (all that stands between `</StandardBusinessDocumentHeader>` and
  `</StandardBusinessDocument>`) and submit it through the API as the client that has the enrolled participant: the
  Testbed takes another instance identifier than its own as long as document and order stay (2.29.2).
  `GET /v1/documents/{id}/evidence?part=all` has the receipts. `FTA_C5_PARTICIPANT` has to name the corner 5 of the
  suite, and then **every** report of the installation goes there: do it before your first client, or in an installation
  of its own, and set it back.
* **Malaysia:** its suites, too, come before the production certificate.
* **Slovakia:** the participant that you enrol has to be in the national SMP (2.31.0).
* **Oman, Singapore, Australia and New Zealand** have suites of their own.

An SMP of your own has a suite as well, which you enter with the SMP's test certificate in the browser.

## Large files

The Testbed's large files have 10 MB [Cases], and the default settings take them in both directions:
`MAX_DOCUMENT_BYTES` is 20 MiB, `MAX_BODY_BYTES_IN_FLIGHT` 64 MiB. What stands in front has to let 2 ×
`MAX_DOCUMENT_BYTES` + 1 MiB pass (41 MiB) and to wait for the answer for 130 s.

Memory, measured with the release binaries and one message at a time; the access point runs the rules of BIS Billing on
it:

| Document | `asp-ap`, at its peak | `testbed-send`, at its peak |
| -------- | --------------------- | --------------------------- |
| none | 60 MB | – |
| 10 MB, 15 000 lines | 220 MB | 195 MB |
| 10 MB, one scanned attachment | 155 MB | 80 MB |
| 50 MB, one scanned attachment (with the settings below) | 310 MB | 260 MB |

A document may have a million XML nodes, whatever its size: elements, their attributes, texts, and the blanks that
indent it. An invoice of 10 MB has up to 870 000.

For larger files raise both settings of `asp-ap`: `MAX_BODY_BYTES_IN_FLIGHT` must be at least 2 × `MAX_DOCUMENT_BYTES` +
1 MiB (`MAX_DOCUMENT_BYTES=62914560` and `MAX_BODY_BYTES_IN_FLIGHT=126877696` take 60 MiB; what 100 MB take: [DEPLOYMENT.md](DEPLOYMENT.md#what-peppol-asks-for)). The command sends up to
100 MiB whatever they say, and refuses a larger file.

## What only the Testbed sees

Nothing on your side tells you these before you run the case:

* **The grade of your TLS.** It is that of your terminator, and SSL Labs shows it to you as well.
* **Whether it takes our answer to a revoked signer**: an ebMS error with HTTP 200, as AS4 has it, and not signed, as we
  sign nothing for strangers. Its release notes speak of SOAP faults with HTTP 400 and 500.
* **Whether our receipt satisfies it.** It compares the digests in it with its message (2.24.4 [News]). Oxalis-NG, phoss
  AP, phase4 and Domibus take our receipts ([ARCHITECTURE.md](ARCHITECTURE.md#own-as4-access-point-and-smp-in-rust)).
* **What its 10 MB consist of.** We tested an invoice of 15 000 lines, indented as most software writes it, and one with
  a scanned attachment.
* **How long it waits** for the file that you have to send, or for a status.
* **Which cases the suite has today.** It was put together anew in July 2026 (2.27.0 [News]); its description is behind
  the login, and so are those of the UAE's suites.

## When a case fails

The log of the case at the Testbed says what it missed. On your side:

| You see | It is |
| ------- | ----- |
| `not sent: … is not registered in the Peppol SML` | `PEPPOL_STAGE` or `PEPPOL_SML_ZONE` is not that of the test network, or the file is of an earlier enrolment |
| `not sent: the access point's certificate: …` for every file | `PEPPOL_AP_TRUST_ROOTS_PATH` is not the test CA, or neither OCSP nor the CRL answers: the rest of the line says which |
| `refused: EBMS:…` | The reason of the other side follows; `refusal.xml` has it whole |
| `no answer: …` | The way out, port 443 to the `access point` that is printed above |
| A reception case fails and the log has no line of it | The way in: DNS, firewall, the terminator's route to `AP_ADDR`. `413` in the terminator's log is its limit for bodies |
| `AS4 message refused` with `PEPPOL:NOT_SERVICED` | The enrolled participant is not `registered` here, or not with `bis-billing-3`; or the document is neither an invoice nor a credit note, which is all that this service takes |
| `AS4 message refused` with `EBMS:0303` | The document is larger than `MAX_DOCUMENT_BYTES` |
| The Testbed gets HTTP 503 | The log of `asp-ap` says why (`AS4 message not processed now`, `what`). Mostly neither OCSP nor the CRL answers it, and nothing is taken from a signer whose certificate it cannot check. Without such a line too many large files came at once: one after the other they are taken |

# Security policy

Fiscenvo ASP carries tax invoices and reports to the tax authorities, so security reports have the highest
priority. The design and its defences are in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#security-reasoning); each
threat and the test that covers it are in [docs/SECURITY-TESTS.md](docs/SECURITY-TESTS.md).

## Supported versions

Only the newest release gets security fixes: a fix comes out as a new release, and nothing is repaired in older versions.
Whoever runs one has to upgrade.

## Reporting a vulnerability

**Please do not open a public issue.** Use GitHub's
[private vulnerability reporting](https://docs.github.com/en/code-security/security-advisories/guidance-on-reporting-and-writing-information-about-vulnerabilities/privately-reporting-a-security-vulnerability)
("Security" tab → "Report a vulnerability") on this repository.

Please include:

- the affected version or commit and deployment details (profile, `PEPPOL_STAGE`, reverse proxy or TLS terminator);
- steps to reproduce or a proof of concept (an AS4 message, an API request, a document);
- the impact as you understand it (a forged receipt or status, data of another client, a document sent or reported
  wrongly, code execution, …).

What to expect:

| Step | Target time |
| ---- | ----------- |
| Acknowledgement | 3 business days |
| Initial assessment and severity | 7 business days |
| Fix for critical / high issues | 30 days |
| Public advisory and credit (if you want it) | after a fix is released |

## Scope

In scope: the services and the operator's tool (`crates/asp*`), the Peppol stack (`crates/peppol`: XML,
canonicalisation, XML-DSig, XML-Enc, AS4, SMP, SML, PKI, OCSP and CRL), the client, partner and sandbox APIs, the
container image and the deployment manifests (`docker-compose.yml`, `deploy/`), and the validation, with the rule
engine in `third_party/` (for example, a document that passes the checks but breaks a rule of its specification, or a
report to a tax authority that misstates it).

Out of scope: denial of service by volume, findings that require a compromised operator or host, the development
profile and its test PKI, the fake corner 5 and other test tools, and reports produced only by automated scanners
without a demonstrated impact.

## Safe harbour

We will not pursue legal action for research that is done in good faith, avoids privacy violations and service
disruption, uses only accounts and systems you own or run yourself, and is reported to us privately first.

//! Every operator-specific or secret value comes from the environment (or a file whose path does).
//! docs/CONFIGURATION.md documents each variable: meaning, format, who issues it and how to verify it.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use crate::corner5::{self, Authority};
use crate::spec::{PINT_AE, Spec};

#[derive(Debug, thiserror::Error)]
#[error("configuration: {0}")]
pub struct ConfigError(pub String);

/// Where settings come from: the environment in production, a map in tests.
type Source<'a> = &'a dyn Fn(&str) -> Option<String>;

struct Env<'a>(Source<'a>);

impl Env<'_> {
    fn var(&self, name: &str) -> Option<String> {
        (self.0)(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
    }

    fn required(&self, name: &str) -> Result<String, ConfigError> {
        self.var(name).ok_or_else(|| ConfigError(format!("{name} is required (see docs/CONFIGURATION.md)")))
    }

    fn parsed<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T, ConfigError> {
        match self.var(name) {
            Some(v) => v.parse().map_err(|_| ConfigError(format!("{name} has an invalid value"))),
            None => Ok(default),
        }
    }

    /// on/true or off/false; anything else refuses to start (a misspelt "of" must not mean "on").
    fn switch(&self, name: &str, default: bool) -> Result<bool, ConfigError> {
        match self.var(name).as_deref() {
            None => Ok(default),
            Some("on" | "true") => Ok(true),
            Some("off" | "false") => Ok(false),
            Some(_) => Err(ConfigError(format!("{name} must be on or off"))),
        }
    }

    fn file(&self, name: &str) -> Result<Option<String>, ConfigError> {
        match self.var(name) {
            Some(path) => std::fs::read_to_string(&path)
                .map(Some)
                .map_err(|e| ConfigError(format!("{name}: cannot read {path}: {e}"))),
            None => Ok(None),
        }
    }

    /// A private key file: refused in production when every user on the host can read it.
    fn secret_file(&self, name: &str, stage: Stage) -> Result<Option<String>, ConfigError> {
        self.var(name).map(|path| secret_at(name, &path, stage)).transpose()
    }
}

/// [`Env::secret_file`] at a path that `name` (a setting) gives.
pub(crate) fn secret_at(name: &str, path: &str, stage: Stage) -> Result<String, ConfigError> {
    let unreadable = |e: std::io::Error| ConfigError(format!("{name}: cannot read {path}: {e}"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).map_err(unreadable)?.permissions().mode();
        if mode & 0o004 != 0 {
            if stage == Stage::Production {
                return Err(ConfigError(format!(
                    "{name}: {path} is readable by every user on this host; restrict it (chmod 600 or 640)"
                )));
            }
            tracing::warn!(file = %path, "{name} is world-readable (allowed in the test stage only)");
        }
    }
    std::fs::read_to_string(path).map_err(unreadable)
}

/// OPS_ADDR alone, which is enough to ask a service whether it is ready.
pub(crate) fn ops_addr(source: Source<'_>) -> Result<SocketAddr, ConfigError> {
    Env(source).parsed("OPS_ADDR", "127.0.0.1:9090".parse().unwrap())
}

fn b64_key(name: &str, v: &str) -> Result<Vec<u8>, ConfigError> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(v.trim())
        .map_err(|_| ConfigError(format!("{name} must be base64")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Test,
    Production,
}

/// Where receivers are looked up.
#[derive(Debug, Clone)]
pub enum Directory {
    /// SML (BDXL U-NAPTR) then SMP, as the Peppol network requires.
    Sml { zone: String },
    /// A fixed table (JSON file) of participant -> endpoint URL and certificate. Development and tests only.
    Static { path: String },
}

/// Which part of the system a process runs. Every service scales on its own and shares the database (and the
/// object store); `All` is the single-process development and small-installation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    All,
    Api,
    Ap,
    Smp,
    Worker,
    /// The operator's commands.
    Cli,
    /// `fiscenvo-asp migrate`: the schema and the object store's bucket, nothing else.
    Migrate,
}

impl Service {
    pub fn name(self) -> &'static str {
        match self {
            Service::All => "all",
            Service::Api => "api",
            Service::Ap => "ap",
            Service::Smp => "smp",
            Service::Worker => "worker",
            Service::Cli => "cli",
            Service::Migrate => "migrate",
        }
    }

    /// Services that sign or decrypt AS4 messages need the access point's private key; the others never see it.
    pub fn needs_ap_key(self) -> bool {
        matches!(self, Service::All | Service::Ap | Service::Worker)
    }

    pub fn runs_jobs(self) -> bool {
        matches!(self, Service::All | Service::Worker)
    }

    /// The SMP's key signs SMP answers and authenticates us to the SML (the worker's jobs, the SML commands).
    pub fn needs_smp_key(self) -> bool {
        matches!(self, Service::All | Service::Smp | Service::Worker | Service::Cli)
    }

    /// Seals and opens documents (ARCHIVE_KEYS): everything but the SMP (participants only) and the migration.
    pub fn seals(self) -> bool {
        !matches!(self, Service::Smp | Service::Migrate)
    }

    /// Reaches the object store: everything but the SMP.
    pub fn stores(self) -> bool {
        self != Service::Smp
    }

    /// Has queries that DATABASE_READ_URL may answer: lists, exports, usage and the SMP's answers.
    pub fn reads_replica(self) -> bool {
        matches!(self, Service::All | Service::Api | Service::Smp)
    }

    /// Takes request bodies on a public listener (the client API, the AS4 endpoint): MAX_BODY_BYTES_IN_FLIGHT
    /// bounds them.
    pub fn takes_bodies(self) -> bool {
        matches!(self, Service::All | Service::Api | Service::Ap)
    }

    /// Checks or creates client API keys (API_KEY_PEPPER).
    pub fn checks_api_keys(self) -> bool {
        matches!(self, Service::All | Service::Api | Service::Cli)
    }
}

/// Where document payloads, Tax Data Documents and AS4 receipts are kept (sealed before they leave the process).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobStore {
    /// In PostgreSQL (BYTEA columns): development and small installations.
    Db,
    /// In an S3-compatible object store.
    S3(S3Config),
}

#[derive(Clone, PartialEq, Eq)]
pub struct S3Config {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    /// `https://endpoint/bucket/key` (MinIO and most S3-compatible stores) instead of `https://bucket.endpoint/key`.
    pub path_style: bool,
    pub prefix: String,
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("path_style", &self.path_style)
            .finish_non_exhaustive()
    }
}

/// Revocation checking: methods in order (the first that gives an answer decides) and what happens when none
/// can answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevocationMethod {
    Ocsp,
    Crl,
}

/// A value that carries a credential (a database URL with its password, OTLP headers with an API key): kept out of
/// `Debug`, so out of the logs.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret<T>(pub T);

impl<T> std::fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Settings for running several replicas of each service (docs/DEPLOYMENT.md).
#[derive(Debug, Clone)]
pub struct Cluster {
    pub db_max_connections: u32,
    /// A read replica for queries that may lag (lists, exports, Peppol Reporting, the SMP read API).
    pub database_read_url: Option<Secret<String>>,
    /// Behind PgBouncer's transaction pooling: migrations go to `database_direct_url` (PgBouncer 1.21+ with
    /// `max_prepared_statements` > 0 required; `crate::pool`).
    pub pgbouncer: bool,
    /// The database itself, not PgBouncer: what migrations use (they take a session lock) when `pgbouncer` is on.
    pub database_direct_url: Option<Secret<String>>,
    pub worker_concurrency: usize,
    pub worker_batch: i64,
    pub worker_poll: Duration,
    pub job_lease: Duration,
    pub leader_lease: Duration,
    /// After SIGTERM: readiness fails at once, requests are still served this long (load balancers notice), and as long
    /// as jobs of this process run, then the listeners drain.
    pub shutdown_delay: Duration,
    /// How long running jobs may take to finish after a shutdown signal, and requests after that
    /// (`crate::serve_service`).
    pub shutdown_drain: Duration,
    pub blob_store: BlobStore,
    /// Outbound SMP lookups are cached this long (0: never).
    pub smp_lookup_cache: Duration,
    pub cache_local_entries: usize,
    /// Cluster-wide: API requests one client may have in progress, inbound AS4 messages one access point may
    /// have in progress, outbound AS4 messages to one access point at once.
    pub client_max_concurrent: u32,
    pub peer_max_concurrent: u32,
    pub peer_send_max_concurrent: u32,
    pub revocation_methods: Vec<RevocationMethod>,
    /// No revocation status obtainable: accept with a warning (test stage only) instead of "try again later".
    pub revocation_soft_fail: bool,
    pub ocsp_nonce: bool,
    pub ocsp_require_nonce: bool,
    pub ocsp_max_age: Duration,
    pub ocsp_timeout: Duration,
    /// OpenTelemetry: OTLP/HTTP endpoint for spans (unset: no export; trace ids are still logged and propagated).
    pub otlp_endpoint: Option<String>,
    pub otlp_headers: Secret<Vec<(String, String)>>,
    pub service_name: Option<String>,
    /// Webhook events and finished jobs are kept this long (whole monthly partitions are dropped after it).
    pub operational_retention_days: u32,
    /// Slow clients (`server`): time for a request head (and between requests on a kept-alive connection),
    /// connections per listener and per peer address, average bytes a second a request body must keep.
    pub header_read_timeout: Duration,
    pub max_connections: usize,
    pub max_connections_per_ip: usize,
    pub body_min_rate: u64,
    /// Per listener: bytes of request bodies held in memory at once (reserved as they arrive); a request that
    /// finds them used up gets 503.
    pub max_body_bytes_in_flight: usize,
    /// How corner 5 confirms a Tax Data Document (UAE DCTCE SA 1.0.5 §3.2): with an MLS (the standard mode), or
    /// by its signed AS4 receipt alone (for test/sandbox configurations).
    pub c5_confirmation: C5Confirmation,
    /// FTA TDD reporting deadline (UAE PASR Annexure Items 2–4: 15 minutes; `FTA_REPORTING_DEADLINE_MINUTES`).
    pub fta_reporting_deadline: Duration,
    /// Grace delay before C3 sends MLS AB when C4 has not yet acknowledged (`MLS_GRACE_SECONDS`, default 300 s).
    pub mls_grace: Duration,
    /// MLS receipt/delivery deadline (UAE PASR Annexure Item 1: 10 minutes; `MLS_DEADLINE_MINUTES`).
    pub mls_deadline: Duration,
    /// MD 197/2026: issue and transmit within this many Business Days; and the official holidays.
    pub transmission_deadline_days: u32,
    pub business_holidays: Vec<time::Date>,
    /// Partner keys: requests a minute per key (`/v1/partner`).
    pub partner_rate_limit_per_minute: u32,
    /// Sandbox accounts (docs/SANDBOX.md): requests a minute per key, documents a day per account (submitted
    /// and simulated inbound), how long their documents are kept, and the pause between simulated network steps.
    pub sandbox_rate_limit_per_minute: u32,
    pub sandbox_daily_documents: u32,
    pub sandbox_retention_days: u32,
    pub sandbox_step: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum C5Confirmation {
    /// Corner 5 answers with an MLS (AP/AB: accepted, RE: rejected); the AS4 receipt means "reported".
    Mls,
    /// The signed AS4 receipt from corner 5 is the confirmation ("accepted"); an MLS, if one comes, still counts.
    Receipt,
}

impl Default for Cluster {
    fn default() -> Cluster {
        Cluster {
            db_max_connections: 10,
            database_read_url: None,
            pgbouncer: false,
            database_direct_url: None,
            worker_concurrency: 32,
            worker_batch: 16,
            worker_poll: Duration::from_millis(500),
            job_lease: Duration::from_secs(60),
            leader_lease: Duration::from_secs(30),
            shutdown_delay: Duration::from_secs(0),
            shutdown_drain: Duration::from_secs(60),
            blob_store: BlobStore::Db,
            smp_lookup_cache: Duration::from_secs(600),
            cache_local_entries: 10_000,
            client_max_concurrent: 32,
            peer_max_concurrent: 32,
            peer_send_max_concurrent: 16,
            revocation_methods: vec![RevocationMethod::Ocsp, RevocationMethod::Crl],
            revocation_soft_fail: false,
            ocsp_nonce: true,
            ocsp_require_nonce: false,
            operational_retention_days: 90,
            header_read_timeout: Duration::from_secs(10),
            max_connections: 4096,
            max_connections_per_ip: 256,
            body_min_rate: 8192,
            max_body_bytes_in_flight: 64 * 1024 * 1024,
            c5_confirmation: C5Confirmation::Mls,
            fta_reporting_deadline: Duration::from_secs(15 * 60),
            mls_grace: Duration::from_secs(300),
            mls_deadline: Duration::from_secs(10 * 60),
            transmission_deadline_days: 14,
            business_holidays: vec![],
            ocsp_max_age: Duration::from_secs(7 * 24 * 3600),
            ocsp_timeout: Duration::from_secs(10),
            otlp_endpoint: None,
            otlp_headers: Secret(vec![]),
            service_name: None,
            partner_rate_limit_per_minute: 300,
            sandbox_rate_limit_per_minute: 120,
            sandbox_daily_documents: 1000,
            sandbox_retention_days: 30,
            sandbox_step: Duration::from_secs(2),
        }
    }
}

#[derive(Clone)]
pub struct Config {
    pub stage: Stage,
    pub database_url: String,
    pub api_addr: SocketAddr,
    pub ap_addr: SocketAddr,
    pub smp_addr: Option<SocketAddr>,
    pub ops_addr: SocketAddr,
    /// Key ring for encryption at rest: (id, 32-byte key); the first one encrypts.
    pub archive_keys: Vec<(String, [u8; 32])>,
    pub api_key_pepper: Vec<u8>,
    pub retention_years: u32,
    pub max_document_bytes: usize,
    pub rate_limit_per_minute: u32,

    pub ap_cert_pem: String,
    /// Only services that sign or decrypt AS4 messages load it ([`Service::needs_ap_key`]).
    pub ap_key_pem: Option<String>,
    /// While that pair is being renewed: another certificate and its key, for what is encrypted to it. Only services that
    /// receive AS4 messages load it.
    pub ap_second_pem: Option<(String, String)>,
    pub ap_public_url: String,
    /// Where the operators of other access points reach ours, as our SMP publishes it ([`Config::ap_contact`]).
    pub ap_contact_url: Option<String>,
    pub ap_trust_roots_pem: Option<String>,
    pub smp_trust_roots_pem: Option<String>,
    pub revocation_check: bool,
    pub directory: Directory,
    pub dns_servers: Vec<SocketAddr>,
    pub message_domain: String,

    /// Without trust roots in the test stage: accept any certificate (PEPPOL_TRUST_ANY=true, never production).
    pub trust_any: bool,

    pub smp_public_url: Option<String>,
    pub smp_cert_pem: Option<String>,
    pub smp_key_pem: Option<String>,
    pub sml_api_url: Option<String>,
    pub sml_test_ca_pem: Option<String>,
    pub sml_smp_id: Option<String>,
    /// The indexer of the Peppol Directory; None: nobody is announced there (`directory`).
    pub directory_api_url: Option<String>,
    /// The SMP of the Oman Tax Authority, which publishes the participants of `pint-om`.
    pub om_smp_api_url: Option<String>,

    /// The corner 5 of each country's tax authority ([`corner5::Authority::setting`]): its Peppol participant, scheme
    /// 0242.
    pub c5: BTreeMap<&'static str, String>,
    /// `FTA_REPORTING`: documents are reported to the tax authorities at all.
    pub fta_reporting: bool,
    /// Enqueue automatic Withdraw TDD (`TDT-006=W`, `report_withdraw`) when C3 rejects an outbound document
    /// after TDD submission (default `true`). Set `false` while rolling from a pre-PASR (`0026`) release
    /// until every `asp-worker` replica runs the new binary.
    pub enable_tdd_withdraw: bool,
    /// MoF/PINT AE "report only" buyer endpoints: no Peppol delivery, TDD only.
    pub report_only_endpoints: Vec<String>,

    pub peppol_reporting_receiver: String,
    pub mls_type: String,
    pub validator_url: Option<String>,
    /// The specifications exchanged (`PEPPOL_SPECIFICATIONS`).
    pub specifications: Vec<&'static Spec>,
    /// The operator's country (`COUNTRY`): the preset of other settings, and the sender's country of our MLS and Peppol
    /// Reporting.
    pub country: String,
    /// IRAS, Singapore's tax authority (`IRAS_REPORTING`), for the participants with a `tax_id`.
    pub iras: Option<crate::iras::Connection>,
    /// MyInvois of Malaysia's tax authority (`MYINVOIS_CLIENT_ID`), for the participants with a `tax_id`.
    pub myinvois: Option<crate::myinvois::Connection>,
    /// Outbound calls may reach private and loopback addresses (test stage only: ALLOW_PRIVATE_NETWORK=true).
    pub allow_private_network: bool,
    pub http_timeout: Duration,
    /// Per listener: requests handled at once (more are answered 503) and the time one may take.
    pub max_concurrent_requests: usize,
    pub request_timeout: Duration,
    /// Delete documents past their retention date (and old delivery records).
    pub purge_expired: bool,
    /// Accepted PINT AE versions (`pint::VERSIONS`; default all: the current and the previous one).
    pub pint_versions: Vec<&'static str>,
    /// Access points outside Peppol (`EDELIVERY_PARTNERS_PATH`); empty: none, and no path for them.
    pub edelivery: Vec<std::sync::Arc<crate::edelivery::Partner>>,
    pub cluster: Cluster,
    /// Who runs the operator's commands (`OPERATOR`), where `--by` does not say it (`cli::actor`).
    pub operator: Option<String>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("stage", &self.stage)
            .field("api_addr", &self.api_addr)
            .field("ap_addr", &self.ap_addr)
            .field("smp_addr", &self.smp_addr)
            .field("ops_addr", &self.ops_addr)
            .field("archive_keys", &self.archive_keys.iter().map(|(id, _)| id).collect::<Vec<_>>())
            .field("ap_public_url", &self.ap_public_url)
            .field("ap_contact_url", &self.ap_contact_url)
            .field("directory", &self.directory)
            .field("c5", &self.c5)
            .field("fta_reporting", &self.fta_reporting)
            .field("specifications", &self.specifications.iter().map(|s| s.name).collect::<Vec<_>>())
            .field("iras", &self.iras.as_ref().map(|c| &c.api))
            .field("myinvois", &self.myinvois.as_ref().map(|c| &c.api))
            .field("enable_tdd_withdraw", &self.enable_tdd_withdraw)
            .field("cluster", &self.cluster)
            .finish_non_exhaustive()
    }
}

impl Config {
    pub fn from_env() -> Result<Config, ConfigError> {
        Self::from_env_for(Service::All)
    }

    pub fn from_env_for(service: Service) -> Result<Config, ConfigError> {
        Self::from_lookup_for(&|name| std::env::var(name).ok(), service)
    }

    pub fn from_lookup(source: Source<'_>) -> Result<Config, ConfigError> {
        Self::from_lookup_for(source, Service::All)
    }

    pub fn from_lookup_for(source: Source<'_>, service: Service) -> Result<Config, ConfigError> {
        let env = Env(source);
        let (var, required) = (|n: &str| env.var(n), |n: &str| env.required(n));
        // No default: a forgotten variable must not mean "test stage, trust everyone".
        let stage = match required("PEPPOL_STAGE")?.as_str() {
            "production" => Stage::Production,
            "test" => Stage::Test,
            _ => {
                return Err(ConfigError("PEPPOL_STAGE must be test or production".into()));
            }
        };
        let flag = |name: &str| -> Result<bool, ConfigError> {
            match var(name).as_deref() {
                None | Some("false") => Ok(false),
                Some("true") if stage == Stage::Test => Ok(true),
                Some("true") => {
                    Err(ConfigError(format!("{name}=true is a test-stage setting; not allowed in production")))
                }
                Some(_) => Err(ConfigError(format!("{name} must be true or false"))),
            }
        };
        // Each service reads only the secrets it uses (docs/DEPLOYMENT.md lists them per service).
        let mut archive_keys: Vec<(String, [u8; 32])> = Vec::new();
        let keys = if service.seals() { required("ARCHIVE_KEYS")? } else { String::new() };
        for entry in keys.split(',').filter(|_| service.seals()) {
            let (id, key) =
                entry.split_once(':').ok_or_else(|| ConfigError("ARCHIVE_KEYS entries are id:base64key".into()))?;
            let id = id.trim().to_string();
            // The id is stored in one length byte in front of every sealed value.
            if id.is_empty() || id.len() > 255 || archive_keys.iter().any(|(k, _)| *k == id) {
                return Err(ConfigError("ARCHIVE_KEYS ids must be 1 to 255 bytes and unique".into()));
            }
            let key: [u8; 32] = b64_key("ARCHIVE_KEYS", key)?
                .try_into()
                .map_err(|_| ConfigError("ARCHIVE_KEYS keys must be 32 bytes".into()))?;
            archive_keys.push((id, key));
        }
        let pepper = if service.checks_api_keys() {
            b64_key("API_KEY_PEPPER", &required("API_KEY_PEPPER")?)?
        } else {
            Vec::new()
        };
        if service.checks_api_keys() && pepper.len() < 32 {
            return Err(ConfigError("API_KEY_PEPPER must be at least 32 random bytes".into()));
        }
        let directory = match var("PEPPOL_DIRECTORY") {
            Some(d) if d.starts_with("static:") => {
                if stage == Stage::Production {
                    return Err(ConfigError("a static Peppol directory is not allowed in production".into()));
                }
                Directory::Static { path: d["static:".len()..].to_string() }
            }
            Some(d) if d != "sml" => {
                return Err(ConfigError("PEPPOL_DIRECTORY is sml (or unset) or static:<path>".into()));
            }
            _ => Directory::Sml {
                zone: var("PEPPOL_SML_ZONE").unwrap_or_else(|| {
                    match stage {
                        Stage::Test => "participant.sml.test.tech.peppol.org",
                        Stage::Production => "participant.sml.prod.tech.peppol.org",
                    }
                    .into()
                }),
            },
        };
        let ap_public_url = required("AP_PUBLIC_URL")?;
        // The URL's host as written: an IPv6 address keeps its brackets (a domain literal in a MessageId).
        let message_domain = var("AP_MESSAGE_DOMAIN").unwrap_or_else(|| {
            url::Url::parse(&ap_public_url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| "localhost".into())
        });
        let dns_servers = var("PEPPOL_DNS_SERVERS")
            .map(|v| {
                v.split(',')
                    .map(|s| {
                        s.trim().parse::<SocketAddr>().map_err(|_| ConfigError("PEPPOL_DNS_SERVERS are ip:port".into()))
                    })
                    .collect()
            })
            .transpose()?
            .unwrap_or_default();
        let country = var("COUNTRY").unwrap_or_else(|| "AE".into());
        if !crate::pint::codes::iso_country(&country) {
            return Err(ConfigError("COUNTRY is an ISO 3166-1 alpha-2 code, in upper case".into()));
        }
        let preset = crate::country::of(&country);
        let specifications = match (var("PEPPOL_SPECIFICATIONS"), preset) {
            (Some(names), _) => crate::spec::parse_list(names.split(',').map(str::trim)),
            (None, Some(c)) => crate::spec::parse_list(c.specifications.iter().copied()),
            (None, None) => {
                Err(format!("COUNTRY={country} has no preset (`fiscenvo-asp country` lists them): required"))
            }
        }
        .map_err(|e| ConfigError(format!("PEPPOL_SPECIFICATIONS: {e}")))?;
        let uae = specifications.contains(&&PINT_AE);
        let mut c5 = BTreeMap::new();
        for a in &corner5::AUTHORITIES {
            let Some(p) = var(a.setting) else { continue };
            if p.strip_prefix("0242:").is_none_or(str::is_empty) {
                return Err(ConfigError(format!("{} must be 0242:<SPID>", a.setting)));
            }
            c5.insert(a.country, p);
        }
        let authorities: Vec<_> = active(&specifications, &country, &c5).collect();
        let validator_url = var("VALIDATOR_URL");
        let fta_reporting = env.switch("FTA_REPORTING", !authorities.is_empty())?;
        if stage == Stage::Production && !authorities.is_empty() {
            if !fta_reporting {
                return Err(ConfigError("FTA_REPORTING=off is a test-stage setting; not allowed in production".into()));
            }
            if let Some(a) = authorities.iter().find(|a| !c5.contains_key(a.country)) {
                return Err(ConfigError(format!("{} is required in production", a.setting)));
            }
        }
        let myinvois = myinvois(&env, stage, service)?;
        if myinvois.is_some() && !specifications.iter().any(|s| s.name == "pint-my") {
            return Err(ConfigError("MYINVOIS_CLIENT_ID needs pint-my in PEPPOL_SPECIFICATIONS".into()));
        }
        let iras = iras(&env, stage, service)?;
        let om_smp_api_url =
            om_smp_api_url(&env, stage)?.filter(|_| specifications.iter().any(|s| s.name == "pint-om"));
        if iras.is_some() && !specifications.iter().any(|s| s.name == "pint-sg") {
            return Err(ConfigError("IRAS_REPORTING needs pint-sg in PEPPOL_SPECIFICATIONS".into()));
        }
        let mls_type = var("MLS_TYPE").unwrap_or_else(|| preset.map_or("ALWAYS_SEND", |c| c.mls_type).into());
        if !matches!(mls_type.as_str(), "ALWAYS_SEND" | "FAILURE_ONLY") {
            return Err(ConfigError("MLS_TYPE must be ALWAYS_SEND or FAILURE_ONLY".into()));
        }
        // The UAE and Oman ask for every answer; Slovakia only for those to its reports, which always do.
        if stage == Stage::Production
            && mls_type != "ALWAYS_SEND"
            && let Some(a) = authorities.iter().find(|a| a.country != "SK")
        {
            return Err(ConfigError(format!(
                "MLS_TYPE=FAILURE_ONLY is a test-stage setting; production in {} requires MLS_TYPE=ALWAYS_SEND",
                a.country
            )));
        }
        let cfg = Config {
            stage,
            database_url: required("DATABASE_URL")?,
            api_addr: env.parsed("API_ADDR", "0.0.0.0:8080".parse().unwrap())?,
            ap_addr: env.parsed("AP_ADDR", "0.0.0.0:8081".parse().unwrap())?,
            smp_addr: var("SMP_ADDR")
                .map(|v| v.parse().map_err(|_| ConfigError("SMP_ADDR is ip:port".into())))
                .transpose()?,
            ops_addr: ops_addr(source)?,
            archive_keys,
            api_key_pepper: pepper,
            retention_years: env.parsed("RETENTION_YEARS", 7)?,
            max_document_bytes: env.parsed("MAX_DOCUMENT_BYTES", 20 * 1024 * 1024)?,
            rate_limit_per_minute: env.parsed("RATE_LIMIT_PER_MINUTE", 600)?,
            ap_cert_pem: env
                .file("PEPPOL_AP_CERT_PATH")?
                .ok_or_else(|| ConfigError("PEPPOL_AP_CERT_PATH is required".into()))?,
            ap_key_pem: match service.needs_ap_key() {
                true => Some(
                    env.secret_file("PEPPOL_AP_KEY_PATH", stage)?
                        .ok_or_else(|| ConfigError("PEPPOL_AP_KEY_PATH is required".into()))?,
                ),
                false => None,
            },
            ap_second_pem: if matches!(service, Service::All | Service::Ap) {
                match (env.file("PEPPOL_AP_SECOND_CERT_PATH")?, env.secret_file("PEPPOL_AP_SECOND_KEY_PATH", stage)?) {
                    (Some(cert), Some(key)) => Some((cert, key)),
                    (None, None) => None,
                    _ => {
                        return Err(ConfigError(
                            "PEPPOL_AP_SECOND_CERT_PATH and PEPPOL_AP_SECOND_KEY_PATH go together".into(),
                        ));
                    }
                }
            } else {
                None
            },
            ap_public_url,
            ap_contact_url: var("AP_CONTACT_URL"),
            ap_trust_roots_pem: env.file("PEPPOL_AP_TRUST_ROOTS_PATH")?,
            smp_trust_roots_pem: env.file("PEPPOL_SMP_TRUST_ROOTS_PATH")?,
            revocation_check: env.switch("PEPPOL_REVOCATION_CHECK", true)?,
            trust_any: flag("PEPPOL_TRUST_ANY")?,
            directory,
            dns_servers,
            message_domain,
            smp_public_url: var("SMP_PUBLIC_URL"),
            // Only with its key: a service that does not sign as the SMP is not given the file.
            smp_cert_pem: if service.needs_smp_key() { env.file("SMP_CERT_PATH")? } else { None },
            smp_key_pem: if service.needs_smp_key() { env.secret_file("SMP_KEY_PATH", stage)? } else { None },
            sml_test_ca_pem: match stage {
                Stage::Test => env.file("SML_TEST_CA_PATH")?,
                Stage::Production if var("SML_TEST_CA_PATH").is_some() => {
                    return Err(ConfigError("SML_TEST_CA_PATH is a test-stage setting".into()));
                }
                Stage::Production => None,
            },
            sml_api_url: var("SML_API_URL").or_else(|| {
                Some(
                    match stage {
                        Stage::Test => "https://api.sml.test.tech.peppol.org/edelivery-sml",
                        Stage::Production => "https://api.sml.prod.tech.peppol.org/edelivery-sml",
                    }
                    .into(),
                )
            }),
            sml_smp_id: var("SML_SMP_ID"),
            directory_api_url: directory_api_url(&env, stage)?,
            om_smp_api_url,
            c5,
            fta_reporting,
            enable_tdd_withdraw: env.switch("ENABLE_TDD_WITHDRAW", true)?,
            report_only_endpoints: match (source)("REPORT_ONLY_ENDPOINTS") {
                Some(raw) if raw.trim().is_empty() || raw.trim().eq_ignore_ascii_case("none") => Vec::new(),
                Some(raw) => raw.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
                None => authorities.iter().flat_map(|a| a.report_only).map(|p| p.to_string()).collect(),
            },
            peppol_reporting_receiver: var("PEPPOL_REPORTING_RECEIVER").unwrap_or_else(|| "9925:be0848934496".into()),
            mls_type,
            validator_url,
            specifications,
            country,
            iras,
            myinvois,
            allow_private_network: flag("ALLOW_PRIVATE_NETWORK")?,
            http_timeout: secs(&env, "HTTP_TIMEOUT_SECS", 60)?,
            max_concurrent_requests: env.parsed("MAX_CONCURRENT_REQUESTS", 64)?,
            request_timeout: secs(&env, "REQUEST_TIMEOUT_SECS", 120)?,
            purge_expired: env.switch("PURGE_EXPIRED", false)?,
            pint_versions: match var("PINT_AE_VERSIONS") {
                Some(v) => crate::pint::parse_versions(&v).map_err(ConfigError)?,
                None => crate::pint::VERSIONS.to_vec(),
            },
            // The SMP exchanges nothing.
            edelivery: match var("EDELIVERY_PARTNERS_PATH").filter(|_| service != Service::Smp) {
                Some(path) => crate::edelivery::load(&path, stage, service)
                    .map_err(|e| ConfigError(format!("EDELIVERY_PARTNERS_PATH: {e}")))?,
                None => Vec::new(),
            },
            cluster: cluster(&env, stage, service, flag("PEPPOL_REVOCATION_SOFT_FAIL")?)?,
            operator: var("OPERATOR")
                .map(|name| crate::partner::text(&name, "OPERATOR", 300).map_err(|e| ConfigError(e.message)))
                .transpose()?,
        };
        if let Some(url) = &cfg.validator_url {
            crate::net::check_target(url, true).map_err(|e| ConfigError(format!("VALIDATOR_URL: {e}")))?;
        }
        // The SMP answers with our participants' signed metadata: it needs its address, certificate and key.
        if service == Service::Smp
            && (cfg.smp_public_url.is_none() || cfg.smp_cert_pem.is_none() || cfg.smp_key_pem.is_none())
        {
            return Err(ConfigError("the SMP service needs SMP_PUBLIC_URL, SMP_CERT_PATH and SMP_KEY_PATH".into()));
        }
        if let Some(url) = &cfg.sml_api_url {
            crate::sml::check_base(url, cfg.allow_private_network).map_err(ConfigError)?;
        }
        // Retention is date arithmetic and PostgreSQL integers: a value past the year 9999 or i32 is a mistake.
        if !(if uae { 7 } else { 1 }..=100).contains(&cfg.retention_years) {
            return Err(ConfigError(
                "RETENTION_YEARS must be at least 1, with pint-ae 7 (UAE PASR transaction log and archive retention), and at most 100"
                    .into(),
            ));
        }
        public_url("AP_PUBLIC_URL", &cfg.ap_public_url, stage)?;
        if let Some(url) = &cfg.ap_contact_url
            && !url::Url::parse(url).is_ok_and(|u| ["https", "http", "mailto"].contains(&u.scheme()))
        {
            return Err(ConfigError("AP_CONTACT_URL is a page (https://…) or an address (mailto:…)".into()));
        }
        if let Some(url) = &cfg.smp_public_url {
            public_url("SMP_PUBLIC_URL", url, stage)?;
        }
        if cfg.max_document_bytes < 64 * 1024 || cfg.max_document_bytes > 100 * 1024 * 1024 {
            return Err(ConfigError("MAX_DOCUMENT_BYTES must be between 64 KiB and 100 MiB".into()));
        }
        // `migrate` says it for asp-api and asp-ap: it runs while those of the old release still serve.
        if (service.takes_bodies() || service == Service::Migrate)
            && cfg.cluster.max_body_bytes_in_flight < cfg.documents_in_hand()
        {
            return Err(ConfigError(
                "MAX_BODY_BYTES_IN_FLIGHT must hold the largest AS4 message: at least 2 x MAX_DOCUMENT_BYTES + 1 MiB \
                 (asp-api and asp-ap do not start with less; `migrate` wants the values that they have)"
                    .into(),
            ));
        }
        if cfg.http_timeout.is_zero() || cfg.request_timeout.is_zero() || cfg.max_concurrent_requests == 0 {
            return Err(ConfigError(
                "HTTP_TIMEOUT_SECS, REQUEST_TIMEOUT_SECS and MAX_CONCURRENT_REQUESTS must be above 0".into(),
            ));
        }
        if cfg.max_concurrent_requests > MAX_PERMITS {
            return Err(ConfigError(format!("MAX_CONCURRENT_REQUESTS is at most {MAX_PERMITS}")));
        }
        if cfg.rate_limit_per_minute == 0 {
            return Err(ConfigError("RATE_LIMIT_PER_MINUTE must be above 0".into()));
        }
        if cfg.stage == Stage::Test && cfg.ap_trust_roots_pem.is_none() && !cfg.trust_any {
            return Err(ConfigError(
                "PEPPOL_AP_TRUST_ROOTS_PATH is not set: set it, or PEPPOL_TRUST_ANY=true to accept any access point \
                 certificate (test stage only)"
                    .into(),
            ));
        }
        if cfg.stage == Stage::Production {
            if cfg.ap_trust_roots_pem.is_none() || cfg.smp_trust_roots_pem.is_none() {
                return Err(ConfigError(
                    "PEPPOL_AP_TRUST_ROOTS_PATH and PEPPOL_SMP_TRUST_ROOTS_PATH are required in production".into(),
                ));
            }
            if !cfg.revocation_check {
                return Err(ConfigError("revocation checking cannot be turned off in production".into()));
            }
            // Without them no participant reaches the SML; those of a country with an SMP of its own need them not.
            if service.runs_jobs()
                && (cfg.specifications.iter().any(|s| s.is_uae())
                    || !preset.is_some_and(|c| c.schemes.iter().any(|s| crate::national_smp::publishes(s))))
                && (cfg.sml_smp_id.is_none() || cfg.smp_cert_pem.is_none() || cfg.smp_key_pem.is_none())
            {
                return Err(ConfigError(
                    "SML_SMP_ID, SMP_CERT_PATH and SMP_KEY_PATH are required in production (SML registration)".into(),
                ));
            }
        }
        Ok(cfg)
    }
}

impl Config {
    /// The authority this service reports a participant's documents to (unless `fta_reporting` is off).
    pub fn authority(&self, participant: &str) -> Option<&'static Authority> {
        corner5::of(participant).filter(|a| self.reports_to(a))
    }

    /// Without a setting our AS4 address: the element is mandatory.
    pub fn ap_contact(&self) -> &str {
        self.ap_contact_url.as_deref().unwrap_or(&self.ap_public_url)
    }

    /// Whether it has anybody's documents to report.
    pub fn reports(&self) -> bool {
        corner5::AUTHORITIES.iter().any(|a| self.reports_to(a))
    }

    /// Bytes of large documents that a service has in hand at once (`AppState::room`): with one of the largest there is always
    /// room for another, also in a worker, which may have been given only the larger MAX_DOCUMENT_BYTES.
    pub fn documents_in_hand(&self) -> usize {
        self.cluster.max_body_bytes_in_flight.max(2 * self.max_document_bytes + 1024 * 1024)
    }

    /// Which settings of `service` are below what Peppol asks of a provider (Peppol Service Level Requirements 1.0.1, 1 and 2);
    /// production says so at its start.
    pub fn below_peppol(&self, service: Service) -> Vec<String> {
        let access_point = matches!(service, Service::All | Service::Ap);
        let idle = self.cluster.header_read_timeout.as_secs();
        let patience = "seconds that a connection is kept without activity";
        [
            (
                service.takes_bodies(),
                "MAX_DOCUMENT_BYTES",
                self.max_document_bytes as u64,
                100_000_000,
                "documents of 100 MB",
            ),
            (access_point, "HEADER_READ_TIMEOUT_SECS", idle, 120, patience),
            (access_point, "REQUEST_TIMEOUT_SECS", self.request_timeout.as_secs(), 120, patience),
            (service == Service::Smp, "HEADER_READ_TIMEOUT_SECS", idle, 20, patience),
            (service.runs_jobs(), "HTTP_TIMEOUT_SECS", self.http_timeout.as_secs(), 120, patience),
        ]
        .into_iter()
        .filter(|(here, _, set, asked, _)| *here && set < asked)
        .map(|(_, name, set, asked, what)| format!("{name}={set} is less than Peppol asks for: {asked}, {what}"))
        .collect()
    }

    /// Whether it has this authority's documents to report.
    pub fn reports_to(&self, a: &Authority) -> bool {
        active(&self.specifications, &self.country, &self.c5).any(|b| b == a)
    }
}

/// The authorities this service has something to report to: those with a specification of their own when it is
/// exchanged, Slovakia (which has none) when it is the operator's country or its corner 5 is set.
fn active<'a>(
    specifications: &'a [&'static Spec],
    country: &'a str,
    c5: &'a BTreeMap<&'static str, String>,
) -> impl Iterator<Item = &'static Authority> + 'a {
    corner5::AUTHORITIES.iter().filter(move |a| match a.specification {
        Some(name) => specifications.iter().any(|s| s.name == name),
        None => country == a.country || c5.contains_key(a.country),
    })
}

/// The most of anything a semaphore counts (connections, requests, jobs, and bytes, of which there is one more: [`crate::limit`]).
const MAX_PERMITS: usize = tokio::sync::Semaphore::MAX_PERMITS - 1;

/// A duration setting in seconds, at most a year: a longer one is a mistake, and overflows the clock arithmetic.
fn secs(env: &Env<'_>, name: &str, default: u64) -> Result<Duration, ConfigError> {
    let s: u64 = env.parsed(name, default)?;
    if s > 366 * 24 * 3600 {
        return Err(ConfigError(format!("{name} is at most 31622400 (a year)")));
    }
    Ok(Duration::from_secs(s))
}

/// A URL we publish or send to: http(s) with a host, without credentials, query or fragment (they would be
/// published or logged); https in production when `https` says so.
pub(crate) fn checked_url(name: &str, url: &str, https: bool) -> Result<(), ConfigError> {
    let u = reqwest::Url::parse(url).map_err(|_| ConfigError(format!("{name} is not a URL")))?;
    if !matches!(u.scheme(), "http" | "https")
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
    {
        return Err(ConfigError(format!(
            "{name} is an http(s) URL with a host, without credentials, query or fragment"
        )));
    }
    if https && u.scheme() != "https" {
        return Err(ConfigError(format!("{name} must be https in production")));
    }
    Ok(())
}

fn myinvois(env: &Env<'_>, stage: Stage, service: Service) -> Result<Option<crate::myinvois::Connection>, ConfigError> {
    let Some(client_id) = env.var("MYINVOIS_CLIENT_ID") else {
        let others = ["MYINVOIS_CLIENT_SECRET", "MYINVOIS_CERT_PATH", "MYINVOIS_KEY_PATH", "MYINVOIS_API_URL"];
        return match others.into_iter().find(|n| env.var(n).is_some()) {
            Some(name) => Err(ConfigError(format!("{name} needs MYINVOIS_CLIENT_ID"))),
            None => Ok(None),
        };
    };
    let (mut api, portal) = match stage {
        Stage::Test => ("https://preprod-api.myinvois.hasil.gov.my".into(), "https://preprod.myinvois.hasil.gov.my"),
        Stage::Production => ("https://api.myinvois.hasil.gov.my".into(), "https://myinvois.hasil.gov.my"),
    };
    if let Some(url) = env.var("MYINVOIS_API_URL") {
        if stage == Stage::Production {
            return Err(ConfigError("MYINVOIS_API_URL is a test-stage setting".into()));
        }
        checked_url("MYINVOIS_API_URL", &url, false)?;
        api = url.trim_end_matches('/').to_string();
    }
    let mut connection = crate::myinvois::Connection {
        api,
        portal: portal.into(),
        client_id,
        client_secret: String::new(),
        signer: None,
    };
    if service.runs_jobs() {
        let needed = |name: &str| ConfigError(format!("{name} is required with MYINVOIS_CLIENT_ID"));
        connection.client_secret = env.required("MYINVOIS_CLIENT_SECRET")?;
        let cert = env.file("MYINVOIS_CERT_PATH")?.ok_or_else(|| needed("MYINVOIS_CERT_PATH"))?;
        let key = env.secret_file("MYINVOIS_KEY_PATH", stage)?.ok_or_else(|| needed("MYINVOIS_KEY_PATH"))?;
        let signer = peppol::cert::Credentials::from_pem(&cert, &key)
            .map_err(|e| ConfigError(format!("MYINVOIS_CERT_PATH, MYINVOIS_KEY_PATH: {e}")))?;
        connection.signer = Some(signer.into());
    }
    Ok(Some(connection))
}

fn directory_api_url(env: &Env<'_>, stage: Stage) -> Result<Option<String>, ConfigError> {
    let host = match stage {
        Stage::Test => "test-directory.peppol.eu",
        Stage::Production => "directory.peppol.eu",
    };
    let url = env.var("DIRECTORY_API_URL").unwrap_or_else(|| format!("https://{host}/indexer/1.0"));
    if url == "off" {
        return Ok(None);
    }
    checked_url("DIRECTORY_API_URL", &url, false)?;
    if !url.starts_with("https://") {
        return Err(ConfigError("DIRECTORY_API_URL is https (it knows us by our SMP certificate), or off".into()));
    }
    Ok(Some(url.trim_end_matches('/').to_string()))
}

/// Published by the OTA itself; against its test SMP only when asked for (as with the SML and `SML_SMP_ID`).
fn om_smp_api_url(env: &Env<'_>, stage: Stage) -> Result<Option<String>, ConfigError> {
    match (env.var("OM_SMP_API_URL"), stage) {
        (Some(_), Stage::Production) => Err(ConfigError("OM_SMP_API_URL is a test-stage setting".into())),
        (None, Stage::Production) => Ok(Some("https://smp-ext-api.taxoman.gov.om/v1/secure/smp/wrapper".into())),
        (None, Stage::Test) => Ok(None),
        (Some(url), Stage::Test) => {
            checked_url("OM_SMP_API_URL", &url, false)?;
            Ok(Some(url.trim_end_matches('/').to_string()))
        }
    }
}

fn iras(env: &Env<'_>, stage: Stage, service: Service) -> Result<Option<crate::iras::Connection>, ConfigError> {
    if !env.switch("IRAS_REPORTING", false)? {
        return match ["IRAS_API_KEY", "IRAS_API_URL"].into_iter().find(|n| env.var(n).is_some()) {
            Some(name) => Err(ConfigError(format!("{name} needs IRAS_REPORTING=on"))),
            None => Ok(None),
        };
    }
    let mut api = match stage {
        Stage::Test => "https://public.api.gov.sg/iras/sbx/gst/einvoicing".into(),
        Stage::Production => "https://public.api.gov.sg/iras/gst/einvoicing".into(),
    };
    if let Some(url) = env.var("IRAS_API_URL") {
        if stage == Stage::Production {
            return Err(ConfigError("IRAS_API_URL is a test-stage setting".into()));
        }
        checked_url("IRAS_API_URL", &url, false)?;
        api = url.trim_end_matches('/').to_string();
    }
    let key = if service.runs_jobs() { env.required("IRAS_API_KEY")? } else { String::new() };
    Ok(Some(crate::iras::Connection { api, key }))
}

fn public_url(name: &str, url: &str, stage: Stage) -> Result<(), ConfigError> {
    checked_url(name, url, stage == Stage::Production)
}

/// The settings for running replicas (docs/CONFIGURATION.md, "Scaling").
fn cluster(env: &Env<'_>, stage: Stage, service: Service, soft_fail: bool) -> Result<Cluster, ConfigError> {
    let d = Cluster::default();
    let on_off = |name: &str, default: bool| env.switch(name, default);
    let blob_store = match env.var("BLOB_STORE").as_deref() {
        None | Some("db") => BlobStore::Db,
        // The SMP never reads documents: no object store credentials.
        Some(_) if !service.stores() => BlobStore::Db,
        Some("s3") => {
            let endpoint = env.required("S3_ENDPOINT")?;
            if !(endpoint.starts_with("https://") || endpoint.starts_with("http://")) {
                return Err(ConfigError("S3_ENDPOINT is an http(s) URL".into()));
            }
            // Requests go to the host itself: a path, credentials or a query would be dropped or leak.
            match reqwest::Url::parse(&endpoint) {
                Ok(u)
                    if u.host_str().is_some()
                        && u.username().is_empty()
                        && u.password().is_none()
                        && u.query().is_none()
                        && u.fragment().is_none()
                        && u.path() == "/" => {}
                _ => {
                    return Err(ConfigError(
                        "S3_ENDPOINT is a scheme and host (and port) only, without a path, credentials or query".into(),
                    ));
                }
            }
            if stage == Stage::Production && !endpoint.starts_with("https://") {
                return Err(ConfigError("S3_ENDPOINT must be https in production".into()));
            }
            let bucket = env.required("S3_BUCKET")?;
            if bucket.len() < 3
                || bucket.len() > 63
                || !bucket.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
            {
                return Err(ConfigError("S3_BUCKET is not a valid bucket name".into()));
            }
            let prefix = env.var("S3_PREFIX").unwrap_or_default();
            if !prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_/.".contains(&b)) {
                return Err(ConfigError("S3_PREFIX may contain letters, digits, - _ / . only".into()));
            }
            // A URL normalises these away: the request would be signed for one path and sent to another.
            if prefix.starts_with('/') || prefix.contains("//") || prefix.split('/').any(|s| s == "." || s == "..") {
                return Err(ConfigError("S3_PREFIX must not start with /, nor contain //, . or .. segments".into()));
            }
            let region = env.var("S3_REGION").unwrap_or_else(|| "us-east-1".into());
            if region.is_empty() || !region.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
                return Err(ConfigError("S3_REGION is a region name like me-central-1".into()));
            }
            BlobStore::S3(S3Config {
                endpoint: endpoint.trim_end_matches('/').to_string(),
                region,
                bucket,
                access_key_id: env.required("S3_ACCESS_KEY_ID")?,
                secret_access_key: env.required("S3_SECRET_ACCESS_KEY")?,
                session_token: env.var("S3_SESSION_TOKEN"),
                path_style: on_off("S3_PATH_STYLE", true)?,
                prefix,
            })
        }
        Some(_) => return Err(ConfigError("BLOB_STORE must be db or s3".into())),
    };
    let revocation_methods = match env.var("PEPPOL_REVOCATION_METHODS") {
        None => d.revocation_methods.clone(),
        Some(v) => {
            let mut out = Vec::new();
            for m in v.split(',').map(str::trim) {
                let m = match m {
                    "ocsp" => RevocationMethod::Ocsp,
                    "crl" => RevocationMethod::Crl,
                    _ => {
                        return Err(ConfigError("PEPPOL_REVOCATION_METHODS is ocsp, crl, ocsp,crl or crl,ocsp".into()));
                    }
                };
                if out.contains(&m) {
                    return Err(ConfigError("PEPPOL_REVOCATION_METHODS lists a method twice".into()));
                }
                out.push(m);
            }
            out
        }
    };
    let (ocsp_nonce, ocsp_require_nonce) = match env.var("OCSP_NONCE").as_deref() {
        None | Some("on") => (true, false),
        Some("off") => (false, false),
        Some("required") => (true, true),
        Some(_) => return Err(ConfigError("OCSP_NONCE is on, off or required".into())),
    };
    let otlp_headers = match env.var("OTEL_EXPORTER_OTLP_HEADERS") {
        None => vec![],
        Some(v) => v
            .split(',')
            .map(|kv| {
                kv.split_once('=')
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                    .filter(|(k, _)| !k.is_empty())
                    .ok_or_else(|| ConfigError("OTEL_EXPORTER_OTLP_HEADERS is key=value,key=value".into()))
            })
            .collect::<Result<_, _>>()?,
    };
    let otlp_headers = Secret(otlp_headers);
    let fta_reporting_deadline =
        match (env.var("FTA_REPORTING_DEADLINE_MINUTES"), env.var("FTA_REPORTING_DEADLINE_HOURS")) {
            (Some(_), Some(_)) => {
                return Err(ConfigError(
                    "set either FTA_REPORTING_DEADLINE_MINUTES or FTA_REPORTING_DEADLINE_HOURS, not both".into(),
                ));
            }
            (Some(v), None) => {
                let mins: u64 =
                    v.parse().map_err(|_| ConfigError("FTA_REPORTING_DEADLINE_MINUTES has an invalid value".into()))?;
                if mins == 0 {
                    return Err(ConfigError("FTA_REPORTING_DEADLINE_MINUTES must be above 0".into()));
                }
                if mins > 366 * 24 * 60 {
                    return Err(ConfigError("FTA_REPORTING_DEADLINE_MINUTES is at most 527040 (a year)".into()));
                }
                Duration::from_secs(mins * 60)
            }
            (None, Some(v)) => {
                let hours: u64 =
                    v.parse().map_err(|_| ConfigError("FTA_REPORTING_DEADLINE_HOURS has an invalid value".into()))?;
                let secs = hours
                    .checked_mul(3600)
                    .ok_or_else(|| ConfigError("FTA_REPORTING_DEADLINE_HOURS is too large".into()))?;
                if hours == 0 {
                    return Err(ConfigError("FTA_REPORTING_DEADLINE_HOURS must be above 0".into()));
                }
                if hours > 366 * 24 {
                    return Err(ConfigError("FTA_REPORTING_DEADLINE_HOURS is at most 8784 (a year)".into()));
                }
                Duration::from_secs(secs)
            }
            (None, None) => d.fta_reporting_deadline,
        };
    let mls_deadline_minutes: u64 = env.parsed("MLS_DEADLINE_MINUTES", 10)?;
    if mls_deadline_minutes == 0 || mls_deadline_minutes > 366 * 24 * 60 {
        return Err(ConfigError("MLS_DEADLINE_MINUTES must be between 1 and 527040 (a year)".into()));
    }
    let mls_deadline = Duration::from_secs(mls_deadline_minutes * 60);
    let mls_grace = Duration::from_secs(env.parsed("MLS_GRACE_SECONDS", 300)?);
    if mls_grace.as_secs() > 3600 || mls_grace >= mls_deadline {
        return Err(ConfigError("MLS_GRACE_SECONDS must be at most 3600 and less than MLS_DEADLINE_MINUTES".into()));
    }
    let c = Cluster {
        db_max_connections: env.parsed("DATABASE_MAX_CONNECTIONS", d.db_max_connections)?,
        database_read_url: env.var("DATABASE_READ_URL").map(Secret),
        pgbouncer: on_off("DATABASE_PGBOUNCER", false)?,
        database_direct_url: env.var("DATABASE_DIRECT_URL").map(Secret),
        worker_concurrency: env.parsed("WORKER_CONCURRENCY", d.worker_concurrency)?,
        worker_batch: env.parsed("WORKER_BATCH", d.worker_batch)?,
        worker_poll: Duration::from_millis(env.parsed("WORKER_POLL_MS", 500)?),
        job_lease: secs(env, "JOB_LEASE_SECS", 60)?,
        leader_lease: secs(env, "LEADER_LEASE_SECS", 30)?,
        shutdown_delay: secs(env, "SHUTDOWN_DELAY_SECS", 5)?,
        shutdown_drain: secs(env, "SHUTDOWN_DRAIN_SECS", 60)?,
        blob_store,
        smp_lookup_cache: secs(env, "SMP_LOOKUP_CACHE_SECS", 600)?,
        cache_local_entries: env.parsed("CACHE_LOCAL_ENTRIES", d.cache_local_entries)?,
        client_max_concurrent: env.parsed("CLIENT_MAX_CONCURRENT", d.client_max_concurrent)?,
        peer_max_concurrent: env.parsed("PEER_MAX_CONCURRENT", d.peer_max_concurrent)?,
        peer_send_max_concurrent: env.parsed("PEER_SEND_MAX_CONCURRENT", d.peer_send_max_concurrent)?,
        revocation_methods,
        revocation_soft_fail: soft_fail,
        ocsp_nonce,
        ocsp_require_nonce,
        ocsp_max_age: secs(env, "OCSP_MAX_AGE_SECS", 7 * 24 * 3600)?,
        ocsp_timeout: secs(env, "OCSP_TIMEOUT_SECS", 10)?,
        otlp_endpoint: env.var("OTEL_EXPORTER_OTLP_ENDPOINT").map(|e| e.trim_end_matches('/').to_string()),
        otlp_headers,
        service_name: env.var("OTEL_SERVICE_NAME"),
        operational_retention_days: env.parsed("RETENTION_OPERATIONAL_DAYS", d.operational_retention_days)?,
        header_read_timeout: secs(env, "HEADER_READ_TIMEOUT_SECS", 10)?,
        max_connections: env.parsed("MAX_CONNECTIONS", d.max_connections)?,
        max_connections_per_ip: env.parsed("MAX_CONNECTIONS_PER_IP", d.max_connections_per_ip)?,
        body_min_rate: env.parsed("BODY_MIN_RATE", d.body_min_rate)?,
        max_body_bytes_in_flight: env.parsed("MAX_BODY_BYTES_IN_FLIGHT", d.max_body_bytes_in_flight)?,
        c5_confirmation: match env.var("FTA_C5_CONFIRMATION").as_deref() {
            None | Some("mls") => C5Confirmation::Mls,
            Some("receipt") if stage == Stage::Production => {
                return Err(ConfigError(
                    "FTA_C5_CONFIRMATION=receipt is a test-stage setting; production requires FTA_C5_CONFIRMATION=mls"
                        .into(),
                ));
            }
            Some("receipt") => C5Confirmation::Receipt,
            Some(_) => return Err(ConfigError("FTA_C5_CONFIRMATION is mls or receipt".into())),
        },
        fta_reporting_deadline,
        mls_grace,
        mls_deadline,
        transmission_deadline_days: env.parsed("TRANSMISSION_DEADLINE_BUSINESS_DAYS", 14)?,
        business_holidays: crate::deadlines::parse_holidays(&env.var("BUSINESS_HOLIDAYS").unwrap_or_default())
            .map_err(ConfigError)?,
        partner_rate_limit_per_minute: env.parsed("PARTNER_RATE_LIMIT_PER_MINUTE", d.partner_rate_limit_per_minute)?,
        sandbox_rate_limit_per_minute: env.parsed("SANDBOX_RATE_LIMIT_PER_MINUTE", d.sandbox_rate_limit_per_minute)?,
        sandbox_daily_documents: env.parsed("SANDBOX_DAILY_DOCUMENTS", d.sandbox_daily_documents)?,
        sandbox_retention_days: env.parsed("SANDBOX_RETENTION_DAYS", d.sandbox_retention_days)?,
        sandbox_step: secs(env, "SANDBOX_STEP_SECS", 2)?,
    };
    if c.partner_rate_limit_per_minute == 0 || c.sandbox_rate_limit_per_minute == 0 || c.sandbox_daily_documents == 0 {
        return Err(ConfigError(
            "PARTNER_RATE_LIMIT_PER_MINUTE, SANDBOX_RATE_LIMIT_PER_MINUTE and SANDBOX_DAILY_DOCUMENTS must be above 0"
                .into(),
        ));
    }
    if !(1..=366).contains(&c.sandbox_retention_days) || c.sandbox_step.as_secs() > 3600 {
        return Err(ConfigError("SANDBOX_RETENTION_DAYS is 1 to 366, SANDBOX_STEP_SECS at most 3600".into()));
    }
    if c.transmission_deadline_days == 0 {
        return Err(ConfigError("TRANSMISSION_DEADLINE_BUSINESS_DAYS must be above 0".into()));
    }
    if c.transmission_deadline_days > 366 {
        return Err(ConfigError("TRANSMISSION_DEADLINE_BUSINESS_DAYS is at most 366 (a year)".into()));
    }
    if c.header_read_timeout.is_zero() || c.max_connections == 0 || c.max_connections_per_ip == 0 {
        return Err(ConfigError(
            "HEADER_READ_TIMEOUT_SECS, MAX_CONNECTIONS and MAX_CONNECTIONS_PER_IP must be above 0".into(),
        ));
    }
    if c.operational_retention_days < crate::partitions::JOB_HISTORY_AFTER_DAYS as u32 {
        return Err(ConfigError("RETENTION_OPERATIONAL_DAYS must be at least 7".into()));
    }
    // Days as a PostgreSQL integer: a larger value would wrap negative and drop every partition at once.
    if c.operational_retention_days > 36_500 {
        return Err(ConfigError("RETENTION_OPERATIONAL_DAYS is at most 36500".into()));
    }
    if [c.max_connections, c.max_body_bytes_in_flight, c.worker_concurrency].iter().any(|&n| n > MAX_PERMITS) {
        return Err(ConfigError(format!(
            "MAX_CONNECTIONS, MAX_BODY_BYTES_IN_FLIGHT and WORKER_CONCURRENCY are at most {MAX_PERMITS}"
        )));
    }
    if c.job_lease.as_secs() > 86_400 || c.leader_lease.as_secs() > 86_400 || c.worker_poll.as_millis() > 60_000 {
        return Err(ConfigError(
            "JOB_LEASE_SECS and LEADER_LEASE_SECS are at most 86400 (a day), WORKER_POLL_MS at most 60000".into(),
        ));
    }
    if c.db_max_connections == 0
        || c.worker_concurrency == 0
        || c.worker_batch <= 0
        || c.worker_poll.is_zero()
        || c.job_lease.as_secs() < 3
        || c.leader_lease.as_secs() < 3
        || c.client_max_concurrent == 0
        || c.peer_max_concurrent == 0
        || c.peer_send_max_concurrent == 0
        // Stored as PostgreSQL integers (quota slots).
        || [c.client_max_concurrent, c.peer_max_concurrent, c.peer_send_max_concurrent].iter().any(|&n| n > i32::MAX as u32)
        || c.cache_local_entries == 0
        || c.ocsp_timeout.is_zero()
    {
        return Err(ConfigError(
            "DATABASE_MAX_CONNECTIONS, WORKER_*, *_MAX_CONCURRENT, CACHE_LOCAL_ENTRIES and OCSP_TIMEOUT_SECS must be \
             above 0 (*_MAX_CONCURRENT at most 2147483647); JOB_LEASE_SECS and LEADER_LEASE_SECS at least 3"
                .into(),
        ));
    }
    // Credentials go in OTEL_EXPORTER_OTLP_HEADERS (kept secret), never in the URL (logged with the configuration).
    if let Some(u) = &c.otlp_endpoint {
        checked_url("OTEL_EXPORTER_OTLP_ENDPOINT", u, false)?;
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// A complete production configuration with readable certificate files.
    fn base() -> HashMap<&'static str, String> {
        let dir = std::env::temp_dir().join(format!("asp-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = peppol::testpki::self_signed("POP000001");
        let write = |name: &str, body: &str| {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
            p.to_string_lossy().into_owned()
        };
        let k = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        HashMap::from([
            ("PEPPOL_STAGE", "production".into()),
            ("DATABASE_URL", "postgres://u:p@db/asp".into()),
            ("ARCHIVE_KEYS", format!("k1:{k}")),
            ("API_KEY_PEPPER", k.into()),
            ("AP_PUBLIC_URL", "https://ap.example.ae/as4".into()),
            ("PEPPOL_AP_CERT_PATH", write("ap.pem", &cert)),
            ("PEPPOL_AP_KEY_PATH", write("ap.key", &key)),
            ("PEPPOL_AP_TRUST_ROOTS_PATH", write("ap-ca.pem", &cert)),
            ("PEPPOL_SMP_TRUST_ROOTS_PATH", write("smp-ca.pem", &cert)),
            ("FTA_C5_PARTICIPANT", "0242:000773".into()),
            ("SML_SMP_ID", "FISCENVO-SMP".into()),
            ("SMP_PUBLIC_URL", "https://smp.example.ae".into()),
            ("SMP_CERT_PATH", write("smp.pem", &cert)),
            ("SMP_KEY_PATH", write("smp.key", &key)),
        ])
    }

    fn load(m: &HashMap<&'static str, String>) -> Result<Config, ConfigError> {
        Config::from_lookup(&|n| m.get(n).cloned())
    }

    fn refused(m: &HashMap<&'static str, String>, mentions: &str) {
        let e = load(m).err().unwrap_or_else(|| panic!("must refuse to start ({mentions})"));
        assert!(e.0.contains(mentions), "{e}");
    }

    #[test]
    fn production_names_the_settings_that_are_below_what_peppol_asks_for() {
        let mut m = base();
        m.insert("SMP_ADDR", "0.0.0.0:8082".into());
        let named = |m: &HashMap<&'static str, String>, s: Service| -> Vec<String> {
            let c = Config::from_lookup_for(&|n| m.get(n).cloned(), s).unwrap();
            c.below_peppol(s).iter().map(|w| w.split('=').next().unwrap().to_string()).collect()
        };
        assert_eq!(named(&m, Service::All), ["MAX_DOCUMENT_BYTES", "HEADER_READ_TIMEOUT_SECS", "HTTP_TIMEOUT_SECS"]);
        assert_eq!(named(&m, Service::Ap), ["MAX_DOCUMENT_BYTES", "HEADER_READ_TIMEOUT_SECS"]);
        assert_eq!(named(&m, Service::Api), ["MAX_DOCUMENT_BYTES"]);
        assert_eq!(named(&m, Service::Worker), ["HTTP_TIMEOUT_SECS"]);
        assert_eq!(named(&m, Service::Smp), ["HEADER_READ_TIMEOUT_SECS"]);
        // A little less is less.
        for (name, value) in [
            ("MAX_DOCUMENT_BYTES", "99999999"),
            ("MAX_BODY_BYTES_IN_FLIGHT", "268435456"),
            ("HEADER_READ_TIMEOUT_SECS", "119"),
            ("REQUEST_TIMEOUT_SECS", "119"),
            ("HTTP_TIMEOUT_SECS", "119"),
        ] {
            m.insert(name, value.into());
        }
        assert_eq!(named(&m, Service::All).len(), 4);
        for (name, value) in [
            ("MAX_DOCUMENT_BYTES", "100000000"),
            ("HEADER_READ_TIMEOUT_SECS", "120"),
            ("REQUEST_TIMEOUT_SECS", "120"),
            ("HTTP_TIMEOUT_SECS", "120"),
        ] {
            m.insert(name, value.into());
        }
        for s in [Service::All, Service::Api, Service::Ap, Service::Smp, Service::Worker, Service::Cli] {
            assert!(named(&m, s).is_empty(), "{s:?}");
        }
    }

    /// What production is started from: the manifests, and the Compose profile `prod`.
    #[test]
    fn the_deployment_files_meet_what_peppol_asks_for() {
        let read = |p: &str| std::fs::read_to_string(format!("{}/../../{p}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        // `NAME: "1"`, `NAME=1` and `{ name: NAME, value: "1" }`.
        let set = |text: &str, name: &str| -> Option<String> {
            let line = text.lines().find(|l| !l.trim_start().starts_with('#') && l.contains(name))?;
            Some(line.split_once(name)?.1.chars().filter(char::is_ascii_digit).collect())
        };
        let compose = read("docker-compose.yml");
        let k8s = read("deploy/k8s/config.yaml");
        let number = |v: Option<String>| v.unwrap().parse::<usize>().unwrap();
        for (service, name) in
            [(Service::Api, "api"), (Service::Ap, "ap"), (Service::Smp, "smp"), (Service::Worker, "worker")]
        {
            let own = read(&format!("deploy/k8s/{name}.yaml"));
            if service != Service::Smp {
                let limit = own.split("limits:").nth(1).unwrap().split("memory: ").nth(1).unwrap();
                let gib = limit.split("Gi").next().unwrap().parse::<usize>().unwrap();
                let times = if service == Service::Api { 15 } else { 10 };
                let takes = times * number(set(&k8s, "MAX_BODY_BYTES_IN_FLIGHT"));
                assert!(gib << 30 >= takes, "{name}: memory for its documents (docs/DEPLOYMENT.md)");
            }
            let block = compose.split(&format!("\n  prod-{name}:\n")).nth(1).unwrap().split("\n\n").next().unwrap();
            assert!(own.contains("configMapRef: { name: asp-config }"), "{name}: its settings in Kubernetes");
            assert!(block.contains("deploy/peppol.env"), "{name}: its settings in Compose");
            for files in [[own, k8s.clone()], [block.to_string(), read("deploy/peppol.env")]] {
                let mut m = base();
                m.insert("SMP_ADDR", "0.0.0.0:8082".into());
                for setting in [
                    "MAX_DOCUMENT_BYTES",
                    "MAX_BODY_BYTES_IN_FLIGHT",
                    "HEADER_READ_TIMEOUT_SECS",
                    "REQUEST_TIMEOUT_SECS",
                    "HTTP_TIMEOUT_SECS",
                ] {
                    if let Some(value) = files.iter().find_map(|f| set(f, setting)) {
                        m.insert(setting, value);
                    }
                }
                let c = Config::from_lookup_for(&|n| m.get(n).cloned(), service).unwrap();
                assert_eq!(c.below_peppol(service), [""; 0], "{name}");
            }
        }
        // The largest AS4 message passes the ingress, and the service answers before that gives up.
        let mib = number(set(&k8s, "MAX_DOCUMENT_BYTES")) >> 20;
        let ingress = read("deploy/k8s/ingress.yaml");
        assert_eq!(set(&ingress, "proxy-body-size"), Some((2 * mib + 1).to_string()));
        assert!(number(set(&ingress, "proxy-read-timeout")) > number(set(&k8s, "REQUEST_TIMEOUT_SECS")));
    }

    #[test]
    fn a_stage_must_be_chosen_and_trusting_everyone_must_be_explicit() {
        let mut m = base();
        m.remove("PEPPOL_STAGE");
        refused(&m, "PEPPOL_STAGE");
        // The test stage without trust roots trusts any certificate: only when asked for in so many words.
        let mut m = base();
        m.insert("PEPPOL_STAGE", "test".into());
        m.remove("PEPPOL_AP_TRUST_ROOTS_PATH");
        refused(&m, "PEPPOL_TRUST_ANY");
        m.insert("PEPPOL_TRUST_ANY", "true".into());
        assert!(load(&m).is_ok());
    }

    #[test]
    fn debug_output_carries_no_database_password_and_no_telemetry_credential() {
        let mut m = base();
        m.insert("DATABASE_READ_URL", "postgres://u:read-secret@replica/asp".into());
        m.insert("DATABASE_DIRECT_URL", "postgres://u:direct-secret@db/asp".into());
        m.insert("DATABASE_PGBOUNCER", "on".into());
        m.insert("OTEL_EXPORTER_OTLP_HEADERS", "authorization=Bearer otlp-secret".into());
        let c = load(&m).unwrap();
        assert_eq!(
            c.cluster.database_direct_url.as_ref().map(|u| u.0.as_str()),
            Some("postgres://u:direct-secret@db/asp")
        );
        assert_eq!(c.cluster.otlp_headers.0[0].1, "Bearer otlp-secret");
        // Formatted on their own too, not only inside the configuration.
        for d in [format!("{c:?}"), format!("{:?}", c.cluster)] {
            assert!(!d.contains("secret") && d.contains("pgbouncer: true"), "{d}");
        }
    }

    #[test]
    fn the_new_limits_have_safe_defaults_and_refuse_zero() {
        let c = load(&base()).unwrap().cluster;
        assert_eq!(
            (c.header_read_timeout.as_secs(), c.max_connections, c.max_connections_per_ip, c.body_min_rate),
            (10, 4096, 256, 8192)
        );
        assert_eq!(c.operational_retention_days, 90);
        for (k, v) in [("HEADER_READ_TIMEOUT_SECS", "0"), ("MAX_CONNECTIONS", "0"), ("MAX_CONNECTIONS_PER_IP", "0")] {
            let mut m = base();
            m.insert(k, v.into());
            refused(&m, "above 0");
        }
        let mut m = base();
        m.insert("RETENTION_OPERATIONAL_DAYS", "3".into());
        refused(&m, "at least 7");
        assert_eq!(c.max_body_bytes_in_flight, 64 << 20);
        let mut m = base();
        m.insert("MAX_DOCUMENT_BYTES", (40 << 20).to_string());
        refused(&m, "MAX_BODY_BYTES_IN_FLIGHT");
        // Only the services that take request bodies are refused, and `migrate`, before they are replaced; a worker
        // makes room for two of the largest by itself.
        for s in [Service::Api, Service::Ap, Service::Migrate] {
            let e = Config::from_lookup_for(&|n| m.get(n).cloned(), s).unwrap_err();
            assert!(e.0.contains("MAX_BODY_BYTES_IN_FLIGHT"), "{s:?}: {e}");
        }
        for s in [Service::Worker, Service::Smp, Service::Cli] {
            let mut ms = m.clone();
            ms.insert("SMP_ADDR", "0.0.0.0:8082".into());
            let c = Config::from_lookup_for(&|n| ms.get(n).cloned(), s).unwrap();
            assert_eq!(c.documents_in_hand(), 81 << 20, "{s:?}");
        }
        m.insert("MAX_BODY_BYTES_IN_FLIGHT", (81 << 20).to_string());
        assert!(load(&m).is_ok());
        assert!(Config::from_lookup_for(&|n| m.get(n).cloned(), Service::Migrate).is_ok());
    }

    #[test]
    fn archive_key_ids_are_usable() {
        let k = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        for bad in [format!(":{k}"), format!("a:{k},a:{k}"), format!("{}:{k}", "x".repeat(256))] {
            let mut m = base();
            m.insert("ARCHIVE_KEYS", bad.clone());
            refused(&m, "ARCHIVE_KEYS");
        }
    }

    #[test]
    fn a_complete_production_configuration_loads_with_safe_defaults() {
        let c = load(&base()).unwrap();
        assert_eq!(c.stage, Stage::Production);
        assert!(matches!(&c.directory, Directory::Sml { zone } if zone == "participant.sml.prod.tech.peppol.org"));
        assert_eq!(c.message_domain, "ap.example.ae");
        let mut v6 = base();
        v6.insert("AP_PUBLIC_URL", "https://[2001:db8::1]:8443/as4".into());
        v6.insert("PEPPOL_STAGE", "test".into());
        assert_eq!(load(&v6).unwrap().message_domain, "[2001:db8::1]");
        assert!(c.revocation_check && !c.allow_private_network && !c.trust_any && !c.purge_expired);
        assert_eq!(
            (c.retention_years, c.max_document_bytes, c.mls_type.as_str()),
            (7, 20 * 1024 * 1024, "ALWAYS_SEND")
        );
        assert_eq!(
            (
                c.cluster.fta_reporting_deadline.as_secs(),
                c.cluster.mls_grace.as_secs(),
                c.cluster.mls_deadline.as_secs(),
            ),
            (15 * 60, 300, 10 * 60)
        );
        assert_eq!(
            c.report_only_endpoints,
            vec!["0235:9900000097".to_string(), "0235:9900000098".to_string(), "0235:9900000099".to_string()]
        );
        assert!(format!("{c:?}").contains("k1") && !format!("{c:?}").contains("AAECAw"), "no key material in logs");
        let mut m = base();
        m.insert("PEPPOL_DNS_SERVERS", "1.1.1.1:53, 9.9.9.9:5353".into());
        m.insert("REPORT_ONLY_ENDPOINTS", "0235:9900000099".into());
        let c = load(&m).unwrap();
        assert_eq!(c.dns_servers.len(), 2);
        assert_eq!(c.report_only_endpoints, vec!["0235:9900000099".to_string()]);
        // Explicit empty override disables report-only endpoints.
        m.insert("REPORT_ONLY_ENDPOINTS", "".into());
        assert!(load(&m).unwrap().report_only_endpoints.is_empty());
        // Backwards-compatible FTA_REPORTING_DEADLINE_HOURS still works when _MINUTES is unset.
        m.insert("FTA_REPORTING_DEADLINE_HOURS", "2".into());
        assert_eq!(load(&m).unwrap().cluster.fta_reporting_deadline.as_secs(), 7200);
        // Setting both _MINUTES and _HOURS is refused.
        m.insert("FTA_REPORTING_DEADLINE_MINUTES", "15".into());
        refused(&m, "not both");
        m.remove("FTA_REPORTING_DEADLINE_HOURS");
        assert_eq!(load(&m).unwrap().cluster.fta_reporting_deadline.as_secs(), 900);
    }

    #[test]
    fn missing_invalid_or_dangerous_settings_refuse_to_start_with_a_clear_message() {
        let cases: Vec<(&str, Option<&str>, &str)> = vec![
            ("DATABASE_URL", None, "DATABASE_URL is required"),
            ("ARCHIVE_KEYS", None, "ARCHIVE_KEYS is required"),
            ("ARCHIVE_KEYS", Some("k1"), "id:base64key"),
            ("ARCHIVE_KEYS", Some("k1:AAAA"), "32 bytes"),
            ("ARCHIVE_KEYS", Some("k1:@@@"), "base64"),
            ("API_KEY_PEPPER", Some("AAAA"), "at least 32"),
            ("AP_PUBLIC_URL", None, "AP_PUBLIC_URL is required"),
            ("AP_PUBLIC_URL", Some("http://ap.example.ae/as4"), "https"),
            ("PEPPOL_STAGE", Some("prod"), "test or production"),
            ("PEPPOL_AP_CERT_PATH", None, "PEPPOL_AP_CERT_PATH is required"),
            ("PEPPOL_AP_KEY_PATH", Some("/nonexistent/ap.key"), "cannot read"),
            ("PEPPOL_AP_TRUST_ROOTS_PATH", None, "required in production"),
            ("PEPPOL_REVOCATION_CHECK", Some("off"), "revocation"),
            ("PEPPOL_DIRECTORY", Some("static:/tmp/d.json"), "static"),
            ("PEPPOL_TRUST_ANY", Some("true"), "test-stage setting"),
            ("ALLOW_PRIVATE_NETWORK", Some("true"), "test-stage setting"),
            ("ALLOW_PRIVATE_NETWORK", Some("yes"), "true or false"),
            ("PEPPOL_DNS_SERVERS", Some("1.1.1.1"), "ip:port"),
            ("FTA_C5_PARTICIPANT", None, "FTA_C5_PARTICIPANT is required"),
            ("FTA_C5_PARTICIPANT", Some("000773"), "0242:"),
            ("MLS_TYPE", Some("SOMETIMES"), "MLS_TYPE"),
            ("MLS_TYPE", Some("FAILURE_ONLY"), "MLS_TYPE=FAILURE_ONLY is a test-stage setting"),
            ("FTA_C5_CONFIRMATION", Some("receipt"), "FTA_C5_CONFIRMATION=receipt is a test-stage setting"),
            ("RETENTION_YEARS", Some("6"), "with pint-ae 7"),
            ("RETENTION_YEARS", Some("five"), "RETENTION_YEARS has an invalid value"),
            ("FTA_REPORTING_DEADLINE_MINUTES", Some("0"), "above 0"),
            ("FTA_REPORTING_DEADLINE_MINUTES", Some("527041"), "at most 527040"),
            ("MLS_DEADLINE_MINUTES", Some("0"), "MLS_DEADLINE_MINUTES"),
            ("MLS_DEADLINE_MINUTES", Some("527041"), "MLS_DEADLINE_MINUTES"),
            ("MLS_GRACE_SECONDS", Some("600"), "less than MLS_DEADLINE_MINUTES"),
            ("MLS_GRACE_SECONDS", Some("3601"), "MLS_GRACE_SECONDS"),
            ("MAX_DOCUMENT_BYTES", Some("10"), "MAX_DOCUMENT_BYTES"),
            ("HTTP_TIMEOUT_SECS", Some("0"), "above 0"),
            ("MAX_CONCURRENT_REQUESTS", Some("0"), "above 0"),
            ("RATE_LIMIT_PER_MINUTE", Some("0"), "above 0"),
            ("PARTNER_RATE_LIMIT_PER_MINUTE", Some("0"), "above 0"),
            ("SANDBOX_RATE_LIMIT_PER_MINUTE", Some("0"), "above 0"),
            ("SANDBOX_DAILY_DOCUMENTS", Some("0"), "above 0"),
            ("SANDBOX_RETENTION_DAYS", Some("0"), "SANDBOX_RETENTION_DAYS is 1 to 366"),
            ("SANDBOX_RETENTION_DAYS", Some("400"), "SANDBOX_RETENTION_DAYS is 1 to 366"),
            ("SANDBOX_STEP_SECS", Some("3601"), "at most 3600"),
            ("SANDBOX_STEP_SECS", Some("soon"), "SANDBOX_STEP_SECS has an invalid value"),
            ("SML_API_URL", Some("https://127.0.0.1/"), "SML_API_URL"),
            ("SML_API_URL", Some("http://sml.example/"), "SML_API_URL"),
            ("SML_TEST_CA_PATH", Some("unused"), "test-stage setting"),
            ("SMP_ADDR", Some("nowhere"), "SMP_ADDR"),
            ("API_ADDR", Some("nowhere"), "API_ADDR"),
            // Fail closed: switches are on or off, nothing else; reporting is never off in production.
            ("FTA_REPORTING", Some("off"), "test-stage setting"),
            ("FTA_REPORTING", Some("of"), "FTA_REPORTING must be on or off"),
            ("PEPPOL_REVOCATION_CHECK", Some("Off"), "PEPPOL_REVOCATION_CHECK must be on or off"),
            ("PURGE_EXPIRED", Some("yes"), "PURGE_EXPIRED must be on or off"),
            ("SML_SMP_ID", None, "SML_SMP_ID, SMP_CERT_PATH and SMP_KEY_PATH are required in production"),
            ("SMP_KEY_PATH", None, "SML_SMP_ID, SMP_CERT_PATH and SMP_KEY_PATH are required in production"),
            ("VALIDATOR_URL", Some("ftp://validator.example"), "VALIDATOR_URL"),
            ("VALIDATOR_URL", Some("https://user:pass@validator.example/"), "VALIDATOR_URL"),
            ("FTA_REPORTING_DEADLINE_HOURS", Some("18446744073709551615"), "too large"),
            ("CLIENT_MAX_CONCURRENT", Some("4294967295"), "at most 2147483647"),
            // Out of range: past the year 9999 or a PostgreSQL integer (a negative retention would drop every
            // partition), past a semaphore's count, or a clock overflow.
            ("RETENTION_YEARS", Some("8000"), "at most 100"),
            ("RETENTION_OPERATIONAL_DAYS", Some("2147483648"), "at most 36500"),
            ("MAX_CONCURRENT_REQUESTS", Some("18446744073709551615"), "MAX_CONCURRENT_REQUESTS is at most"),
            ("MAX_BODY_BYTES_IN_FLIGHT", Some("18446744073709551615"), "MAX_BODY_BYTES_IN_FLIGHT"),
            ("MAX_CONNECTIONS", Some("18446744073709551615"), "MAX_CONNECTIONS"),
            ("WORKER_CONCURRENCY", Some("18446744073709551615"), "WORKER_CONCURRENCY"),
            ("JOB_LEASE_SECS", Some("86401"), "at most 86400"),
            ("LEADER_LEASE_SECS", Some("86401"), "at most 86400"),
            ("WORKER_POLL_MS", Some("60001"), "WORKER_POLL_MS at most 60000"),
            ("HEADER_READ_TIMEOUT_SECS", Some("18446744073709551615"), "at most 31622400"),
            ("REQUEST_TIMEOUT_SECS", Some("31622401"), "REQUEST_TIMEOUT_SECS is at most"),
            ("TRANSMISSION_DEADLINE_BUSINESS_DAYS", Some("4000000000"), "at most 366"),
            ("FTA_REPORTING_DEADLINE_HOURS", Some("8785"), "at most 8784"),
            ("FTA_REPORTING_DEADLINE_HOURS", Some("0"), "FTA_REPORTING_DEADLINE_HOURS must be above 0"),
            ("TRANSMISSION_DEADLINE_BUSINESS_DAYS", Some("0"), "TRANSMISSION_DEADLINE_BUSINESS_DAYS must be above 0"),
            ("FTA_C5_CONFIRMATION", Some("x"), "FTA_C5_CONFIRMATION is mls or receipt"),
            // Published or logged URLs: no credentials, no query; https where peers reach us in production.
            ("AP_PUBLIC_URL", Some("https://user:pw@ap.example.ae/as4"), "without credentials"),
            ("AP_PUBLIC_URL", Some("not a url"), "AP_PUBLIC_URL is not a URL"),
            ("SMP_PUBLIC_URL", Some("http://smp.example.ae"), "SMP_PUBLIC_URL must be https"),
            ("SMP_PUBLIC_URL", Some("https://smp.example.ae/?token=x"), "SMP_PUBLIC_URL"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", Some("https://user:token@otel.example:4318"), "without credentials"),
            (
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                Some("https://otel.example:4318/?api_key=x"),
                "OTEL_EXPORTER_OTLP_ENDPOINT",
            ),
            ("PEPPOL_DIRECTORY", Some("statc:/tmp/d.json"), "PEPPOL_DIRECTORY is sml"),
            ("PEPPOL_SPECIFICATIONS", Some("pint-ae,bis"), "\"bis\" is not a specification"),
            ("COUNTRY", Some("Norway"), "ISO 3166-1"),
            ("COUNTRY", Some("PL"), "COUNTRY=PL has no preset"),
        ];
        for (name, value, mentions) in cases {
            let mut m = base();
            match value {
                Some(v) => m.insert(name, v.into()),
                None => m.remove(name),
            };
            refused(&m, mentions);
        }
    }

    #[test]
    fn the_connection_to_myinvois_is_complete_or_absent() {
        let mut m = base();
        assert!(load(&m).unwrap().myinvois.is_none());
        m.insert("COUNTRY", "MY".into());
        m.insert("MYINVOIS_CLIENT_SECRET", "s".into());
        refused(&m, "MYINVOIS_CLIENT_SECRET needs MYINVOIS_CLIENT_ID");
        m.insert("MYINVOIS_CLIENT_ID", "erp".into());
        refused(&m, "MYINVOIS_CERT_PATH is required");
        let certificate = m["PEPPOL_AP_CERT_PATH"].clone();
        m.insert("MYINVOIS_CERT_PATH", certificate.clone());
        refused(&m, "MYINVOIS_KEY_PATH is required");
        m.insert("MYINVOIS_KEY_PATH", certificate);
        refused(&m, "MYINVOIS_CERT_PATH, MYINVOIS_KEY_PATH: ");
        let key = m["PEPPOL_AP_KEY_PATH"].clone();
        m.insert("MYINVOIS_KEY_PATH", key);
        let c = load(&m).unwrap();
        assert!(format!("{c:?}").contains("https://api.myinvois.hasil.gov.my"), "{c:?}");
        let c = c.myinvois.unwrap();
        assert_eq!((c.portal.as_str(), c.client_secret.as_str()), ("https://myinvois.hasil.gov.my", "s"));
        // The API learns that there is a connection, and none of its secrets.
        let api = Config::from_lookup_for(&|n| m.get(n).cloned(), Service::Api).unwrap().myinvois.unwrap();
        assert!(api.client_secret.is_empty() && api.signer.is_none());
        m.insert("MYINVOIS_API_URL", "https://stand-in.example/".into());
        refused(&m, "MYINVOIS_API_URL is a test-stage setting");
        m.insert("PEPPOL_STAGE", "test".into());
        assert_eq!(load(&m).unwrap().myinvois.unwrap().api, "https://stand-in.example");
        m.remove("MYINVOIS_API_URL");
        assert_eq!(load(&m).unwrap().myinvois.unwrap().api, "https://preprod-api.myinvois.hasil.gov.my");
        m.insert("PEPPOL_SPECIFICATIONS", "pint-sg".into());
        refused(&m, "MYINVOIS_CLIENT_ID needs pint-my");
    }

    #[test]
    fn a_country_with_an_smp_of_its_own_needs_none_of_ours() {
        let mut m = base();
        for name in ["SML_SMP_ID", "SMP_CERT_PATH", "SMP_KEY_PATH", "SMP_PUBLIC_URL", "SMP_ADDR"] {
            m.remove(name);
        }
        refused(&m, "SML_SMP_ID, SMP_CERT_PATH and SMP_KEY_PATH are required");
        m.remove("FTA_C5_PARTICIPANT");
        m.insert("COUNTRY", "OM".into());
        m.insert("OM_C5_PARTICIPANT", "0242:001090-TaxAuthority.OMN".into());
        let c = load(&m).unwrap();
        assert!(c.om_smp_api_url.unwrap().starts_with("https://smp-ext-api.taxoman.gov.om/"));
        // Emirati participants beside the Omani ones do need it.
        m.insert("PEPPOL_SPECIFICATIONS", "pint-om,pint-ae".into());
        m.insert("FTA_C5_PARTICIPANT", "0242:000773".into());
        refused(&m, "SML_SMP_ID, SMP_CERT_PATH and SMP_KEY_PATH are required");
        m.remove("PEPPOL_SPECIFICATIONS");
        m.remove("FTA_C5_PARTICIPANT");
        m.insert("OM_SMP_API_URL", "https://stand-in.example/".into());
        refused(&m, "OM_SMP_API_URL is a test-stage setting");
        m.insert("PEPPOL_STAGE", "test".into());
        assert_eq!(load(&m).unwrap().om_smp_api_url.as_deref(), Some("https://stand-in.example"));
        m.remove("OM_SMP_API_URL");
        assert_eq!(load(&m).unwrap().om_smp_api_url, None);
    }

    #[test]
    fn the_peppol_directory_is_that_of_the_stage_unless_set() {
        let mut m = base();
        let url = |m: &HashMap<_, _>| load(m).unwrap().directory_api_url;
        assert_eq!(url(&m).as_deref(), Some("https://directory.peppol.eu/indexer/1.0"));
        m.insert("PEPPOL_STAGE", "test".into());
        assert_eq!(url(&m).as_deref(), Some("https://test-directory.peppol.eu/indexer/1.0"));
        m.insert("DIRECTORY_API_URL", "https://directory.example/indexer/1.0/".into());
        assert_eq!(url(&m).as_deref(), Some("https://directory.example/indexer/1.0"));
        m.insert("DIRECTORY_API_URL", "off".into());
        assert_eq!(url(&m), None);
        for wrong in ["http://directory.example/indexer/1.0", "of", "https://u:p@directory.example/"] {
            m.insert("DIRECTORY_API_URL", wrong.into());
            refused(&m, "DIRECTORY_API_URL");
        }
    }

    #[test]
    fn iras_is_reached_with_its_key_and_only_when_asked_for() {
        let mut m = base();
        m.remove("FTA_C5_PARTICIPANT");
        m.insert("COUNTRY", "SG".into());
        assert!(load(&m).unwrap().iras.is_none());
        m.insert("IRAS_API_KEY", "k".into());
        refused(&m, "IRAS_API_KEY needs IRAS_REPORTING=on");
        m.insert("IRAS_REPORTING", "on".into());
        let c = load(&m).unwrap().iras.unwrap();
        assert_eq!((c.api.as_str(), c.key.as_str()), ("https://public.api.gov.sg/iras/gst/einvoicing", "k"));
        m.remove("IRAS_API_KEY");
        refused(&m, "IRAS_API_KEY is required");
        // The API service knows that there is a connection, and not its key.
        let api = Config::from_lookup_for(&|n| m.get(n).cloned(), Service::Api).unwrap().iras.unwrap();
        assert!(api.key.is_empty());
        m.insert("IRAS_API_KEY", "k".into());
        m.insert("IRAS_API_URL", "https://stand-in.example/".into());
        refused(&m, "IRAS_API_URL is a test-stage setting");
        m.insert("PEPPOL_STAGE", "test".into());
        assert_eq!(load(&m).unwrap().iras.unwrap().api, "https://stand-in.example");
        m.remove("IRAS_API_URL");
        assert_eq!(load(&m).unwrap().iras.unwrap().api, "https://public.api.gov.sg/iras/sbx/gst/einvoicing");
        m.insert("PEPPOL_SPECIFICATIONS", "pint-my".into());
        refused(&m, "IRAS_REPORTING needs pint-sg");
    }

    #[test]
    fn the_fta_is_left_out_only_without_pint_ae() {
        let mut m = base();
        m.remove("FTA_C5_PARTICIPANT");
        m.insert("PEPPOL_SPECIFICATIONS", "bis-billing-3,pint-sg".into());
        m.insert("COUNTRY", "PL".into());
        let c = load(&m).unwrap();
        assert!(!c.fta_reporting && c.country == "PL" && c.specifications.len() == 2, "a country without a preset");
        m.insert("PEPPOL_SPECIFICATIONS", "bis-billing-3,pint-ae".into());
        refused(&m, "FTA_C5_PARTICIPANT is required");
        m.insert("FTA_REPORTING", "off".into());
        refused(&m, "FTA_REPORTING=off is a test-stage setting");
    }

    #[test]
    fn a_country_presets_the_other_settings() {
        let mut m = base();
        let names = |c: &Config| c.specifications.iter().map(|s| s.name).collect::<Vec<_>>();
        let c = load(&m).unwrap();
        assert_eq!(
            (c.country.as_str(), names(&c), c.mls_type.as_str(), c.fta_reporting),
            ("AE", vec!["pint-ae"], "ALWAYS_SEND", true)
        );
        m.remove("FTA_C5_PARTICIPANT");
        m.insert("COUNTRY", "BE".into());
        m.insert("RETENTION_YEARS", "5".into());
        let c = load(&m).unwrap();
        assert_eq!((names(&c), c.mls_type.as_str(), c.fta_reporting), (vec!["bis-billing-3"], "FAILURE_ONLY", false));
        m.insert("MLS_TYPE", "ALWAYS_SEND".into());
        m.insert("PEPPOL_SPECIFICATIONS", "nlcius".into());
        let c = load(&m).unwrap();
        assert_eq!((names(&c), c.mls_type.as_str()), (vec!["nlcius"], "ALWAYS_SEND"), "each can be set by hand");
        // Every preset is a configuration that starts, once a tax administration that takes reports is named.
        for country in &crate::country::COUNTRIES {
            let mut m = base();
            m.remove("FTA_C5_PARTICIPANT");
            m.insert("COUNTRY", country.code.into());
            let authority = corner5::AUTHORITIES.iter().find(|a| a.country == country.code);
            if let Some(a) = authority {
                refused(&m, &format!("{} is required in production", a.setting));
                m.insert(a.setting, "0242:000773".into());
                m.insert("FTA_REPORTING", "off".into());
                refused(&m, "not allowed in production");
                m.remove("FTA_REPORTING");
            }
            let c = load(&m).unwrap();
            assert_eq!(names(&c), country.specifications, "{}", country.code);
            assert_eq!((c.fta_reporting, c.reports()), (authority.is_some(), authority.is_some()), "{}", country.code);
            for a in &corner5::AUTHORITIES {
                assert_eq!(c.reports_to(a), Some(a) == authority, "{} {}", country.code, a.country);
                let someone = format!("{}:1", a.scheme);
                assert_eq!(c.authority(&someone), Some(a).filter(|a| Some(*a) == authority));
            }
        }
        // An operator elsewhere with Slovak participants names their corner 5, and may ask for refusals only: Oman may
        // not.
        for (setting, specification, mls) in
            [("SK_C5_PARTICIPANT", "bis-billing-3", Ok(())), ("OM_C5_PARTICIPANT", "pint-om", Err(()))]
        {
            let mut m = base();
            m.remove("FTA_C5_PARTICIPANT");
            m.insert("COUNTRY", "BE".into());
            m.insert("PEPPOL_SPECIFICATIONS", specification.into());
            m.insert(setting, "000773".into());
            refused(&m, &format!("{setting} must be 0242:"));
            m.insert(setting, "0242:000773".into());
            match mls {
                Ok(()) => assert!(load(&m).unwrap().reports()),
                Err(()) => refused(&m, "production in OM requires MLS_TYPE=ALWAYS_SEND"),
            }
        }
    }

    #[test]
    fn a_world_readable_private_key_is_refused_in_production() {
        use std::os::unix::fs::PermissionsExt;
        let m = base();
        std::fs::set_permissions(&m["PEPPOL_AP_KEY_PATH"], std::fs::Permissions::from_mode(0o644)).unwrap();
        refused(&m, "readable by every user");
        let mut m = m;
        m.insert("PEPPOL_STAGE", "test".into());
        assert!(load(&m).is_ok(), "a warning only in the test stage");
    }

    #[test]
    fn test_stage_settings() {
        let mut m = base();
        m.insert("PEPPOL_STAGE", "test".into());
        m.insert("PEPPOL_DIRECTORY", "static:/tmp/directory.json".into());
        m.insert("ALLOW_PRIVATE_NETWORK", "true".into());
        m.insert("FTA_REPORTING", "off".into());
        m.remove("FTA_C5_PARTICIPANT");
        m.insert("PEPPOL_REVOCATION_CHECK", "off".into());
        let c = load(&m).unwrap();
        assert!(matches!(&c.directory, Directory::Static { path } if path == "/tmp/directory.json"));
        assert!(c.allow_private_network && !c.fta_reporting && !c.revocation_check);
        assert_eq!(c.sml_api_url.as_deref(), Some("https://api.sml.test.tech.peppol.org/edelivery-sml"));
        // A development stack serving only partners and sandbox accounts: no SML registration, no corner 5, and no
        // production refusal in its way.
        for k in ["SML_SMP_ID", "SMP_KEY_PATH", "SMP_CERT_PATH", "SMP_PUBLIC_URL"] {
            m.remove(k);
        }
        m.insert("SANDBOX_STEP_SECS", "0".into());
        for s in [Service::All, Service::Api, Service::Worker, Service::Cli] {
            let c = Config::from_lookup_for(&|n| m.get(n).cloned(), s).unwrap_or_else(|e| panic!("{s:?}: {e}"));
            assert!(c.sml_smp_id.is_none() && c.cluster.sandbox_step.is_zero());
        }
    }

    #[test]
    fn scaling_settings_and_their_refusals() {
        let mut m = base();
        let c = load(&m).unwrap();
        assert!(c.enable_tdd_withdraw, "ENABLE_TDD_WITHDRAW defaults to true");
        // Allowed to be turned off in production during rolling upgrades from pre-PASR releases.
        m.insert("ENABLE_TDD_WITHDRAW", "false".into());
        assert!(!load(&m).unwrap().enable_tdd_withdraw);
        m.insert("ENABLE_TDD_WITHDRAW", "off".into());
        assert!(!load(&m).unwrap().enable_tdd_withdraw);
        m.insert("ENABLE_TDD_WITHDRAW", "on".into());
        assert!(load(&m).unwrap().enable_tdd_withdraw);
        m.insert("ENABLE_TDD_WITHDRAW", "maybe".into());
        refused(&m, "ENABLE_TDD_WITHDRAW");
        m.remove("ENABLE_TDD_WITHDRAW");
        assert_eq!(c.cluster.blob_store, BlobStore::Db);
        assert_eq!(c.cluster.revocation_methods, vec![RevocationMethod::Ocsp, RevocationMethod::Crl]);
        assert!(!c.cluster.revocation_soft_fail && c.cluster.ocsp_nonce && !c.cluster.ocsp_require_nonce);
        assert_eq!(c.pint_versions, crate::pint::VERSIONS.to_vec());
        for (k, v) in [
            ("BLOB_STORE", "s3"),
            ("S3_ENDPOINT", "https://s3.me-central-1.amazonaws.com"),
            ("S3_BUCKET", "asp-archive"),
            ("S3_ACCESS_KEY_ID", "AKIA"),
            ("S3_SECRET_ACCESS_KEY", "secret"),
            ("S3_REGION", "me-central-1"),
            ("S3_PATH_STYLE", "off"),
            ("PEPPOL_REVOCATION_METHODS", "crl, ocsp"),
            ("OCSP_NONCE", "required"),
            ("DATABASE_PGBOUNCER", "on"),
            ("DATABASE_READ_URL", "postgres://ro@replica/asp"),
            ("WORKER_CONCURRENCY", "64"),
            ("JOB_LEASE_SECS", "30"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://otel:4318/"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "api-key=abc, x-tenant=1"),
            ("PINT_AE_VERSIONS", "1.0.5"),
        ] {
            m.insert(k, v.into());
        }
        let c = load(&m).unwrap();
        let BlobStore::S3(s3) = &c.cluster.blob_store else { panic!("s3") };
        assert_eq!((s3.bucket.as_str(), s3.region.as_str(), s3.path_style), ("asp-archive", "me-central-1", false));
        assert!(!format!("{c:?}").contains("secret"), "no S3 secret in logs");
        assert_eq!(c.cluster.revocation_methods, vec![RevocationMethod::Crl, RevocationMethod::Ocsp]);
        assert!(c.cluster.ocsp_require_nonce && c.cluster.pgbouncer);
        assert_eq!(c.cluster.otlp_endpoint.as_deref(), Some("http://otel:4318"));
        assert_eq!(c.cluster.otlp_headers.0.len(), 2);
        assert_eq!(c.pint_versions, vec!["1.0.5"]);
        let cases: Vec<(&str, &str, &str)> = vec![
            ("BLOB_STORE", "disk", "BLOB_STORE"),
            ("S3_ENDPOINT", "http://minio:9000", "https in production"),
            ("S3_ENDPOINT", "minio:9000", "http(s) URL"),
            ("S3_BUCKET", "No_Such", "bucket name"),
            ("S3_PREFIX", "a b", "S3_PREFIX"),
            ("S3_PREFIX", "prod/./", "S3_PREFIX"),
            ("S3_PREFIX", "../x/", "S3_PREFIX"),
            ("S3_PREFIX", "/prod/", "S3_PREFIX"),
            ("S3_PREFIX", "prod//x/", "S3_PREFIX"),
            ("S3_ENDPOINT", "https://s3.example.ae/base", "without a path"),
            ("S3_ENDPOINT", "https://user:pw@s3.example.ae", "without a path"),
            ("S3_ENDPOINT", "https://s3.example.ae/?x=1", "without a path"),
            ("S3_REGION", "me central 1", "S3_REGION"),
            ("S3_REGION", "x</LocationConstraint>", "S3_REGION"),
            ("PEPPOL_REVOCATION_METHODS", "ocsp,ocsp", "twice"),
            ("PEPPOL_REVOCATION_METHODS", "scvp", "PEPPOL_REVOCATION_METHODS"),
            ("PEPPOL_REVOCATION_SOFT_FAIL", "true", "test-stage setting"),
            ("OCSP_NONCE", "maybe", "OCSP_NONCE"),
            ("DATABASE_PGBOUNCER", "yes", "on or off"),
            ("JOB_LEASE_SECS", "1", "at least 3"),
            ("WORKER_CONCURRENCY", "0", "above 0"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "otel:4318", "OTEL_EXPORTER_OTLP_ENDPOINT"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "novalue", "key=value"),
            ("PINT_AE_VERSIONS", "1.0.3", "not a supported"),
            ("PINT_AE_VERSIONS", "1.0.5,1.0.5", "twice"),
        ];
        for (k, v, mentions) in cases {
            let mut bad = m.clone();
            bad.insert(k, v.into());
            refused(&bad, mentions);
        }
        let mut no_secret = m.clone();
        no_secret.remove("S3_SECRET_ACCESS_KEY");
        refused(&no_secret, "S3_SECRET_ACCESS_KEY");
        // Soft-fail is a test-stage setting.
        let mut t = base();
        t.insert("PEPPOL_STAGE", "test".into());
        t.insert("PEPPOL_REVOCATION_SOFT_FAIL", "true".into());
        assert!(load(&t).unwrap().cluster.revocation_soft_fail);
    }

    #[test]
    fn each_service_reads_only_the_secrets_it_uses() {
        let for_service =
            |m: &HashMap<&'static str, String>, s: Service| Config::from_lookup_for(&|n| m.get(n).cloned(), s);
        let mut m = base();
        for (k, v) in [
            ("BLOB_STORE", "s3"),
            ("S3_ENDPOINT", "https://s3.me-central-1.amazonaws.com"),
            ("S3_BUCKET", "asp-archive"),
            ("S3_ACCESS_KEY_ID", "AKIA"),
            ("S3_SECRET_ACCESS_KEY", "secret"),
            ("SMP_ADDR", "0.0.0.0:8082"),
        ] {
            m.insert(k, v.into());
        }
        // The SMP: no archive keys, no API key pepper, no object store, no access point key.
        let mut smp = m.clone();
        for k in ["ARCHIVE_KEYS", "API_KEY_PEPPER", "S3_ACCESS_KEY_ID", "S3_SECRET_ACCESS_KEY", "PEPPOL_AP_KEY_PATH"] {
            smp.remove(k);
        }
        let c = for_service(&smp, Service::Smp).unwrap();
        assert!(c.archive_keys.is_empty() && c.api_key_pepper.is_empty() && c.cluster.blob_store == BlobStore::Db);
        assert!(c.smp_key_pem.is_some() && c.ap_key_pem.is_none());
        // ... but its own address, certificate and key.
        for k in ["SMP_PUBLIC_URL", "SMP_CERT_PATH", "SMP_KEY_PATH"] {
            let mut bad = smp.clone();
            bad.remove(k);
            let e = for_service(&bad, Service::Smp).err().unwrap();
            assert!(e.0.contains("the SMP service needs"), "{k}: {e}");
        }
        // The migration: the object store (its bucket), nothing it does not use.
        let mut migrate = m.clone();
        for k in ["ARCHIVE_KEYS", "API_KEY_PEPPER", "PEPPOL_AP_KEY_PATH", "SMP_KEY_PATH"] {
            migrate.remove(k);
        }
        let c = for_service(&migrate, Service::Migrate).unwrap();
        assert!(matches!(c.cluster.blob_store, BlobStore::S3(_)) && c.archive_keys.is_empty());
        // The access point and the worker: no pepper; a key file they do not use is never read.
        let mut ap = m.clone();
        ap.remove("API_KEY_PEPPER");
        ap.insert("SMP_KEY_PATH", "/nonexistent/smp.key".into());
        assert!(for_service(&ap, Service::Ap).unwrap().smp_key_pem.is_none());
        let e = for_service(&ap, Service::Api).err().unwrap();
        assert!(e.0.contains("API_KEY_PEPPER is required"), "{e}");
        let mut api = m.clone();
        api.insert("PEPPOL_AP_KEY_PATH", "/nonexistent/ap.key".into());
        api.insert("SMP_KEY_PATH", "/nonexistent/smp.key".into());
        api.insert("SMP_CERT_PATH", "/nonexistent/smp.pem".into());
        let c = for_service(&api, Service::Api).unwrap();
        assert!(c.ap_key_pem.is_none() && c.smp_key_pem.is_none() && !c.archive_keys.is_empty());
        // One settings file for every service (docker compose's prod profile): the SMP certificate is in the SMP's
        // and the worker's directories only.
        ap.insert("SMP_CERT_PATH", "/nonexistent/smp.pem".into());
        migrate.insert("SMP_CERT_PATH", "/nonexistent/smp.pem".into());
        assert!(for_service(&ap, Service::Ap).unwrap().smp_cert_pem.is_none());
        assert!(for_service(&migrate, Service::Migrate).unwrap().smp_cert_pem.is_none());
        let mut worker = m.clone();
        worker.insert("SMP_CERT_PATH", "/nonexistent/smp.pem".into());
        let e = for_service(&worker, Service::Worker).err().unwrap();
        assert!(e.0.contains("SMP_CERT_PATH"), "{e}");
        assert_eq!(Service::Migrate.name(), "migrate");
    }

    #[test]
    fn the_second_access_point_pair_is_complete_and_read_where_messages_arrive() {
        use std::os::unix::fs::PermissionsExt;
        let mut m = base();
        assert!(load(&m).unwrap().ap_second_pem.is_none());
        let pair = (m["SMP_CERT_PATH"].clone(), m["SMP_KEY_PATH"].clone());
        m.insert("PEPPOL_AP_SECOND_CERT_PATH", pair.0.clone());
        refused(&m, "PEPPOL_AP_SECOND_CERT_PATH and PEPPOL_AP_SECOND_KEY_PATH go together");
        m.insert("PEPPOL_AP_SECOND_KEY_PATH", pair.1.clone());
        assert!(load(&m).unwrap().ap_second_pem.is_some());
        std::fs::set_permissions(&pair.1, std::fs::Permissions::from_mode(0o644)).unwrap();
        refused(&m, "PEPPOL_AP_SECOND_KEY_PATH");
        // One settings file for every service: the others do not look for it.
        m.insert("PEPPOL_AP_SECOND_KEY_PATH", "/nonexistent/second.key".into());
        std::fs::set_permissions(&pair.1, std::fs::Permissions::from_mode(0o600)).unwrap();
        m.insert("SMP_ADDR", "0.0.0.0:8082".into());
        for s in [Service::Api, Service::Smp, Service::Worker, Service::Cli, Service::Migrate] {
            let c = Config::from_lookup_for(&|n| m.get(n).cloned(), s).unwrap_or_else(|e| panic!("{s:?}: {e}"));
            assert!(c.ap_second_pem.is_none());
        }
        for s in [Service::Ap, Service::All] {
            let e = Config::from_lookup_for(&|n| m.get(n).cloned(), s).err().unwrap();
            assert!(e.0.contains("PEPPOL_AP_SECOND_KEY_PATH: cannot read"), "{s:?}: {e}");
        }
    }

    #[test]
    fn only_services_that_sign_or_decrypt_need_the_access_point_key() {
        let mut m = base();
        m.remove("PEPPOL_AP_KEY_PATH");
        for s in [Service::Api, Service::Smp, Service::Cli, Service::Migrate] {
            assert!(Config::from_lookup_for(&|n| m.get(n).cloned(), s).is_ok(), "{s:?}");
        }
        for s in [Service::Ap, Service::Worker, Service::All] {
            let e = Config::from_lookup_for(&|n| m.get(n).cloned(), s).err().unwrap();
            assert!(e.0.contains("PEPPOL_AP_KEY_PATH"), "{s:?}");
        }
        assert_eq!(
            [Service::All, Service::Api, Service::Ap, Service::Smp, Service::Worker, Service::Cli].map(Service::name),
            ["all", "api", "ap", "smp", "worker", "cli"]
        );
        assert!(Service::Worker.runs_jobs() && !Service::Api.runs_jobs());
    }
}

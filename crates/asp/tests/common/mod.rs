//! Shared harness for the integration suites: a fresh PostgreSQL schema per test (on an asp_test_* database
//! named by DATABASE_URL_TEST; tests skip when it is unset), the service's listeners on loopback ports, a fake
//! corner 5, a webhook sink, and helpers to act as a client or as a foreign access point.
#![allow(dead_code)]

pub mod fault;
pub mod samples;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use fiscenvo_asp::config::{Config, Directory, Stage};
use fiscenvo_asp::fake_peer::FakePeer;
use fiscenvo_asp::{AppState, crypto, jobs};
use peppol::as4::{self, UserMessage};
use peppol::cert::{Cert, Credentials};
use peppol::sbdh::{self, Header, Id};
use peppol::testpki::self_signed;
use serde_json::{Value, json};
use uuid::Uuid;

pub const DB_ENV: &str = "DATABASE_URL_TEST";
/// Set when DATABASE_URL_TEST goes through PgBouncer (transaction pooling): the database behind it, reached
/// directly, for creating the test databases and migrating them (migrations take a session lock).
pub const DIRECT_ENV: &str = "DATABASE_URL_TEST_DIRECT";

/// Through PgBouncer: the direct URL of the database behind it.
pub fn pgbouncer() -> Option<String> {
    std::env::var(DIRECT_ENV).ok().filter(|u| !u.is_empty())
}

fn with_database(url: &str, name: &str) -> String {
    let (base, query) = url.split_once('?').map(|(b, q)| (b, format!("?{q}"))).unwrap_or((url, String::new()));
    format!("{}/{name}{query}", base.rsplit_once('/').unwrap().0)
}

fn base_url() -> Option<String> {
    let url = std::env::var(DB_ENV).ok()?;
    let name = url.split('?').next().unwrap().rsplit('/').next().unwrap().to_string();
    assert!(name.starts_with("asp_test_"), "DATABASE_URL_TEST must name an asp_test_* database");
    Some(url)
}

/// The URL a service uses for the test database `schema` (a schema of DATABASE_URL_TEST, selected by the
/// search_path; through PgBouncer, where a search_path does not survive transaction pooling, a database of its
/// own), and the direct URL when through PgBouncer.
pub fn url_for(schema: &str) -> Option<(String, Option<String>)> {
    let url = base_url()?;
    Some(match pgbouncer() {
        Some(direct) => {
            let name = format!("{}_{schema}", url.split('?').next().unwrap().rsplit('/').next().unwrap());
            (with_database(&url, &name), Some(with_database(&direct, &name)))
        }
        None => (format!("{url}?options=-c%20search_path%3D{schema}"), None),
    })
}

/// Through PgBouncer: the direct URL of the database a service URL names.
pub fn direct_for(url: &str) -> Option<String> {
    let name = url.split('?').next()?.rsplit('/').next()?;
    pgbouncer().map(|d| with_database(&d, name))
}

/// Creates the test database `schema` afresh (empty) and returns [`url_for`].
pub async fn fresh(schema: &str) -> Option<(String, Option<String>)> {
    let url = base_url()?;
    let (service, direct) = url_for(schema)?;
    match &direct {
        Some(d) => {
            let name = d.split('?').next().unwrap().rsplit('/').next().unwrap().to_string();
            let admin = sqlx::PgPool::connect(&pgbouncer().unwrap()).await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")))
                .execute(&admin)
                .await
                .unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}"))).execute(&admin).await.unwrap();
            admin.close().await;
        }
        None => {
            let admin = sqlx::postgres::PgPoolOptions::new().max_connections(1).connect(&url).await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA IF EXISTS {schema} CASCADE")))
                .execute(&admin)
                .await
                .unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}"))).execute(&admin).await.unwrap();
            admin.close().await;
        }
    }
    Some((service, direct))
}

/// The range of a request for what a test just stored: a day more on both sides, so midnight (UTC) may pass.
pub fn around_now() -> String {
    let day = |d| (time::OffsetDateTime::now_utc() + time::Duration::days(d)).date();
    format!("from={}&to={}", day(-1), day(2))
}

/// A pool on `url` as the services open one (`fiscenvo_asp::pool`).
pub async fn connect(url: &str) -> sqlx::PgPool {
    let cfg = fiscenvo_asp::config::Cluster { pgbouncer: pgbouncer().is_some(), ..Default::default() };
    fiscenvo_asp::pool(url, &cfg).await.unwrap()
}

/// Migrates the test database `schema` (directly, not through PgBouncer), up to `version` or all.
pub async fn migrate(schema: &str, version: Option<i64>) {
    let (service, direct) = url_for(schema).unwrap();
    let pool = sqlx::PgPool::connect(direct.as_deref().unwrap_or(&service)).await.unwrap();
    fiscenvo_asp::migrate(&pool, version).await.unwrap();
    pool.close().await;
}

/// A fresh, migrated test database, so tests can run in parallel.
pub async fn db(schema: &str) -> Option<sqlx::PgPool> {
    let pool = empty_db(schema).await?;
    migrate(schema, None).await;
    Some(pool)
}

/// From now on every document is stored as a node of release 2.0.1 does it while the services are rolled: without what
/// migration 0049 brought. This release does all the rest with it.
pub async fn stored_by_2_0_1(db: &sqlx::PgPool) {
    let sql = "CREATE FUNCTION as_2_0_1() RETURNS trigger LANGUAGE plpgsql AS $$
               BEGIN NEW.as4_timestamp := NULL; NEW.envelope_bytes := NULL; RETURN NEW; END $$;
               CREATE TRIGGER as_2_0_1 BEFORE INSERT ON documents FOR EACH ROW EXECUTE FUNCTION as_2_0_1()";
    sqlx::raw_sql(sql).execute(db).await.unwrap();
}

/// A fresh, empty test database (no migrations applied).
pub async fn empty_db(schema: &str) -> Option<sqlx::PgPool> {
    let (url, _) = fresh(schema).await?;
    Some(connect(&url).await)
}

/// Replaces the (empty) legacy partitions of a fresh schema by whole months, from `months` months before the
/// current one to the months created ahead (asp::partitions), so tests can place rows in past months.
pub async fn monthly_partitions(db: &sqlx::PgPool, months: u32) {
    for (table, _) in fiscenvo_asp::partitions::TABLES {
        let sql = format!(
            "ALTER TABLE {table} DETACH PARTITION {table}_legacy; DROP TABLE {table}_legacy;
             DO $$ DECLARE m timestamptz := date_trunc('month', now(), 'UTC') - interval '{months} months';
             BEGIN EXECUTE format('CREATE TABLE %I PARTITION OF {table} FOR VALUES FROM (%L) TO (%L)',
                                  '{table}_p' || to_char(m AT TIME ZONE 'UTC', 'YYYYMM'), m, m + interval '1 month'); END $$"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(db).await.unwrap();
    }
    fiscenvo_asp::partitions::ensure(db).await.unwrap();
}

/// Another connection pool on an existing test database: what another replica of a service has.
pub async fn pool(schema: &str) -> sqlx::PgPool {
    connect(&url_for(schema).unwrap().0).await
}

pub async fn bind() -> (tokio::net::TcpListener, String) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    (l, format!("http://{a}"))
}

/// A port for a program that is started a moment later: below those that the kernel gives to outgoing connections (on Linux
/// from 32768 on), or one of a running load could take it before the program listens.
pub fn free_port() -> u16 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    loop {
        // (Other test programs run at the same time.)
        let n = std::process::id() * 31 + NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let port = 20_000 + (n % 12_000) as u16;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

/// Serves `app` with the service's own listener loop and its default connection limits (`server`).
pub fn serve(l: tokio::net::TcpListener, app: Router) {
    serve_with(l, app, limits(), Default::default());
}

pub fn limits() -> fiscenvo_asp::server::Limits {
    fiscenvo_asp::conn_limits(&config("", "", "", ""))
}

pub fn serve_with(
    l: tokio::net::TcpListener,
    app: Router,
    limits: fiscenvo_asp::server::Limits,
    metrics: Arc<fiscenvo_asp::metrics::Metrics>,
) {
    let (stop, stopped) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        fiscenvo_asp::server::serve(l, app, limits, metrics, stopped).await.unwrap();
        drop(stop);
    });
}

pub type Hooks = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

async fn hook(State(h): State<Hooks>, headers: HeaderMap, body: Bytes) -> &'static str {
    let sig = headers.get("X-ASP-Signature").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    h.lock().unwrap().push((sig, body.to_vec()));
    "ok"
}

pub struct Env {
    pub st: AppState,
    pub api: String,
    /// Our AS4 endpoint.
    pub as4: String,
    pub hook_url: String,
    pub hooks: Hooks,
    pub http: reqwest::Client,
    pub c5: FakePeer,
    pub ap_cert_pem: String,
}

pub const ALL: &[&str] =
    &["documents:write", "documents:read", "participants:write", "participants:read", "webhooks:write", "archive:read"];

/// The participant ids of the fixtures: the seller and the buyer of `invoice.xml`.
pub const SELLER: &str = "0235:1001234567";
pub const BUYER: &str = "0235:1007654321";

pub fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// The fixture invoice with a fresh UUID and number, so one test can submit several.
pub fn invoice(n: u32) -> String {
    fixture("invoice.xml")
        .replace("6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d", &Uuid::new_v4().to_string())
        .replace("INV-2026-0001", &format!("INV-2026-{n:04}"))
}

/// A configuration like a test-stage deployment, with every outbound target on loopback.
pub fn config(ap_cert: &str, ap_key: &str, as4_endpoint: &str, directory_path: &str) -> Config {
    Config {
        stage: Stage::Test,
        database_url: String::new(),
        api_addr: "127.0.0.1:0".parse().unwrap(),
        ap_addr: "127.0.0.1:0".parse().unwrap(),
        smp_addr: None,
        ops_addr: "127.0.0.1:0".parse().unwrap(),
        archive_keys: vec![("t1".into(), [9u8; 32])],
        api_key_pepper: vec![7u8; 32],
        retention_years: 7,
        max_document_bytes: 5 * 1024 * 1024,
        rate_limit_per_minute: 10_000,
        ap_cert_pem: ap_cert.into(),
        ap_key_pem: Some(ap_key.into()),
        ap_second_pem: None,
        ap_public_url: as4_endpoint.into(),
        ap_contact_url: None,
        ap_trust_roots_pem: None,
        smp_trust_roots_pem: None,
        revocation_check: false,
        trust_any: true,
        directory: Directory::Static { path: directory_path.into() },
        dns_servers: vec![],
        message_domain: "asp.test".into(),
        smp_public_url: None,
        smp_cert_pem: None,
        smp_key_pem: None,
        sml_api_url: None,
        sml_test_ca_pem: None,
        sml_smp_id: None,
        directory_api_url: None,
        om_smp_api_url: None,
        c5: [("AE", "0242:000773".to_string())].into(),
        fta_reporting: true,
        enable_tdd_withdraw: true,
        report_only_endpoints: vec!["0235:9900000097".into(), "0235:9900000098".into(), "0235:9900000099".into()],
        peppol_reporting_receiver: "9925:be0848934496".into(),
        mls_type: "ALWAYS_SEND".into(),
        validator_url: None,
        specifications: vec![&fiscenvo_asp::spec::PINT_AE],
        country: "AE".into(),
        iras: None,
        myinvois: None,
        allow_private_network: true,
        http_timeout: Duration::from_secs(20),
        max_concurrent_requests: 64,
        request_timeout: Duration::from_secs(60),
        purge_expired: false,
        pint_versions: fiscenvo_asp::pint::VERSIONS.to_vec(),
        edelivery: vec![],
        cluster: fiscenvo_asp::config::Cluster {
            pgbouncer: pgbouncer().is_some(),
            // The fixtures carry a fixed issue date: no "transmitted late" notes as they age (tests/fta_deadlines.rs
            // tests the deadline).
            transmission_deadline_days: 10_000,
            ..Default::default()
        },
        operator: None,
    }
}

pub async fn setup(schema: &str) -> Option<Env> {
    setup_with(schema, |_| {}).await
}

/// Our access point is seat POP000001 (SPID 000001); the fake corner 5 is POP000773 (SPID 000773). The static
/// directory routes the buyer, our own SPID and corner 5.
pub async fn setup_with(schema: &str, tweak: impl FnOnce(&mut Config)) -> Option<Env> {
    setup_inner(schema, false, tweak).await.map(|(env, _)| env)
}

/// Fault proxies in front of every dependency of a test environment (chaos tests): the database, the receiving
/// access point of the buyer, corner 5 and the client's webhook receiver; and the ops listener (readiness and
/// metrics).
pub struct Faults {
    pub db: fault::Proxy,
    pub peer: fault::Proxy,
    pub c5: fault::Proxy,
    pub hooks: fault::Proxy,
    pub ops: String,
    /// The same schema without the proxy (for the test's own checks while the database "is down").
    pub direct: sqlx::PgPool,
}

/// Like [`setup_with`], with the service's database pool, the buyer's access point, corner 5 and the webhook
/// receiver each behind a [`fault::Proxy`].
pub async fn setup_faulty(schema: &str, tweak: impl FnOnce(&mut Config)) -> Option<(Env, Faults)> {
    setup_inner(schema, true, tweak).await.map(|(env, f)| (env, f.unwrap()))
}

/// A pool on `schema` as a service configured with `cluster` opens it (small, with a short wait for a connection), whose
/// connections go through `proxy` to the test database.
pub async fn pool_through(schema: &str, proxy: &fault::Proxy, cluster: &fiscenvo_asp::config::Cluster) -> sqlx::PgPool {
    use std::str::FromStr;
    // url_for: the schema's search_path, or through PgBouncer the test's own database.
    let opts = sqlx::postgres::PgConnectOptions::from_str(&url_for(schema).unwrap().0)
        .unwrap()
        .host("127.0.0.1")
        .port(proxy.addr.port());
    fiscenvo_asp::pool_options(cluster)
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(3))
        // The tests' own statements go through it too, and must not meet a connection that an outage has just broken.
        .test_before_acquire(true)
        .connect_lazy_with(opts)
}

/// The test database's address (for a proxy in front of it).
pub fn db_addr() -> std::net::SocketAddr {
    use std::net::ToSocketAddrs;
    use std::str::FromStr;
    let o = sqlx::postgres::PgConnectOptions::from_str(&std::env::var(DB_ENV).unwrap()).unwrap();
    (o.get_host(), o.get_port()).to_socket_addrs().unwrap().find(|a| a.is_ipv4()).unwrap()
}

async fn setup_inner(schema: &str, faulty: bool, tweak: impl FnOnce(&mut Config)) -> Option<(Env, Option<Faults>)> {
    let pool = db(schema).await?;
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = std::env::temp_dir().join(format!("asp-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (ap_cert, ap_key) = self_signed("POP000001");
    let (c5_cert, c5_key) = self_signed("POP000773");
    let (as4_l, as4_url) = bind().await;
    let (c5_l, c5_url) = bind().await;
    let (api_l, api_url) = bind().await;
    let (hook_l, hook_url) = bind().await;
    let as4_endpoint = format!("{as4_url}/as4");
    let faults = if faulty {
        let (ops_l, ops) = bind().await;
        let f = Faults {
            db: fault::Proxy::start(vec![db_addr()]).await,
            peer: fault::Proxy::to(&as4_url).await,
            c5: fault::Proxy::to(&c5_url).await,
            hooks: fault::Proxy::to(&hook_url).await,
            ops,
            direct: pool.clone(),
        };
        Some((f, ops_l))
    } else {
        None
    };
    let (buyer_ap, c5_ap) = match &faults {
        Some((f, _)) => (format!("{}/as4", f.peer.url()), format!("{}/as4", f.c5.url())),
        None => (as4_endpoint.clone(), format!("{c5_url}/as4")),
    };
    let directory = json!({
        BUYER: { "url": buyer_ap, "cert_pem": ap_cert },
        "0242:000001": { "url": as4_endpoint, "cert_pem": ap_cert },
        "0242:000773": { "url": c5_ap, "cert_pem": c5_cert },
    });
    let dir_path = dir.join("directory.json");
    std::fs::write(&dir_path, directory.to_string()).unwrap();
    let mut cfg = config(&ap_cert, &ap_key, &as4_endpoint, &dir_path.to_string_lossy());
    tweak(&mut cfg);
    let pool = match &faults {
        Some((f, _)) => pool_through(schema, &f.db, &cfg.cluster).await,
        None => pool,
    };
    let mut st = AppState::with_pool(cfg, pool).unwrap();
    if let Some(rules) = RULES.get() {
        st.rules = rules.clone();
    }
    let c5 = FakePeer::new(
        Credentials::from_pem(&c5_cert, &c5_key).unwrap(),
        Some((as4_endpoint.clone(), Cert::from_pem(&ap_cert).unwrap())),
    );
    serve(as4_l, fiscenvo_asp::ap::as4_router(st.clone()));
    serve(c5_l, c5.clone().router());
    serve(api_l, fiscenvo_asp::api_app(st.clone()));
    let hooks: Hooks = Default::default();
    serve(hook_l, Router::new().route("/hook", post(hook)).with_state(hooks.clone()));
    let hook_url = match &faults {
        Some((f, _)) => format!("{}/hook", f.hooks.url()),
        None => format!("{hook_url}/hook"),
    };
    let faults = faults.map(|(f, ops_l)| {
        serve(ops_l, fiscenvo_asp::ops_router(st.clone()));
        f
    });
    Some((
        Env {
            st,
            api: api_url,
            as4: as4_endpoint,
            hook_url,
            hooks,
            // (A test beside this one may set a proxy in the environment for a moment. The server hangs up on an idle
            // connection after 10 s: none is used again near that.)
            http: reqwest::Client::builder().no_proxy().pool_idle_timeout(Duration::from_secs(5)).build().unwrap(),
            c5,
            ap_cert_pem: ap_cert,
        },
        faults,
    ))
}

/// The official rules of the other specifications, for the environments set up after a test has loaded them.
pub static RULES: std::sync::OnceLock<Arc<fiscenvo_asp::rules::Rules>> = std::sync::OnceLock::new();

/// `let Some(env) = env!(...)` with the skip message.
#[macro_export]
macro_rules! need_db {
    ($e:expr) => {
        match $e {
            Some(env) => env,
            None => {
                eprintln!("DATABASE_URL_TEST not set, skipping");
                return;
            }
        }
    };
}

impl Env {
    pub async fn call(&self, key: &str, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut r = self.http.request(method, format!("{}{path}", self.api)).bearer_auth(key);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let res = r.send().await.unwrap();
        let code = res.status().as_u16();
        let text = res.text().await.unwrap();
        (code, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    pub async fn get(&self, key: &str, path: &str) -> (u16, Value) {
        self.call(key, reqwest::Method::GET, path, None).await
    }

    pub async fn submit(&self, key: &str, xml: &str, idem: Option<&str>) -> (u16, Value) {
        let mut r = self
            .http
            .post(format!("{}/v1/documents", self.api))
            .bearer_auth(key)
            .header("Content-Type", "application/xml")
            .body(xml.to_string());
        if let Some(k) = idem {
            r = r.header("Idempotency-Key", k);
        }
        let res = r.send().await.unwrap();
        let code = res.status().as_u16();
        let text = res.text().await.unwrap();
        (code, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    /// Runs due jobs (fast-forwarding retry delays, MLS grace periods excepted) until `done` holds.
    pub async fn until<F: AsyncFn() -> bool>(&self, what: &str, done: F) {
        for _ in 0..200 {
            if done().await {
                return;
            }
            self.run_jobs().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting for: {what}");
    }

    /// One round of the job worker with retry delays fast-forwarded (MLS grace periods excepted).
    pub async fn run_jobs(&self) {
        sqlx::query("UPDATE jobs SET run_at = now() WHERE done_at IS NULL AND run_at > now() AND kind <> 'mls'")
            .execute(&self.st.db)
            .await
            .unwrap();
        jobs::run_due(&self.st).await.unwrap();
    }

    /// As if the last attempts of the jobs that wait for somebody were hours ago: they go as soon as that one answers.
    pub async fn waited_for_hours(&self) {
        let later = "UPDATE jobs SET wake_from = now(), run_at = now() + CASE WHEN waits_for IS NULL THEN '0' ELSE '5 hours' END::interval
                      WHERE done_at IS NULL AND wake_from IS NOT NULL";
        sqlx::query(later).execute(&self.st.db).await.unwrap();
    }

    /// The document. A service that is too busy to answer in time is asked again, as the API guide says.
    pub async fn doc(&self, key: &str, id: &str) -> Value {
        for _ in 0..50 {
            let (code, v) = self.get(key, &format!("/v1/documents/{id}")).await;
            if ![408, 503].contains(&code) {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("no answer about {id}");
    }

    /// A client company with one API key.
    pub async fn client(&self, name: &str, scopes: &[&str]) -> (Uuid, String) {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO clients (id, name) VALUES ($1, $2)")
            .bind(id)
            .bind(name)
            .execute(&self.st.db)
            .await
            .unwrap();
        (id, self.key(id, scopes).await)
    }

    pub async fn key(&self, client: Uuid, scopes: &[&str]) -> String {
        let (key_id, key, hash) = crypto::new_api_key(&self.st.cfg.api_key_pepper);
        let scopes: Vec<String> = scopes.iter().map(|s| s.to_string()).collect();
        sqlx::query("INSERT INTO api_keys (id, client_id, hash, scopes) VALUES ($1, $2, $3, $4)")
            .bind(&key_id)
            .bind(client)
            .bind(hash)
            .bind(scopes)
            .execute(&self.st.db)
            .await
            .unwrap();
        key
    }

    /// A participant the operator has verified and the SML has registered.
    pub async fn registered(&self, client: Uuid, value: &str) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO participants (id, client_id, scheme, value, name, status) VALUES ($1, $2, split_part($3, ':', 1), $3, 'Test company', 'registered')")
            .bind(id)
            .bind(client)
            .bind(value)
            .execute(&self.st.db)
            .await
            .unwrap();
        id
    }

    /// Two clients: A sells (SELLER), B buys (BUYER), both registered here, with all scopes.
    pub async fn seller_and_buyer(&self) -> ((Uuid, String), (Uuid, String)) {
        let a = self.client("Falcon Trading", ALL).await;
        let b = self.client("Oasis Retail", ALL).await;
        self.registered(a.0, SELLER).await;
        self.registered(b.0, BUYER).await;
        (a, b)
    }

    /// A partner created by the operator (production clients allowed or not) and a partner key with every
    /// partner scope: (partner id, key).
    pub async fn partner(&self, name: &str, production: bool) -> (Uuid, String) {
        let id = op(self, "partner-create", &[name]).await;
        if production {
            op(self, "partner-set", &[&id, "production", "on"]).await;
        }
        (Uuid::parse_str(&id).unwrap(), op(self, "partner-key-create", &[&id]).await)
    }

    /// A request with a partner key (or any key) and a JSON body.
    pub async fn pcall(&self, key: &str, method: reqwest::Method, path: &str, body: Value) -> (u16, Value) {
        self.call(key, method, path, Some(body)).await
    }

    /// A sandbox client of the partner with a key of every client scope and the sandbox participant SELLER:
    /// (client id, key).
    pub async fn sandbox_client(&self, partner_key: &str, name: &str) -> (String, String) {
        let (code, c) = self
            .pcall(partner_key, reqwest::Method::POST, "/v1/partner/clients", json!({ "name": name, "sandbox": true }))
            .await;
        assert_eq!(code, 201, "{c}");
        let id = c["id"].as_str().unwrap().to_string();
        let (code, k) = self
            .pcall(
                partner_key,
                reqwest::Method::POST,
                &format!("/v1/partner/clients/{id}/keys"),
                json!({ "scopes": ALL }),
            )
            .await;
        assert_eq!(code, 201, "{k}");
        let key = k["key"].as_str().unwrap().to_string();
        assert!(key.starts_with("fasp_test_"), "{key}");
        let (code, p) = self
            .pcall(&key, reqwest::Method::POST, "/v1/participants", json!({ "identifier": SELLER, "name": name }))
            .await;
        assert_eq!((code, p["status"].as_str()), (201, Some("registered")), "{p}");
        (id, key)
    }

    pub async fn count(&self, sql: &str) -> i64 {
        let n: (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(sql.to_string())).fetch_one(&self.st.db).await.unwrap();
        n.0
    }

    /// How many statements wait for a lock of the server process `pid`, or for one of those that do (the second waiter of a
    /// row waits for the first). Not a test beside this one that builds an index: that waits for every transaction there is.
    pub async fn waiting_for(&self, pid: i32) -> i64 {
        let waiting = "WITH RECURSIVE l AS (SELECT pid FROM pg_locks WHERE NOT granted AND locktype <> 'virtualxid'),
                                      w AS (SELECT pid FROM l WHERE $1 = ANY (pg_blocking_pids(pid))
                                            UNION SELECT l.pid FROM l JOIN w ON w.pid = ANY (pg_blocking_pids(l.pid)))
                       SELECT count(*) FROM w";
        sqlx::query_scalar(waiting).bind(pid).fetch_one(&self.st.db).await.unwrap()
    }

    /// Sends an SBD to our AS4 endpoint as the access point `from`; returns the HTTP status and body.
    pub async fn as4_send(&self, from: &Credentials, h: &Header, payload: &str, message_id: &str) -> (u16, String) {
        let sbd = sbdh::wrap(h, payload);
        self.as4_send_sbd(from, h, sbd.as_bytes(), message_id).await
    }

    pub async fn as4_send_sbd(&self, from: &Credentials, h: &Header, sbd: &[u8], message_id: &str) -> (u16, String) {
        self.as4_send_at(from, h, sbd, message_id, as4::now()).await
    }

    /// The same by a clock that says `timestamp`.
    pub async fn as4_send_at(
        &self,
        from: &Credentials,
        h: &Header,
        sbd: &[u8],
        message_id: &str,
        timestamp: String,
    ) -> (u16, String) {
        let meta = UserMessage {
            message_id: message_id.to_string(),
            timestamp,
            conversation_id: Uuid::new_v4().to_string(),
            from_party: String::new(),
            to_party: String::new(),
            service: h.process.value.clone(),
            service_type: h.process.scheme.clone(),
            action: h.document_type.uri(),
            original_sender: h.sender.clone(),
            final_recipient: h.receiver.clone(),
        };
        let sent = as4::build_user_message(from, &self.st.ap_cert, &meta, sbd, "peer.test").unwrap();
        self.as4_post(&sent.content_type, sent.body).await
    }

    /// Status 0: no HTTP answer (the connection was refused or closed, as a shedding listener may do).
    pub async fn as4_post(&self, content_type: &str, body: Vec<u8>) -> (u16, String) {
        match self.http.post(&self.as4).header("Content-Type", content_type).body(body).send().await {
            Ok(res) => (res.status().as_u16(), res.text().await.unwrap_or_default()),
            Err(_) => (0, String::new()),
        }
    }
}

/// Three workers of their own on the test database `schema`, until `done`. Only the long waits of a backoff are cut short:
/// what a receiver asks for (a few seconds) is waited for. (In a second there are then more attempts than a job has.)
pub async fn three_workers<F: AsyncFn() -> bool>(env: &Env, schema: &str, done: F) {
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..3 {
        let st = AppState::with_pool((*env.st.cfg).clone(), pool(schema).await).unwrap();
        workers.spawn(jobs::worker(st, stopped.clone()));
    }
    let mut finished = false;
    for _ in 0..600 {
        finished = done().await;
        if finished {
            break;
        }
        sqlx::query("UPDATE jobs SET run_at = now(), attempts = 1 WHERE done_at IS NULL AND run_at > now() + interval '20 seconds' AND kind <> 'mls'")
            .execute(&env.st.db)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.send(true).unwrap();
    while let Some(ended) = workers.join_next().await {
        ended.unwrap();
    }
    assert!(finished, "the three workers did not finish in time");
}

/// Every partner scope.
pub const PARTNER_ALL: &[&str] = &["clients:read", "clients:write", "keys:write", "webhooks:write"];

/// An operator command (`fiscenvo-asp <cmd> <args>`, the partner and account ones); its output.
pub async fn op(env: &Env, cmd: &str, args: &[&str]) -> String {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    fiscenvo_asp::partner::cli(&env.st, cmd, &args, "operator").await.unwrap_or_else(|e| panic!("{cmd}: {e}"))
}

/// The fixture invoice to `receiver` (a participant id) with a fresh UUID and number `n`.
/// An invoice with a note of `bytes` bytes that do not compress.
pub fn large_invoice(n: u32, bytes: usize) -> String {
    use base64::Engine;
    let noise: Vec<u8> = (0..bytes / 4 * 3 / 32).flat_map(|_| fiscenvo_asp::crypto::random_bytes::<32>()).collect();
    let note = base64::engine::general_purpose::STANDARD.encode(noise);
    let after = "</cbc:InvoiceTypeCode>";
    invoice(n).replacen(after, &format!("{after}<cbc:Note>{note}</cbc:Note>"), 1)
}

pub fn invoice_to(n: u32, receiver: &str) -> String {
    let (scheme, value) = receiver.split_once(':').unwrap();
    invoice(n).replace(
        "<cbc:EndpointID schemeID=\"0235\">1007654321</cbc:EndpointID>",
        &format!("<cbc:EndpointID schemeID=\"{scheme}\">{value}</cbc:EndpointID>"),
    )
}

/// An SBDH for a PINT AE invoice from `sender` to `receiver`.
pub fn invoice_header(sender: &str, receiver: &str, instance: &str) -> Header {
    Header {
        sender: Id::participant(sender),
        receiver: Id::participant(receiver),
        document_type: Id::new(
            "peppol-doctype-wildcard",
            "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
        ),
        process: Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing"),
        instance_id: instance.into(),
        standard: "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2".into(),
        type_version: "2.1".into(),
        doc_type: "Invoice".into(),
        created: "2026-12-16T10:00:00Z".into(),
        country_c1: Some("AE".into()),
        mls_to: None,
        mls_type: None,
    }
}

/// An MLS (`code`) about the transmission `reference`, from `from_spid` to our SPID 000001.
pub fn mls_message(from_spid: &str, reference: &str, code: peppol::mls::Code) -> (Header, String) {
    let description = match code {
        peppol::mls::Code::Accepted => None,
        peppol::mls::Code::AcknowledgedOnly => Some("The document was made available to the receiver.".into()),
        peppol::mls::Code::Rejected => Some("The document failed validation".into()),
    };
    let m = peppol::mls::Mls {
        id: Uuid::new_v4().to_string(),
        sender_spid: from_spid.into(),
        receiver_spid: "000001".into(),
        code,
        description,
        reference: reference.into(),
        issues: vec![],
        issue_date: "2026-12-16".into(),
        issue_time: "10:00:00Z".into(),
    };
    let h = Header {
        sender: Id::participant(&format!("0242:{from_spid}")),
        receiver: Id::participant("0242:000001"),
        document_type: peppol::mls::document_type(),
        process: peppol::mls::process(),
        instance_id: m.id.clone(),
        standard: peppol::mls::AR_NS.into(),
        type_version: "2.1".into(),
        doc_type: "ApplicationResponse".into(),
        created: "2026-12-16T10:00:00Z".into(),
        country_c1: Some("AE".into()),
        mls_to: None,
        mls_type: None,
    };
    (h, peppol::mls::build(&m))
}

pub fn new_message_id() -> String {
    as4::new_id("peer.test")
}

/// The ebMS error code in an AS4 answer, if it is an error.
pub fn ebms_code(body: &str) -> Option<String> {
    let i = body.find("errorCode=\"")? + "errorCode=\"".len();
    Some(body[i..i + body[i..].find('"')?].to_string())
}

/// A Norwegian and an Austrian participant (schemes 0192 and 9914).
pub const NO_SELLER: &str = "0192:991825827";
pub const AT_BUYER: &str = "9914:ATU12345678";
pub const BIS3: &str = "urn:cen.eu:en16931:2017#compliant#urn:fdc:peppol.eu:2017:poacc:billing:3.0";

/// A BIS Billing 3 invoice as its official rules accept it: UBL 2.1 without a UUID, in euro.
pub fn bis_invoice(n: u32, seller: &str, buyer: &str) -> String {
    let party = |role: &str, id: &str, country: &str, vat_id: &str| {
        let (scheme, value) = id.split_once(':').unwrap();
        format!(
            "<cac:{role}><cac:Party><cbc:EndpointID schemeID=\"{scheme}\">{value}</cbc:EndpointID>\
             <cac:PostalAddress><cac:Country><cbc:IdentificationCode>{country}</cbc:IdentificationCode></cac:Country></cac:PostalAddress>\
             <cac:PartyTaxScheme><cbc:CompanyID>{vat_id}</cbc:CompanyID><cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:PartyTaxScheme>\
             <cac:PartyLegalEntity><cbc:RegistrationName>{role}</cbc:RegistrationName></cac:PartyLegalEntity></cac:Party></cac:{role}>"
        )
    };
    let vat = "<cbc:ID>Z</cbc:ID><cbc:Percent>0</cbc:Percent><cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme>";
    format!(
        "<Invoice xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\" xmlns:cac=\"{}\" xmlns:cbc=\"{}\">\
         <cbc:CustomizationID>{BIS3}</cbc:CustomizationID><cbc:ProfileID>urn:fdc:peppol.eu:2017:poacc:billing:01:1.0</cbc:ProfileID>\
         <cbc:ID>NO-{n}</cbc:ID><cbc:IssueDate>2026-12-15</cbc:IssueDate><cbc:DueDate>2027-01-15</cbc:DueDate><cbc:InvoiceTypeCode>380</cbc:InvoiceTypeCode>\
         <cbc:DocumentCurrencyCode>EUR</cbc:DocumentCurrencyCode><cbc:BuyerReference>r</cbc:BuyerReference>{}{}\
         <cac:TaxTotal><cbc:TaxAmount currencyID=\"EUR\">0.00</cbc:TaxAmount><cac:TaxSubtotal><cbc:TaxableAmount currencyID=\"EUR\">100.00</cbc:TaxableAmount>\
         <cbc:TaxAmount currencyID=\"EUR\">0.00</cbc:TaxAmount><cac:TaxCategory>{vat}</cac:TaxCategory></cac:TaxSubtotal></cac:TaxTotal>\
         <cac:LegalMonetaryTotal><cbc:LineExtensionAmount currencyID=\"EUR\">100.00</cbc:LineExtensionAmount>\
         <cbc:TaxExclusiveAmount currencyID=\"EUR\">100.00</cbc:TaxExclusiveAmount><cbc:TaxInclusiveAmount currencyID=\"EUR\">100.00</cbc:TaxInclusiveAmount>\
         <cbc:PayableAmount currencyID=\"EUR\">100.00</cbc:PayableAmount></cac:LegalMonetaryTotal>\
         <cac:InvoiceLine><cbc:ID>1</cbc:ID><cbc:InvoicedQuantity unitCode=\"C62\">1</cbc:InvoicedQuantity><cbc:LineExtensionAmount currencyID=\"EUR\">100.00</cbc:LineExtensionAmount>\
         <cac:Item><cbc:Name>i</cbc:Name><cac:ClassifiedTaxCategory>{vat}</cac:ClassifiedTaxCategory></cac:Item>\
         <cac:Price><cbc:PriceAmount currencyID=\"EUR\">100.00</cbc:PriceAmount></cac:Price></cac:InvoiceLine></Invoice>",
        fiscenvo_asp::ubl::CAC,
        fiscenvo_asp::ubl::CBC,
        party("AccountingSupplierParty", seller, "NO", "NO991825827MVA"),
        party("AccountingCustomerParty", buyer, "AT", "ATU12345678"),
    )
}

/// PINT AE and BIS Billing 3, with a validation service that has the rules of what the document says it is: it refuses one
/// that holds `REFUSE`, names no specification for one that holds `UNNAMED`, another for `MISNAMED`, and only takes
/// `ACCEPTED` in (202).
pub async fn international() -> impl FnOnce(&mut Config) {
    let (l, url) = bind().await;
    let validate = |axum::extract::RawQuery(q): axum::extract::RawQuery, body: String| async move {
        let (q, body) = (q.unwrap_or_default(), body.replace("&#64;", "@"));
        let asked = url::form_urlencoded::parse(q.as_bytes()).find(|(k, _)| k == "customization");
        let named = match asked {
            Some((_, v)) if !body.contains(&format!("<cbc:CustomizationID>{v}</cbc:CustomizationID>")) => None,
            Some((_, v)) if body.contains("MISNAMED") => Some(format!("{v}#other")),
            Some((_, v)) if !body.contains("UNNAMED") => Some(v.into_owned()),
            _ => None,
        };
        let errors = if body.contains("REFUSE") { json!([{ "rule": "BR-01", "message": "m" }]) } else { json!([]) };
        let status =
            if body.contains("ACCEPTED") { axum::http::StatusCode::ACCEPTED } else { axum::http::StatusCode::OK };
        (status, axum::Json(json!({ "errors": errors, "customization": named })))
    };
    serve(l, Router::new().route("/validate", post(validate)).layer(axum::extract::DefaultBodyLimit::disable()));
    move |cfg| {
        cfg.validator_url = Some(format!("{url}/validate"));
        cfg.specifications = fiscenvo_asp::spec::parse_list(["pint-ae", "bis-billing-3"].into_iter()).unwrap();
    }
}

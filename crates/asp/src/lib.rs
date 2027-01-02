//! Fiscenvo-ASP: the software of an e-invoicing service provider. Client API, Peppol access point (our own AS4 stack,
//! crate `peppol`), SMP, what the country's tax authority asks for (Tax Data Documents to corner 5, MyInvois, IRAS), archive,
//! webhooks.

pub mod ap;
pub mod api;
pub mod archive;
pub mod audit;
pub mod auth;
pub mod blob;
pub mod cache;
pub mod cli;
pub mod config;
pub mod corner5;
pub mod country;
pub mod crypto;
pub mod deadlines;
pub mod delay;
pub mod directory;
pub mod edelivery;
pub mod end_user;
pub mod error;
pub mod failure;
pub mod fake_peer;
pub mod identifiers;
pub mod iras;
pub mod jobs;
pub mod json_doc;
pub mod leader;
pub mod levels;
pub mod limits;
pub mod metrics;
pub mod myinvois;
pub mod national_smp;
pub mod net;
pub mod ops;
pub mod partitions;
pub mod partner;
pub mod peppol_reporting;
pub mod periodic;
pub mod pint;
pub mod pipeline;
pub mod revocation;
pub mod rules;
pub mod s3;
pub mod sandbox;
pub mod server;
pub mod sml;
pub mod spec;
pub mod tdd;
pub mod testbed;
pub mod trace;
pub mod transport;
pub mod ubl;
pub mod validator;
pub mod webhooks;
pub mod zip;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use peppol::cert::{Cert, Credentials};
use peppol::pki::TrustStore;
use sqlx::PgPool;

use crate::config::{Config, Service};

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub service: Service,
    /// This process, as leases name it: host name and a random suffix.
    pub instance: Arc<str>,
    pub db: PgPool,
    /// Queries that may lag behind (lists, exports, usage, the SMP read API): the read replica when DATABASE_READ_URL is set
    /// and the service has such queries, else the primary.
    pub read_db: PgPool,
    pub vault: crypto::Vault,
    pub blobs: blob::Blobs,
    /// Outbound HTTP to addresses others choose (AS4, SMP, CRLs, OCSP): public addresses only, never for a
    /// sandbox account (`net`).
    pub http: net::Peppol,
    pub webhook_http: reqwest::Client,
    /// The operator's own services (VALIDATOR_URL), which may be on a private network.
    pub local_http: reqwest::Client,
    /// Mutual-TLS client for the SML, with the SMP certificate.
    pub sml_http: Option<reqwest::Client>,
    pub ap_cert: Cert,
    /// The access point's key: only in services that sign or decrypt AS4 messages.
    pub ap: Option<Arc<Credentials>>,
    /// Opens, and signs the answer to, what is encrypted to its certificate and nothing else (docs/OPERATIONS.md,
    /// "Certificate rotation").
    pub ap_second: Option<Arc<Credentials>>,
    pub smp: Option<Arc<Credentials>>,
    pub ap_trust: Option<TrustStore>,
    pub smp_trust: Option<TrustStore>,
    /// The official rules of the specifications other than PINT AE; empty with VALIDATOR_URL, and in the services
    /// that check no document.
    pub rules: Arc<rules::Rules>,
    pub cache: cache::Cache,
    pub lookup: Arc<transport::Lookup>,
    pub local_limiter: Arc<limits::LocalLimiter>,
    pub lines: Arc<limits::Lines>,
    pub metrics: Arc<metrics::Metrics>,
    /// Wakes this process's worker after work was queued here (other replicas poll).
    pub wake: Arc<tokio::sync::Notify>,
    /// Turns for [`AppState::compute`].
    pub processors: Arc<tokio::sync::Semaphore>,
    /// Bytes of [`AppState::room`], and of [`AppState::wait_to_unpack`]: apart, as a worker in the same process may have a
    /// document in hand while it waits for the access point to answer that very one.
    pub room: Arc<tokio::sync::Semaphore>,
    pub unpacked: Arc<tokio::sync::Semaphore>,
    /// Held by the job that waits for its turn there (`jobs::room`).
    pub line: Arc<tokio::sync::Mutex<()>>,
    /// Set on a shutdown signal: readiness fails so load balancers stop sending requests.
    pub draining: Arc<std::sync::atomic::AtomicBool>,
    /// How many migrations this process has applied ([`AppState::connect`]).
    pub migrated: usize,
    /// Our SPID (scheme 0242 value): MLS sender/receiver and TDD reporter's representative.
    pub spid: String,
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn rfc3339(t: time::OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339).unwrap_or_default()
}

/// A pooled connection idle at least this long is checked before it is used again.
pub const POOL_IDLE_CHECK: std::time::Duration = std::time::Duration::from_secs(1);

/// A connection pool sized per service. Statements are always named and cached: sqlx prepares and runs a
/// statement in two round trips, and behind PgBouncer's transaction pooling another client may get the server
/// connection in between, so an unnamed statement can meet another client's parameters. PgBouncer 1.21+ with
/// `max_prepared_statements` > 0 tracks named statements and prepares them on whichever server connection a client
/// gets (deploy/pgbouncer/pgbouncer.ini; tests/pgbouncer.rs).
pub async fn pool(url: &str, cfg: &config::Cluster) -> Result<PgPool, String> {
    open(url, pool_options(cfg)).await
}

async fn open(url: &str, options: sqlx::postgres::PgPoolOptions) -> Result<PgPool, String> {
    use std::str::FromStr;
    let opts = sqlx::postgres::PgConnectOptions::from_str(url).map_err(|e| format!("database URL: {e}"))?;
    let e = match options.connect_with(opts.clone()).await {
        Ok(pool) => return Ok(pool),
        // The pool has asked again and again until its time was over, and does not say what it heard.
        Err(late @ sqlx::Error::PoolTimedOut) => {
            answered(PING, <sqlx::PgConnection as sqlx::Connection>::connect_with(&opts)).await.err().unwrap_or(late)
        }
        Err(e) => e,
    };
    Err(format!("database {}:{}: {e}", opts.get_host(), opts.get_port()))
}

/// A statement that waits for its answer, but no longer than `limit`. When the database's host vanishes (power, network, a
/// failover to another host), nothing resets its connections, and no answer ever comes on them.
pub async fn answered<T>(
    limit: std::time::Duration,
    statement: impl Future<Output = sqlx::Result<T>>,
) -> sqlx::Result<T> {
    let late = || Err(sqlx::Error::Io(std::io::ErrorKind::TimedOut.into()));
    tokio::time::timeout(limit, statement).await.unwrap_or_else(|_| late())
}

/// How long a connection may take to say that it works.
const PING: std::time::Duration = std::time::Duration::from_secs(3);

/// Whether a connection works and, with `writes`, its server takes any: after a failover it may be one to a standby, or to the
/// old primary that came back as one. One round trip either way, and no session state (PgBouncer).
async fn usable(conn: &mut sqlx::PgConnection, writes: bool) -> sqlx::Result<bool> {
    answered(PING, async {
        if !writes {
            return sqlx::Connection::ping(conn).await.map(|()| true);
        }
        let row = sqlx::raw_sql("SHOW transaction_read_only").fetch_one(conn).await?;
        sqlx::Row::try_get::<String, _>(&row, 0).map(|read_only| read_only == "off")
    })
    .await
}

/// The settings of the services' own pool, without its database ([`pool`]).
pub fn pool_options(cfg: &config::Cluster) -> sqlx::postgres::PgPoolOptions {
    options(cfg, true)
}

/// `writes`: its connections go to a server that takes writes; the pool of a read replica cannot ask for that.
fn options(cfg: &config::Cluster, writes: bool) -> sqlx::postgres::PgPoolOptions {
    // The other way round: a service whose host vanished in the middle of a transaction would keep its locks until the
    // database's kernel gives the connection up, by default after two hours. PgBouncer has settings of its own for that
    // (deploy/pgbouncer/pgbouncer.ini).
    let lease = cfg.job_lease.as_secs();
    let told = (!cfg.pgbouncer).then(|| {
        format!(
            "SET idle_in_transaction_session_timeout = '{}s'; SET tcp_keepalives_idle = {lease};
             SET tcp_keepalives_interval = 10; SET tcp_keepalives_count = 3",
            2 * lease
        )
    });
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(cfg.db_max_connections)
        .acquire_timeout(std::time::Duration::from_secs(10))
        // sqlx pings every connection before handing it out: one more round trip per query, which doubles the
        // database time once the database is not next door (measured across hosts: docs/BENCHMARK.md, "Real
        // hosts"). A connection in steady use is alive; one idle for a while is still checked first.
        .test_before_acquire(false)
        .before_acquire(move |conn, meta| {
            Box::pin(async move { Ok(meta.idle_for < POOL_IDLE_CHECK || usable(conn, writes).await?) })
        })
        // sqlx pings what comes back to the pool, however long that takes: a dead connection would keep its place. And
        // each would keep the buffers of its largest statement: with the documents in the database three times one.
        .after_release(move |conn, _| {
            sqlx::Connection::shrink_buffers(conn);
            Box::pin(usable(conn, writes))
        })
        .after_connect(move |conn, _| {
            let told = told.clone();
            Box::pin(async move {
                if let Some(settings) = told {
                    // A database that does not take them works without.
                    let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(settings)).execute(conn).await;
                }
                Ok(())
            })
        })
}

/// The schema migrations; run them with [`migrate`], which locks (sqlx's own lock is off, see there). Migrations
/// of a later release already applied are left alone: the previous release still starts on the newer schema (a
/// rolling upgrade, a rollback).
pub static MIGRATOR: sqlx::migrate::Migrator =
    sqlx::migrate::Migrator { locking: false, ignore_missing: true, ..sqlx::migrate!("./migrations") };

/// How long [`migrate`] waits for another process's migrations before it gives up (the process exits; a deploy
/// starts it again).
pub const MIGRATION_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Applies the migrations (all, or up to `target`) and fills in what they need; see [`migrate_with`].
pub async fn migrate(pool: &PgPool, target: Option<i64>) -> Result<usize, String> {
    migrate_with(pool, target, MIGRATION_LOCK_WAIT, true).await
}

/// [`migrate`], waiting at most `wait` for another process's migrations; how many it has applied. Processes that start
/// at once take turns under an advisory lock that is polled, not awaited: sqlx's own lock waits inside a statement, and
/// CREATE INDEX CONCURRENTLY (0010, 0012), run while holding the lock, waits for every older statement to finish, so
/// the two deadlocked. The wait is logged every 10 s. `look_again`: the stored documents are looked through
/// ([`backfill`]) also when there was nothing to apply, which takes the longer the more there are.
pub async fn migrate_with(
    pool: &PgPool,
    target: Option<i64>,
    wait: std::time::Duration,
    look_again: bool,
) -> Result<usize, String> {
    use sqlx::migrate::{Migrate, MigrateError};
    const LOCK: i64 = 0x6173_705f_6d69_6772; // "asp_migr"
    let e = |e: &dyn std::fmt::Display| format!("migrations: {e}");
    let mut conn = pool.acquire().await.map_err(|x| e(&x))?;
    // The lock belongs to this session: the connection is closed afterwards, which releases it, and never goes
    // back to the pool (after an error, or when this future is dropped) holding it.
    conn.close_on_drop();
    let started = std::time::Instant::now();
    let mut told = started;
    while !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
        .bind(LOCK)
        .fetch_one(&mut *conn)
        .await
        .map_err(|x| e(&x))?
    {
        if started.elapsed() >= wait {
            return Err(e(&format!("another process held the migration lock for {} s; giving up", wait.as_secs())));
        }
        if told.elapsed() >= std::time::Duration::from_secs(10) {
            told = std::time::Instant::now();
            tracing::info!(waited_secs = started.elapsed().as_secs(), "waiting for another process's migrations");
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let table = &*MIGRATOR.table_name;
    let apply = async {
        conn.ensure_migrations_table(table).await?;
        let before = conn.list_applied_migrations(table).await?.len();
        match target {
            Some(v) => MIGRATOR.run_to(v, &mut *conn).await?,
            None => MIGRATOR.run(&mut *conn).await?,
        }
        Ok::<_, MigrateError>(conn.list_applied_migrations(table).await?.len() - before)
    };
    // One that runs without a transaction may leave an index half built (docs/OPERATIONS.md, "Migrations").
    let all_or_nothing = |version| MIGRATOR.iter().any(|m| m.version == version && !m.no_tx);
    let ran = match apply.await {
        Ok(applied) if (applied > 0 || look_again) && target.is_none_or(|v| v >= 49) => {
            match backfill(&mut conn).await {
                // The next start has nothing to apply, and would not do it again.
                Err(why) if !look_again => {
                    tracing::error!(error = why, "stored documents not looked through: run `fiscenvo-asp migrate`");
                    Ok(applied)
                }
                filled => filled.map(|()| applied),
            }
        }
        Ok(applied) => Ok(applied),
        Err(MigrateError::ExecuteMigration(x, version)) if all_or_nothing(version) => {
            Err(e(&not_applied(&mut conn, &format!("migration {version}"), x).await))
        }
        Err(x @ MigrateError::ExecuteMigration(..)) => {
            Err(format!("{} (docs/OPERATIONS.md, \"Migrations\", says how to go on)", e(&x)))
        }
        Err(x) => Err(e(&x)),
    };
    // Let go of the lock before returning: PostgreSQL ends a session, and lets go of what it holds, some time after the
    // client has closed it. (After an early return or in a cancelled future that is soon enough: close_on_drop.)
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)").bind(LOCK).execute(&mut *conn).await;
    let _ = conn.close().await;
    ran
}

/// Why `what` has failed. A table that somebody else uses is waited for no longer than 5 s (`lock_timeout`), as every
/// request that comes after us waits behind us: then in words for an operator, with who has our tables at this moment
/// and had them before (one of another role, or with `track_activities` off, does not show since when; one that is idle
/// has just let go).
async fn not_applied(conn: &mut sqlx::PgConnection, what: &str, e: sqlx::Error) -> String {
    if !matches!(&e, sqlx::Error::Database(d) if d.code().as_deref() == Some("55P03")) {
        return format!("{what}: {e}");
    }
    let users: Option<String> = sqlx::query_scalar(
        "SELECT string_agg(DISTINCT concat_ws(' since ', coalesce(nullif(a.application_name, ''), a.usename, a.backend_type),
                                              to_char(a.xact_start AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')), ', ')
           FROM pg_locks l
           JOIN pg_class c ON c.oid = l.relation AND c.relnamespace = current_schema()::regnamespace
           JOIN pg_stat_activity a ON a.pid = l.pid AND a.datname = current_database()
          WHERE l.granted AND a.pid <> pg_backend_pid()
            AND (a.xact_start < now() - interval '6 seconds'
                 OR a.xact_start IS NULL AND a.state IS DISTINCT FROM 'idle')",
    )
    .fetch_one(conn)
    .await
    .unwrap_or_default();
    let users = users.map(|u| format!(" (at this moment: {u})")).unwrap_or_default();
    format!(
        "{what} needs a table that somebody else is using, as a rule a backup or a long report{users}. What came before \
         it is done, this step has changed nothing, and the services that run go on: run `fiscenvo-asp migrate` again \
         once that is over"
    )
}

/// Online, idempotent, bounded batched backfills (at most 5 000 rows per transaction, `lock_timeout = '5s'`)
/// for the UAE PASR / DCTCE columns introduced in migrations 0030–0032, and for the attempts of jobs that release 2.0.0
/// queued. Runs outside any `ALTER TABLE` lock so live traffic is never blocked while upgrading from pre-PASR schemas.
async fn backfill(conn: &mut sqlx::PgConnection) -> Result<(), String> {
    use sqlx::Connection;
    const BATCHES: &[(&str, &str)] = &[
        (
            "7-year retention floor",
            "WITH batch AS (
                 SELECT id FROM documents
                  WHERE NOT sandbox
                    AND NOT (direction = 'outbound' AND state = 'rejected')
                    AND (lower(sender) LIKE '0235:%' OR lower(receiver) LIKE '0235:%')
                    AND retain_until < created_at + interval '2562 days'
                  LIMIT 5000
             )
             UPDATE documents d
                SET retain_until = d.created_at + interval '2562 days'
               FROM batch
              WHERE d.id = batch.id",
        ),
        (
            "positive_mls_expected",
            "WITH batch AS (
                 SELECT id FROM documents
                  WHERE direction = 'outbound' AND positive_mls_expected
                    AND (NOT (lower(receiver) LIKE '0235:%' OR receiver LIKE '0248:%' AND sender LIKE '0248:%') OR report_only)
                  LIMIT 5000
             )
             UPDATE documents d
                SET positive_mls_expected = false
               FROM batch
              WHERE d.id = batch.id",
        ),
        (
            "inbound mls_sent_at",
            "WITH batch AS (
                 SELECT d.id,
                        coalesce(pa.accepted_at, j.done_at, jh.done_at) AS sent_at,
                        pa.outcome
                   FROM documents d
                   LEFT JOIN LATERAL (
                        SELECT accepted_at, substring(transmission from 5) AS outcome
                          FROM peer_acceptances
                         WHERE ref_id = d.id AND transmission LIKE 'mls-%'
                         ORDER BY accepted_at ASC
                         LIMIT 1
                   ) pa ON true
                   LEFT JOIN LATERAL (
                        SELECT done_at
                          FROM jobs
                         WHERE kind = 'mls' AND ref_id = d.id AND done_at IS NOT NULL AND last_error IS NULL
                         ORDER BY id DESC
                         LIMIT 1
                   ) j ON pa.accepted_at IS NULL
                   LEFT JOIN LATERAL (
                        SELECT done_at
                          FROM job_history
                         WHERE kind = 'mls' AND ref_id = d.id AND done_at IS NOT NULL AND last_error IS NULL
                         ORDER BY done_at DESC
                         LIMIT 1
                   ) jh ON pa.accepted_at IS NULL AND j.done_at IS NULL
                  WHERE d.direction = 'inbound'
                    AND NOT d.sandbox
                    AND d.mls_sent_at IS NULL
                    AND NOT EXISTS (SELECT 1 FROM jobs oj WHERE oj.kind = 'mls' AND oj.ref_id = d.id AND oj.done_at IS NULL)
                    AND (pa.accepted_at IS NOT NULL
                         OR d.mls_ended_at IS NULL AND coalesce(j.done_at, jh.done_at) IS NOT NULL)
                  LIMIT 5000
             )
             UPDATE documents d
                SET mls_sent_at = batch.sent_at,
                    mls_outcome = coalesce(d.mls_outcome, batch.outcome)
               FROM batch
              WHERE d.id = batch.id",
        ),
        (
            // Stored before 0030 brought the column. A later release fills it itself, and an operator may have ended
            // the status message since: docs/OPERATIONS.md, "Incidents".
            "inbound mls_required",
            "WITH batch AS (
                 SELECT d.id FROM documents d
                  WHERE d.direction = 'inbound'
                    AND NOT d.sandbox
                    AND NOT d.mls_required
                    AND d.mls_sent_at IS NULL
                    AND NOT starts_with(coalesce(d.peer_ap, ''), 'edelivery:')
                    AND d.created_at < (SELECT installed_on FROM _sqlx_migrations WHERE version = 30)
                    AND (d.state = 'rejected'
                         OR EXISTS (SELECT 1 FROM jobs j WHERE j.kind = 'mls' AND j.ref_id = d.id AND j.done_at IS NULL))
                  LIMIT 5000
             )
             UPDATE documents d
                SET mls_required = true
               FROM batch
              WHERE d.id = batch.id",
        ),
        (
            "tdd_withdraw_mls_rejected",
            "WITH batch AS (
                 SELECT d.id FROM documents d
                  WHERE d.tdd_withdraw IS NOT NULL
                    AND d.fta_state = 'rejected'
                    AND NOT d.tdd_withdraw_mls_rejected
                    AND EXISTS (
                        SELECT 1 FROM tdd_attempts a
                         WHERE a.document_id = d.id
                           AND a.kind = 'W'
                           AND a.instance_id = d.tdd_withdraw_instance_id
                           AND a.mls_code = 'RE'
                    )
                  LIMIT 5000
             )
             UPDATE documents d
                SET tdd_withdraw_mls_rejected = true
               FROM batch
              WHERE d.id = batch.id",
        ),
        (
            "tdd_withdraw_requested_at",
            "WITH batch AS (
                 SELECT d.id FROM documents d
                  WHERE d.direction = 'outbound'
                    AND d.mls_rejected
                    AND d.fta_state NOT IN ('not_required', 'withdrawn')
                    AND d.tdd_withdraw_requested_at IS NULL
                    AND (d.tdd_withdraw IS NOT NULL
                         OR EXISTS (SELECT 1 FROM jobs j WHERE j.kind = 'report_withdraw' AND j.ref_id = d.id AND j.done_at IS NULL))
                  LIMIT 5000
             )
             UPDATE documents d
                SET tdd_withdraw_requested_at = coalesce(d.tdd_withdraw_dispatched_at, d.updated_at, d.created_at)
               FROM batch
              WHERE d.id = batch.id",
        ),
        (
            "tdd_attempts (S/F/R)",
            "WITH batch AS (
                 SELECT d.id,
                        d.tdd_attempt,
                        CASE
                            WHEN d.tdd_attempt > 0 THEN 'R'
                            WHEN d.direction = 'inbound' AND d.state = 'rejected' THEN 'F'
                            ELSE 'S'
                        END AS kind,
                        CASE
                            WHEN d.tdd_attempt = 0 THEN 'tdd'
                            ELSE 'tdd-r-' || d.tdd_attempt
                        END AS tx_key,
                        d.tdd_instance_id,
                        coalesce(d.tdd_as4_message_id, pa.as4_message_id) AS as4_message_id,
                        coalesce(d.tdd_ref_digests, pa.ref_digests) AS ref_digests,
                        coalesce(d.tdd_peer_ap, pa.peer_ap) AS peer_ap,
                        d.tdd,
                        d.tdd_receipt,
                        coalesce(d.tdd_dispatched_at, d.tdd_sent_at, pa.accepted_at, d.created_at) AS dispatched_at,
                        coalesce(d.tdd_sent_at, pa.accepted_at) AS sent_at,
                        CASE
                            WHEN d.fta_mls_rejected THEN 'RE'
                            WHEN d.fta_state = 'accepted' AND d.tdd_withdraw IS NULL THEN 'AP'
                            ELSE NULL
                        END AS mls_code,
                        d.created_at
                   FROM documents d
                   LEFT JOIN peer_acceptances pa
                     ON pa.ref_id = d.id
                    AND pa.transmission = CASE WHEN d.tdd_attempt = 0 THEN 'tdd' ELSE 'tdd-r-' || d.tdd_attempt END
                  WHERE d.tdd IS NOT NULL
                    AND d.tdd_instance_id IS NOT NULL
                    AND NOT EXISTS (
                        SELECT 1 FROM tdd_attempts a
                         WHERE (a.document_id = d.id
                                AND a.transmission_key = CASE WHEN d.tdd_attempt = 0 THEN 'tdd' ELSE 'tdd-r-' || d.tdd_attempt END)
                            OR a.instance_id = d.tdd_instance_id
                    )
                  LIMIT 5000
             )
             INSERT INTO tdd_attempts (
                 document_id, attempt_no, kind, transmission_key, instance_id,
                 as4_message_id, ref_digests, peer_ap, xml, receipt,
                 dispatched_at, sent_at, mls_code, created_at
             )
             SELECT id, tdd_attempt, kind, tx_key, tdd_instance_id,
                    as4_message_id, ref_digests, peer_ap, tdd, tdd_receipt,
                    dispatched_at, sent_at, mls_code, created_at
               FROM batch
             ON CONFLICT DO NOTHING",
        ),
        (
            "tdd_attempts (W)",
            "WITH batch AS (
                 SELECT d.id,
                        d.tdd_withdraw_attempt,
                        CASE
                            WHEN d.tdd_withdraw_attempt = 0 THEN 'tdd-w'
                            ELSE 'tdd-w-' || d.tdd_withdraw_attempt
                        END AS tx_key,
                        d.tdd_withdraw_instance_id,
                        coalesce(d.tdd_withdraw_as4_message_id, pa.as4_message_id) AS as4_message_id,
                        coalesce(d.tdd_withdraw_ref_digests, pa.ref_digests) AS ref_digests,
                        coalesce(d.tdd_withdraw_peer_ap, pa.peer_ap) AS peer_ap,
                        d.tdd_withdraw,
                        d.tdd_withdraw_receipt,
                        coalesce(d.tdd_withdraw_dispatched_at, d.tdd_withdraw_sent_at, pa.accepted_at, d.updated_at, d.created_at) AS dispatched_at,
                        coalesce(d.tdd_withdraw_sent_at, pa.accepted_at) AS sent_at,
                        CASE
                            WHEN d.tdd_withdraw_mls_rejected THEN 'RE'
                            WHEN d.fta_state = 'withdrawn' THEN 'AP'
                            ELSE NULL
                        END AS mls_code,
                        coalesce(d.tdd_withdraw_requested_at, d.updated_at, d.created_at) AS created_at
                   FROM documents d
                   LEFT JOIN peer_acceptances pa
                     ON pa.ref_id = d.id
                    AND pa.transmission = CASE WHEN d.tdd_withdraw_attempt = 0 THEN 'tdd-w' ELSE 'tdd-w-' || d.tdd_withdraw_attempt END
                  WHERE d.tdd_withdraw IS NOT NULL
                    AND d.tdd_withdraw_instance_id IS NOT NULL
                    AND NOT EXISTS (
                        SELECT 1 FROM tdd_attempts a
                         WHERE (a.document_id = d.id
                                AND a.transmission_key = CASE WHEN d.tdd_withdraw_attempt = 0 THEN 'tdd-w' ELSE 'tdd-w-' || d.tdd_withdraw_attempt END)
                            OR a.instance_id = d.tdd_withdraw_instance_id
                    )
                  LIMIT 5000
             )
             INSERT INTO tdd_attempts (
                 document_id, attempt_no, kind, transmission_key, instance_id,
                 as4_message_id, ref_digests, peer_ap, xml, receipt,
                 dispatched_at, sent_at, mls_code, created_at
             )
             SELECT id, tdd_withdraw_attempt, 'W', tx_key, tdd_withdraw_instance_id,
                    as4_message_id, ref_digests, peer_ap, tdd_withdraw, tdd_withdraw_receipt,
                    dispatched_at, sent_at, mls_code, created_at
               FROM batch
             ON CONFLICT DO NOTHING",
        ),
        (
            // (The first attempt was a moment after a job was queued, as far as anybody knows.)
            "attempts of what is tried until it arrives (pipeline::JOB_MLS, JOB_REPORT, JOB_REPORT_WITHDRAW, JOB_IRAS)",
            "WITH batch AS (
                 SELECT id FROM jobs
                  WHERE done_at IS NULL AND kind IN ('mls', 'report', 'report_withdraw', 'iras') AND max_attempts < 1500
                  LIMIT 5000
             )
             UPDATE jobs j SET max_attempts = 1500,
                    first_attempt_at = CASE WHEN attempts + woken > 0 THEN coalesce(first_attempt_at, created_at) END
               FROM batch WHERE j.id = batch.id",
        ),
    ];
    for &(name, sql) in BATCHES {
        let batch = async |conn: &mut sqlx::PgConnection| {
            let mut tx = conn.begin().await?;
            sqlx::query("SET LOCAL lock_timeout = '5s'").execute(&mut *tx).await?;
            let n = sqlx::query(sql).execute(&mut *tx).await?.rows_affected();
            tx.commit().await.map(|()| n)
        };
        let mut total = 0u64;
        loop {
            match batch(conn).await {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) => return Err(not_applied(conn, &format!("backfill {name}"), e).await),
            }
        }
        if total > 0 {
            tracing::info!(backfill = name, rows = total, "online backfill completed");
        }
    }
    Ok(())
}

/// Checks that every migration this binary knows is applied and succeeded. Extra migrations of a newer release
/// (including an unfinished one, which is logged as a warning) are left alone so a rolling upgrade or rollback
/// still starts.
async fn check_schema(db: &PgPool) -> Result<(), String> {
    let latest = MIGRATOR.iter().map(|m| m.version).max().unwrap_or(0);
    let known: std::collections::HashSet<i64> = MIGRATOR.iter().map(|m| m.version).collect();
    let rows: Vec<(i64, bool)> = match sqlx::query_as("SELECT version, success FROM _sqlx_migrations")
        .fetch_all(db)
        .await
    {
        Ok(rows) => rows,
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("42P01") => {
            return Err(format!(
                "the database schema is older than version {latest}: run `fiscenvo-asp migrate` first (docs/DEPLOYMENT.md)"
            ));
        }
        Err(e) => return Err(format!("database schema check: {e}")),
    };
    if let Some((dirty, _)) = rows.iter().find(|(v, ok)| !ok && known.contains(v)) {
        return Err(format!("database migration {dirty} did not finish: inspect `_sqlx_migrations` before starting"));
    }
    for (v, _) in rows.iter().filter(|(v, ok)| !ok && !known.contains(v)) {
        tracing::warn!(
            version = v,
            "unknown newer database migration did not finish; starting anyway for rollback compatibility"
        );
    }
    let applied: std::collections::HashSet<i64> = rows.into_iter().filter(|(_, ok)| *ok).map(|(v, _)| v).collect();
    if let Some(missing) = MIGRATOR.iter().map(|m| m.version).find(|v| !applied.contains(v)) {
        return Err(format!(
            "the database schema is missing migration {missing} (needs version {latest}): run `fiscenvo-asp migrate` first (docs/DEPLOYMENT.md)"
        ));
    }
    Ok(())
}

/// Without a country's settings nothing is reported to its authority, nor resubmitted or withdrawn there: refused on a
/// database that ever had one of its participants (the row stays when it is removed), and while a report waits.
async fn no_open_duties(db: &PgPool, cfg: &Config) -> Result<(), String> {
    for a in corner5::AUTHORITIES.iter().filter(|a| !cfg.reports_to(a)) {
        let owed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM participants p JOIN clients c ON c.id = p.client_id
                             WHERE ($1 = ANY(p.specifications) OR $3 AND p.scheme = $2) AND NOT c.sandbox)
                 OR EXISTS (SELECT 1 FROM jobs j JOIN documents d ON d.id = j.ref_id
                             WHERE j.done_at IS NULL AND j.kind IN ('report', 'report_withdraw')
                               AND starts_with(CASE d.direction WHEN 'outbound' THEN d.sender ELSE d.receiver END, $2 || ':'))",
        )
        .bind(a.specification)
        .bind(a.scheme)
        // In production nobody of the country is taken on without its reports (`api::create_participant`).
        .bind(cfg.stage == config::Stage::Production)
        .fetch_one(db)
        .await
        .map_err(|e| format!("tax reporting check: {e}"))?;
        if owed {
            return Err(match a.specification {
                Some(s) => format!(
                    "PEPPOL_SPECIFICATIONS leaves out {s}, but this database has or had participants of scheme {}, whose documents may still need the {}, or open report jobs: keep {s}",
                    a.scheme, a.name
                ),
                None => format!(
                    "{} is not set, but this database has or had participants of scheme {}, whose documents go to the {}, or open report jobs: keep it",
                    a.setting, a.scheme, a.name
                ),
            });
        }
    }
    for (setting, connected, job, specification, country) in [
        ("MYINVOIS_CLIENT_ID", cfg.myinvois.is_some(), pipeline::JOB_CLEAR.0, "pint-my", "MY"),
        ("IRAS_REPORTING", cfg.iras.is_some(), pipeline::JOB_IRAS.0, "pint-sg", "SG"),
    ] {
        let owed: bool = !connected
            && sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM participants p JOIN clients c ON c.id = p.client_id
                                 WHERE p.tax_id <> $1 AND $2 = ANY(p.specifications) AND p.country = $4 AND p.status <> 'deleted' AND NOT c.sandbox)
                     OR EXISTS (SELECT 1 FROM jobs WHERE done_at IS NULL AND kind = $3)
                     OR $4 = 'SG' AND EXISTS (SELECT 1 FROM documents WHERE fta_state = 'pending' AND starts_with(sender, '0195:')
                                                 AND direction = 'outbound' AND state <> 'failed')",
            )
            .bind(myinvois::EXEMPT)
            .bind(specification)
            .bind(job)
            .bind(country)
            .fetch_one(db)
            .await
            .map_err(|e| format!("tax authority check: {e}"))?;
        if owed {
            return Err(format!(
                "{setting} is not set, but this database has {specification} participants with a tax_id, or open `{job}` jobs: keep it until they are done and every such participant is `exempt` (fiscenvo-asp participant-tax-id)"
            ));
        }
    }
    Ok(())
}

impl AppState {
    /// CPU work on a whole document, off the async runtime, on as many threads as there are processors at most: a thread
    /// goes on when its request has timed out, but one that gives up while it waits for its turn has cost nothing.
    pub async fn compute<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
        let turn = self.processors.clone().acquire_owned().await.map_err(|e| e.to_string())?;
        let task = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            work()
        });
        task.await.map_err(|e| format!("validation task: {e}"))
    }

    /// Room for a stored document of `bytes` ([`AppState::size_of`]), which takes several times that while it is
    /// opened, sent, reported or handed out: a process has so many of them in hand at once
    /// (`Config::documents_in_hand`), small ones not counted. None: not now.
    pub fn room(&self, bytes: usize) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.room.clone().try_acquire_many_owned(self.share(bytes)).ok()
    }

    /// The same, once there is some. Whoever waits is served in turn, before anybody who asks for [`AppState::room`].
    pub async fn wait_for_room(&self, bytes: usize) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.room.clone().acquire_many_owned(self.share(bytes)).await.ok()
    }

    /// The size of a stored document, whose row says `bytes`. That of one which release 2.0.1 has stored, or stores
    /// while the services are rolled, says nothing: then as much as lies in the row or in the object store. One of
    /// which nobody can tell counts as larger than all.
    pub async fn size_of(&self, id: uuid::Uuid, bytes: Option<i32>) -> usize {
        if let Some(bytes) = bytes {
            return bytes as usize;
        }
        let sql =
            concat!("SELECT ", blob::unless_large!("payload"), ", octet_length(payload) FROM documents WHERE id = $1");
        let stored: Result<(Vec<u8>, i32), _> = sqlx::query_as(sql).bind(id).fetch_one(&self.db).await;
        match stored {
            Ok((column, bytes)) => self.blobs.size(&column, bytes as usize).await.unwrap_or(usize::MAX),
            Err(_) => usize::MAX,
        }
    }

    /// The same for a received document, which is about to be unpacked.
    async fn wait_to_unpack(&self, bytes: usize) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.unpacked.clone().acquire_many_owned(self.share(bytes)).await.ok()
    }

    /// (One that is larger than all of it, from before the setting was lowered, has it alone.)
    fn share(&self, bytes: usize) -> u32 {
        if bytes <= server::ANSWER_PIECE { 0 } else { bytes.min(self.cfg.documents_in_hand()) as u32 }
    }

    /// The message is built and goes out: from here on it takes about its size, no longer several times that. A
    /// receiver that hangs keeps it for minutes, and the documents for others must not have to wait for that.
    fn on_its_way(room: &mut tokio::sync::OwnedSemaphorePermit) {
        drop(room.split(room.num_permits() / 4 * 3));
    }

    /// Connects for `service`. The all-in-one process and `fiscenvo-asp migrate` apply the migrations (under a lock, so
    /// concurrent starts are safe; through PgBouncer run `migrate` against the database directly); the scaled services
    /// and the other operator commands only check the schema is current. What an older release has stored is looked
    /// through by whoever has applied one, and by `migrate` each time: every start would take the longer the more
    /// documents there are.
    pub async fn connect(cfg: Config, service: Service) -> Result<AppState, String> {
        let db = pool(&cfg.database_url, &cfg.cluster).await?;
        let mut migrated = 0;
        if matches!(service, Service::All | Service::Migrate) {
            let apply =
                async |db: &PgPool| migrate_with(db, None, MIGRATION_LOCK_WAIT, service == Service::Migrate).await;
            if cfg.cluster.pgbouncer {
                // The migration lock is a session lock: through transaction pooling it can land on one server
                // connection and its release on another, and stay held there (the next release's migrate waits).
                let direct = cfg.cluster.database_direct_url.as_ref().map(|u| u.0.as_str()).ok_or(
                    "DATABASE_PGBOUNCER=on: migrations must reach the database itself; set DATABASE_DIRECT_URL (docs/DEPLOYMENT.md)",
                )?;
                let one = config::Cluster { pgbouncer: false, db_max_connections: 1, ..cfg.cluster.clone() };
                let d = pool(direct, &one).await?;
                migrated = apply(&d).await?;
                d.close().await;
            } else {
                migrated = apply(&db).await?;
            }
        } else {
            check_schema(&db).await?;
        }
        if !matches!(service, Service::Migrate | Service::Cli) {
            no_open_duties(&db, &cfg).await?;
        }
        let read_db = match &cfg.cluster.database_read_url {
            Some(url) if service.reads_replica() => open(&url.0, options(&cfg.cluster, false)).await?,
            _ => db.clone(),
        };
        let mut st = AppState::build(cfg, service, db, read_db)?;
        st.migrated = migrated;
        if st.cfg.validator_url.is_none() {
            let enabled = &st.cfg.specifications;
            if matches!(service, Service::All | Service::Migrate) {
                rules::fetch(&st.db, st.http.client()?, enabled).await?;
            }
            if service.takes_bodies() {
                st.rules = Arc::new(rules::load(&st.db, enabled).await?);
            }
        }
        Ok(st)
    }

    /// Compatibility for tests and tools: everything in one process on one pool.
    pub async fn new(cfg: Config) -> Result<AppState, String> {
        AppState::connect(cfg, Service::All).await
    }

    pub fn with_pool(cfg: Config, db: PgPool) -> Result<AppState, String> {
        AppState::build(cfg, Service::All, db.clone(), db)
    }

    pub fn build(cfg: Config, service: Service, db: PgPool, read_db: PgPool) -> Result<AppState, String> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let ap_cert = Cert::chain_from_pem(&cfg.ap_cert_pem)
            .map_err(|e| format!("AP certificate: {e}"))?
            .into_iter()
            .next()
            .ok_or("AP certificate: no certificate in PEPPOL_AP_CERT_PATH")?;
        let ap = cfg
            .ap_key_pem
            .as_deref()
            .map(|k| Credentials::from_pem(&cfg.ap_cert_pem, k).map(Arc::new))
            .transpose()
            .map_err(|e| format!("AP certificate: {e}"))?;
        if ap.is_none() && service.needs_ap_key() {
            return Err("PEPPOL_AP_KEY_PATH is required".into());
        }
        let ap_second = cfg
            .ap_second_pem
            .as_ref()
            .map(|(c, k)| Credentials::from_pem(c, k).map(Arc::new))
            .transpose()
            .map_err(|e| format!("second AP certificate: {e}"))?;
        let smp = match (&cfg.smp_cert_pem, &cfg.smp_key_pem) {
            (Some(c), Some(k)) => {
                Some(Arc::new(Credentials::from_pem(c, k).map_err(|e| format!("SMP certificate: {e}"))?))
            }
            _ => None,
        };
        let sml_http = match (&cfg.smp_cert_pem, &cfg.smp_key_pem, &cfg.sml_smp_id) {
            (Some(c), Some(k), Some(_)) => {
                let mut builder = net::builder(cfg.allow_private_network, cfg.http_timeout).identity(
                    reqwest::Identity::from_pem(format!("{c}\n{k}").as_bytes())
                        .map_err(|e| format!("SMP client certificate: {e}"))?,
                );
                if let Some(pem) = &cfg.sml_test_ca_pem {
                    if cfg.stage != config::Stage::Test {
                        return Err("SML_TEST_CA_PATH is a test-stage setting".into());
                    }
                    builder = builder.add_root_certificate(
                        reqwest::Certificate::from_pem(pem.as_bytes()).map_err(|e| format!("SML_TEST_CA_PATH: {e}"))?,
                    );
                }
                Some(builder.build().map_err(|e| e.to_string())?)
            }
            _ => None,
        };
        let ap_trust = cfg
            .ap_trust_roots_pem
            .as_deref()
            .map(TrustStore::from_pem)
            .transpose()
            .map_err(|e| format!("AP CA: {e}"))?;
        let smp_trust = cfg
            .smp_trust_roots_pem
            .as_deref()
            .map(TrustStore::from_pem)
            .transpose()
            .map_err(|e| format!("SMP CA: {e}"))?;
        if ap_trust.is_none() {
            tracing::warn!("PEPPOL_TRUST_ANY: any access point certificate is trusted (test stage only)");
        }
        // The second pair of a renewal is the other one, and of the same CA. Outside its validity it is not used.
        let second = ap_second.as_ref().map(|s| &s.cert);
        if second == Some(&ap_cert) {
            return Err("PEPPOL_AP_SECOND_CERT_PATH holds the certificate of PEPPOL_AP_CERT_PATH: during a renewal one is the old, the other the new one (docs/OPERATIONS.md, \"Certificate rotation\")".into());
        }
        let unused = second.and_then(transport::outside_validity);
        if let Some(why) = &unused {
            tracing::warn!("PEPPOL_AP_SECOND_CERT_PATH is not used: {why}");
        } else if let Some(cert) = second {
            // The runbook waits for this line before it goes on: a misspelt setting would say nothing.
            tracing::info!(serial = cert.serial_decimal(), "PEPPOL_AP_SECOND_CERT_PATH is used");
        }
        // Production refuses development certificates: ours must chain to the configured Peppol CAs.
        if cfg.stage == config::Stage::Production {
            if smp.is_some() && cfg.ap_contact_url.is_none() {
                tracing::warn!(
                    "AP_CONTACT_URL is not set: other providers do not find whom to call in our SMP's entries"
                );
            }
            let now = now_secs();
            if let Some(t) = &ap_trust {
                t.verify(&ap_cert, now, None).map_err(|e| {
                    format!("PEPPOL_AP_CERT_PATH does not chain to PEPPOL_AP_TRUST_ROOTS_PATH (a development or expired certificate?): {e}")
                })?;
                // One that is not valid yet is used as soon as it is, without another start.
                if let Some(second) = second.filter(|s| now < s.validity().1) {
                    t.verify(second, now.max(second.validity().0), None).map_err(|e| {
                        format!("PEPPOL_AP_SECOND_CERT_PATH does not chain to PEPPOL_AP_TRUST_ROOTS_PATH: {e}")
                    })?;
                }
            }
            if let (Some(t), Some(s)) = (&smp_trust, &smp) {
                t.verify(&s.cert, now, None).map_err(|e| {
                    format!("SMP_CERT_PATH does not chain to PEPPOL_SMP_TRUST_ROOTS_PATH (a development or expired certificate?): {e}")
                })?;
            }
        }
        let lookup = transport::Lookup::from_config(&cfg.directory, &cfg.dns_servers)?;
        let spid = std::env::var("PEPPOL_SPID")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| pipeline::spid_from_cn(&ap_cert.common_name().unwrap_or_default()));
        let host = std::env::var("HOSTNAME").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "asp".into());
        let instance: Arc<str> = format!("{host}-{}", crypto::hex(&crypto::random_bytes::<4>())).into();
        Ok(AppState {
            processors: Arc::new(tokio::sync::Semaphore::new(
                std::thread::available_parallelism().map_or(2, std::num::NonZero::get),
            )),
            room: Arc::new(tokio::sync::Semaphore::new(cfg.documents_in_hand())),
            unpacked: Arc::new(tokio::sync::Semaphore::new(cfg.documents_in_hand())),
            line: Default::default(),
            vault: crypto::Vault::new(cfg.archive_keys.clone()),
            blobs: blob::Blobs::new(&cfg.cluster.blob_store, cfg.http_timeout),
            http: net::Peppol::new(net::client(cfg.allow_private_network, cfg.http_timeout)),
            webhook_http: net::client(cfg.allow_private_network, std::time::Duration::from_secs(15)),
            local_http: net::client(true, cfg.http_timeout),
            cache: cache::Cache::new(cfg.cluster.cache_local_entries),
            service,
            instance,
            db,
            read_db,
            sml_http,
            ap_cert,
            ap,
            ap_second,
            smp,
            ap_trust,
            smp_trust,
            rules: Default::default(),
            lookup: Arc::new(lookup),
            local_limiter: Default::default(),
            lines: Default::default(),
            metrics: Default::default(),
            wake: Default::default(),
            draining: Default::default(),
            migrated: 0,
            spid,
            cfg: Arc::new(cfg),
        })
    }

    /// The access point's credentials, for the services that have them.
    pub fn ap_creds(&self) -> Result<Arc<Credentials>, String> {
        self.ap.clone().ok_or_else(|| format!("the {} service has no access point key", self.service.name()))
    }
}

async fn healthz() -> &'static str {
    "ok"
}

/// `/readyz` answers within this time. Its query waits in the same queue for a connection as the requests: longer than the
/// second that a probe waits by default, so the probes of deploy/k8s wait a little longer than this.
pub const READY_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

/// Ready when not draining and, in time, the database takes writes and its read replica (when the service uses one) and the
/// object store (where used) answer.
async fn readyz(State(st): State<AppState>) -> impl IntoResponse {
    let draining = || st.draining.load(std::sync::atomic::Ordering::Relaxed);
    let mut asked = "database unavailable";
    let answer = if draining() { Ok(Ok(())) } else { tokio::time::timeout(READY_WITHIN, ready(&st, &mut asked)).await };
    match answer {
        // (Also when the signal has come while the database was asked.)
        _ if draining() => (StatusCode::SERVICE_UNAVAILABLE, "draining"),
        Ok(Ok(())) => (StatusCode::OK, "ready"),
        Ok(Err(why)) => (StatusCode::SERVICE_UNAVAILABLE, why),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, asked),
    }
}

/// `asked`: what to say when somebody never answers.
async fn ready(st: &AppState, asked: &mut &'static str) -> Result<(), &'static str> {
    let primary = async { usable(&mut *st.db.acquire().await?, true).await };
    match primary.await {
        Ok(true) => {}
        Ok(false) => return Err("the database takes no writes"),
        Err(_) => return Err(*asked),
    }
    if !Arc::ptr_eq(&st.read_db.connect_options(), &st.db.connect_options()) {
        *asked = "read replica unavailable";
        sqlx::query("SELECT 1").execute(&st.read_db).await.map_err(|_| *asked)?;
    }
    *asked = "object store unavailable";
    if st.service != Service::Smp {
        // (One that never answers is named, too.)
        let store = tokio::time::timeout(READY_WITHIN * 4 / 5, st.blobs.ready()).await;
        if let Err(why) = store.unwrap_or_else(|_| Err("no answer".into())) {
            // Once a minute: probes ask every few seconds.
            static TOLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let minute = now_secs() / 60;
            if TOLD.swap(minute, std::sync::atomic::Ordering::Relaxed) != minute {
                tracing::warn!(error = why, "not ready: object store unavailable");
            }
            return Err(*asked);
        }
    }
    Ok(())
}

/// The certificates that this process uses, by the names of their gauge. Not the second one of the access point: it ends
/// without anybody having to act.
pub(crate) fn certificates(st: &AppState) -> Vec<(String, &Cert)> {
    let signer = st.cfg.myinvois.as_ref().and_then(|c| c.signer.as_ref());
    let own =
        [("ap", Some(&st.ap_cert)), ("smp", st.smp.as_ref().map(|s| &s.cert)), ("myinvois", signer.map(|s| &s.cert))];
    let own = own.into_iter().filter_map(|(which, cert)| Some((which.to_string(), cert?)));
    own.chain(st.cfg.edelivery.iter().flat_map(|p| p.certs())).collect()
}

async fn metrics_text(State(st): State<AppState>) -> impl IntoResponse {
    let queue = if st.service.runs_jobs() {
        metrics::queue(&st.db, st.cfg.cluster.fta_reporting_deadline, st.cfg.cluster.mls_deadline).await
    } else {
        None
    };
    // (A database that does not answer is waited for once.)
    let answers = queue.is_some();
    let mut out = st.metrics.render(st.service.name(), queue);
    metrics::render_certificates(&certificates(&st), &mut out);
    if answers && let Ok(end_users) = end_user::to_do(&st).await {
        metrics::render_end_users(end_users, &mut out);
    }
    if answers && let Ok(overdue) = ops::removals_overdue(&st).await {
        metrics::render_removals(overdue, &mut out);
    }
    out.push_str(&format!(
        "# HELP asp_log_lines_dropped_total Log lines that could not be written (full disk, closed stderr)\n# TYPE asp_log_lines_dropped_total counter\nasp_log_lines_dropped_total {}\n",
        LOG_LINES_DROPPED.load(std::sync::atomic::Ordering::Relaxed)
    ));
    ([(axum::http::header::CONTENT_TYPE, "text/plain; version=0.0.4")], out)
}

/// Health, readiness and metrics: an internal listener, never exposed publicly.
pub fn ops_router(st: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics_text))
        .with_state(st)
}

/// The client API also answers health checks (for load balancers in front of it). Answers carry client data
/// and stored, client-supplied XML: never sniffed, rendered, framed, cached or leaked in a Referer (only the
/// public documents, `api::public_doc`, may be cached).
pub fn api_app(st: AppState) -> Router {
    use axum::http::{HeaderName, HeaderValue, header};
    use tower_http::set_header::SetResponseHeaderLayer;
    // Partner routes (`partner`) and the sandbox's own (`sandbox`) are separate trees; requests with a sandbox key
    // run out of reach of the Peppol network (`sandbox::scope`).
    let routes = api::router(st.clone()).merge(partner::router(st.clone())).merge(sandbox::router(st.clone()));
    let limited = limit(
        routes.layer(axum::middleware::from_fn(sandbox::scope)).layer(axum::middleware::from_fn(limits::release_after)),
        &st,
        st.cfg.max_document_bytes,
    );
    let mut app = limited.route("/healthz", get(healthz)).layer(axum::middleware::from_fn(trace::middleware));
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; frame-ancestors 'none'"),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        let name: HeaderName = name;
        app = app.layer(SetResponseHeaderLayer::overriding(name, HeaderValue::from_static(value)));
    }
    // Only the public documents (`api::public_doc`) set their own; every other answer is no-store.
    app.layer(SetResponseHeaderLayer::if_not_present(header::CACHE_CONTROL, HeaderValue::from_static("no-store")))
}

/// Marks an answer that may be replaced by `503` when the answers in memory are at their limit: its request
/// stored nothing (as every GET and HEAD), so the client can simply ask again.
#[derive(Clone, Copy)]
pub struct Repeatable;

/// Marks an answer whose bytes are static, shared by every request (the OpenAPI document): it holds no memory of
/// its own, so it takes nothing from the answers' budget.
#[derive(Clone, Copy)]
pub struct Shared;

/// The authenticated account (`client:<id>` or `partner:<id>`) an answer belongs to: set by
/// [`limits::release_after`] so one account can hold at most its share of the listener's answer budget.
#[derive(Clone)]
pub struct Account(pub Arc<str>);

/// The limits of a public listener, in this order:
/// * a declared body over `max_body` is refused before anything else (`api::refuse_oversized`), holding no
///   request slot;
/// * at most MAX_CONCURRENT_REQUESTS requests at once (more get 503 at once, holding no connection slot in a
///   queue); a streamed answer (an export) keeps its request slot until it has been sent;
/// * at most MAX_BODY_BYTES_IN_FLIGHT bytes of request bodies in memory at once, reserved as they arrive (a
///   slow sender holds only what it has sent) and given back when the handler is done; a request that finds
///   them used up gets 503;
/// * as many bytes of answers over 64 KiB (`server::ANSWER_PIECE`, static `Shared` ones aside) waiting for their
///   peers, held until each has been taken: an idle account (`Account`) may take one answer of any size (of those
///   larger than the budget there is one at a time), and further concurrent answers stay within one quarter per
///   account; one that does not fit gets 503 when it is `Repeatable` (or answers a GET or HEAD), and otherwise keeps
///   its request slot until it has been sent;
/// * each request within REQUEST_TIMEOUT_SECS, body upload included (a slow sender is cut off), else 408; so is a body that
///   the listener has given up for arriving too slowly (`server::MinRate`).
///
/// Slow request heads and bodies, and peers that stop reading answers or read them too slowly, are cut off by
/// the listener itself (`server`).
pub fn limit<S: Clone + Send + Sync + 'static>(router: Router<S>, st: &AppState, max_body: usize) -> Router<S> {
    let permits = Arc::new(tokio::sync::Semaphore::new(st.cfg.max_concurrent_requests));
    let total = st.cfg.cluster.max_body_bytes_in_flight;
    // (By a byte more than all of it `api::refuse_oversized` shows that a body without a length is too long. The largest AS4
    // message may take all of it.)
    let budget = Arc::new(tokio::sync::Semaphore::new(total + 1));
    let answers = server::AnswerBudget::new(total, (total / 4).max(1));
    let timeout = st.cfg.request_timeout;
    let metrics = st.metrics.clone();
    router
        .layer(axum::middleware::from_fn(move |req: Request, next: Next| {
            let (permits, budget, answers, metrics) =
                (permits.clone(), budget.clone(), answers.clone(), metrics.clone());
            async move {
                let Ok(permit) = permits.try_acquire_owned() else {
                    metrics::inc(&metrics.requests_shed);
                    return busy(StatusCode::SERVICE_UNAVAILABLE, "too many requests at once; retry shortly");
                };
                let safe = matches!(*req.method(), axum::http::Method::GET | axum::http::Method::HEAD);
                let (req, reserved) = server::reserve_body(req, budget);
                let res = match tokio::time::timeout(timeout, next.run(req)).await {
                    Ok(r) => r,
                    Err(_) => busy(StatusCode::REQUEST_TIMEOUT, "the request took too long"),
                };
                if reserved.exceeded() {
                    metrics::inc(&metrics.requests_shed);
                    return busy(StatusCode::SERVICE_UNAVAILABLE, "too much request data at once; retry shortly");
                }
                // The handler saw a body it could not read and says 400, which clients take for a final answer.
                if reserved.too_slow() {
                    return busy(StatusCode::REQUEST_TIMEOUT, "the request arrived too slowly; send it again");
                }
                let size = axum::body::HttpBody::size_hint(res.body()).exact();
                if size.is_some_and(|n| n <= server::ANSWER_PIECE as u64) || res.extensions().get::<Shared>().is_some()
                {
                    return res;
                }
                let owner = res.extensions().get::<Account>().map(|a| a.0.clone());
                let room = size.and_then(|n| usize::try_from(n).ok()).and_then(|n| answers.try_take(owner, n));
                match (size, room) {
                    (Some(_), Some(room)) => res.map(|b| server::holding(b, room)),
                    (Some(_), None) if safe || res.extensions().get::<Repeatable>().is_some() => {
                        metrics::inc(&metrics.requests_shed);
                        busy(StatusCode::SERVICE_UNAVAILABLE, "too much answer data at once; retry shortly")
                    }
                    _ => res.map(|b| server::holding(b, permit)),
                }
            }
        }))
        .layer(axum::middleware::from_fn_with_state(
            (max_body, st.cfg.cluster.header_read_timeout),
            api::refuse_oversized,
        ))
}

fn busy(code: StatusCode, msg: &'static str) -> Response {
    (code, [(axum::http::header::RETRY_AFTER, "5")], msg).into_response()
}

/// The connection limits of every listener (`server`).
pub fn conn_limits(cfg: &Config) -> server::Limits {
    server::Limits {
        header_read_timeout: cfg.cluster.header_read_timeout,
        max_connections: cfg.cluster.max_connections,
        max_connections_per_ip: cfg.cluster.max_connections_per_ip,
        body_min_rate: cfg.cluster.body_min_rate,
    }
}

async fn listen(
    addr: std::net::SocketAddr,
    app: Router,
    name: &'static str,
    st: AppState,
    stop: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let l = tokio::net::TcpListener::bind(addr).await.map_err(|e| format!("{name} {addr}: {e}"))?;
    tracing::info!(%addr, "{name} listening");
    server::serve(l, app, conn_limits(&st.cfg), st.metrics.clone(), stop).await
}

/// SIGINT or SIGTERM (what container runtimes send), from this call on.
pub(crate) fn shutdown() -> impl Future<Output = ()> + Send + 'static {
    #[cfg(unix)]
    let (mut int, mut term) = {
        use tokio::signal::unix::{SignalKind, signal};
        (signal(SignalKind::interrupt()).expect("SIGINT"), signal(SignalKind::terminate()).expect("SIGTERM"))
    };
    async move {
        #[cfg(unix)]
        tokio::select! {
            _ = int.recv() => {}
            _ = term.recv() => {}
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// What the listeners have at least to finish the requests in hand, however long the jobs took (SHUTDOWN_DRAIN_SECS
/// where that is less); those of the all-in-one process have no more. With the default settings a process is gone 80 s
/// after the signal at the latest: systemd, Compose and Kubernetes kill it after 90.
const LAST_REQUESTS: std::time::Duration = std::time::Duration::from_secs(15);

/// Runs `service` until a shutdown signal (the all-in-one process runs everything). On the signal readiness fails at
/// once (load balancers notice), and the worker claims nothing more, lets running jobs finish and hands back the leases
/// of those that do not within SHUTDOWN_DRAIN_SECS (and the leader lease). Requests are served all that time, and for
/// SHUTDOWN_DELAY_SECS at least: a job may be sending to this very process, and its clients would meet a closed door
/// for as long as its slowest receiver takes. Then the listeners stop accepting and finish their requests in what is
/// left of SHUTDOWN_DRAIN_SECS, or in [`LAST_REQUESTS`].
///
/// A signal that comes before it is ready ends it, too: the first process of a container does not die of one that it does
/// not handle, and would be killed only after all the time that a stop may take.
pub async fn serve_service(service: Service) -> Result<(), String> {
    let mut signal = Box::pin(shutdown());
    // The first line of its log: which release runs here.
    tracing::info!(service = service.name(), version = env!("CARGO_PKG_VERSION"), "starting");
    let mut connected = std::pin::pin!(async {
        let cfg = Config::from_env_for(service).map_err(|e| e.to_string())?;
        let st = AppState::connect(cfg, service).await?;
        if service == Service::All {
            // Everything in one process: the bucket too, like `migrate`.
            st.blobs.ensure().await?;
        }
        Ok::<_, String>(st)
    });
    let st = tokio::select! {
        st = &mut connected => st?,
        () = &mut signal => {
            // Not in the middle of a migration: an index that is half built would have to be dropped by hand.
            match tokio::time::timeout(LAST_REQUESTS, connected).await {
                Err(_) if service == Service::All => tracing::warn!(
                    "stopped before it was ready, perhaps in the middle of a migration: run `fiscenvo-asp migrate` \
                     before the next start (docs/OPERATIONS.md, \"Migrations\")"
                ),
                _ => tracing::info!("stopped before it was ready"),
            }
            return Ok(());
        }
    };
    run_until(st, signal).await
}

/// Runs `work` until it ends by itself. When it crashes it begins anew: the process would go on answering that it is ready, and
/// send nothing. (The jobs that it had in hand are taken over once their leases are over.)
async fn again<F: std::future::Future<Output = ()>>(what: &str, work: impl Fn() -> F) {
    use futures_util::FutureExt;
    while std::panic::AssertUnwindSafe(work()).catch_unwind().await.is_err() {
        tracing::error!("crashed, and begins anew: {what}");
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

/// [`serve_service`], connected, with any shutdown trigger (tests).
pub async fn run_until(
    st: AppState,
    signal: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    if let Some(endpoint) = &st.cfg.cluster.otlp_endpoint {
        let name = st.cfg.cluster.service_name.clone().unwrap_or_else(|| format!("asp-{}", st.service.name()));
        trace::start_exporter(endpoint, &st.cfg.cluster.otlp_headers.0, &name);
    }
    let (stop_http, http_stopped) = tokio::sync::watch::channel(false);
    let (stop_work, work_stopped) = tokio::sync::watch::channel(false);
    let mut set = tokio::task::JoinSet::new();
    let s = st.service;
    let cfg = st.cfg.clone();
    if cfg.stage == config::Stage::Production {
        for setting in cfg.below_peppol(s) {
            tracing::warn!("{setting} (docs/DEPLOYMENT.md, \"What Peppol asks for\")");
        }
    }
    if matches!(s, Service::All | Service::Api) {
        set.spawn(listen(cfg.api_addr, api_app(st.clone()), "client API", st.clone(), http_stopped.clone()));
    }
    if matches!(s, Service::All | Service::Ap) {
        set.spawn(listen(
            cfg.ap_addr,
            ap::as4_router(st.clone()),
            "AS4 access point",
            st.clone(),
            http_stopped.clone(),
        ));
    }
    if matches!(s, Service::All | Service::Smp) {
        match cfg.smp_addr {
            Some(addr) => {
                set.spawn(listen(addr, ap::smp_router(st.clone()), "SMP", st.clone(), http_stopped.clone()));
            }
            None if s == Service::Smp => return Err("SMP_ADDR is required for the SMP service".into()),
            None => {}
        }
    }
    set.spawn(listen(cfg.ops_addr, ops_router(st.clone()), "ops", st.clone(), http_stopped.clone()));
    let worker = s.runs_jobs().then(|| {
        let st = st.clone();
        let stopped = work_stopped.clone();
        tokio::spawn(async move {
            tokio::join!(
                again("the worker", || jobs::worker(st.clone(), stopped.clone())),
                again("the periodic tasks", || periodic::leader(st.clone(), stopped.clone())),
            );
        })
    });
    // A listener that fails (address in use) stops everything at once; otherwise wait for the signal.
    let failed = tokio::select! {
        _ = signal => None,
        r = set.join_next() => Some(r.map(|r| r.unwrap_or_else(|e| Err(e.to_string()))).unwrap_or(Ok(()))),
    };
    st.draining.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = stop_work.send(true);
    let (drain, mut delay) = (cfg.cluster.shutdown_drain, cfg.cluster.shutdown_delay);
    if failed.is_some() || s == Service::Worker {
        // No load balancer sends anything to a worker.
        delay = std::time::Duration::ZERO;
    }
    if failed.is_some() {
        let _ = stop_http.send(true);
    } else {
        tracing::info!(secs = delay.as_secs(), jobs = worker.is_some(), "draining: readiness fails, still serving");
    }
    let jobs = async {
        let Some(w) = worker else { return std::time::Duration::ZERO };
        let began = std::time::Instant::now();
        // The worker hands its jobs back by itself within the drain time; this is the backstop.
        let abort = w.abort_handle();
        if tokio::time::timeout(drain + std::time::Duration::from_secs(5), w).await.is_err() {
            abort.abort();
        }
        began.elapsed()
    };
    let (took, ()) = tokio::join!(jobs, tokio::time::sleep(delay));
    let _ = stop_http.send(true);
    let least = LAST_REQUESTS.min(drain);
    let left = match s {
        // Nobody else answers meanwhile: one client that fetches its archive would keep all others out for a minute.
        Service::All => least,
        _ => drain.saturating_sub(took).max(least),
    };
    let _ = tokio::time::timeout(left, async { while set.join_next().await.is_some() {} }).await;
    set.abort_all();
    tracing::info!("stopped");
    failed.unwrap_or(Ok(()))
}

/// The entry point of the per-service binaries (`asp-api`, `asp-ap`, `asp-smp`, `asp-worker`).
pub async fn main_for(service: Service) {
    if std::env::args().nth(1).as_deref().is_some_and(|a| matches!(a, "--version" | "-V")) {
        println!("asp-{} {}", service.name(), env!("CARGO_PKG_VERSION"));
        return;
    }
    init_logging(true);
    if let Err(e) = serve_service(service).await {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

/// Log lines that could not be written (a full log disk, a closed stderr): `asp_log_lines_dropped_total`.
pub static LOG_LINES_DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// stderr that never fails: a line that cannot be written is dropped and counted. (tracing-subscriber reports a
/// failed write with `eprintln!`, which panics when stderr itself is what failed: a full log disk would stop
/// the service.)
struct LossyStderr;

impl std::io::Write for LossyStderr {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Ok(lossy_write(&mut std::io::stderr(), buf))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stderr().flush();
        Ok(())
    }
}

/// Writes `buf` to `w`; a failure is counted, never returned.
fn lossy_write(w: &mut impl std::io::Write, buf: &[u8]) -> usize {
    if w.write_all(buf).is_err() {
        LOG_LINES_DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    buf.len()
}

/// JSON logs on stderr (stdout carries command output: keys, ids, report previews), with the trace and span ids of the
/// request or job each line belongs to. Slow statements (sqlx tells of each that takes a second, with all of its SQL)
/// are for the log of a `service`: into the terminal of whoever runs a command comes the answer.
pub fn init_logging(service: bool) {
    let mut filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,sqlx=warn".into());
    if !service {
        filter = filter.add_directive("sqlx::query=off".parse().expect("a directive"));
    }
    let _ = tracing_subscriber::fmt()
        .json()
        .with_current_span(true)
        .with_span_list(false)
        .with_writer(|| LossyStderr)
        .with_env_filter(filter)
        .try_init();
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::atomic::Ordering;

    #[tokio::test(start_paused = true)]
    async fn work_that_crashes_begins_anew() {
        let begun = std::sync::atomic::AtomicU32::new(0);
        super::again("a test", || async {
            assert!(begun.fetch_add(1, Ordering::Relaxed) == 2, "it crashes twice");
        })
        .await;
        assert_eq!(begun.into_inner(), 3);
    }

    #[test]
    fn a_log_line_that_cannot_be_written_is_counted_not_an_error() {
        let before = super::LOG_LINES_DROPPED.load(Ordering::Relaxed);
        let mut full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        assert_eq!(super::lossy_write(&mut full, b"{\"level\":\"INFO\"}\n"), 17);
        assert_eq!(super::LOG_LINES_DROPPED.load(Ordering::Relaxed), before + 1);
        let mut stderr = super::LossyStderr;
        assert_eq!(stderr.write(b"").unwrap(), 0);
        stderr.flush().unwrap();
    }

    #[tokio::test]
    async fn schema_check_reports_database_errors_rather_than_saying_older_schema() {
        let db = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let e = super::check_schema(&db).await.unwrap_err();
        assert!(e.starts_with("database schema check:"), "{e}");
    }
}

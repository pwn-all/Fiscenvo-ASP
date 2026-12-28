//! The operator's commands (`fiscenvo-asp <command>`): run the service, migrate, manage client accounts, API keys
//! and participant verification, partners (`partner::cli`). There is deliberately no HTTP admin API for the
//! operator; partners have their own, narrower one (docs/PARTNERS.md).

use uuid::Uuid;

use crate::config::{Config, Service};
use crate::{AppState, crypto, sml};

pub const USAGE: &str = "usage: (and the partner and account commands below)
  fiscenvo-asp serve             (every service in one process; scaled deployments run asp-api, asp-ap, asp-smp, asp-worker)
  fiscenvo-asp migrate           (applies the database migrations; run once per release, before the services)
  fiscenvo-asp participant-verify <participant-id>   (after checking the client owns the TIN; registers it in the SML)
  fiscenvo-asp participant-tax-id <participant-id> <TIN[:registration number]|GST number|exempt>   (Malaysia: on whose behalf MyInvois validates its documents; Singapore: whose sales go to IRAS)
  fiscenvo-asp participant-directory <participant-id> on|off   (its name and country in the Peppol Directory, or not; `on` again repeats it)
  fiscenvo-asp participants-republish   (after a new access point certificate or address: tells Oman's SMP; ours needs no telling, Malaysia, Singapore and Slovakia hear it from you)
  fiscenvo-asp sml-smp-register <physical-ip>   (uses SML_SMP_ID and SMP_PUBLIC_URL)
  fiscenvo-asp sml-smp-read <physical-ip>
  fiscenvo-asp sml-smp-update <physical-ip>
  fiscenvo-asp sml-smp-delete
  fiscenvo-asp sml-address-register      our own address (0242:<SPID>), for the status messages sent to us
  fiscenvo-asp sml-address-delete
  fiscenvo-asp participant-migrate-out <participant-id> [key-file]   (prints a generated key if omitted)
  fiscenvo-asp participant-migrate-in <participant-id> <key-file>   (after verifying the TIN)
  fiscenvo-asp participant-migrate-finish <participant-id> <new-smp-url>   (old SMP after DNS cutover)
  fiscenvo-asp report-preview <YYYY-MM>   (prints that month's Peppol TSR and EUSR without sending them)
  fiscenvo-asp document-retry <document-id> [--confirm-c5-missing]   (retries a failed send/report/withdraw, resubmits a C5-rejected TDD as TDT-006=R, reconciles a pending receipt, or with --confirm-c5-missing retries an overdue missing-C5-MLS TDD after status reconciliation)
  fiscenvo-asp country [code]    (what COUNTRY=<code> sets, what you have to obtain, what this release does not do)
  fiscenvo-asp rules-import <file.jar>   (validation rules from a file, for `migrate` without internet access)
  fiscenvo-asp keygen            (prints a random 32-byte base64 value for ARCHIVE_KEYS / API_KEY_PEPPER)
  fiscenvo-asp --version         (prints the version)
  fiscenvo-asp fake-peer         (development only: a stand-in corner 5 / access point, see docs/OPERATIONS.md)";

/// Runs one command; the configuration comes from the environment.
pub async fn run(args: &[String]) -> Result<(), String> {
    let cmd = args.first().map(String::as_str).unwrap_or("serve");
    if matches!(cmd, "--version" | "-V" | "version") {
        println!("fiscenvo-asp {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if cmd == "keygen" {
        use base64::Engine;
        println!("{}", base64::engine::general_purpose::STANDARD.encode(crypto::random_bytes::<32>()));
        return Ok(());
    }
    if cmd == "country" {
        let text = match args.get(1) {
            None => crate::country::list(),
            Some(code) => crate::country::of(&code.to_ascii_uppercase())
                .ok_or_else(|| format!("{code} has no preset\n{}", crate::country::list()))?
                .describe(),
        };
        print!("{text}");
        return Ok(());
    }
    if cmd == "fake-peer" {
        return fake_peer().await;
    }
    if !crate::partner::CLI_COMMANDS.contains(&cmd)
        && !matches!(
            cmd,
            "serve"
                | "migrate"
                | "participant-verify"
                | "participant-tax-id"
                | "participant-directory"
                | "participants-republish"
                | "report-preview"
                | "rules-import"
                | "document-retry"
                | "sml-smp-register"
                | "sml-smp-read"
                | "sml-smp-update"
                | "sml-smp-delete"
                | "sml-address-register"
                | "sml-address-delete"
                | "participant-migrate-out"
                | "participant-migrate-in"
                | "participant-migrate-finish"
        )
    {
        return Err(format!("{USAGE}{}", crate::partner::CLI_USAGE));
    }
    // Operator commands never need the access point's private key; `serve` runs everything; only `migrate` (and
    // `serve`) change the schema.
    let service = match cmd {
        "serve" => Service::All,
        "migrate" => Service::Migrate,
        // Oman's SMP knows us by the access point's certificate.
        "participants-republish" => Service::Worker,
        _ => Service::Cli,
    };
    let cfg = Config::from_env_for(service).map_err(|e| e.to_string())?;
    let st = AppState::connect(cfg, service).await?;
    command(&st, cmd, &args[1..]).await
}

/// The commands that need the database.
pub async fn command(st: &AppState, cmd: &str, args: &[String]) -> Result<(), String> {
    if crate::partner::CLI_COMMANDS.contains(&cmd) {
        let out = crate::partner::cli(st, cmd, args).await?;
        if !out.is_empty() {
            println!("{out}");
        }
        return Ok(());
    }
    match (cmd, args) {
        // Everything in one process: the bucket too, like `migrate`.
        ("serve", _) => {
            st.blobs.ensure().await?;
            crate::serve(st.clone()).await
        }
        // The migrations ran when connecting; then the partitions ahead and the object store's bucket.
        ("migrate", _) => {
            crate::partitions::ensure(&st.db).await.map_err(|e| format!("partitions: {e}"))?;
            st.blobs.ensure().await
        }
        ("rules-import", [path]) => {
            let jar = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
            println!("{} stored", crate::rules::import(&st.db, &jar).await?);
            Ok(())
        }
        ("report-preview", [period, ..]) => {
            let (tsr, eusr) = crate::peppol_reporting::build(st, period).await?;
            println!("{tsr}\n{eusr}");
            Ok(())
        }
        ("document-retry", [_]) | ("document-retry", [_, _]) => {
            let (id_str, confirm_c5_missing) = match args {
                [id] => (id.as_str(), false),
                [id, flag] if flag == "--confirm-c5-missing" => (id.as_str(), true),
                [flag, id] if flag == "--confirm-c5-missing" => (id.as_str(), true),
                _ => return Err("usage: fiscenvo-asp document-retry <document-id> [--confirm-c5-missing]".into()),
            };
            let id = Uuid::parse_str(id_str).map_err(|_| "document id is a UUID".to_string())?;
            let outcome = crate::pipeline::retry_with(st, id, confirm_c5_missing).await.map_err(|e| e.to_string())?;
            if outcome.queued.is_empty() {
                if outcome.needs_c5_confirmation {
                    return Err(
                        "document has an overdue Tax Data Document awaiting C5 MLS past MLS_DEADLINE_MINUTES; reconcile C5 status first (UAE DCTCE SA §§3.2.2/4.2.2/5.2.2/7.2.2), then re-run with --confirm-c5-missing to send it again"
                            .into(),
                    );
                }
                if outcome.withdrawing {
                    return Err(
                        "the document could not be delivered and its report to the tax authority is being taken back; it can be sent again, and reported anew, once its fta_state is withdrawn (or not_required)"
                            .into(),
                    );
                }
                return Err(
                    "nothing to retry: the document has no failed sending (before delivery), failed or C5-rejected Tax Data Document (TDT-006=R), failed/rejected Withdraw TDD (TDT-006=W) or unsent status message (MLS), or its job is still running"
                        .into(),
                );
            }
            println!("{id}: {} queued again", outcome.queued.join(" and "));
            Ok(())
        }
        ("sml-smp-register" | "sml-smp-read" | "sml-smp-update", [ip]) => {
            let ip = ip.parse().map_err(|_| "expected the SMP's physical IP address")?;
            let op = match cmd {
                "sml-smp-register" => sml::Smp::Create(ip),
                "sml-smp-read" => sml::Smp::Read(ip),
                _ => sml::Smp::Update(ip),
            };
            if let Some(record) = sml::smp(st, op).await.map_err(|(_, msg)| msg)? {
                println!("{} {}", record.logical, record.physical);
            }
            Ok(())
        }
        ("sml-smp-delete", []) => {
            sml::smp(st, sml::Smp::Delete).await.map_err(|(_, msg)| msg)?;
            Ok(())
        }
        // Status messages to us are looked up like anybody's documents: our SMP serves our own address, and the SML has
        // to name our SMP for it.
        ("sml-address-register" | "sml-address-delete", []) => {
            let own = peppol::sbdh::Id::participant(&format!("0242:{}", st.spid));
            let done = sml::manage(st, cmd == "sml-address-register", &own).await;
            println!("{}: {}", own.value, done.map_err(|(_, msg)| msg)?);
            Ok(())
        }
        ("participant-migrate-out", [id]) => {
            let key = sml::migration_key();
            migrate_participant(st, id, sml::Migration::Prepare, &key).await?;
            println!("{key}");
            Ok(())
        }
        ("participant-migrate-out", [id, path]) => {
            migrate_participant(st, id, sml::Migration::Prepare, &read_key(path)?).await
        }
        ("participant-migrate-in", [id, path]) => {
            migrate_participant(st, id, sml::Migration::Complete, &read_key(path)?).await
        }
        ("participant-migrate-finish", [id, url]) => finish_migration(st, id, url).await,
        ("participant-verify", [id, ..]) => {
            let id = Uuid::parse_str(id).map_err(|_| "participant id is a UUID".to_string())?;
            verify_participant(st, id).await?;
            println!("{id} verified; its registration is queued (GET /v1/participants shows what it waits for)");
            Ok(())
        }
        ("participants-republish", []) => {
            let told = crate::national_smp::republish(st).await?;
            println!("{}", told.join("\n"));
            match told.iter().filter(|t| t.contains(": FAILED, ")).count() {
                0 => Ok(()),
                n => Err(format!("{n} of {} not published", told.len())),
            }
        }
        ("participant-tax-id", [id, tax_id]) => {
            let id = Uuid::parse_str(id).map_err(|_| "participant id is a UUID".to_string())?;
            let participant: Option<(String, String, Vec<String>, bool)> = sqlx::query_as(
                "SELECT p.value, p.country, p.specifications, c.sandbox
                   FROM participants p JOIN clients c ON c.id = p.client_id WHERE p.id = $1 AND p.status <> 'deleted'",
            )
            .bind(id)
            .fetch_optional(&st.db)
            .await
            .map_err(|e| e.to_string())?;
            let (value, country, specifications, sandbox) = participant.ok_or("no participant with this id")?;
            let tax_id = crate::api::tax_id(st, &value, &country, &specifications, sandbox, Some(tax_id))
                .map_err(|e| e.message)?;
            sqlx::query("UPDATE participants SET tax_id = $2, updated_at = now() WHERE id = $1")
                .bind(id)
                .bind(&tax_id)
                .execute(&st.db)
                .await
                .map_err(|e| e.to_string())?;
            println!("{value}: {}; documents already submitted keep theirs", tax_id.unwrap_or_default());
            Ok(())
        }
        ("participant-directory", [id, listed]) => {
            let id = Uuid::parse_str(id).map_err(|_| "participant id is a UUID".to_string())?;
            println!("{}", list_participant(st, id, crate::partner::on_off(listed)?).await?);
            Ok(())
        }
        _ => Err(format!("{USAGE}{}", crate::partner::CLI_USAGE)),
    }
}

/// Publishes a participant's name and country, or takes them back: its business card in our SMP at once, the Peppol Directory
/// when a worker has told it. Repeated, it tells the Directory again.
async fn list_participant(st: &AppState, id: Uuid, listed: bool) -> Result<String, String> {
    let e = |e: sqlx::Error| e.to_string();
    let mut tx = st.db.begin().await.map_err(e)?;
    let row: Option<(String, String, String, Uuid, Option<Uuid>)> = sqlx::query_as(
        "UPDATE participants p SET directory = $2, updated_at = now() FROM clients c
          WHERE p.id = $1 AND c.id = p.client_id AND p.status NOT IN ('deleting', 'deleted') AND NOT c.sandbox
          RETURNING p.value, p.country, p.status, c.id, c.partner_id",
    )
    .bind(id)
    .bind(listed)
    .fetch_optional(&mut *tx)
    .await
    .map_err(e)?;
    let (value, country, status, client, partner) = row.ok_or("no participant with this id (outside the sandbox)")?;
    if listed {
        crate::api::listed(&value, &country, Some(true)).map_err(|e| e.message)?;
    }
    let detail = serde_json::json!({ "identifier": value, "listed": listed });
    crate::partner::audit(&mut tx, "operator", partner, Some(client), "participant.directory", &id.to_string(), detail)
        .await
        .map_err(e)?;
    if status == "registered" {
        crate::pipeline::enqueue_in(&mut tx, crate::pipeline::JOB_DIRECTORY, id, 0).await.map_err(e)?;
    }
    tx.commit().await.map_err(e)?;
    st.wake.notify_one();
    Ok(match (listed, status.as_str()) {
        (true, "registered") => format!("{value}: its name and country are published; the Peppol Directory is told"),
        (true, _) => format!("{value}: its name and country will be published once it is registered"),
        (false, _) if crate::country::wants_card(&country, &value) => {
            format!(
                "{value}: not published any more, although {country} wants it in the Peppol Directory (docs/COUNTRIES.md)"
            )
        }
        (false, _) => format!("{value}: its name and country are not published"),
    })
}

fn read_key(path: &str) -> Result<String, String> {
    let key = std::fs::read_to_string(path).map_err(|e| format!("migration key file: {e}"))?;
    Ok(key.trim_end_matches(['\r', '\n']).to_string())
}

const PREPARED: &str = "SML migration prepared; still serving until cutover";

/// Reserve the unique TIN and lock the participant before contacting the SML. The worker and
/// other clients see the new state only after the SML acknowledges the operation.
async fn migrate_participant(st: &AppState, id: &str, step: sml::Migration, key: &str) -> Result<(), String> {
    let id = Uuid::parse_str(id).map_err(|_| "participant id is a UUID")?;
    let mut tx = st.db.begin().await.map_err(|e| e.to_string())?;
    let directory: Option<bool> = sqlx::query_scalar("SELECT directory FROM participants WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    let value: Option<String> = match step {
        // The Peppol Directory hears of it before the next SMP tells it about the participant (1.1.1, §6.4).
        sml::Migration::Prepare => {
            sqlx::query_scalar(
                "UPDATE participants SET status_detail=$2, directory=false, updated_at=now()
             WHERE id=$1 AND status='registered' RETURNING value",
            )
            .bind(id)
            .bind(PREPARED)
            .fetch_optional(&mut *tx)
            .await
        }
        sml::Migration::Complete => sqlx::query_scalar(
            "UPDATE participants SET status='registered', status_detail='migrated in through the SML', updated_at=now()
             WHERE id=$1 AND status IN ('unverified','failed') RETURNING value",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await,
    }
    .map_err(|e| e.to_string())?;
    let value = value.ok_or("participant missing or in the wrong state for migration")?;
    if crate::national_smp::has(&value) {
        return Err(format!("{value} is published by its country's SMP: the move is made there"));
    }
    let registered = matches!(step, sml::Migration::Complete);
    crate::sandbox::sml_guard(st, &mut *tx, id, registered).await.map_err(|(_, msg)| msg)?;
    if directory == Some(true) {
        let told = crate::pipeline::enqueue_in(&mut tx, crate::pipeline::JOB_DIRECTORY, id, 0).await;
        told.map_err(|e| e.to_string())?;
    }
    sml::migrate(st, &peppol::sbdh::Id::participant(&value), step, key).await.map_err(|(_, msg)| msg)?;
    tx.commit().await.map_err(|e| format!("SML accepted migration but local commit failed: {e}"))
}

/// Retire the old local record after DNS has switched. An SML Delete here would target the new owner.
async fn finish_migration(st: &AppState, id: &str, destination: &str) -> Result<(), String> {
    let id = Uuid::parse_str(id).map_err(|_| "participant id is a UUID")?;
    let ours = st.cfg.smp_public_url.as_deref().ok_or("SMP_PUBLIC_URL is required")?;
    let expected = crate::net::check_target(destination.trim_end_matches('/'), st.cfg.allow_private_network)?;
    if expected.scheme() != "https"
        || expected == crate::net::check_target(ours.trim_end_matches('/'), st.cfg.allow_private_network)?
    {
        return Err("expected the new SMP's HTTPS URL".into());
    }
    let mut tx = st.db.begin().await.map_err(|e| e.to_string())?;
    let value: String = sqlx::query_scalar(
        "UPDATE participants SET status='deleted', status_detail='migrated out through the SML', updated_at=now()
         WHERE id=$1 AND status='registered' AND status_detail=$2 RETURNING value",
    )
    .bind(id)
    .bind(PREPARED)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .ok_or("no prepared migration for this participant")?;
    let published =
        crate::transport::smp_of(st, &peppol::sbdh::Id::participant(&value)).await.map_err(|e| e.to_string())?;
    if published.and_then(|url| reqwest::Url::parse(&url).ok()) != Some(expected) {
        return Err("SML DNS does not point at the new SMP yet".into());
    }
    tx.commit().await.map_err(|e| e.to_string())
}

/// The operator has checked that the client owns the TIN (EmaraTax, trade licence): the claim becomes a
/// participant and is registered in the SML. A partner's submission is approved the same way (its evidence:
/// `participant-pending`); the partner hears `participant.verified`, then `participant.registered`. A registration that
/// failed (the SML was down for longer than its attempts last) is queued again in the same way.
pub async fn verify_participant(st: &AppState, id: Uuid) -> Result<(), String> {
    let mut tx = st.db.begin().await.map_err(|e| e.to_string())?;
    let row: Option<(Uuid, String)> = sqlx::query_as("UPDATE participants SET status = 'pending', status_detail = 'verified by the operator', updated_at = now() WHERE id = $1 AND status IN ('unverified', 'failed') RETURNING client_id, value")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(d) if d.is_unique_violation() => {
                "another client already holds this identifier as a verified participant".to_string()
            }
            e => e.to_string(),
        })?;
    let Some((client, value)) = row else {
        return Err("no unverified participant with this id, nor one whose registration failed".into());
    };
    crate::sandbox::sml_guard(st, &mut *tx, id, true).await.map_err(|(_, msg)| msg)?;
    crate::partner::participant_event_in(&mut tx, st, client, id, &value, "participant.verified", Some("operator"))
        .await
        .map_err(|e| e.to_string())?;
    crate::pipeline::enqueue_in(&mut tx, crate::pipeline::JOB_SMP_REGISTER, id, 0).await.map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    st.wake.notify_one();
    Ok(())
}

/// FAKE_PEER_ADDR, FAKE_PEER_CERT_PATH, FAKE_PEER_KEY_PATH; optional FAKE_PEER_CONFIRM_URL and
/// FAKE_PEER_CONFIRM_CERT_PATH (the ASP's AS4 URL and certificate, to send MLS confirmations for TDDs).
async fn fake_peer() -> Result<(), String> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let read = |k: &str| -> Result<String, String> {
        let path = std::env::var(k).map_err(|_| format!("{k} is required"))?;
        std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))
    };
    let creds = peppol::cert::Credentials::from_pem(&read("FAKE_PEER_CERT_PATH")?, &read("FAKE_PEER_KEY_PATH")?)
        .map_err(|e| e.to_string())?;
    let confirm = match std::env::var("FAKE_PEER_CONFIRM_URL") {
        Ok(url) => {
            Some((url, peppol::cert::Cert::from_pem(&read("FAKE_PEER_CONFIRM_CERT_PATH")?).map_err(|e| e.to_string())?))
        }
        Err(_) => None,
    };
    let addr = std::env::var("FAKE_PEER_ADDR").unwrap_or_else(|_| "0.0.0.0:8090".into());
    let l = tokio::net::TcpListener::bind(&addr).await.map_err(|e| format!("{addr}: {e}"))?;
    tracing::warn!(%addr, "fake peer (development only) listening");
    axum::serve(l, crate::fake_peer::FakePeer::new(creds, confirm).router())
        .with_graceful_shutdown(crate::shutdown())
        .await
        .map_err(|e| e.to_string())
}

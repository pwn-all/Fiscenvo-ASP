//! The operator's commands (`fiscenvo-asp <command>`): run the service, migrate, manage client accounts, API keys
//! and participant verification, partners (`partner::cli`), and see and mend what is wrong (`ops`). There is deliberately
//! no HTTP admin API for the operator; partners have their own, narrower one (docs/PARTNERS.md). Whoever changes something
//! does it under a name ([`actor`]) that goes into the audit log with it.

use std::io::Read;

use peppol::cert::Cert;
use serde_json::json;
use uuid::Uuid;

use crate::config::{Config, Service, Stage};
use crate::end_user::{self, Check};
use crate::jobs::open_job;
use crate::partner::audit;
use crate::{AppState, crypto, directory, ops, sml};

pub const USAGE: &str = "usage: (and the partner and account commands below; one that changes something takes --by <name>, or OPERATOR from the environment: who runs it, in production not without; `-` in the place of a file is its standard input)
  fiscenvo-asp serve             (every service in one process; scaled deployments run asp-api, asp-ap, asp-smp, asp-worker)
  fiscenvo-asp migrate           (applies the database migrations; run once per release, before the services)
  fiscenvo-asp ready             (asks the service at OPS_ADDR whether it is ready, and says why not; the exit code is 0 only when it is)
  fiscenvo-asp participant-verify <participant-id> --against <register or document> --record <n>   (after checking that the client is who its record says, as end-user-evidence prints it with its number; registers it in the SML)
  fiscenvo-asp participant-checked <participant-id> --against <register or document> --record <n>   (its record again: every year, and after a change)
  fiscenvo-asp end-users-due     (whose record is incomplete, whom nobody has checked yet, and who is due for a check within 30 days)
  fiscenvo-asp end-users-deadline <YYYY-MM-DD>   (by when those are checked whom nobody has checked yet)
  fiscenvo-asp end-user-set <participant-id> <file.json>   (completes or changes its record: `end_user` of docs/API.md)
  fiscenvo-asp end-user-evidence <participant-id>   (the record and its history, for you to check and for an authority)
  fiscenvo-asp participant-tax-id <participant-id> <TIN[:registration number]|GST number|exempt>   (Malaysia: on whose behalf MyInvois validates its documents; Singapore: whose sales go to IRAS)
  fiscenvo-asp participant-directory <participant-id> on|off   (its name and country in the Peppol Directory, or not; `on` again repeats it)
  fiscenvo-asp participants-republish   (after a new access point certificate or address: tells Oman's SMP; ours needs no telling, Malaysia, Singapore and Slovakia hear it from you)
  fiscenvo-asp sml-smp-register <physical-ip>   (uses SML_SMP_ID and SMP_PUBLIC_URL)
  fiscenvo-asp sml-smp-read <physical-ip>
  fiscenvo-asp sml-smp-update <physical-ip>
  fiscenvo-asp sml-smp-delete
  fiscenvo-asp sml-smp-certificate <new-certificate.pem> [YYYY-MM-DD]   (announces the next SMP certificate and the day of the change, while the present one is valid: docs/OPERATIONS.md, \"Certificate rotation\")
  fiscenvo-asp sml-address-register      our own address (0242:<SPID>), for the status messages sent to us
  fiscenvo-asp sml-address-delete
  fiscenvo-asp participant-migrate-out <participant-id> [key-file]   (takes it out of the Peppol Directory, then prepares the move; prints a generated key if omitted)
  fiscenvo-asp participant-migrate-in <participant-id> <key-file> --against <register or document> --record <n>   (in place of participant-verify)
  fiscenvo-asp participant-migrate-finish <participant-id> <new-smp-url>   (old SMP after DNS cutover)
  fiscenvo-asp report-preview <YYYY-MM>   (prints that month's Peppol TSR and EUSR without sending them)
  fiscenvo-asp testbed-send <file> [evidence directory] [instance identifier]   (test stage only: sends an envelope of the Peppol Testbed, or a ZIP of them, byte for byte, or a TSR or EUSR in the monthly job's envelope, and keeps the evidence, docs/TESTBED.md)
  fiscenvo-asp service-report <YYYY-MM> [--json]   (that month's service levels: how many messages kept each, and which did not)
  fiscenvo-asp document-retry <document-id> [--confirm-c5-missing]   (retries a failed send/report/withdraw, resubmits a C5-rejected TDD as TDT-006=R, reconciles a pending receipt, has what waits for its next attempt tried now, or with --confirm-c5-missing retries an overdue missing-C5-MLS TDD after status reconciliation)
  fiscenvo-asp audit-log client|partner|participant|document|person <id or name> [count]   (who did what, the newest first)
  fiscenvo-asp audit-verify [head]   (whether anybody has touched the audit log; with the head that it printed before, also whether its end is there)
  fiscenvo-asp audit-export <from> <to>   (its entries as lines of JSON; days YYYY-MM-DD, <to> not included)
  fiscenvo-asp country [code]    (what COUNTRY=<code> sets, what you have to obtain, what this release does not do)
  fiscenvo-asp rules-import <file.jar>   (validation rules from a file, for `migrate` without internet access)
  fiscenvo-asp keygen            (prints a random 32-byte base64 value for ARCHIVE_KEYS / API_KEY_PEPPER)
  fiscenvo-asp --version         (prints the version)
  fiscenvo-asp fake-peer         (development only: a stand-in corner 5 / access point, see docs/OPERATIONS.md)";

pub fn usage() -> String {
    format!("{USAGE}{}{}", ops::CLI_USAGE, crate::partner::CLI_USAGE)
}

/// The commands that [`command`] runs itself.
const COMMANDS: [&str; 21] = [
    "serve",
    "migrate",
    "participant-verify",
    "participant-tax-id",
    "participant-directory",
    "participants-republish",
    "report-preview",
    "testbed-send",
    "service-report",
    "rules-import",
    "document-retry",
    "sml-smp-register",
    "sml-smp-read",
    "sml-smp-update",
    "sml-smp-delete",
    "sml-smp-certificate",
    "sml-address-register",
    "sml-address-delete",
    "participant-migrate-out",
    "participant-migrate-in",
    "participant-migrate-finish",
];

/// Every command that needs the database.
pub fn commands() -> impl Iterator<Item = &'static str> {
    let theirs = crate::partner::CLI_COMMANDS.into_iter().chain(end_user::CLI_COMMANDS).chain(ops::CLI_COMMANDS);
    COMMANDS.into_iter().chain(theirs).chain(crate::audit::CLI_COMMANDS)
}

/// The commands that change nothing, and the two that a deployment runs and no person: `serve`, and `migrate`, whose
/// changes are in `_sqlx_migrations`. Any other needs a name, but for those of [`changes`] that only look.
const NAMELESS: [&str; 22] = [
    "serve",
    "migrate",
    "report-preview",
    "testbed-send",
    "service-report",
    "sml-smp-read",
    "partner-list",
    "partner-show",
    "partner-audit",
    "participant-pending",
    "end-users-due",
    "end-user-evidence",
    "status",
    "document-find",
    "document-show",
    "mls-list",
    "client-list",
    "client-show",
    "participant-list",
    "audit-log",
    "audit-verify",
    "audit-export",
];

/// Whether a command changes something, with these arguments.
pub(crate) fn changes(cmd: &str, args: &[String]) -> bool {
    let given = |option: &str| args.iter().any(|a| a == option);
    match cmd {
        "document-retry" if given("--reports-unanswered") => given("--yes") && given("--confirm-c5-missing"),
        "document-retry" if given("--failed-since") => given("--yes"),
        "peppol-reports" => given("--resend"),
        cmd => !NAMELESS.contains(&cmd),
    }
}

/// Who runs a command, as the audit log names them (`--by <name>`, else OPERATOR), and its other arguments. In
/// production a command that changes something is not run without.
pub fn actor(st: &AppState, cmd: &str, args: &[String]) -> Result<(String, Vec<String>), String> {
    let mut args = args.to_vec();
    let mut name = st.cfg.operator.clone();
    if let Some(at) = args.iter().position(|a| a == "--by") {
        let given = args.get(at + 1).ok_or("--by needs a value")?;
        name = Some(crate::partner::text(given, "--by", 300).map_err(|e| e.message)?);
        args.drain(at..at + 2);
    }
    if name.is_none() && st.cfg.stage == Stage::Production && changes(cmd, &args) {
        return Err(format!(
            "{cmd} goes into the audit log: say who you are with --by \"<your name>\", or set OPERATOR in your \
             environment"
        ));
    }
    Ok((name.map_or("operator".into(), |name| format!("operator:{name}")), args))
}

/// Runs one command; the configuration comes from the environment.
pub async fn run(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first().map(String::as_str) else { return Err(usage()) };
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
    if cmd == "ready" {
        return ready().await;
    }
    if cmd == "serve" {
        return crate::serve_service(Service::All).await;
    }
    if !commands().any(|c| c == cmd) {
        return Err(usage());
    }
    // Two operator commands need the access point's private key; only `migrate` (and `serve`) change the schema.
    let service = match cmd {
        "migrate" => Service::Migrate,
        // Oman's SMP knows us by the access point's certificate, and its key signs what is sent.
        "participants-republish" | "testbed-send" => Service::Worker,
        _ => Service::Cli,
    };
    let cfg = Config::from_env_for(service).map_err(|e| e.to_string())?;
    let st = AppState::connect(cfg, service).await?;
    command(&st, cmd, &args[1..]).await
}

/// Prints an answer. (`println!` panics when nobody reads on, as before `| head`.)
pub(crate) fn print(answer: &str) -> Result<(), String> {
    use std::io::Write;
    writeln!(std::io::stdout(), "{answer}").map_err(|e| format!("the answer could not be printed: {e}"))
}

/// The file that a command is given, or its own standard input (`-`, `/dev/stdin`). That one is not opened by its name:
/// where the pipe is another user's (`systemd-run --pipe -p User=…`) this is refused.
pub(crate) fn input(path: &str) -> std::io::Result<Box<dyn Read>> {
    match path {
        "-" | "/dev/stdin" => Ok(Box::new(std::io::stdin())),
        _ => Ok(Box::new(std::fs::File::open(path)?)),
    }
}

/// The commands that need the database.
pub async fn command(st: &AppState, cmd: &str, args: &[String]) -> Result<(), String> {
    let (actor, args) = &actor(st, cmd, args)?;
    let args = &args[..];
    let answer = if crate::partner::CLI_COMMANDS.contains(&cmd) {
        Some(crate::partner::cli(st, cmd, args, actor).await?)
    } else if end_user::CLI_COMMANDS.contains(&cmd) {
        Some(end_user::cli(st, cmd, args, actor).await?)
    } else if ops::CLI_COMMANDS.contains(&cmd) || ops::retries(cmd, args) {
        Some(ops::cli(st, cmd, args, actor).await?)
    } else if crate::audit::CLI_COMMANDS.contains(&cmd) {
        Some(crate::audit::cli(st, cmd, args).await?)
    } else {
        None
    };
    if let Some(out) = answer {
        return if out.is_empty() { Ok(()) } else { print(&out) };
    }
    let e = |e: sqlx::Error| e.to_string();
    let smp = async |op| sml::smp(st, op).await.map_err(|(_, msg)| msg);
    let our_smp = st.cfg.sml_smp_id.as_deref().unwrap_or_default();
    match (cmd, args) {
        // The migrations ran when connecting; then the partitions ahead and the object store's bucket.
        ("migrate", _) => {
            crate::partitions::ensure(&st.db).await.map_err(|e| format!("partitions: {e}"))?;
            st.blobs.ensure().await?;
            let latest = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success");
            let latest: i64 = latest.fetch_one(&st.db).await.map_err(e)?;
            print(&format!("The schema is at migration {latest}: {} applied now", st.migrated))
        }
        ("rules-import", [path]) => {
            let mut jar = vec![];
            input(path).and_then(|mut file| file.read_to_end(&mut jar)).map_err(|e| format!("{path}: {e}"))?;
            let mut tx = st.db.begin().await.map_err(e)?;
            let name = crate::rules::import(&mut *tx, &jar).await?;
            audit(&mut tx, actor, None, None, "rules.import", &name, json!({})).await.map_err(e)?;
            crate::audit::commit(tx, st).await.map_err(e)?;
            print(&format!("{name} stored"))
        }
        ("report-preview", [period, ..]) => {
            let (tsr, eusr) = crate::peppol_reporting::build(st, period).await?;
            print(&format!("{tsr}\n{eusr}"))
        }
        ("testbed-send", [file, rest @ ..]) if rest.len() < 3 => {
            let dir = rest.first().map_or("testbed-evidence", String::as_str);
            crate::testbed::send(st, file, dir, rest.get(1).map(String::as_str)).await
        }
        ("service-report", args) => print(&crate::levels::cli(st, args).await?),
        ("document-retry", [_]) | ("document-retry", [_, _]) => {
            let (id_str, confirm_c5_missing) = match args {
                [id] => (id.as_str(), false),
                [id, flag] if flag == "--confirm-c5-missing" => (id.as_str(), true),
                [flag, id] if flag == "--confirm-c5-missing" => (id.as_str(), true),
                _ => return Err("usage: fiscenvo-asp document-retry <document-id> [--confirm-c5-missing]".into()),
            };
            let id = Uuid::parse_str(id_str).map_err(|_| "document id is a UUID".to_string())?;
            let outcome = crate::pipeline::retry_with(st, id, confirm_c5_missing, actor);
            let outcome = outcome.await.map_err(|e| e.to_string())?;
            for (job, until) in &outcome.due {
                print(&format!("{id}: {job} is tried now, it would have waited until {}", ops::second(*until)))?;
            }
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
                if outcome.due.is_empty() {
                    let there = "SELECT EXISTS (SELECT 1 FROM documents WHERE id = $1)";
                    if !sqlx::query_scalar::<_, bool>(there).bind(id).fetch_one(&st.db).await.map_err(e)? {
                        return Err("no document with this id".into());
                    }
                    return Err(
                        "nothing to retry: the document has no failed sending (before delivery), failed or C5-rejected Tax Data Document (TDT-006=R), failed/rejected Withdraw TDD (TDT-006=W) or unsent status message (MLS), and nothing of it waits for a later attempt; or it is being tried, or about to be (or its company in Singapore has left, or is exempt now, and IRAS would not get it)"
                            .into(),
                    );
                }
            } else {
                print(&format!("{id}: {} queued again", outcome.queued.join(" and ")))?;
            }
            if let Some(why) = outcome.uncorrectable {
                print(&format!("{id}: its report, which corner 5 has refused, cannot be corrected: {why}"))?;
            }
            Ok(())
        }
        ("sml-smp-register" | "sml-smp-read" | "sml-smp-update", [ip]) => {
            let ip = ip.parse().map_err(|_| "expected the SMP's physical IP address")?;
            let (action, op, done) = match cmd {
                "sml-smp-register" => ("sml.smp_register", sml::Smp::Create(ip), "registered in the SML"),
                "sml-smp-update" => ("sml.smp_update", sml::Smp::Update(ip), "updated in the SML"),
                _ => {
                    if let Some(record) = smp(sml::Smp::Read(ip)).await? {
                        print(&format!("{} {}", record.logical, record.physical))?;
                    }
                    return Ok(());
                }
            };
            let detail = json!({ "url": st.cfg.smp_public_url, "address": ip });
            crate::audit::outside(st, actor, None, action, our_smp, detail, smp(op)).await?;
            print(&format!("{our_smp}: {done}"))
        }
        ("sml-smp-delete", []) => {
            let change = smp(sml::Smp::Delete);
            crate::audit::outside(st, actor, None, "sml.smp_delete", our_smp, json!({}), change).await?;
            print(&format!("{our_smp}: removed from the SML"))
        }
        ("sml-smp-certificate", [path, day @ ..]) if day.len() < 2 => {
            let pem = input(path).and_then(std::io::read_to_string).map_err(|e| format!("{path}: {e}"))?;
            let format = time::macros::format_description!("[year]-[month]-[day]");
            let date = |d: &String| time::Date::parse(d, format).map_err(|_| format!("{d} is not a date (YYYY-MM-DD)"));
            // (Its issuers may follow it in the file, as `sml::announce` has it.)
            let chain = Cert::chain_from_pem(&pem).unwrap_or_default();
            let serial = chain.first().map(Cert::serial_decimal).unwrap_or_default();
            let (detail, change) =
                (json!({ "serial": serial }), sml::announce(st, &pem, day.first().map(date).transpose()?));
            let day = crate::audit::outside(st, actor, None, "sml.smp_certificate", our_smp, detail, change).await?;
            print(&format!(
                "Announced for {day}. Until then leave SMP_CERT_PATH and SMP_KEY_PATH as they are.
The SML changes in the first hours of that day (Brussels time) and refuses the present certificate from then on.
See that it has:
  SMP_CERT_PATH=<new-certificate.pem> SMP_KEY_PATH=<its key> fiscenvo-asp sml-smp-read <physical-ip>
prints your SMP. Then put the new files in the place of the present ones and restart asp-worker and asp-smp
(docs/OPERATIONS.md, \"Certificate rotation\")."
            ))
        }
        // Status messages to us are looked up like anybody's documents: our SMP serves our own address, and the SML has
        // to name our SMP for it.
        ("sml-address-register" | "sml-address-delete", []) => {
            let own = peppol::sbdh::Id::participant(&format!("0242:{}", st.spid));
            let create = cmd == "sml-address-register";
            let action = if create { "sml.address_register" } else { "sml.address_delete" };
            let change = async { sml::manage(st, create, &own).await.map_err(|(_, msg)| msg) };
            let done = crate::audit::outside(st, actor, None, action, &own.value, json!({}), change).await?;
            print(&format!("{}: {done}", own.value))
        }
        ("participant-migrate-out", [id]) => {
            let key = sml::migration_key();
            migrate_participant(st, id, sml::Migration::Prepare, &key, None, actor).await?;
            print(&key)
        }
        ("participant-migrate-out", [id, path]) => {
            migrate_participant(st, id, sml::Migration::Prepare, &read_key(path)?, None, actor).await.map(drop)
        }
        ("participant-migrate-in", [id, path, options @ ..]) => {
            let (check, key) = (Check::from_args(options, actor)?, read_key(path)?);
            let checked = migrate_participant(st, id, sml::Migration::Complete, &key, Some(&check), actor).await?;
            if !checked.is_empty() {
                print(&checked)?;
            }
            Ok(())
        }
        ("participant-migrate-finish", [id, url]) => finish_migration(st, id, url, actor).await,
        ("participant-verify", [id, options @ ..]) => {
            let id = Uuid::parse_str(id).map_err(|_| "participant id is a UUID".to_string())?;
            let checked = verify_participant(st, id, &Check::from_args(options, actor)?).await?;
            if !checked.is_empty() {
                print(&checked)?;
            }
            print(&format!("{id} verified; its registration is queued (GET /v1/participants shows what it waits for)"))
        }
        ("participants-republish", []) => {
            let change = async {
                let told = crate::national_smp::republish(st).await?;
                print(&told.join("\n"))?;
                match told.iter().filter(|t| t.contains(": FAILED, ")).count() {
                    0 => Ok(()),
                    n => Err(format!("{n} of {} not published", told.len())),
                }
            };
            crate::audit::outside(st, actor, None, "participants.republish", "", json!({}), change).await
        }
        ("participant-tax-id", [id, tax_id]) => {
            let id = Uuid::parse_str(id).map_err(|_| "participant id is a UUID".to_string())?;
            let mut tx = st.db.begin().await.map_err(e)?;
            let participant: Option<(String, String, Vec<String>, bool, Uuid, Option<String>)> = sqlx::query_as(
                "SELECT p.value, p.country, p.specifications, c.sandbox, c.id, p.tax_id
                   FROM participants p JOIN clients c ON c.id = p.client_id WHERE p.id = $1 AND p.status <> 'deleted'
                    FOR NO KEY UPDATE OF p",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(e)?;
            let (value, country, specifications, sandbox, client, before) =
                participant.ok_or("no participant with this id")?;
            let tax_id = crate::api::tax_id(st, &value, &country, &specifications, sandbox, Some(tax_id))
                .map_err(|e| e.message)?;
            sqlx::query("UPDATE participants SET tax_id = $2, updated_at = now() WHERE id = $1")
                .bind(id)
                .bind(&tax_id)
                .execute(&mut *tx)
                .await
                .map_err(e)?;
            let detail = json!({ "from": before, "to": tax_id });
            audit(&mut tx, actor, None, Some(client), "participant.tax_id", &id.to_string(), detail)
                .await
                .map_err(e)?;
            crate::audit::commit(tx, st).await.map_err(e)?;
            let tax_id = tax_id.unwrap_or_default();
            let others = if country == "SG" && tax_id == crate::myinvois::EXEMPT {
                // (`jobs::for_iras`)
                "nothing goes to IRAS for it any more, not even what still waits for that"
            } else {
                "documents already submitted keep theirs"
            };
            print(&format!("{value}: {tax_id}; {others}"))
        }
        ("participant-directory", [id, listed]) => {
            let id = Uuid::parse_str(id).map_err(|_| "participant id is a UUID".to_string())?;
            print(&list_participant(st, id, crate::partner::on_off(listed)?, actor).await?)
        }
        _ => Err(usage()),
    }
}

/// Publishes a participant's name and country, or takes them back: its business card in our SMP at once, the Peppol Directory
/// when a worker has told it. Repeated, it tells the Directory again.
async fn list_participant(st: &AppState, id: Uuid, listed: bool, actor: &str) -> Result<String, String> {
    let e = |e: sqlx::Error| e.to_string();
    let on = directory::is_on(&st.cfg);
    let mut tx = st.db.begin().await.map_err(e)?;
    let row: Option<(String, String, String, Uuid, Option<Uuid>, bool)> = sqlx::query_as(concat!(
        "UPDATE participants p SET directory = $2, updated_at = now(),
                in_directory = CASE WHEN $2 AND $3 AND p.in_directory THEN NULL ELSE p.in_directory END
           FROM clients c
          WHERE p.id = $1 AND c.id = p.client_id AND p.status NOT IN ('deleting', 'deleted') AND NOT c.sandbox
          RETURNING p.value, p.country, p.status, c.id, c.partner_id, ",
        directory::untold!(),
        " IS NOT NULL"
    ))
    .bind(id)
    .bind(listed)
    .bind(on)
    .fetch_optional(&mut *tx)
    .await
    .map_err(e)?;
    let (value, country, status, client, partner, untold) =
        row.ok_or("no participant with this id (outside the sandbox)")?;
    if listed {
        crate::api::listed(&value, &country, Some(true)).map_err(|e| e.message)?;
    }
    let detail = json!({ "identifier": value, "listed": listed });
    audit(&mut tx, actor, partner, Some(client), "participant.directory", &id.to_string(), detail).await.map_err(e)?;
    crate::pipeline::tell_directory_in(&mut tx, id).await.map_err(e)?;
    crate::audit::commit(tx, st).await.map_err(e)?;
    st.wake.notify_one();
    let card = match (listed, status.as_str()) {
        (true, "registered") => "its name and country are published".to_string(),
        (true, _) => "its name and country will be published once it is registered".to_string(),
        (false, _) if crate::country::wants_card(&country, &value) => {
            format!("not published any more, although {country} wants it in the Peppol Directory (docs/COUNTRIES.md)")
        }
        (false, _) => "its name and country are not published".to_string(),
    };
    let told = match (untold, on) {
        (false, _) => "",
        (true, true) => "; the Peppol Directory is told",
        (true, false) => "; the Peppol Directory is not told: it is off here (DIRECTORY_API_URL)",
    };
    Ok(format!("{value}: {card}{told}"))
}

fn read_key(path: &str) -> Result<String, String> {
    let key = input(path).and_then(std::io::read_to_string).map_err(|e| format!("migration key file: {e}"))?;
    Ok(key.trim_end_matches(['\r', '\n']).to_string())
}

const PREPARED: &str = "SML migration prepared; still serving until cutover";

/// One step of a participant's move from one SMP to another. `check`: the operator's, of one that comes in, as in
/// [`verify_participant`].
async fn migrate_participant(
    st: &AppState,
    id: &str,
    step: sml::Migration,
    key: &str,
    check: Option<&Check>,
    actor: &str,
) -> Result<String, String> {
    let id = Uuid::parse_str(id).map_err(|_| "participant id is a UUID")?;
    let client = sqlx::query_scalar("SELECT client_id FROM participants WHERE id = $1").bind(id);
    let client: Option<Uuid> = client.fetch_optional(&st.db).await.map_err(|e| e.to_string())?;
    let action = match step {
        sml::Migration::Prepare => "participant.migrate_out",
        sml::Migration::Complete => "participant.migrate_in",
    };
    // (Around the transaction, not in it: the pool may have no other connection.)
    let change = move_participant(st, id, step, key, check);
    crate::audit::outside(st, actor, client, action, &id.to_string(), json!({}), change).await
}

/// Reserve the unique TIN and lock the participant before contacting the SML. The worker and other clients see the new
/// state only after the SML acknowledges the operation.
async fn move_participant(
    st: &AppState,
    id: Uuid,
    step: sml::Migration,
    key: &str,
    check: Option<&Check>,
) -> Result<String, String> {
    let e = |e: sqlx::Error| e.to_string();
    let leaves = matches!(step, sml::Migration::Prepare);
    if leaves {
        // Not only when the SML is asked: by then the Peppol Directory has deleted the entry.
        sml::check_key(key)?;
    }
    let left = leaves && leave_directory(st, id).await?;
    let mut tx = st.db.begin().await.map_err(e)?;
    let value: Option<String> = match step {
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
    .map_err(e)?;
    let value = value.ok_or("participant missing or in the wrong state for migration")?;
    if crate::national_smp::has(&value) {
        return Err(format!("{value} is published by its country's SMP: the move is made there"));
    }
    crate::sandbox::sml_guard(st, &mut *tx, id, !leaves).await.map_err(|(_, msg)| msg)?;
    let checked = match check {
        Some(check) => end_user::check_in(&mut tx, st, id, check).await?,
        None => String::new(),
    };
    if !leaves {
        crate::pipeline::tell_directory_in(&mut tx, id).await.map_err(e)?;
    }
    let moved = sml::migrate(st, &peppol::sbdh::Id::participant(&value), step, key).await;
    moved.map_err(|(_, msg)| match left {
        true => format!(
            "{msg}. The Peppol Directory has deleted its entry already: run this again, or `directory-retry` to have it back"
        ),
        false => msg,
    })?;
    let committed = crate::audit::commit(tx, st).await;
    committed.map_err(|e| format!("SML accepted migration but local commit failed: {e}"))?;
    Ok(checked)
}

/// Has the Peppol Directory delete the entry of a participant that is about to move: the next SMP makes its own once it
/// has the key, and a deletion of ours that came after that would take it out (1.1.1, §6.4). So nothing about it is
/// left in the queue either. Whether there was an entry; an error: the move is not to be prepared. So it is where the
/// Directory is off here and may have one.
async fn leave_directory(st: &AppState, id: Uuid) -> Result<bool, String> {
    let e = |e: sqlx::Error| e.to_string();
    let mut tx = st.db.begin().await.map_err(e)?;
    directory::lock_in(&mut tx, id).await.map_err(e)?;
    let claims = "SELECT o.id, p.value, o.in_directory IS NOT FALSE
                    FROM participants p JOIN participants o ON lower(o.value) = lower(p.value)
                   WHERE p.id = $1 AND p.status = 'registered'";
    let claims: Vec<(Uuid, String, bool)> = sqlx::query_as(claims).bind(id).fetch_all(&mut *tx).await.map_err(e)?;
    let ids: Vec<Uuid> = claims.iter().map(|c| c.0).collect();
    let end = concat!(
        "UPDATE jobs SET done_at = now(), last_error = NULL WHERE kind = 'directory' AND ref_id = ANY($1) AND ",
        open_job!(),
        " AND (locked_until IS NULL OR locked_until < now())"
    );
    sqlx::query(end).bind(&ids).execute(&mut *tx).await.map_err(e)?;
    // What a worker is telling now could be heard after us.
    let telling = concat!(
        "SELECT EXISTS (SELECT 1 FROM jobs WHERE kind = 'directory' AND ref_id = ANY($1) AND ",
        open_job!(),
        ")"
    );
    if sqlx::query_scalar(telling).bind(&ids).fetch_one(&mut *tx).await.map_err(e)? {
        return Err(
            "a worker is telling the Peppol Directory about it at this moment: run this again in a minute".into()
        );
    }
    let entered = claims.iter().find(|c| c.2).map(|c| c.1.clone());
    if let Some(value) = &entered {
        if let Err((perhaps, why)) = directory::tell(st, &peppol::sbdh::Id::participant(value), false).await {
            tx.rollback().await.map_err(e)?;
            if perhaps {
                let mut conn = st.db.acquire().await.map_err(e)?;
                directory::unsure_in(&mut conn, id).await.map_err(e)?;
            }
            return Err(format!(
                "the Peppol Directory has not deleted its entry: {why}. The move is not prepared, as the entry has to go first (Peppol Directory 1.1.1, §6.4): run this again once it answers, with DIRECTORY_API_URL on (docs/OPERATIONS.md, \"Migrating a participant between SMPs\")"
            ));
        }
        directory::confirmed_in(&mut tx, value, false).await.map_err(e)?;
    }
    tx.commit().await.map_err(e)?;
    Ok(entered.is_some())
}

/// Retire the old local record after DNS has switched. An SML Delete here would target the new owner, and so would one
/// in the Peppol Directory.
async fn finish_migration(st: &AppState, id: &str, destination: &str, actor: &str) -> Result<(), String> {
    let id = Uuid::parse_str(id).map_err(|_| "participant id is a UUID")?;
    let ours = st.cfg.smp_public_url.as_deref().ok_or("SMP_PUBLIC_URL is required")?;
    let expected = crate::net::check_target(destination.trim_end_matches('/'), st.cfg.allow_private_network)?;
    if expected.scheme() != "https"
        || expected == crate::net::check_target(ours.trim_end_matches('/'), st.cfg.allow_private_network)?
    {
        return Err("expected the new SMP's HTTPS URL".into());
    }
    let mut tx = st.db.begin().await.map_err(|e| e.to_string())?;
    let (value, client): (String, Uuid) = sqlx::query_as(
        "UPDATE participants
            SET status='deleted', status_detail='migrated out through the SML', updated_at=now()
          WHERE id=$1 AND status='registered' AND status_detail=$2 RETURNING value, client_id",
    )
    .bind(id)
    .bind(PREPARED)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .ok_or("no prepared migration for this participant")?;
    let published =
        crate::transport::smp_of(st, &peppol::sbdh::Id::participant(&value)).await.map_err(|e| e.to_string())?;
    if published.and_then(|url| reqwest::Url::parse(&url).ok()).as_ref() != Some(&expected) {
        return Err("SML DNS does not point at the new SMP yet".into());
    }
    let detail = json!({ "identifier": value, "smp": expected.as_str() });
    audit(&mut tx, actor, None, Some(client), "participant.migrate_finish", &id.to_string(), detail)
        .await
        .map_err(|e| e.to_string())?;
    crate::audit::commit(tx, st).await.map_err(|e| e.to_string())
}

/// The operator has checked that the client owns the TIN (EmaraTax, trade licence) and is who its record says
/// (`check`, in production not without: `end_user::check_in`): the claim becomes a participant and is registered in
/// the SML. A partner's submission is approved the same way (its evidence: `participant-pending`); the partner hears
/// `participant.verified`, then `participant.registered`. A registration that failed (the SML was down for longer than
/// its attempts last) is queued again in the same way. Says what was recorded of the check.
pub async fn verify_participant(st: &AppState, id: Uuid, check: &Check) -> Result<String, String> {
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
    let checked = end_user::check_in(&mut tx, st, id, check).await?;
    let event = "participant.verified";
    crate::partner::participant_event_in(&mut tx, st, client, id, &value, event, Some(&check.actor))
        .await
        .map_err(|e| e.to_string())?;
    crate::pipeline::enqueue_in(&mut tx, crate::pipeline::JOB_SMP_REGISTER, id, 0).await.map_err(|e| e.to_string())?;
    crate::audit::commit(tx, st).await.map_err(|e| e.to_string())?;
    st.wake.notify_one();
    Ok(checked)
}

/// What `/readyz` says at OPS_ADDR, which is all that this command reads: the health check of a container, whose
/// environment is that of the service in it.
async fn ready() -> Result<(), String> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut at = crate::config::ops_addr(&|name| std::env::var(name).ok()).map_err(|e| e.to_string())?;
    if at.ip().is_unspecified() {
        at.set_ip(if at.is_ipv4() { [127, 0, 0, 1].into() } else { std::net::Ipv6Addr::LOCALHOST.into() });
    }
    let http = crate::net::client(true, crate::READY_WITHIN + std::time::Duration::from_secs(1));
    let nobody = |e| format!("no answer at {at} (OPS_ADDR): {}", crate::net::why(e));
    let answer = http.get(format!("http://{at}/readyz")).send().await.map_err(nobody)?;
    let status = answer.status();
    match answer.text().await.map_err(nobody)?.as_str() {
        "ready" => print("ready"),
        "" => Err(format!("no /readyz at {at} (OPS_ADDR): HTTP {status}")),
        why => Err(why.into()),
    }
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
            let chain = Cert::chain_from_pem(&read("FAKE_PEER_CONFIRM_CERT_PATH")?).map_err(|e| e.to_string())?;
            Some((url, chain.into_iter().next().ok_or("no certificate in FAKE_PEER_CONFIRM_CERT_PATH")?))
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

//! Startup and the operator's command line, through the real binary: settings that are missing, invalid or
//! dangerous stop the service with a message naming them; the operator commands work against the database;
//! `serve` answers and, on SIGTERM, drains and exits 0.
//!
//! The database cases need DATABASE_URL_TEST (an asp_test_* database; the binary gets a schema of its own
//! through the URL's search_path) and are skipped when it is unset.

mod common;

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use base64::Engine;
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_fiscenvo-asp");
const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

/// Certificate files (keys owner-only) and an empty static directory.
struct Files {
    dir: PathBuf,
}

impl Files {
    fn new() -> Files {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("asp-startup-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = peppol::testpki::self_signed("POP000001");
        for (name, body) in [("ap.pem", &cert), ("ap.key", &key), ("smp.pem", &cert), ("smp.key", &key)] {
            std::fs::write(dir.join(name), body).unwrap();
            std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::write(dir.join("directory.json"), "{}").unwrap();
        Files { dir }
    }

    fn path(&self, name: &str) -> String {
        self.dir.join(name).to_string_lossy().into_owned()
    }
}

/// A test-stage configuration as the development stack uses it.
fn test_stage(f: &Files, db: &str) -> Vec<(&'static str, String)> {
    let mut v = database(db);
    v.extend([
        ("PEPPOL_STAGE", "test".into()),
        ("ARCHIVE_KEYS", format!("k1:{KEY}")),
        ("API_KEY_PEPPER", KEY.into()),
        ("AP_PUBLIC_URL", "http://127.0.0.1:1/as4".into()),
        ("PEPPOL_AP_CERT_PATH", f.path("ap.pem")),
        ("PEPPOL_AP_KEY_PATH", f.path("ap.key")),
        ("PEPPOL_TRUST_ANY", "true".into()),
        ("PEPPOL_DIRECTORY", format!("static:{}", f.path("directory.json"))),
        ("PEPPOL_REVOCATION_CHECK", "off".into()),
        ("FTA_C5_PARTICIPANT", "0242:000773".into()),
        ("ALLOW_PRIVATE_NETWORK", "true".into()),
        ("API_ADDR", format!("127.0.0.1:{}", common::free_port())),
        ("AP_ADDR", format!("127.0.0.1:{}", common::free_port())),
        ("OPS_ADDR", format!("127.0.0.1:{}", common::free_port())),
    ]);
    v
}

/// A complete production configuration (the database URL may be unreachable: settings are checked first).
fn production(f: &Files, db: &str) -> Vec<(&'static str, String)> {
    vec![
        ("PEPPOL_STAGE", "production".into()),
        ("DATABASE_URL", db.into()),
        ("ARCHIVE_KEYS", format!("k1:{KEY}")),
        ("API_KEY_PEPPER", KEY.into()),
        ("AP_PUBLIC_URL", "https://ap.example.ae/as4".into()),
        ("PEPPOL_AP_CERT_PATH", f.path("ap.pem")),
        ("PEPPOL_AP_KEY_PATH", f.path("ap.key")),
        ("PEPPOL_AP_TRUST_ROOTS_PATH", f.path("ap.pem")),
        ("PEPPOL_SMP_TRUST_ROOTS_PATH", f.path("smp.pem")),
        ("FTA_C5_PARTICIPANT", "0242:000773".into()),
        ("SML_SMP_ID", "FISCENVO-SMP".into()),
        ("SMP_CERT_PATH", f.path("smp.pem")),
        ("SMP_KEY_PATH", f.path("smp.key")),
    ]
}

fn with(mut env: Vec<(&'static str, String)>, name: &'static str, value: Option<&str>) -> Vec<(&'static str, String)> {
    env.retain(|(k, _)| *k != name);
    if let Some(v) = value {
        env.push((name, v.into()));
    }
    env
}

/// The binary with exactly `env` (plus PATH and the coverage tooling's variables).
fn cmd(env: &[(&'static str, String)], args: &[&str]) -> Command {
    let mut c = Command::new(BIN);
    c.env_clear();
    for (k, v) in std::env::vars() {
        if k == "PATH" || k.starts_with("LLVM_") || k.starts_with("CARGO_LLVM_COV") {
            c.env(k, v);
        }
    }
    c.envs(env.iter().map(|(k, v)| (*k, v.as_str()))).args(args);
    c
}

/// Exit code, the command's output (the last stdout line: JSON log lines go to stdout as well) and stderr.
fn run(env: &[(&'static str, String)], args: &[&str]) -> (i32, String, String) {
    let out = cmd(env, args).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let result = if args.first() == Some(&"report-preview") {
        stdout.lines().filter(|l| !l.starts_with("{\"timestamp\"")).collect::<Vec<_>>().join("\n")
    } else {
        stdout.lines().last().unwrap_or("").to_string()
    };
    (
        out.status.code().unwrap_or(-1),
        result.trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    )
}

/// [`run`], with `content` as its standard input, which can be read and not opened by its name: a socket, as the pipe of
/// another user is for a command under `systemd-run --pipe -p User=…`.
fn run_with_input(env: &[(&'static str, String)], args: &[&str], content: &str) -> (bool, String) {
    let (mut ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut c = cmd(env, args);
    c.stdin(std::os::fd::OwnedFd::from(theirs)).stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = c.spawn().unwrap();
    std::io::Write::write_all(&mut ours, content.as_bytes()).unwrap();
    drop(ours);
    let out = child.wait_with_output().unwrap();
    (out.status.success(), String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned())
}

/// A fresh test database for the binary (a schema chosen by the URL's search_path, or through PgBouncer a
/// database of its own; then also the direct address migrations use).
async fn schema_url(schema: &str) -> Option<String> {
    common::fresh(schema).await.map(|(url, _)| url)
}

/// The database settings of the binary's environment.
fn database(db: &str) -> Vec<(&'static str, String)> {
    let mut v = vec![("DATABASE_URL", db.to_string())];
    if let Some(direct) = common::direct_for(db) {
        v.extend([("DATABASE_PGBOUNCER", "on".into()), ("DATABASE_DIRECT_URL", direct)]);
    }
    v
}

#[test]
fn keygen_needs_no_configuration_and_prints_32_random_bytes() {
    let (code, version, _) = run(&[], &["--version"]);
    assert_eq!((code, version.trim()), (0, concat!("fiscenvo-asp ", env!("CARGO_PKG_VERSION"))));
    let (code, a, _) = run(&[], &["keygen"]);
    let (_, b, _) = run(&[], &["keygen"]);
    assert_eq!(code, 0);
    assert_eq!(base64::engine::general_purpose::STANDARD.decode(&a).unwrap().len(), 32);
    assert_ne!(a, b);
}

/// Nor does a forgotten one start the service, with all of its settings there.
#[test]
fn an_unknown_command_or_none_prints_the_usage() {
    let all = test_stage(&Files::new(), "postgres-nowhere://asp_test_none");
    for (env, args) in [(&[][..], &["frobnicate"][..]), (&[], &[]), (&all, &[])] {
        let (code, out, err) = run(env, args);
        assert_eq!((code, out.as_str()), (1, ""), "{args:?}: {err}");
        assert!(err.starts_with("usage:") && err.contains("participant-verify"), "{args:?}: {err}");
    }
}

#[test]
fn missing_invalid_or_dangerous_settings_stop_startup_with_a_message_naming_the_setting() {
    use std::os::unix::fs::PermissionsExt;
    let f = Files::new();
    // Never reached by the settings cases; for the last one an unusable URL gives the database refusal at once
    // (an unreachable server would be retried for half a minute).
    let db = "postgres-nowhere://asp_test_none";
    // `migrate` reads only what it uses (no archive keys, API key pepper or private keys): those cases are `serve`'s.
    let serve_only = ["ARCHIVE_KEYS", "API_KEY_PEPPER is required", "PEPPOL_AP_KEY_PATH: cannot read"];
    let cases: Vec<(Vec<(&'static str, String)>, &str)> = vec![
        (vec![], "PEPPOL_STAGE is required"),
        (with(test_stage(&f, db), "PEPPOL_TRUST_ANY", None), "PEPPOL_TRUST_ANY"),
        (
            with(production(&f, db), "ALLOW_PRIVATE_NETWORK", Some("true")),
            "ALLOW_PRIVATE_NETWORK=true is a test-stage setting",
        ),
        (with(production(&f, db), "PEPPOL_TRUST_ANY", Some("true")), "PEPPOL_TRUST_ANY=true is a test-stage setting"),
        (with(production(&f, db), "PEPPOL_REVOCATION_CHECK", Some("off")), "revocation checking cannot be turned off"),
        (with(production(&f, db), "AP_PUBLIC_URL", Some("http://ap.example.ae/as4")), "AP_PUBLIC_URL must be https"),
        (with(production(&f, db), "ARCHIVE_KEYS", Some("k1:short")), "ARCHIVE_KEYS"),
        (with(production(&f, db), "API_KEY_PEPPER", None), "API_KEY_PEPPER is required"),
        (with(production(&f, db), "FTA_C5_PARTICIPANT", None), "FTA_C5_PARTICIPANT is required in production"),
        (with(production(&f, db), "RETENTION_YEARS", Some("2")), "RETENTION_YEARS must be at least 1, with pint-ae 7"),
        (with(production(&f, db), "FTA_REPORTING", Some("off")), "FTA_REPORTING=off is a test-stage setting"),
        (with(production(&f, db), "MLS_TYPE", Some("FAILURE_ONLY")), "MLS_TYPE=FAILURE_ONLY is a test-stage setting"),
        (
            with(production(&f, db), "FTA_C5_CONFIRMATION", Some("receipt")),
            "FTA_C5_CONFIRMATION=receipt is a test-stage setting",
        ),
        (with(production(&f, db), "PURGE_EXPIRED", Some("yes")), "PURGE_EXPIRED must be on or off"),
        (
            with(production(&f, db), "PEPPOL_AP_KEY_PATH", Some("/nonexistent/ap.key")),
            "PEPPOL_AP_KEY_PATH: cannot read",
        ),
        // Settings pass; the database is unreachable: still a clear refusal, not a panic.
        (production(&f, db), "database:"),
    ];
    for (env, mentions) in cases {
        for command in ["serve", "migrate"] {
            if command == "migrate" && serve_only.contains(&mentions) {
                continue;
            }
            let (code, _, err) = run(&env, &[command]);
            assert_eq!(code, 1, "{mentions}: {err}");
            assert!(err.contains(mentions), "expected {mentions:?} in: {err}");
        }
    }
    // A private key every user on the host can read is refused in production, tolerated in the test stage.
    std::fs::set_permissions(f.path("ap.key"), std::fs::Permissions::from_mode(0o644)).unwrap();
    let (code, _, err) = run(&production(&f, db), &["serve"]);
    assert_eq!(code, 1);
    assert!(err.contains("readable by every user"), "{err}");
    // The migration never reads the access point's key.
    let (_, _, err) = run(&production(&f, db), &["migrate"]);
    assert!(err.contains("database:"), "{err}");
    let (_, _, err) = run(&test_stage(&f, db), &["migrate"]);
    assert!(err.contains("database:"), "only the unreachable database stops the test stage: {err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_operator_commands_manage_clients_keys_participants_and_report_previews() {
    let Some(db) = schema_url("st_cli").await else {
        eprintln!("DATABASE_URL_TEST not set, skipping");
        return;
    };
    let f = Files::new();
    let env = test_stage(&f, &db);
    assert_eq!(run(&env, &["migrate"]).0, 0);
    let (code, client, err) = run(&env, &["client-create", "Acme Trading"]);
    assert_eq!(code, 0, "{err}");
    Uuid::parse_str(&client).unwrap();
    let (code, key, _) = run(&env, &["key-create", &client, "documents:read,documents:write", "ERP"]);
    assert_eq!(code, 0);
    assert!(key.starts_with("fasp_") && key.len() == 5 + 12 + 1 + 64, "{key}");
    let (code, _, err) = run(&env, &["key-create", &client, "documents:read,admin"]);
    assert_eq!((code, err.contains("unknown scope admin")), (1, true), "{err}");
    let (code, _, err) = run(&env, &["key-create", "acme"]);
    assert_eq!((code, err.contains("client id is a UUID")), (1, true), "{err}");
    let (code, _, err) = run(&env, &["key-create"]);
    assert_eq!((code, err.contains("usage:")), (1, true), "{err}");
    let key_id = key.split('_').nth(1).unwrap();
    assert_eq!(run(&env, &["key-revoke", key_id]).0, 0);
    let (code, _, err) = run(&env, &["key-revoke", key_id]);
    assert_eq!((code, err.lines().last()), (1, Some("no such active key")));

    // Verifying a client's claim queues its SML registration; once only.
    let pool = sqlx::postgres::PgPoolOptions::new().max_connections(1).connect(&db).await.unwrap();
    let pid = Uuid::new_v4();
    sqlx::query("INSERT INTO participants (id, client_id, scheme, value, name, status) VALUES ($1, $2, '0235', '0235:1001234567', 'Acme', 'unverified')")
        .bind(pid)
        .bind(Uuid::parse_str(&client).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let (code, out, _) = run(&env, &["participant-verify", &pid.to_string()]);
    assert_eq!((code, out.contains("verified")), (0, true), "{out}");
    let (status, jobs): (String, i64) = sqlx::query_as(
        "SELECT p.status, (SELECT count(*) FROM jobs WHERE kind = 'smp_register' AND ref_id = p.id) FROM participants p WHERE p.id = $1",
    )
    .bind(pid)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), jobs), ("pending", 1));
    let (code, _, err) = run(&env, &["participant-verify", &pid.to_string()]);
    assert_eq!((code, err.contains("no unverified participant")), (1, true), "{err}");
    assert_eq!(run(&env, &["participant-verify", "x"]).0, 1);
    // The register of end users: what the service's own binary takes and prints.
    let pid = pid.to_string();
    let (code, out, err) = run(&env, &["participant-checked", &pid, "--against", "EmaraTax", "--by", "Jane Doe"]);
    assert_eq!((code, out.starts_with("no record checked against EmaraTax, again by 2")), (0, true), "{out} {err}");
    // From a pipe, as into a container that has no file of it.
    let mut set = cmd(&env, &["end-user-set", &pid, "/dev/stdin"]);
    let mut set = set.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    std::io::Write::write_all(&mut set.stdin.take().unwrap(), br#"{"legal_name":"Acme Trading L.L.C"}"#).unwrap();
    let out = set.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("record lacks legal_id, address, contact, "), "{said}");
    // Somebody types one for as long as it takes: until then there is no transaction, which the database would end.
    let typed = f.path("typed");
    assert!(Command::new("mkfifo").arg(&typed).status().unwrap().success());
    let named = with(env.clone(), "PGAPPNAME", Some("st_typed"));
    let set = cmd(&named, &["end-user-set", &pid, &typed]).stdout(Stdio::piped()).spawn().unwrap();
    // (This end opens once the command has the other one.)
    let mut keyboard = std::fs::File::options().write(true).open(&typed).unwrap();
    let begun = "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'st_typed' AND state LIKE 'idle in transaction%'";
    assert_eq!(sqlx::query_scalar::<_, i64>(begun).fetch_one(&pool).await.unwrap(), 0);
    std::io::Write::write_all(&mut keyboard, br#"{"legal_name":"Acme Trading L.L.C"}"#).unwrap();
    drop(keyboard);
    assert!(set.wait_with_output().unwrap().status.success());
    // Every command that is given a file takes its own standard input: all of it is read, and `junk` is not what they want.
    for input in ["-", "/dev/stdin"] {
        let (done, said) = run_with_input(&env, &["end-user-set", &pid, input], r#"{"agreement_date":"2026-12-01"}"#);
        assert!(done && said.contains("record lacks legal_id, address, "), "{input}: {said}");
        let evidence = f.path("evidence");
        for (args, answer) in [
            (&["end-user-set", &pid, input][..], "expected value at line 1 column 1"),
            (&["rules-import", input], "is not that of an archive this release uses"),
            (&["sml-smp-certificate", input], "SML management requires SML_API_URL"),
            (&["participant-migrate-out", &pid, input], "invalid SML migration key"),
            (&["participant-migrate-in", &pid, input, "--against", "x"], "in the wrong state for migration"),
            (&["testbed-send", input, &evidence], "1 of 1 files without a receipt"),
        ] {
            let (done, said) = run_with_input(&env, args, "junk");
            assert!(!done && said.contains(answer), "{args:?}: {said}");
        }
    }
    let (code, out, _) = run(&env, &["participant-checked", &pid, "--against", "EmaraTax", "--by", "Jane Doe"]);
    assert_eq!((code, out.starts_with("the record of 2")), (0, true), "{out}");
    let (code, out, _) = run(&env, &["end-user-evidence", &pid]);
    assert_eq!((code, out.ends_with("  operator:Jane Doe  check: against EmaraTax")), (0, true), "{out}");
    let (code, out, _) = run(&env, &["end-users-due"]);
    assert_eq!((code, out.starts_with(&pid), out.contains("record lacks legal_id")), (0, true, true), "{out}");
    let (code, _, err) = run(&env, &["end-users-due", "all"]);
    assert_eq!((code, err.contains("usage:")), (1, true), "{err}");
    // What the person on call asks: a script goes by the exit code, a program by the JSON and nothing beside it.
    let (code, _, err) = run(&env, &["status"]);
    assert_eq!((code, err.contains("1 of these need somebody")), (1, true), "no worker is running: {err}");
    let (code, _, err) = run(&env, &["status", "--json"]);
    assert_eq!((code, err.contains("need somebody")), (1, false), "{err}");
    let out = cmd(&env, &["status", "--json"]).output().unwrap().stdout;
    let all: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert!(all["needs_somebody"] == true && all["queue"]["needs_somebody"] == true, "{all:#}");
    let (code, out, err) = run(&env, &["document-retry", "--failed-since", "2026-12-01"]);
    assert_eq!((code, out.as_str()), (0, "none"), "{err}");
    // One that waits for its receiver goes now, and the operator reads what he was spared.
    let document = Uuid::new_v4();
    let waits = "INSERT INTO documents (id, client_id, direction, state, fta_state, kind, sender, receiver, doctype, process,
                                        request_sha256, payload, sbdh_instance_id, retain_until)
                 VALUES ($1, $2, 'outbound', 'validated', 'not_required', 'invoice', '0235:1001234567', '0235:1007654321', 'd',
                         'p', '', '', 'i', now())";
    sqlx::query(waits).bind(document).bind(Uuid::parse_str(&client).unwrap()).execute(&pool).await.unwrap();
    let job = "INSERT INTO jobs (kind, ref_id, attempts, max_attempts, run_at) VALUES ('send', $1, 9, 22, '2100-06-01 12:00+00')";
    sqlx::query(job).bind(document).execute(&pool).await.unwrap();
    let (code, out, err) = run(&env, &["document-retry", &document.to_string()]);
    let now = format!("{document}: send is tried now, it would have waited until 2100-06-01T12:00:00Z");
    assert_eq!((code, out), (0, now), "{err}");
    let (code, _, err) = run(&env, &["document-retry", &document.to_string()]);
    assert_eq!((code, err.contains("nothing to retry")), (1, true), "{err}");
    let (code, out, _) = run(&env, &["participant-list", "--status", "pending", "--json"]);
    assert_eq!((code, out.as_str()), (0, "]"), "it is pending: {out}");
    let (code, _, err) = run(&env, &["participant-remove", &pid]);
    assert_eq!((code, err.contains("usage:")), (1, true), "without a reason: {err}");
    // Nobody reads on, as before `| head`.
    for args in [&["client-list"][..], &["status"]] {
        let mut child = cmd(&env, args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        drop(child.stdout.take());
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.code() == Some(1) && err.contains("could not be printed"), "{args:?}: {err}");
    }
    // The same database, in production: nobody is taken on whose record is empty.
    let mut live = production(&f, &db);
    live.extend(database(&db).into_iter().skip(1));
    sqlx::query("UPDATE participants SET status = 'failed'").execute(&pool).await.unwrap();
    let verify = ["participant-verify", &pid, "--against", "EmaraTax"];
    let (code, _, err) = run(&live, &verify);
    assert_eq!((code, err.contains("say who you are with --by")), (1, true), "nor by somebody nameless: {err}");
    let (code, _, err) = run(&with(live.clone(), "OPERATOR", Some("Omar Said")), &verify);
    assert_eq!((code, err.contains("the end user's record lacks legal_id, address,")), (1, true), "{err}");
    let (code, out, err) = run(&env, &["participant-verify", &pid, "--against", "EmaraTax"]);
    assert_eq!((code, out.contains("verified")), (0, true), "{err}");

    // The report of the service levels is all there is on stdout.
    let out = cmd(&env, &["service-report", "2026-12", "--json"]).output().unwrap();
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((&report["period"], &report["levels"][0]["met"]), (&"2026-12".into(), &serde_json::Value::Null));
    let (code, out, _) = run(&env, &["service-report", "2026-12"]);
    assert_eq!((code, out.starts_with("* Backups")), (0, true), "{out}");
    assert_eq!(run(&env, &["service-report"]).0, 1);

    let (code, out, _) = run(&env, &["report-preview", "2026-12"]);
    assert_eq!(code, 0);
    assert!(out.contains("TransactionStatisticsReport") && out.contains("EndUserStatisticsReport"), "{out}");
    let (code, _, err) = run(&env, &["report-preview", "December"]);
    assert_eq!((code, err.lines().last()), (1, Some("period is YYYY-MM")));

    // The audit log has all of it, under the names; its check fails for whoever runs it from cron, and says why.
    let live = with(live, "OPERATOR", Some("Omar Said"));
    assert_eq!(run(&live, &["client-create", "Oasis Retail", "--by", "Jane Doe"]).0, 0);
    assert_eq!(run(&live, &["client-create", "Gulf Ledger"]).0, 0);
    let (code, said, _) = run(&live, &["audit-log", "person", "Omar Said"]);
    assert_eq!((code, said.contains("\toperator:Omar Said\t")), (0, true), "{said}");
    let (code, head, err) = run(&live, &["audit-verify"]);
    assert_eq!((code, head.starts_with("head ")), (0, true), "{head} {err}");
    let head = head.strip_prefix("head ").unwrap();
    assert_eq!(run(&live, &["audit-verify", head]).0, 0);
    let (from, to) = (time::OffsetDateTime::now_utc().date() - time::Duration::DAY, "2999-01-01");
    let exported = cmd(&live, &["audit-export", &from.to_string(), to]).output().unwrap();
    let exported = String::from_utf8(exported.stdout).unwrap();
    let lines: Vec<serde_json::Value> = exported.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let newest = lines.last().unwrap();
    assert_eq!((&newest["actor"], &newest["action"]), (&"operator:Omar Said".into(), &"client.create".into()));
    assert_eq!(format!("{}:{}", newest["n"], newest["mac"].as_str().unwrap()), head, "a head in every line");
    assert_eq!(run(&live, &["audit-export", "yesterday", to]).0, 1);
    let removed =
        "ALTER TABLE audit_log DISABLE TRIGGER USER; DELETE FROM audit_log WHERE id = (SELECT max(id) FROM audit_log)";
    sqlx::raw_sql(removed).execute(&pool).await.unwrap();
    // All of that is where a script keeps it, with the head to go on with once somebody has looked.
    let found = cmd(&live, &["audit-verify", head]).output().unwrap();
    let [said, err] = [found.stdout, found.stderr].map(|s| String::from_utf8(s).unwrap());
    let removed = format!("removed: entry {} (id ", newest["n"]);
    assert!(found.status.code() == Some(1) && said.starts_with(&removed) && !err.contains(&removed), "{said}{err}");
    assert!(said.lines().last().unwrap().starts_with("head ") && said.lines().count() == 2, "{said}");
    assert!(err.contains("1 of these need somebody: docs/OPERATIONS.md, \"See whether"), "{err}");
    let (code, out, err) = run(&live, &["audit-verify", "yesterday's"]);
    assert_eq!((code, out.as_str(), err.contains("a head is <number>:<MAC>")), (1, "", true), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_operator_sends_a_file_of_the_testbed_and_sees_the_refusal_or_the_receipt() {
    let Some(db) = schema_url("st_testbed").await else {
        eprintln!("DATABASE_URL_TEST not set, skipping");
        return;
    };
    let there = common::setup("st_testbed_there").await.unwrap();
    let f = Files::new();
    let directory = serde_json::json!({ "*": { "url": there.as4, "cert_pem": there.ap_cert_pem } });
    std::fs::write(f.path("directory.json"), directory.to_string()).unwrap();
    let header = common::invoice_header(common::SELLER, common::BUYER, "PGD000001-151");
    std::fs::write(f.path("sbd.xml"), peppol::sbdh::wrap(&header, &common::invoice(1))).unwrap();
    let env = test_stage(&f, &db);
    assert_eq!(run(&env, &["migrate"]).0, 0);
    let send = || {
        let out = cmd(&env, &["testbed-send", &f.path("sbd.xml"), &f.path("evidence")]).output().unwrap();
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    };
    // Nobody has registered that number there.
    let (code, shown) = send();
    assert_eq!(code, Some(1), "{shown}");
    assert!(shown.contains("refused: EBMS:0004 PEPPOL:NOT_SERVICED"), "{shown}");
    for fact in ["sha256 ", "message id ", "sent at ", "access point ", "certificate ", &f.path("evidence")] {
        assert!(shown.contains(fact), "{fact}: {shown}");
    }
    there.seller_and_buyer().await;
    let (code, shown) = send();
    assert!(code == Some(0) && shown.contains("result         receipt"), "{code:?} {shown}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_answers_until_sigterm_then_drains_and_exits_cleanly() {
    let Some(db) = schema_url("st_serve").await else {
        eprintln!("DATABASE_URL_TEST not set, skipping");
        return;
    };
    let f = Files::new();
    let smp_port = common::free_port();
    let (second, second_key) = peppol::testpki::self_signed("POP000001");
    std::fs::write(f.path("second.pem"), second).unwrap();
    std::fs::write(f.path("second.key"), second_key).unwrap();
    let mut env = test_stage(&f, &db);
    env.extend([
        ("SMP_ADDR", format!("127.0.0.1:{smp_port}")),
        ("SMP_PUBLIC_URL", format!("http://127.0.0.1:{smp_port}")),
        ("SMP_CERT_PATH", f.path("smp.pem")),
        ("SMP_KEY_PATH", f.path("smp.key")),
        ("PEPPOL_AP_SECOND_CERT_PATH", f.path("second.pem")),
        ("PEPPOL_AP_SECOND_KEY_PATH", f.path("second.key")),
    ]);
    let addr = |k: &str| env.iter().find(|(n, _)| *n == k).unwrap().1.clone();
    let (api, ap, ops) = (addr("API_ADDR"), addr("AP_ADDR"), addr("OPS_ADDR"));
    let mut child = cmd(&env, &["serve"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let pid = child.id().to_string();
    let http = reqwest::Client::new();
    // Each listener begins in a task of its own: on a busy machine one may answer before another is there.
    let smp = format!("127.0.0.1:{smp_port}");
    let listening = || [&api, &ap, &ops, &smp].iter().all(|at| std::net::TcpStream::connect(at).is_ok());
    let mut up = false;
    for _ in 0..200 {
        if listening() && http.get(format!("http://{api}/healthz")).send().await.is_ok_and(|r| r.status() == 200) {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !up {
        let _ = Command::new("kill").args(["-KILL", &pid]).status();
        let mut err = String::new();
        child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
        panic!("the service did not come up: {err}");
    }
    // Every listener answers: ops (readiness), AS4 (an unsigned error for a stranger), SMP (nobody here).
    assert_eq!(http.get(format!("http://{ops}/readyz")).send().await.unwrap().text().await.unwrap(), "ready");
    let res = http
        .post(format!("http://{ap}/as4"))
        .header("Content-Type", "application/soap+xml")
        .body("<x/>")
        .send()
        .await
        .unwrap();
    assert!(res.text().await.unwrap().contains("eb:Error"));
    let smp = http
        .get(format!("http://127.0.0.1:{smp_port}/iso6523-actorid-upis%3A%3A0235%3A1001234567"))
        .send()
        .await
        .unwrap();
    assert_eq!(smp.status(), 404);

    assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
    let waited =
        tokio::time::timeout(Duration::from_secs(150), tokio::task::spawn_blocking(move || child.wait_with_output()))
            .await;
    let out = match waited {
        Ok(r) => r.unwrap().unwrap(),
        Err(_) => {
            let _ = Command::new("kill").args(["-KILL", &pid]).status();
            panic!("the service did not stop after SIGTERM");
        }
    };
    let log = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "exit {:?}: {log}", out.status);
    assert!(log.contains("listening") && log.contains("\"stopped\""), "{log}");
    assert!(log.contains("PEPPOL_AP_SECOND_CERT_PATH is used"), "docs/OPERATIONS.md waits for it: {log}");
    assert!(http.get(format!("http://{api}/healthz")).send().await.is_err(), "the listener is closed");
    assert!(!log.contains("Peppol asks for"), "the test stage may have any limits: {log}");
}

/// Peppol asks a provider to keep a silent connection for 120 seconds and to take documents of 100 MB.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_says_at_its_start_which_settings_are_below_what_peppol_asks_for() {
    let Some(db) = schema_url("st_below").await else {
        eprintln!("DATABASE_URL_TEST not set, skipping");
        return;
    };
    let f = Files::new();
    let mut env = production(&f, &db);
    env.extend(database(&db).into_iter().skip(1));
    let ports = ["API_ADDR", "AP_ADDR", "OPS_ADDR"].map(|a| (a, format!("127.0.0.1:{}", common::free_port())));
    let ops = ports[2].1.clone();
    env.extend(ports);
    let mut child = cmd(&env, &["serve"]).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let http = reqwest::Client::new();
    for _ in 0..200 {
        if http.get(format!("http://{ops}/healthz")).send().await.is_ok() || child.try_wait().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    child.kill().unwrap();
    let mut log = String::new();
    child.stderr.take().unwrap().read_to_string(&mut log).unwrap();
    child.wait().unwrap();
    for setting in ["MAX_DOCUMENT_BYTES=20971520", "HEADER_READ_TIMEOUT_SECS=10", "HTTP_TIMEOUT_SECS=60"] {
        assert!(log.contains(&format!("{setting} is less than Peppol asks for")), "{setting}: {log}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_development_fake_peer_starts_answers_and_stops_on_sigterm() {
    let f = Files::new();
    let (code, _, err) = run(&[], &["fake-peer"]);
    assert_eq!((code, err.lines().last()), (1, Some("FAKE_PEER_CERT_PATH is required")));
    let port = common::free_port();
    // The access point's certificate as its CA delivers it, with the chain.
    let chain = std::fs::read_to_string(f.path("ap.pem")).unwrap() + &peppol::testpki::TestCa::new("Test AP CA").pem;
    std::fs::write(f.path("chain.pem"), chain).unwrap();
    let env = vec![
        ("FAKE_PEER_ADDR", format!("127.0.0.1:{port}")),
        ("FAKE_PEER_CERT_PATH", f.path("ap.pem")),
        ("FAKE_PEER_KEY_PATH", f.path("ap.key")),
        ("FAKE_PEER_CONFIRM_URL", "http://127.0.0.1:9/as4".into()),
        ("FAKE_PEER_CONFIRM_CERT_PATH", f.path("chain.pem")),
    ];
    let mut child = cmd(&env, &["fake-peer"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let http = reqwest::Client::new();
    let mut received = None;
    for _ in 0..100 {
        if let Ok(r) = http.get(format!("http://127.0.0.1:{port}/received")).send().await {
            received = Some(r.text().await.unwrap());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(received.as_deref(), Some("0"), "nothing received yet");
    assert!(Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap().success());
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

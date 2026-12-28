//! Interoperability, the other direction: Oxalis-NG (Apache CXF + WSS4J) sends a signed and encrypted AS4
//! message to OUR access point endpoint, which must verify, decrypt, store the invoice for the receiving
//! participant and answer with a receipt Oxalis accepts.
//!
//! `tests/interop/oxalis-env.sh up`, then
//! `DATABASE_URL_TEST=postgres://…/asp_test_x cargo test -p fiscenvo-asp --test interop_oxalis_inbound -- --ignored`

use std::collections::HashMap;
use std::process::Command;
use std::str::FromStr;
use std::time::Duration;

use fiscenvo_asp::AppState;
use fiscenvo_asp::config::{Config, Directory, Stage};
use peppol::sbdh::{self, Header, Id};
use uuid::Uuid;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs Docker, the Oxalis-NG peer files (tests/interop/oxalis-env.sh up) and DATABASE_URL_TEST"]
async fn oxalis_sends_to_our_access_point() {
    let path = std::env::var("INTEROP_ENV").unwrap_or_else(|_| "/tmp/fiscenvo-asp-interop/env".into());
    let env: HashMap<String, String> = std::fs::read_to_string(path)
        .expect("run tests/interop/oxalis-env.sh up")
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect();
    let dir = env["INTEROP_DIR"].clone();
    let url = std::env::var("DATABASE_URL_TEST").expect("DATABASE_URL_TEST");
    assert!(url.rsplit('/').next().unwrap().starts_with("asp_test_"));
    let admin = sqlx::postgres::PgPoolOptions::new().max_connections(1).connect(&url).await.unwrap();
    sqlx::query("DROP SCHEMA IF EXISTS interop_in CASCADE").execute(&admin).await.unwrap();
    sqlx::query("CREATE SCHEMA interop_in").execute(&admin).await.unwrap();
    let opts = sqlx::postgres::PgConnectOptions::from_str(&url).unwrap().options([("search_path", "interop_in")]);
    let pool = sqlx::postgres::PgPoolOptions::new().max_connections(5).connect_with(opts).await.unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();

    let dir_file = format!("{dir}/empty-directory.json");
    std::fs::write(&dir_file, "{}").unwrap();
    let cfg = Config {
        stage: Stage::Test,
        database_url: String::new(),
        api_addr: "127.0.0.1:0".parse().unwrap(),
        ap_addr: "0.0.0.0:18091".parse().unwrap(),
        smp_addr: None,
        ops_addr: "127.0.0.1:0".parse().unwrap(),
        archive_keys: vec![("t1".into(), [5u8; 32])],
        api_key_pepper: vec![3u8; 32],
        retention_years: 7,
        max_document_bytes: 5 * 1024 * 1024,
        rate_limit_per_minute: 1000,
        ap_cert_pem: std::fs::read_to_string(&env["OUR_CERT"]).unwrap(),
        ap_key_pem: Some(std::fs::read_to_string(&env["OUR_KEY"]).unwrap()),
        ap_second_pem: None,
        ap_public_url: "http://host.docker.internal:18091/as4".into(),
        ap_contact_url: None,
        ap_trust_roots_pem: None,
        smp_trust_roots_pem: None,
        revocation_check: false,
        trust_any: true,
        directory: Directory::Static { path: dir_file },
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
        c5: Default::default(),
        fta_reporting: false,
        enable_tdd_withdraw: true,
        report_only_endpoints: vec![],
        peppol_reporting_receiver: "9925:be0848934496".into(),
        mls_type: "ALWAYS_SEND".into(),
        validator_url: None,
        specifications: vec![&fiscenvo_asp::spec::PINT_AE],
        country: "AE".into(),
        iras: None,
        myinvois: None,
        allow_private_network: true,
        http_timeout: Duration::from_secs(20),
        max_concurrent_requests: 16,
        request_timeout: Duration::from_secs(60),
        purge_expired: false,
        pint_versions: fiscenvo_asp::pint::VERSIONS.to_vec(),
        edelivery: vec![],
        cluster: Default::default(),
        operator: None,
    };
    let st = AppState::with_pool(cfg, pool).unwrap();
    let client = Uuid::new_v4();
    sqlx::query("INSERT INTO clients (id, name) VALUES ($1, 'Oasis Retail')")
        .bind(client)
        .execute(&st.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO participants (id, client_id, scheme, value, name, status) VALUES ($1, $2, '0235', '0235:1007654321', 'Oasis Retail LLC', 'registered')")
        .bind(Uuid::new_v4())
        .bind(client)
        .execute(&st.db)
        .await
        .unwrap();
    let l = tokio::net::TcpListener::bind("0.0.0.0:18091").await.unwrap();
    let app = fiscenvo_asp::ap::as4_router(st.clone());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let invoice =
        std::fs::read_to_string(format!("{}/tests/fixtures/invoice.xml", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let instance = Uuid::new_v4().to_string();
    let h = Header {
        sender: Id::participant("0235:1001234567"),
        receiver: Id::participant("0235:1007654321"),
        document_type: Id::new(
            "peppol-doctype-wildcard",
            "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2::Invoice##urn:peppol:pint:billing-1@ae-1::2.1",
        ),
        process: Id::new("cenbii-procid-ubl", "urn:peppol:bis:billing"),
        instance_id: instance.clone(),
        standard: "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2".into(),
        type_version: "2.1".into(),
        doc_type: "Invoice".into(),
        created: "2026-12-16T10:00:00Z".into(),
        country_c1: Some("AE".into()),
        mls_to: None,
        mls_type: Some("FAILURE_ONLY".into()),
    };
    std::fs::write(format!("{dir}/inbound-sbd.xml"), sbdh::wrap(&h, &invoice)).unwrap();
    let out = tokio::task::spawn_blocking(move || {
        Command::new("docker")
            .args([
                "run",
                "--rm",
                "--add-host=host.docker.internal:host-gateway",
                "-e",
                "MODE=standalone",
                "-e",
                "OXALIS_HOME=/oxalis-ng/conf",
            ])
            .args([
                "-v",
                &format!("{dir}/oxalis/conf:/oxalis-ng/conf"),
                "-v",
                &format!("{dir}/oxalis/ext:/oxalis-ng/ext"),
                "-v",
                &format!("{dir}/oxalis/local:/local"),
            ])
            .args(["-v", &format!("{dir}:/data"), "norstella/oxalis-ng:1.5.1"])
            .args([
                "-f",
                "/data/inbound-sbd.xml",
                "-u",
                "http://host.docker.internal:18091/as4",
                "--cert",
                "/data/POP000001.pem",
            ])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let log = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    let interesting: Vec<&str> = log
        .lines()
        .filter(|l| {
            l.contains("ERROR")
                || l.contains("Exception")
                || l.contains("transmission")
                || l.contains("Receipt")
                || l.contains("failed")
        })
        .take(30)
        .collect();
    eprintln!("{}", interesting.join("\n"));
    let row: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT state, sender, number FROM documents WHERE direction = 'inbound' AND sbdh_instance_id = $1",
    )
    .bind(&instance)
    .fetch_optional(&st.db)
    .await
    .unwrap();
    let (state, sender, number) = row.expect("our AP stored the invoice Oxalis sent");
    assert_eq!(
        (state.as_str(), sender.as_str(), number.as_deref()),
        ("validated", "0235:1001234567", Some("INV-2026-0001"))
    );
    assert!(out.status.success(), "Oxalis did not accept our receipt:\n{log}");
}

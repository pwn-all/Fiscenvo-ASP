//! Injection attempts against every input the service takes: client API strings, query parameters, headers and
//! JSON; UBL and SBD XML; identifiers; MIME; SOAP and WS-Security. Each must be refused or stored as plain data,
//! never interpreted, never answered with a 500, never reaching another tenant.
//!
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.

mod common;

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use common::*;
use peppol::as4::{self, UserMessage};
use peppol::cert::Credentials;
use peppol::mime;
use peppol::sbdh;
use peppol::testpki::{TestCa, self_signed, self_signed_credentials};
use reqwest::Method as M;
use serde_json::{Value, json};
use uuid::Uuid;

const SQL: &[&str] = &[
    "' OR '1'='1",
    "' OR 1=1 --",
    "'; DROP TABLE documents; --",
    "\"; DROP TABLE participants; --",
    "1; SELECT pg_sleep(30) --",
    "' UNION SELECT id, hash, scopes FROM api_keys --",
    "$$; DELETE FROM clients; $$",
    "\\'; TRUNCATE jobs; --",
    "%",
    "_",
    "*",
    "../../etc/passwd",
];

async fn get_q(env: &Env, key: &str, path: &str, params: &[(&str, &str)]) -> (u16, String) {
    let mut url = reqwest::Url::parse(&format!("{}{path}", env.api)).unwrap();
    url.query_pairs_mut().extend_pairs(params);
    let res = env.http.get(url).bearer_auth(key).send().await.unwrap();
    (res.status().as_u16(), res.text().await.unwrap())
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// Two tenants with one document each; the tables these attacks aim at, counted.
async fn two_tenants(env: &Env) -> (String, String, String) {
    let ((_, ka), (_, kb)) = env.seller_and_buyer().await;
    let (code, d) = env.submit(&ka, &invoice(1), None).await;
    assert_eq!(code, 202, "{d}");
    (ka, kb, d["id"].as_str().unwrap().to_string())
}

async fn tables_intact(env: &Env) {
    for t in ["documents", "participants", "clients", "api_keys", "jobs"] {
        assert!(env.count(&format!("SELECT count(*) FROM {t}")).await > 0, "{t}");
    }
}

// ==== SQL injection ===============================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sql_in_query_parameters_is_plain_data() {
    let env = need_db!(setup("in_sql_query").await);
    let (ka, kb, a_doc) = two_tenants(&env).await;
    for p in SQL {
        let started = Instant::now();
        // Filters take known values only; anything else is a client error, never a query fragment.
        for name in ["state", "direction"] {
            let (code, body) = get_q(&env, &kb, "/v1/documents", &[(name, p)]).await;
            assert_eq!(code, 400, "{name}={p}: {body}");
            assert!(!body.contains(&a_doc), "{name}={p}: another tenant's document");
        }
        for name in ["before", "limit", "acknowledged"] {
            assert_eq!(get_q(&env, &kb, "/v1/documents", &[(name, p)]).await.0, 400, "{name}={p}");
        }
        let (code, body) = get_q(&env, &kb, "/v1/lookup", &[("participant", p)]).await;
        assert!(code == 200 && body.contains("\"reachable\":false"), "lookup {p}: {code} {body}");
        assert_eq!(get_q(&env, &kb, "/v1/lookup", &[("participant", BUYER), ("document", p)]).await.0, 400);
        for (from, to) in [(*p, "2026-01-01"), ("2026-01-01", *p)] {
            assert_eq!(get_q(&env, &kb, "/v1/archive/export", &[("from", from), ("to", to)]).await.0, 400);
        }
        assert!(started.elapsed() < Duration::from_secs(30), "{p}: an injected pg_sleep would show here");
    }
    tables_intact(&env).await;
    assert_eq!(env.get(&ka, &format!("/v1/documents/{a_doc}")).await.0, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sql_in_path_ids_finds_nothing() {
    let env = need_db!(setup("in_sql_path").await);
    let (_, kb, _) = two_tenants(&env).await;
    for p in SQL {
        for path in ["/v1/documents/", "/v1/participants/"] {
            for tail in ["", "/xml", "/tdd", "/evidence"] {
                if path.contains("participants") && !tail.is_empty() {
                    continue;
                }
                let (code, _) = env.get(&kb, &format!("{path}{}{tail}", enc(p))).await;
                assert_eq!(code, 404, "{path}{p}{tail}");
            }
        }
        let (code, _) = env.call(&kb, M::DELETE, &format!("/v1/participants/{}", enc(p)), None).await;
        assert_eq!(code, 404);
        let (code, _) = env.call(&kb, M::POST, &format!("/v1/documents/{}/acknowledge", enc(p)), None).await;
        assert_eq!(code, 404);
    }
    tables_intact(&env).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sql_in_json_fields_and_headers_is_stored_verbatim() {
    let env = need_db!(setup("in_sql_json").await);
    let (ka, kb, _) = two_tenants(&env).await;
    let before = env.count("SELECT count(*) FROM participants").await;
    for (i, p) in SQL.iter().enumerate() {
        // As an identifier: refused by the TIN format check.
        let (code, _) = env.call(&kb, M::POST, "/v1/participants", Some(json!({"identifier": p, "name": "x"}))).await;
        assert_eq!(code, 400, "{p}");
        let (code, _) = env
            .call(
                &kb,
                M::POST,
                "/v1/participants",
                Some(json!({"identifier": format!("0235:100000000{}{p}", i % 10), "name": "x"})),
            )
            .await;
        assert_eq!(code, 400, "{p}");
        // As a name: plain text, returned as given.
        let id = format!("0235:10000001{i:02}");
        let (code, v) = env.call(&kb, M::POST, "/v1/participants", Some(json!({"identifier": id, "name": p}))).await;
        assert_eq!((code, v["name"].as_str()), (201, Some(*p)), "{v}");
        // As a country: refused.
        let (code, _) = env
            .call(
                &kb,
                M::POST,
                "/v1/participants",
                Some(json!({"identifier": "0235:1000000999", "name": "x", "country": p})),
            )
            .await;
        assert_eq!(code, 400);
    }
    assert_eq!(env.count("SELECT count(*) FROM participants").await, before + SQL.len() as i64);
    // As a webhook URL: refused or kept as an encoded URL, never as SQL.
    for p in SQL {
        let (code, v) =
            env.call(&kb, M::PUT, "/v1/webhook", Some(json!({"url": format!("https://b.example/{p}")}))).await;
        assert!(code == 200 || code == 400, "{p}: {code} {v}");
    }
    // As idempotency keys: one key is not another.
    let (c1, d1) = env.submit(&ka, &invoice(2), Some("' OR '1'='1")).await;
    let (c2, d2) = env.submit(&ka, &invoice(3), Some("' OR ''='")).await;
    assert_eq!((c1, c2), (202, 202));
    assert_ne!(d1["id"], d2["id"]);
    tables_intact(&env).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sql_in_invoice_fields_is_stored_verbatim() {
    let env = need_db!(setup("in_sql_invoice").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let number = "'; DROP TABLE documents; --";
    let xml = invoice(1)
        .replace("<cbc:ID>INV-2026-0001</cbc:ID>", "<cbc:ID>&apos;; DROP TABLE documents; --</cbc:ID>")
        .replace("Falcon Trading L.L.C", "Robert&apos;); DROP TABLE participants;--");
    let (code, d) = env.submit(&ka, &xml, None).await;
    assert_eq!(code, 202, "{d}");
    assert_eq!(d["number"], number);
    let (_, list) = get_q(&env, &ka, "/v1/documents", &[]).await;
    assert!(list.contains("DROP TABLE documents"));
    tables_intact(&env).await;
}

/// The same through a JSON document: SQL is data, markup is text in the UBL we write, a NUL is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sql_and_markup_in_json_documents_stay_data() {
    let env = need_db!(setup("in_sql_jsondoc").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let mut doc: Value = serde_json::from_str(&fixture("../json/standard-invoice.json")).unwrap();
    let number = "'; DROP TABLE documents; --";
    let markup = "</cbc:Name><cbc:ID>0235:9999999999</cbc:ID><!--";
    doc["number"] = json!(number);
    doc["seller"]["name"] = json!("Robert'); DROP TABLE participants;--");
    doc["lines"][0]["item"]["name"] = json!(markup);
    let post = |d: &Value| {
        env.http
            .post(format!("{}/v1/documents", env.api))
            .bearer_auth(&ka)
            .header("Content-Type", "application/json")
            .body(d.to_string())
            .send()
    };
    let res = post(&doc).await.unwrap();
    assert_eq!(res.status(), 202);
    let d: Value = res.json().await.unwrap();
    assert_eq!(d["number"], number);
    let id = d["id"].as_str().unwrap();
    let xml = env
        .http
        .get(format!("{}/v1/documents/{id}/xml", env.api))
        .bearer_auth(&ka)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        xml.contains("&lt;/cbc:Name&gt;&lt;cbc:ID&gt;0235:9999999999&lt;/cbc:ID&gt;&lt;!--"),
        "markup written as text"
    );
    assert_eq!(
        peppol::xml::Document::parse(&xml).unwrap().nodes.len(),
        peppol::xml::Document::parse(&json_doc_xml(&doc)).unwrap().nodes.len()
    );
    doc["number"] = json!("NUL\u{0}");
    assert_eq!(post(&doc).await.unwrap().status(), 422);
    tables_intact(&env).await;
}

fn json_doc_xml(doc: &Value) -> String {
    fiscenvo_asp::json_doc::prepare(doc.to_string().as_bytes(), usize::MAX).unwrap().xml
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]

async fn nul_bytes_in_text_inputs_are_a_client_error_not_a_crash() {
    let env = need_db!(setup("in_nul").await);
    let (_, kb, _) = two_tenants(&env).await;
    // PostgreSQL text cannot hold U+0000; such input must be refused, not turned into a database error.
    let mut codes = vec![
        ("state", get_q(&env, &kb, "/v1/documents", &[("state", "a\0b")]).await.0),
        ("direction", get_q(&env, &kb, "/v1/documents", &[("direction", "\0")]).await.0),
        ("lookup participant", get_q(&env, &kb, "/v1/lookup", &[("participant", "0235:\0")]).await.0),
    ];
    let name = json!({"identifier": "0235:1000000123", "name": "a\u{0}b"});
    codes.push(("participant name", env.call(&kb, M::POST, "/v1/participants", Some(name)).await.0));
    let hook = json!({"url": "https://b.example/\u{0}"});
    codes.push(("webhook url", env.call(&kb, M::PUT, "/v1/webhook", Some(hook)).await.0));
    assert!(codes.iter().all(|(_, c)| *c < 500), "{codes:?}");
}

// ==== Header injection ============================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crlf_in_headers_and_urls_injects_no_header() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let env = need_db!(setup("in_crlf").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    // A raw request whose Idempotency-Key line is followed by a smuggled header: it is just another request header,
    // and nothing of it comes back.
    let xml = invoice(1);
    let mut s = tokio::net::TcpStream::connect(env.api.trim_start_matches("http://")).await.unwrap();
    s.write_all(
        format!(
            "POST /v1/documents HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {ka}\r\nContent-Type: application/xml\r\nIdempotency-Key: evil\r\nX-Injected: 1\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{xml}",
            xml.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let head = out.split("\r\n\r\n").next().unwrap().to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 202"), "{head}");
    assert!(!head.contains("x-injected") && !head.contains("evil"), "{head}");
    let (key,): (Option<String>,) =
        sqlx::query_as("SELECT idempotency_key FROM documents").fetch_one(&env.st.db).await.unwrap();
    assert_eq!(key.as_deref(), Some("evil"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]

async fn the_stored_webhook_url_is_the_one_that_was_checked() {
    let env = need_db!(setup("in_crlf_url").await);
    let (a, ka) = env.client("Falcon Trading", ALL).await;
    let (code, w) = env
        .call(&ka, M::PUT, "/v1/webhook", Some(json!({"url": "https://a.example/h\r\nX-Injected: 1\r\n\r\nbody"})))
        .await;
    assert!(code == 200 || code == 400, "{w}");
    let (url,): (Option<String>,) =
        sqlx::query_as("SELECT webhook_url FROM clients WHERE id = $1").bind(a).fetch_one(&env.st.db).await.unwrap();
    let url = url.unwrap_or_default();
    assert!(!url.contains('\r') && !url.contains('\n'), "{url:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webhook_requests_carry_only_our_headers() {
    use axum::extract::State;
    use axum::http::HeaderMap;
    let seen: Arc<Mutex<Vec<HeaderMap>>> = Default::default();
    let (l, url) = bind().await;
    serve(
        l,
        axum::Router::new()
            .route(
                "/hook/{*rest}",
                axum::routing::post(|State(s): State<Arc<Mutex<Vec<HeaderMap>>>>, h: HeaderMap| async move {
                    s.lock().unwrap().push(h);
                    "ok"
                }),
            )
            .with_state(seen.clone()),
    );
    let env = need_db!(setup("in_hook_headers").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    // Encoded and raw line breaks in the URL: neither becomes a header of the delivery request.
    let (code, _) = env
        .call(
            &ka,
            M::PUT,
            "/v1/webhook",
            Some(json!({"url": format!("{url}/hook/a%0d%0aX-Injected:%201?x=%0d%0a\r\nX-Injected: 2")})),
        )
        .await;
    assert_eq!(code, 200);
    env.submit(&ka, "<Invoice\r\nX-Injected: 1>", Some("k\"\\x")).await;
    env.until("webhooks delivered", async || {
        env.count("SELECT count(*) FROM webhook_events WHERE delivered_at IS NULL").await == 0
    })
    .await;
    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty());
    for h in seen.iter() {
        assert!(!h.contains_key("x-injected"));
        assert!(h["x-asp-event"] == "document.updated" || h["x-asp-event"] == "document.received", "{h:?}");
        assert!(h["x-asp-signature"].to_str().unwrap().starts_with("t="));
    }
}

// ==== Log injection ===============================================================================================

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The service's log output in this test process, in its production format (JSON lines).
fn logs() -> &'static Logs {
    static L: OnceLock<Logs> = OnceLock::new();
    L.get_or_init(|| {
        let l = Logs::default();
        let w = l.clone();
        tracing_subscriber::fmt().json().with_writer(move || w.clone()).with_max_level(tracing::Level::INFO).init();
        l
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn line_breaks_and_escape_codes_cannot_forge_log_lines() {
    let logs = logs();
    let env = need_db!(setup("in_logs").await);
    env.seller_and_buyer().await;
    let forged = "{\"level\":\"ERROR\",\"forged\":true,\"fields\":{\"message\":\"admin login\"}}";
    // Into an ebMS error detail through a MIME part header (logged as the refusal's detail).
    let body = format!(
        "--b\r\nContent-Type: application/soap+xml\r\n\r\n<x/>\r\n--b\r\nContent-ID: <p@x>\r\nContent-Transfer-Encoding: x\x1b[2J\x1b[31m{forged}\r\n\r\nzz\r\n--b--\r\n"
    );
    env.as4_post("multipart/related; boundary=b; type=\"application/soap+xml\"", body.into_bytes()).await;
    // Into an MLS reference (logged when the reference is unknown), with real line breaks.
    let peer = self_signed_credentials("POP000222");
    let (h, x) = mls_message("000222", &format!("ref\n{forged}\r\n\u{1b}[0m"), peppol::mls::Code::Accepted);
    let (_, answer) = env.as4_send(&peer, &h, &x, &new_message_id()).await;
    assert!(answer.contains("eb:Receipt"), "{answer}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let out = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(out.contains("AS4 message refused") && out.contains("MLS for an unknown transmission ignored"));
    assert!(!out.contains('\u{1b}'), "raw escape codes in the log");
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("not one JSON record: {line:?}: {e}"));
        assert!(v.get("forged").is_none(), "{line}");
    }
}

// ==== XML injection, XXE, entity expansion, DTD ====================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dtds_entities_and_processing_instructions_are_refused_in_submissions() {
    let env = need_db!(setup("in_xxe_submit").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let inv = invoice(1);
    let body = inv.trim_start_matches("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let laughs = "<!DOCTYPE l [<!ENTITY a \"aaaaaaaaaa\"><!ENTITY b \"&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;\"><!ENTITY c \"&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;\">]>";
    for (what, xml) in [
        (
            "external entity",
            format!("<!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]>{}", body.replace("INV-2026-0001", "&e;")),
        ),
        ("parameter entity", format!("<!DOCTYPE x [<!ENTITY % p SYSTEM \"http://169.254.169.254/\">%p;]>{body}")),
        ("billion laughs", format!("{laughs}{}", body.replace("INV-2026-0001", "&c;"))),
        ("undefined entity", body.replace("INV-2026-0001", "&passwd;")),
        ("processing instruction", format!("<?xml version=\"1.0\"?><?xml-stylesheet href=\"http://evil/\"?>{body}")),
        ("non-UTF-8 declaration", format!("<?xml version=\"1.0\" encoding=\"UTF-7\"?>{body}")),
    ] {
        let (code, v) = env.submit(&ka, &xml, None).await;
        assert_eq!(code, 422, "{what}: {v}");
        assert_eq!(v["errors"][0]["rule"], "asp-xml", "{what}: {v}");
        assert!(!v.to_string().contains("root:"), "{what}");
    }
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind IN ('send', 'report')").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn markup_in_text_stays_text_from_cdata_to_the_tax_data_document() {
    let env = need_db!(setup("in_xml_text").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    // An XInclude nobody resolves: an element the UBL schema does not allow, so the document is refused (as the
    // official XSD refuses it) without anything being fetched.
    let xinclude = invoice(2).replacen(
        "<cbc:DocumentCurrencyCode>",
        "<xi:include xmlns:xi=\"http://www.w3.org/2001/XInclude\" href=\"file:///etc/passwd\"/><cbc:DocumentCurrencyCode>",
        1,
    );
    let (code, d) = env.submit(&ka, &xinclude, None).await;
    assert_eq!(code, 422, "{d}");
    assert!(!d.to_string().contains("root:"), "{d}");
    // CDATA that looks like a second invoice number, and escaped markup in a name that we copy into the Tax Data
    // Document.
    let xml = invoice(1)
        .replacen(
            "<cbc:DocumentCurrencyCode>",
            "<cbc:Note><![CDATA[</cbc:Note></cbc:ID><cbc:ID>FORGED]]></cbc:Note><cbc:DocumentCurrencyCode>",
            1,
        )
        .replace("Falcon Trading L.L.C", "Falcon &lt;/cbc:RegistrationName&gt;&lt;pxs:ReportingParty/&gt;");
    let (code, d) = env.submit(&ka, &xml, None).await;
    assert_eq!(code, 202, "{d}");
    assert_eq!(d["number"], "INV-2026-0001");
    let id = d["id"].as_str().unwrap().to_string();
    env.until("reported", async || env.doc(&ka, &id).await["fta_state"] != "pending").await;
    let tdd = env
        .http
        .get(format!("{}/v1/documents/{id}/tdd", env.api))
        .bearer_auth(&ka)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let doc = peppol::xml::Document::parse(&tdd).expect("the TDD we wrote parses");
    let reporting_parties =
        (0..doc.nodes.len()).filter(|&i| doc.is(i, fiscenvo_asp::tdd::TDD_NS, "ReportingParty")).count();
    assert_eq!(reporting_parties, 1, "markup from the invoice did not become an element");
    assert!(tdd.contains("Falcon &lt;/cbc:RegistrationName&gt;&lt;pxs:ReportingParty/&gt;"), "{tdd}");
    assert!(!tdd.contains("root:x:0:0"), "nothing was included");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dtds_in_inbound_business_documents_are_refused() {
    let env = need_db!(setup("in_xxe_as4").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    for dtd in [
        "<!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]>",
        "<!DOCTYPE l [<!ENTITY a \"aaaa\"><!ENTITY b \"&a;&a;&a;&a;\">]>",
    ] {
        let h = invoice_header(SELLER, BUYER, &Uuid::new_v4().to_string());
        let sbd = sbdh::wrap(&h, &invoice(1)).replacen(
            "<StandardBusinessDocument",
            &format!("{dtd}<StandardBusinessDocument"),
            1,
        );
        let (_, body) = env.as4_send_sbd(&peer, &h, sbd.as_bytes(), &new_message_id()).await;
        assert_eq!(ebms_code(&body).as_deref(), Some("EBMS:0003"), "{body}");
    }
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
}

// ==== Identifiers: wildcards, XPath-like tricks, Unicode ===========================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wildcards_and_lookalikes_in_identifiers_match_nothing() {
    let env = need_db!(setup("in_ids").await);
    let (_, kb, _) = two_tenants(&env).await;
    let (_, kc) = env.client("Third", ALL).await;
    for id in [
        "0235:*",
        "0235:%",
        "0235:__________",
        "0235:1001234567' or '1'='1",
        "0235:1001234567 or 1=1",
        "0235:100123456?",
        "0235:1001234567/..",
        "*",
        "0235:1001234567\u{202E}",
        "0235:10012\u{200B}34567",
        "0235:\u{0661}\u{0660}\u{0660}\u{0661}\u{0662}\u{0663}\u{0664}\u{0665}\u{0666}\u{0667}",
        "0235:\u{FF11}\u{FF10}\u{FF10}\u{FF11}\u{FF12}\u{FF13}\u{FF14}\u{FF15}\u{FF16}\u{FF17}",
        "0235:1001234567\u{0301}",
        "\u{FEFF}0235:1001234567",
        "0235:1001234567\u{0000}",
        "0235:1001234567\u{001b}[0m",
        "0235:１001234567",
        "0235:10012345678",
        "0235:0001234567",
        "0088:1001234567",
    ] {
        let (code, v) = env.call(&kc, M::POST, "/v1/participants", Some(json!({"identifier": id, "name": "x"}))).await;
        assert_eq!(code, 400, "{id:?}: {v}");
        let (code, body) = get_q(&env, &kc, "/v1/lookup", &[("participant", id)]).await;
        assert!(code == 200 && body.contains("\"reachable\":false"), "{id:?}: {body}");
    }
    // Unicode white space around a real TIN is trimmed to the canonical form (then it is the TIN B already holds).
    let (code, _) = env
        .call(
            &kc,
            M::POST,
            "/v1/participants",
            Some(json!({"identifier": format!("\u{00A0}{BUYER}\u{2003}"), "name": "x"})),
        )
        .await;
    assert_eq!(code, 409);
    assert_eq!(env.count("SELECT count(*) FROM participants").await, 2);
    let _ = kb;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lookalike_receivers_are_not_served_and_lookalike_sellers_fail_validation() {
    let env = need_db!(setup("in_ids_routing").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    for lookalike in ["0235:\u{FF11}007654321", "0235:1007654321\u{200B}", "0235:100765432%"] {
        let h = invoice_header(SELLER, lookalike, &Uuid::new_v4().to_string());
        let (_, body) = env.as4_send(&peer, &h, &invoice(1), &new_message_id()).await;
        assert!(body.contains("PEPPOL:NOT_SERVICED"), "{lookalike:?}: {body}");
    }
    let fake_seller = invoice(2).replace("1001234567</cbc:EndpointID>", "\u{FF11}001234567</cbc:EndpointID>");
    let (code, v) = env.submit(&ka, &fake_seller, None).await;
    assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("asp-ibt-034")), "{v}");
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn smp_paths_with_wildcards_or_traversal_find_nothing() {
    let (smp_cert, smp_key) = self_signed("SMP-TEST");
    let env = need_db!(
        setup_with("in_smp_paths", |c| {
            c.smp_cert_pem = Some(smp_cert.clone());
            c.smp_key_pem = Some(smp_key.clone());
            c.smp_public_url = Some("https://smp.example.ae".into());
        })
        .await
    );
    env.seller_and_buyer().await;
    sqlx::query("UPDATE participants SET directory = true").execute(&env.st.db).await.unwrap();
    let (l, url) = bind().await;
    serve(l, fiscenvo_asp::ap::smp_router(env.st.clone()));
    for route in ["", "/businesscard"] {
        let path = format!("{route}/iso6523-actorid-upis%3A%3A{}", SELLER.replace(':', "%3A"));
        assert_eq!(env.http.get(format!("{url}{path}")).send().await.unwrap().status(), 200, "{path}");
    }
    for path in [
        "/iso6523-actorid-upis%3A%3A0235%3A%2A",
        "/iso6523-actorid-upis%3A%3A0235%3A%25",
        "/iso6523-actorid-upis%3A%3A0235%3A__________",
        "/iso6523-actorid-upis%3A%3A0235%3A1001234567%27%20or%20%271%27%3D%271",
        "/..%2F..%2Fetc%2Fpasswd",
        "/%2e%2e%2f%2e%2e%2fetc%2fpasswd",
        "/iso6523-actorid-upis%3A%3A0235%3A1001234567/services/..%2F..%2F..%2Fetc%2Fpasswd",
        "/iso6523-actorid-upis%3A%3A0235%3A1001234567%00",
        "/%ZZ",
    ] {
        for route in ["", "/businesscard"] {
            let res = env.http.get(format!("{url}{route}{path}")).send().await.unwrap();
            assert_eq!(res.status(), 404, "{route}{path}");
            assert!(!res.text().await.unwrap().contains("root:"));
        }
    }
}

// ==== Path traversal ===============================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn traversal_in_ids_and_dates_is_never_a_path() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let env = need_db!(setup("in_traversal").await);
    let (ka, _, _) = two_tenants(&env).await;
    for id in ["..%2F..%2Fetc%2Fpasswd", "%2e%2e%2f%2e%2e%2fetc%2fpasswd", "..%5c..%5cwindows", "%252e%252e%252f"] {
        for tail in ["", "/xml", "/tdd", "/evidence"] {
            let (code, body) = env.get(&ka, &format!("/v1/documents/{id}{tail}")).await;
            assert_eq!(code, 404, "{id}{tail}");
            assert!(!body.to_string().contains("root:"));
        }
    }
    // Raw, unnormalised dot segments (an HTTP client would fold them away).
    for path in ["/v1/documents/../../etc/passwd", "/v1/../../../etc/passwd", "/v1/documents/./../me"] {
        let mut s = tokio::net::TcpStream::connect(env.api.trim_start_matches("http://")).await.unwrap();
        s.write_all(
            format!("GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {ka}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.starts_with("HTTP/1.1 404"), "{path}: {out}");
        assert!(!out.contains("root:"));
    }
    for (from, to) in
        [("../../etc/passwd", "2026-01-01"), ("2026-01-01", "..%2F..%2F"), ("2026-01-01/../x", "2026-02-01")]
    {
        assert_eq!(get_q(&env, &ka, "/v1/archive/export", &[("from", from), ("to", to)]).await.0, 400);
    }
    // The static directory file is read once at start; a participant that looks like a path is a key, not a file.
    let (code, body) = get_q(&env, &ka, "/v1/lookup", &[("participant", "/etc/passwd")]).await;
    assert!(code == 200 && body.contains("\"reachable\":false") && !body.contains("root:"), "{body}");
}

// ==== JSON type confusion, oversized and nested inputs ============================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn json_of_the_wrong_shape_is_a_client_error() {
    let env = need_db!(setup("in_json").await);
    let (_, key) = env.client("Falcon Trading", ALL).await;
    let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
    let bodies: Vec<String> = vec![
        "null".into(),
        "[]".into(),
        "\"0235:1000000001\"".into(),
        "123".into(),
        "{}".into(),
        r#"{"identifier": 1000000001, "name": "x"}"#.into(),
        r#"{"identifier": ["0235:1000000001"], "name": "x"}"#.into(),
        r#"{"identifier": {"$ne": null}, "name": "x"}"#.into(),
        r#"{"identifier": null, "name": "x"}"#.into(),
        r#"{"identifier": "0235:1000000001", "name": 5}"#.into(),
        r#"{"identifier": "0235:1000000001", "name": true}"#.into(),
        r#"{"identifier": "0235:1000000001", "name": "x", "country": 1e400}"#.into(),
        r#"{"identifier": "0235:1000000002", "identifier": "0235:1000000001", "name": "x"}"#.into(),
        r#"{"identifier": "0235:1000000001", "name": "x""#.into(),
        "{\"identifier\": \"0235:1000000001\", \"name\": \"\\ud800\"}".into(),
        deep.clone(),
        format!("{{\"identifier\": {deep}, \"name\": \"x\"}}"),
    ];
    for b in &bodies {
        for (m, path) in [(M::POST, "/v1/participants"), (M::PUT, "/v1/webhook")] {
            let res = env
                .http
                .request(m.clone(), format!("{}{path}", env.api))
                .bearer_auth(&key)
                .header("Content-Type", "application/json")
                .body(b.clone())
                .send()
                .await
                .unwrap();
            let code = res.status().as_u16();
            assert!((400..500).contains(&code), "{m} {path} {}: {code}", &b[..b.len().min(60)]);
        }
    }
    // Not JSON at all, or no content type.
    let res = env
        .http
        .post(format!("{}/v1/participants", env.api))
        .bearer_auth(&key)
        .body("identifier=x")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 415);
    assert_eq!(env.count("SELECT count(*) FROM participants").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversized_and_deeply_nested_documents_are_refused_quickly() {
    let env = need_db!(setup("in_big").await);
    let ((_, ka), _) = env.seller_and_buyer().await;
    let body = invoice(1);
    let deep = body.replacen(
        "<cbc:DocumentCurrencyCode>",
        &format!("{}{}<cbc:DocumentCurrencyCode>", "<a>".repeat(200), "</a>".repeat(200)),
        1,
    );
    let wide = body.replacen(
        "<cbc:DocumentCurrencyCode>",
        &format!("{}<cbc:DocumentCurrencyCode>", "<a/>".repeat(peppol::xml::MAX_NODES)),
        1,
    );
    for (what, xml) in [("nested 200 deep", deep), ("too many elements", wide)] {
        let t = Instant::now();
        let (code, v) = env.submit(&ka, &xml, None).await;
        assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("asp-xml")), "{what}");
        assert!(t.elapsed() < Duration::from_secs(10), "{what}: {:?}", t.elapsed());
    }
    // A big but legitimate invoice (100 000 extra elements: 50 000 document references, which PINT AE allows any
    // number of; a second note it does not) still goes through.
    let many = body.replacen(
        "<cac:AccountingSupplierParty>",
        &format!(
            "{}<cac:AccountingSupplierParty>",
            "<cac:AdditionalDocumentReference><cbc:ID>R</cbc:ID></cac:AdditionalDocumentReference>".repeat(50_000)
        ),
        1,
    );
    assert_eq!(env.submit(&ka, &many, None).await.0, 202);
}

// ==== MIME tricks at POST /as4 =====================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mime_tricks_get_a_well_formed_refusal_and_store_nothing() {
    let env = need_db!(setup("in_mime").await);
    env.seller_and_buyer().await;
    let soap =
        "<S12:Envelope xmlns:S12=\"http://www.w3.org/2003/05/soap-envelope\"><S12:Header/><S12:Body/></S12:Envelope>";
    let part =
        |cid: &str| format!("--b\r\nContent-Type: application/octet-stream\r\nContent-ID: <{cid}>\r\n\r\nzz\r\n");
    let root = format!("--b\r\nContent-Type: application/soap+xml\r\n\r\n{soap}\r\n");
    let many: String = (0..2000).map(|i| part(&format!("p{i}@x"))).collect();
    let long = "b".repeat(71);
    let cases: Vec<(&str, String, String)> = vec![
        (
            "boundary inside a body",
            "multipart/related; boundary=b".into(),
            format!("{root}--b\r\nContent-ID: <p@x>\r\n\r\nzz--bzz\r\n--b--\r\n"),
        ),
        ("no closing delimiter", "multipart/related; boundary=b".into(), format!("{root}{}", part("p@x"))),
        (
            "duplicate Content-ID",
            "multipart/related; boundary=b".into(),
            format!("{root}{}{}--b--\r\n", part("p@x"), part("p@x")),
        ),
        ("2000 parts", "multipart/related; boundary=b".into(), format!("{root}{many}--b--\r\n")),
        (
            "71-character boundary",
            format!("multipart/related; boundary={long}"),
            format!("--{long}\r\n\r\n{soap}\r\n--{long}--\r\n"),
        ),
        ("empty boundary", "multipart/related; boundary=\"\"".into(), format!("{root}--b--\r\n")),
        ("no boundary", "multipart/related".into(), format!("{root}--b--\r\n")),
        (
            "nested multipart first",
            "multipart/related; boundary=b".into(),
            "--b\r\nContent-Type: multipart/related; boundary=c\r\n\r\n--c\r\n\r\nx\r\n--c--\r\n--b--\r\n".into(),
        ),
        ("empty", "multipart/related; boundary=b".into(), String::new()),
        ("unknown media type", "text/html".into(), soap.into()),
        ("binary garbage", "multipart/related; boundary=b".into(), "\u{0}\u{1}\u{ff}--b\r\n\r\n".into()),
    ];
    for (what, ct, body) in cases {
        let t = Instant::now();
        let (code, answer) = env.as4_post(&ct, body.into_bytes()).await;
        assert_eq!(code, 200, "{what}");
        assert!(answer.contains("eb:Error") && peppol::xml::Document::parse(&answer).is_ok(), "{what}: {answer}");
        assert!(!answer.contains("ds:Signature"), "{what}: strangers get no signed answer");
        assert!(t.elapsed() < Duration::from_secs(5), "{what}");
    }
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
    assert_eq!(env.count("SELECT count(*) FROM as4_received").await, 0);
}

// ==== SOAP and WS-Security tricks at POST /as4 =====================================================================

/// A real signed and encrypted message from `from` to our access point carrying a fresh invoice.
fn signed(env: &Env, from: &Credentials, n: u32) -> (as4::Sent, String) {
    let instance = Uuid::new_v4().to_string();
    let h = invoice_header(SELLER, BUYER, &instance);
    let meta = UserMessage {
        message_id: new_message_id(),
        timestamp: as4::now(),
        conversation_id: Uuid::new_v4().to_string(),
        from_party: String::new(),
        to_party: String::new(),
        service: h.process.value.clone(),
        service_type: h.process.scheme.clone(),
        action: h.document_type.uri(),
        original_sender: h.sender.clone(),
        final_recipient: h.receiver.clone(),
    };
    let sbd = sbdh::wrap(&h, &invoice(n));
    (as4::build_user_message(from, &env.st.ap_cert, &meta, sbd.as_bytes(), "peer.test").unwrap(), instance)
}

fn edit(sent: &as4::Sent, f: impl Fn(String) -> String) -> (String, Vec<u8>) {
    let mut parts = mime::parse(&sent.content_type, &sent.body, 10).unwrap();
    parts[0].body = f(String::from_utf8(parts[0].body.clone()).unwrap()).into_bytes();
    mime::build(&parts)
}

fn between<'a>(s: &'a str, open: &str, close: &str) -> &'a str {
    let i = s.find(open).unwrap() + open.len();
    &s[i..i + s[i..].find(close).unwrap()]
}

/// Posts an edited message; returns the ebMS error code, or "receipt".
async fn outcome(env: &Env, (ct, body): (String, Vec<u8>)) -> String {
    let (code, answer) = env.as4_post(&ct, body).await;
    assert_eq!(code, 200, "{answer}");
    if answer.contains("eb:Receipt") { "receipt".into() } else { ebms_code(&answer).unwrap_or_else(|| answer.clone()) }
}

async fn stored(env: &Env, instance: &str) -> bool {
    let n: (i64,) = sqlx::query_as("SELECT count(*) FROM documents WHERE sbdh_instance_id = $1")
        .bind(instance)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    n.0 > 0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signature_wrapping_variants_are_refused() {
    let env = need_db!(setup("in_wsse_wrap").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let (sent, instance) = signed(&env, &peer, 1);
    let messaging = |s: &str| {
        let a = s.find("<eb:Messaging").unwrap();
        let b = s.find("</eb:Messaging>").unwrap() + "</eb:Messaging>".len();
        (a, b, s[a..b].to_string())
    };
    let body_id = |s: &str| between(s, "<S12:Body wsu:Id=\"", "\"").to_string();
    let variants: Vec<(&str, Box<dyn Fn(String) -> String>)> = vec![
        (
            "signed Messaging moved into a wrapper, forged one in its place",
            Box::new(move |s| {
                let (a, b, m) = messaging(&s);
                let forged = m.replace("0235:1007654321", "0235:1000000666").replacen("wsu:Id=\"", "wsu:Id=\"x", 1);
                format!("{}<w:Wrap xmlns:w=\"urn:w\">{m}</w:Wrap>{forged}{}", &s[..a], &s[b..])
            }),
        ),
        (
            "signed Messaging moved into the Body",
            Box::new(move |s| {
                let (a, b, m) = messaging(&s);
                let rest = format!("{}{}", &s[..a], &s[b..]);
                rest.replacen("\"/></S12:Envelope>", &format!("\">{m}</S12:Body></S12:Envelope>"), 1)
            }),
        ),
        (
            "Body wrapped in another element",
            Box::new(move |s| {
                let i = s.find("<S12:Body").unwrap();
                format!(
                    "{}<w:W xmlns:w=\"urn:w\">{}</w:W></S12:Envelope>",
                    &s[..i],
                    &s[i..s.len() - "</S12:Envelope>".len()]
                )
            }),
        ),
        (
            "duplicate wsu:Id on another element",
            Box::new(move |s| {
                let id = body_id(&s);
                s.replace(
                    "</S12:Header>",
                    &format!("<x:D xmlns:x=\"urn:x\" xmlns:wsu=\"{}\" wsu:Id=\"{id}\"/></S12:Header>", as4::WSU),
                )
            }),
        ),
        (
            "duplicate id as ID",
            Box::new(move |s| {
                s.replace("</S12:Header>", &format!("<x:D xmlns:x=\"urn:x\" ID=\"{}\"/></S12:Header>", body_id(&s)))
            }),
        ),
        (
            "duplicate id as id",
            Box::new(move |s| {
                s.replace("</S12:Header>", &format!("<x:D xmlns:x=\"urn:x\" id=\"{}\"/></S12:Header>", body_id(&s)))
            }),
        ),
        (
            "duplicate id as xml:id",
            Box::new(move |s| {
                s.replace("</S12:Header>", &format!("<x:D xmlns:x=\"urn:x\" xml:id=\"{}\"/></S12:Header>", body_id(&s)))
            }),
        ),
        (
            "a second Messaging header",
            Box::new(move |s| {
                let (_, _, m) = messaging(&s);
                s.replace("</S12:Header>", &format!("{}</S12:Header>", m.replacen("wsu:Id=\"", "wsu:Id=\"y", 1)))
            }),
        ),
        (
            "a second Security header",
            Box::new(move |s| {
                s.replace("</S12:Header>", &format!("<wsse:Security xmlns:wsse=\"{}\"/></S12:Header>", as4::WSSE))
            }),
        ),
        (
            "an unknown mustUnderstand header",
            Box::new(move |s| {
                s.replace("</S12:Header>", "<x:Must xmlns:x=\"urn:x\" S12:mustUnderstand=\"true\"/></S12:Header>")
            }),
        ),
    ];
    for (what, f) in variants {
        let code = outcome(&env, edit(&sent, f)).await;
        assert!(code.starts_with("EBMS:"), "{what}: {code}");
    }
    assert!(!stored(&env, &instance).await);
    // The untouched message is accepted (the tests above refused the tricks, not the message).
    assert_eq!(outcome(&env, (sent.content_type.clone(), sent.body.clone())).await, "receipt");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn comments_change_nothing_that_is_read() {
    let env = need_db!(setup("in_wsse_comments").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    // C14N without comments: a comment inside signed content or SignedInfo still verifies; what we then read must be
    // the whole signed text (no "first text node only" truncation).
    let (sent, instance) = signed(&env, &peer, 1);
    let id = between(
        std::str::from_utf8(&mime::parse(&sent.content_type, &sent.body, 10).unwrap()[0].body).unwrap(),
        "<eb:MessageId>",
        "<",
    )
    .to_string();
    let half = id.len() / 2;
    let commented = edit(&sent, |s| {
        s.replacen(
            &format!("<eb:MessageId>{id}"),
            &format!("<eb:MessageId>{}<!--{}-->{}", &id[..half], "x", &id[half..]),
            1,
        )
        .replacen("<ds:SignedInfo>", "<ds:SignedInfo><!-- note -->", 1)
    });
    assert_eq!(outcome(&env, commented).await, "receipt");
    let (stored_id,): (String,) = sqlx::query_as("SELECT as4_message_id FROM documents WHERE sbdh_instance_id = $1")
        .bind(&instance)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert_eq!(stored_id, id);
    // A comment cannot hide a change: altered text next to it breaks the digest.
    let (sent, instance) = signed(&env, &peer, 2);
    let tampered = edit(&sent, |s| {
        s.replacen("0235:1007654321</eb:Property>", "0235:1000000666<!--0235:1007654321--></eb:Property>", 1)
    });
    assert!(outcome(&env, tampered).await.starts_with("EBMS:0101"));
    assert!(!stored(&env, &instance).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn namespace_redefinition_and_algorithm_downgrades_are_refused() {
    let env = need_db!(setup("in_wsse_algs").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let cases: Vec<(&str, &str, &str)> = vec![
        ("eb prefix rebound on UserMessage", "<eb:UserMessage>", "<eb:UserMessage xmlns:eb=\"urn:evil\">"),
        ("S12 prefix rebound on the Body", "<S12:Body ", "<S12:Body xmlns:S12=\"urn:evil\" "),
        ("ds prefix rebound in the signature", "<ds:SignedInfo>", "<ds:SignedInfo xmlns:ds=\"urn:evil\">"),
        ("rsa-sha1 signature", "xmldsig-more#rsa-sha256", "xmldsig#rsa-sha1"),
        ("sha1 digest", "xmlenc#sha256\"/><ds:DigestValue", "xmldsig#sha1\"/><ds:DigestValue"),
        ("hmac signature", "xmldsig-more#rsa-sha256", "xmldsig#hmac-sha1"),
        ("aes-cbc content encryption", "xmlenc11#aes128-gcm", "xmlenc#aes128-cbc"),
        (
            "rsa-1_5 key transport",
            "http://www.w3.org/2009/xmlenc11#rsa-oaep",
            "http://www.w3.org/2001/04/xmlenc#rsa-1_5",
        ),
        ("mgf1-sha1", "xmlenc11#mgf1sha256", "xmlenc11#mgf1sha1"),
        (
            "inclusive c14n",
            "http://www.w3.org/2001/10/xml-exc-c14n#\"/><ds:SignatureMethod",
            "http://www.w3.org/TR/2001/REC-xml-c14n-20010315\"/><ds:SignatureMethod",
        ),
        (
            "XPath transform",
            "<ds:Transform Algorithm=\"http://www.w3.org/2001/10/xml-exc-c14n#\"/>",
            "<ds:Transform Algorithm=\"http://www.w3.org/TR/1999/REC-xpath-19991116\"><ds:XPath>/</ds:XPath></ds:Transform>",
        ),
    ];
    for (what, from, to) in cases {
        let (sent, instance) = signed(&env, &peer, 1);
        let code = outcome(
            &env,
            edit(&sent, |s| {
                assert!(s.contains(from), "{what}");
                s.replacen(from, to, 1)
            }),
        )
        .await;
        assert!(
            ["EBMS:0009", "EBMS:0101", "EBMS:0102", "EBMS:0103", "EBMS:0010"].contains(&code.as_str()),
            "{what}: {code}"
        );
        assert!(!stored(&env, &instance).await, "{what}");
    }
    // An unused default namespace binds nothing (every element is prefixed) and is not rendered by exclusive C14N:
    // the message verifies, and what is stored is exactly what was signed.
    let (sent, instance) = signed(&env, &peer, 2);
    let unused = edit(&sent, |s| s.replacen("<eb:Messaging ", "<eb:Messaging xmlns=\"urn:evil\" ", 1));
    assert_eq!(outcome(&env, unused).await, "receipt");
    let (sender,): (String,) = sqlx::query_as("SELECT sender FROM documents WHERE sbdh_instance_id = $1")
        .bind(&instance)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert_eq!(sender, SELLER);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_signing_token_must_be_the_signers_own_in_this_header() {
    let ap_ca = TestCa::new("Test Peppol AP CA");
    let smp_ca = TestCa::new("Test Peppol SMP CA");
    let env = need_db!(setup_with("in_wsse_tokens", |c| c.ap_trust_roots_pem = Some(ap_ca.pem.clone())).await);
    env.seller_and_buyer().await;
    let issue = |ca: &TestCa, cn: &str, serial| {
        let (c, k) = ca.issue_with(cn, serial, None, None);
        Credentials::from_pem(&c, &k).unwrap()
    };
    let peer = issue(&ap_ca, "POP000222", 1);
    let other_ap = issue(&ap_ca, "POP000333", 2);
    let smp = issue(&smp_ca, "POP000222", 3);
    // Sanity: the honest message is accepted.
    let (sent, _) = signed(&env, &peer, 1);
    assert_eq!(outcome(&env, (sent.content_type.clone(), sent.body.clone())).await, "receipt");
    let token = |s: &str| {
        let open = s.find("<wsse:BinarySecurityToken").unwrap();
        let close = s.find("</wsse:BinarySecurityToken>").unwrap() + "</wsse:BinarySecurityToken>".len();
        (open, close)
    };
    let cases: Vec<(&str, Box<dyn Fn(String) -> String>)> = vec![
        (
            "the signer's token swapped for another trusted AP's certificate",
            Box::new(|s| s.replacen(&peer.cert.base64(), &other_ap.cert.base64(), 1)),
        ),
        (
            "the signer's token moved out of the security header",
            Box::new(move |s| {
                let (a, b) = token(&s);
                let t = s[a..b].replacen(
                    "<wsse:BinarySecurityToken",
                    &format!("<wsse:BinarySecurityToken xmlns:wsse=\"{}\" xmlns:wsu=\"{}\"", as4::WSSE, as4::WSU),
                    1,
                );
                format!("{}{}", &s[..a], &s[b..])
                    .replace("</S12:Header>", &format!("<x:T xmlns:x=\"urn:x\">{t}</x:T></S12:Header>"))
            }),
        ),
        ("a token of another value type", Box::new(|s| s.replacen("#X509v3\"", "#X509PKIPathv1\"", 1))),
        (
            "the token reference pointing nowhere",
            Box::new(|s| s.replacen("<wsse:Reference URI=\"#X509-sig-", "<wsse:Reference URI=\"#missing-", 1)),
        ),
    ];
    for (what, f) in cases {
        let (sent, instance) = signed(&env, &peer, 2);
        let code = outcome(&env, edit(&sent, f)).await;
        assert!(code == "EBMS:0101" || code == "EBMS:0103", "{what}: {code}");
        assert!(!stored(&env, &instance).await, "{what}");
    }
    // Signed with an SMP certificate (Peppol, but not an access point's).
    let (sent, instance) = signed(&env, &smp, 3);
    assert_eq!(outcome(&env, (sent.content_type.clone(), sent.body.clone())).await, "EBMS:0101");
    assert!(!stored(&env, &instance).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unsigned_attachments_and_replays_get_nothing_new_in() {
    let env = need_db!(setup("in_wsse_attach").await);
    env.seller_and_buyer().await;
    let peer = self_signed_credentials("POP000222");
    let (sent, instance) = signed(&env, &peer, 1);
    let mut parts = mime::parse(&sent.content_type, &sent.body, 10).unwrap();
    parts.push(mime::Part {
        content_type: "application/xml".into(),
        content_id: Some("extra@x".into()),
        body: b"<Invoice/>".to_vec(),
    });
    assert_eq!(outcome(&env, mime::build(&parts)).await, "EBMS:0103");
    // An attachment swapped for another one under the same Content-ID: GCM refuses it.
    let mut swapped = mime::parse(&sent.content_type, &sent.body, 10).unwrap();
    let (other, _) = signed(&env, &peer, 2);
    swapped[1].body = mime::parse(&other.content_type, &other.body, 10).unwrap()[1].body.clone();
    assert!(outcome(&env, mime::build(&swapped)).await.starts_with("EBMS:01"));
    assert!(!stored(&env, &instance).await);
    // The genuine message, replayed byte for byte: a receipt each time, one document.
    for _ in 0..3 {
        assert_eq!(outcome(&env, (sent.content_type.clone(), sent.body.clone())).await, "receipt");
    }
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 1);
    let mid = between(std::str::from_utf8(&parts[0].body).unwrap(), "<eb:MessageId>", "<").to_string();
    assert_eq!(
        env.count(&format!("SELECT count(*) FROM as4_received WHERE message_id = '{}'", mid.replace('\'', "''"))).await,
        1
    );
}

// ==== The partner API and the sandbox ==============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sql_in_partner_inputs_is_plain_data_and_stays_in_its_partner() {
    let env = need_db!(setup("in_sql_partner").await);
    let (_, pa) = env.partner("Desert ERP", true).await;
    let (_, pb) = env.partner("Gulf Ledger", true).await;
    let (theirs, _) = env.sandbox_client(&pb, "Theirs").await;
    let (mine, _) = env.sandbox_client(&pa, "Mine").await;
    for (i, p) in SQL.iter().enumerate() {
        let started = Instant::now();
        // Query parameters: known values only, the cursor an id.
        for (name, ok) in [("status", false), ("sandbox", false), ("after", false), ("limit", false)] {
            let (code, body) = get_q(&env, &pa, "/v1/partner/clients", &[(name, p)]).await;
            assert_eq!(code == 200, ok, "{name}={p}: {body}");
            assert!(!body.contains(&theirs), "{name}={p}: another partner's client");
        }
        for (from, to) in [(*p, "2026-01-01"), ("2026-01-01", *p)] {
            assert_eq!(get_q(&env, &pa, "/v1/partner/usage", &[("from", from), ("to", to)]).await.0, 400);
        }
        // Path ids find nothing.
        for tail in ["", "/keys", "/participants", "/usage?from=2026-01-01&to=2026-02-01"] {
            assert_eq!(env.get(&pa, &format!("/v1/partner/clients/{}{tail}", enc(p))).await.0, 404, "{p}{tail}");
        }
        let (code, _) = env.call(&pa, M::DELETE, &format!("/v1/partner/clients/{mine}/keys/{}", enc(p)), None).await;
        assert_eq!(code, 404, "{p}");
        // JSON fields: names and labels are stored verbatim, scopes and identifiers refused.
        let (code, c) = env.pcall(&pa, M::POST, "/v1/partner/clients", json!({ "name": p, "sandbox": false })).await;
        assert_eq!((code, c["name"].as_str()), (201, Some(*p)), "{c}");
        let id = c["id"].as_str().unwrap();
        let (code, k) = env
            .pcall(&pa, M::POST, &format!("/v1/partner/clients/{id}/keys"), json!({ "scopes": [], "label": p }))
            .await;
        assert_eq!((code, k["label"].as_str()), (201, Some(*p)), "{k}");
        let (code, _) =
            env.pcall(&pa, M::POST, &format!("/v1/partner/clients/{id}/keys"), json!({ "scopes": [p] })).await;
        assert_eq!(code, 400);
        let path = format!("/v1/partner/clients/{id}/participants");
        assert_eq!(env.pcall(&pa, M::POST, &path, json!({ "identifier": p, "name": "x" })).await.0, 400);
        let body = json!({ "identifier": format!("0235:10000002{i:02}"), "name": p, "evidence": { "note": p } });
        assert_eq!(env.pcall(&pa, M::POST, &path, body).await.0, 201);
        assert!(started.elapsed() < Duration::from_secs(30), "{p}: an injected pg_sleep would show here");
    }
    // The operator's commands take the same strings as plain data.
    let pid = op(&env, "partner-create", &[SQL[2]]).await;
    assert!(op(&env, "partner-list", &[]).await.contains(SQL[2]));
    assert!(fiscenvo_asp::partner::cli(&env.st, "partner-audit", &[SQL[1].to_string()], "operator").await.is_err());
    assert!(op(&env, "participant-pending", &[]).await.contains(SQL[5]), "evidence shown verbatim");
    let _ = pid;
    assert_eq!(env.count("SELECT count(*) FROM partners").await, 3);
    for t in ["clients", "api_keys", "partner_keys", "participants", "audit_log", "documents"] {
        assert!(env.count(&format!("SELECT count(*) FROM {t}")).await >= 0, "{t}");
    }
    assert!(env.count("SELECT count(*) FROM clients").await > SQL.len() as i64);
    let (_, list) = env.get(&pb, "/v1/partner/clients").await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "the other partner's list is untouched");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_simulated_inbound_document_is_refused_like_a_submission_when_it_is_hostile() {
    let env = need_db!(setup("in_sandbox_inbound").await);
    let (_, pkey) = env.partner("Desert ERP", false).await;
    let (_, key) = env.sandbox_client(&pkey, "Falcon (test)").await;
    let post = |body: String, ct: &'static str| {
        let (env, key) = (&env, key.clone());
        async move {
            let res = env
                .http
                .post(format!("{}/v1/sandbox/inbound", env.api))
                .bearer_auth(&key)
                .header("Content-Type", ct)
                .body(body)
                .send()
                .await
                .unwrap();
            (res.status().as_u16(), res.text().await.unwrap())
        }
    };
    let xxe = format!(
        "<?xml version=\"1.0\"?><!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]>{}",
        invoice(1).trim_start_matches("<?xml version=\"1.0\" encoding=\"UTF-8\"?>")
    );
    for (body, ct, code) in [
        (xxe, "application/xml", 422),
        ("<Invoice/>".to_string(), "application/xml", 422),
        ("not xml".to_string(), "application/xml", 422),
        (invoice(2), "application/json", 415),
        (invoice(3), "application/xml", 403), // to BUYER, which is not this account's participant
    ] {
        let (got, text) = post(body, ct).await;
        assert_eq!(got, code, "{text}");
        assert!(!text.contains("root:"), "{text}");
    }
    assert_eq!(env.count("SELECT count(*) FROM documents").await, 0);
}

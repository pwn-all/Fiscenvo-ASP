//! Property tests (proptest) for the service's own readers of untrusted input: the UBL reader (generated and
//! mutated invoices, amounts at the Decimal limits), the Tax Data Document builder on whatever the reader accepts,
//! and the client API's JSON bodies and query strings through the real router (in process, with a database).
//! Never a panic, never a 5xx, and what is accepted stays consistent.
//!
//! The API part needs DATABASE_URL_TEST (an asp_test_* database); it is skipped when unset.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;
use fiscenvo_asp::{tdd, ubl};
use peppol::xml::Document;
use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
use rust_decimal::Decimal;
use serde_json::Value;
use tower::ServiceExt;

fn runner(cases: u32) -> TestRunner {
    TestRunner::new_with_rng(
        Config { cases, failure_persistence: None, ..Config::default() },
        TestRng::deterministic_rng(RngAlgorithm::ChaCha),
    )
}

// ---- UBL reader and TDD builder -----------------------------------------------------------------------------------

/// Amounts as they may appear: ordinary, signed, the Decimal limits and just past them, scientific, junk.
fn amount() -> impl Strategy<Value = String> {
    prop_oneof![
        12 => "-?[0-9]{1,12}(\\.[0-9]{1,4})?",
        1 => "[0-9]{25,40}",
        1 => Just("79228162514264337593543950335".to_string()),
        1 => Just("-79228162514264337593543950335".to_string()),
        1 => Just("79228162514264337593543950336".to_string()),
        1 => Just("0.0000000000000000000000000001".to_string()),
        1 => Just("1e5".to_string()),
        1 => Just(String::new()),
        1 => "[ -~]{0,12}",
    ]
}

/// Text for names and identifiers, escaped as XML text (so the document stays well formed).
fn text() -> impl Strategy<Value = String> {
    "[ -~\u{e9}\u{202E}\u{FFFD}]{0,30}".prop_map(|s| peppol::xml::esc(&s))
}

fn invoice_from(f: &Fields) -> String {
    let base = invoice(1);
    base.replace(">1000.00</cbc:TaxExclusiveAmount>", &format!(">{}</cbc:TaxExclusiveAmount>", f.ex))
        .replace(">1050.00</cbc:TaxInclusiveAmount>", &format!(">{}</cbc:TaxInclusiveAmount>", f.inc))
        .replacen(
            "<cbc:TaxAmount currencyID=\"AED\">50.00",
            &format!("<cbc:TaxAmount currencyID=\"{}\">{}", f.tax_currency, f.tax),
            1,
        )
        .replace(">AED</cbc:DocumentCurrencyCode>", &format!(">{}</cbc:DocumentCurrencyCode>", f.currency))
        .replace(">1001234567</cbc:EndpointID>", &format!(">{}</cbc:EndpointID>", f.seller))
        .replace("Falcon Trading L.L.C", &f.name)
        .replace(">380</cbc:InvoiceTypeCode>", &format!(">{}</cbc:InvoiceTypeCode>", f.type_code))
        .replace("<cbc:IssueDate>2026-12-15", &format!("<cbc:IssueDate>{}", f.date))
}

#[derive(Debug, Clone)]
struct Fields {
    ex: String,
    inc: String,
    tax: String,
    currency: String,
    tax_currency: String,
    seller: String,
    name: String,
    type_code: String,
    date: String,
}

fn fields() -> impl Strategy<Value = Fields> {
    (
        (amount(), amount(), amount(), any::<bool>()),
        prop_oneof![6 => Just("AED".to_string()), 1 => "[A-Z]{0,4}"],
        prop_oneof![6 => Just("AED".to_string()), 1 => "[A-Z]{3}"],
        prop_oneof![6 => Just("1001234567".to_string()), 1 => "[0-9]{0,12}", 1 => text()],
        prop_oneof![6 => "[A-Za-z][ -~\u{e9}]{0,30}".prop_map(|s| peppol::xml::esc(&s)), 1 => text()],
        prop_oneof![6 => Just("380".to_string()), 1 => "[0-9]{1,3}"],
        prop_oneof![6 => Just("2026-12-15".to_string()), 1 => "[0-9-]{0,12}"],
    )
        .prop_map(|((ex, inc, tax, consistent), currency, tax_currency, seller, name, type_code, date)| {
            // Half the time the totals add up, so that the reader's acceptance path is exercised too.
            let sum = || ex.parse::<Decimal>().ok()?.checked_add(tax.parse::<Decimal>().ok()?);
            let inc = if consistent { sum().map(|d| d.to_string()).unwrap_or(inc) } else { inc };
            Fields { ex, inc, tax, currency, tax_currency, seller, name, type_code, date }
        })
}

/// A Tax Data Document for an accepted invoice (or, `None`, a refused one) is well-formed XML.
fn tdd_of(source: &Document, u: Option<&ubl::Ubl>) {
    let r = tdd::Reporting {
        role: tdd::Role::Receiver,
        type_code: if u.is_some() { "S" } else { "F" },
        scope: "D",
        reporter: "0235:1007654321",
        c5_id: "000773",
        representative_id: "000001",
        transport_header_id: Some("i-1"),
        date: "2026-12-16",
        time: "10:00:00Z",
    };
    let x = tdd::build(&r, u, source);
    Document::parse(&x).unwrap_or_else(|e| panic!("TDD must be well formed: {e:?}\n{x}"));
}

#[test]
fn generated_invoices_are_read_or_refused_and_accepted_totals_add_up() {
    let accepted = std::cell::Cell::new(0);
    runner(2000)
        .run(&fields(), |f| {
            let x = invoice_from(&f);
            match ubl::read(&x) {
                Ok((u, doc)) => {
                    // Whatever is accepted satisfies ibt-109 + ibt-110 = ibt-112 without overflow.
                    let tax = u.tax_totals.iter().find(|(c, _)| *c == u.currency).map(|(_, a)| *a).unwrap();
                    assert_eq!(u.tax_exclusive.checked_add(tax), u.tax_inclusive, "{f:?}");
                    tdd_of(&doc, Some(&u));
                    accepted.set(accepted.get() + 1);
                }
                Err(v) => assert!(!v.is_empty() && v.iter().all(|v| !v.rule.is_empty()), "{f:?}"),
            }
            Ok(())
        })
        .unwrap();
    assert!(accepted.get() >= 100, "the acceptance path must be exercised ({} of 2000)", accepted.get());
}

const FRAGMENTS: [&str; 12] = [
    "<",
    "&",
    "<!DOCTYPE x>",
    "<cbc:EmbeddedDocumentBinaryObject>",
    "</cbc:EmbeddedDocumentBinaryObject>",
    "<cbc:ID>2</cbc:ID>",
    "<cac:LegalMonetaryTotal/>",
    "\u{0}",
    "]]>",
    "xmlns:cbc=\"urn:x\"",
    "79228162514264337593543950335",
    "<cbc:TaxAmount currencyID=\"AED\">1</cbc:TaxAmount>",
];

fn mutate(src: &str, edits: &[(u8, usize, usize)]) -> String {
    let mut b = src.as_bytes().to_vec();
    for &(op, at, arg) in edits {
        let i = at % (b.len() + 1);
        match op {
            0 if i < b.len() => {
                b.remove(i);
            }
            1 => {
                let f = FRAGMENTS[arg % FRAGMENTS.len()].as_bytes();
                b.splice(i..i, f.iter().copied());
            }
            2 if i < b.len() => b[i] ^= 1 << (arg % 8),
            _ => b.truncate(i.max(b.len() / 2)),
        }
    }
    String::from_utf8_lossy(&b).into_owned()
}

#[test]
fn mutated_invoices_never_panic_the_reader_or_the_report_builder() {
    let base = invoice(1);
    let usd = fixture("invoice-usd.xml");
    runner(3000)
        .run(&(prop::collection::vec((0u8..4, any::<usize>(), any::<usize>()), 1..6), any::<bool>()), |(e, which)| {
            let x = mutate(if which { &base } else { &usd }, &e);
            let accepted = ubl::read(&x);
            if let Ok(source) = Document::parse(&x) {
                // An inbound document that fails validation is still reported (type F) if it is XML at all.
                tdd_of(&source, accepted.as_ref().ok().map(|(u, _)| u));
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn totals_at_the_decimal_limit_are_violations_not_panics() {
    let max = Decimal::MAX.to_string();
    for (ex, tax, inc) in [
        (max.as_str(), "1", max.as_str()),
        (max.as_str(), max.as_str(), max.as_str()),
        ("-79228162514264337593543950335", "-1", max.as_str()),
        (max.as_str(), "0", max.as_str()),
    ] {
        let f = Fields {
            ex: ex.into(),
            inc: inc.into(),
            tax: tax.into(),
            currency: "AED".into(),
            tax_currency: "AED".into(),
            seller: "1001234567".into(),
            name: "x".into(),
            type_code: "380".into(),
            date: "2026-12-15".into(),
        };
        let r = ubl::read(&invoice_from(&f));
        assert_eq!(r.is_ok(), tax == "0", "{ex} + {tax} = {inc}: {:?}", r.err());
    }
}

// ---- JSON documents -------------------------------------------------------------------------------------------

/// One of PINT AE and one of EN 16931.
fn json_examples() -> [String; 2] {
    ["foreign-currency", "bis-billing-3"]
        .map(|name| std::fs::read_to_string(format!("{}/tests/json/{name}.json", env!("CARGO_MANIFEST_DIR"))).unwrap())
}

/// Whatever a JSON document becomes: refused with problems that have a rule and, but for the document as a whole,
/// a path; or a UBL document the reader takes (its totals add up), written the same way again.
fn json_outcome(body: &[u8]) {
    match fiscenvo_asp::json_doc::prepare(body, 1 << 20) {
        Ok(p) => {
            ubl::read(&p.xml).expect("the UBL we write is read back, its totals adding up");
            assert_eq!(fiscenvo_asp::json_doc::prepare(body, 1 << 20).unwrap().xml, p.xml);
        }
        Err(fiscenvo_asp::json_doc::Refusal::Invalid(problems)) => {
            assert!(!problems.is_empty());
            assert!(problems.iter().all(|p| p.rule.starts_with("json-") && !p.message.is_empty()), "{problems:?}");
        }
        Err(fiscenvo_asp::json_doc::Refusal::TooLarge(n)) => assert!(n > 1 << 20),
    }
}

#[test]
fn mutated_json_documents_never_panic_and_what_is_written_reads_back() {
    for base in json_examples() {
        runner(1500)
            .run(&prop::collection::vec((0u8..4, any::<usize>(), any::<usize>()), 1..6), |e| {
                json_outcome(mutate(&base, &e).as_bytes());
                Ok(())
            })
            .unwrap();
    }
}

/// Any value in any field of a valid document.
#[test]
fn any_value_in_any_field_of_a_json_document() {
    fn leaves(v: &Value, at: &mut Vec<Vec<String>>, path: Vec<String>) {
        match v {
            Value::Object(o) => o.iter().for_each(|(k, x)| leaves(x, at, [path.clone(), vec![k.clone()]].concat())),
            Value::Array(a) => {
                a.iter().enumerate().for_each(|(i, x)| leaves(x, at, [path.clone(), vec![i.to_string()]].concat()))
            }
            _ => at.push(path),
        }
    }
    for example in json_examples() {
        let doc: Value = serde_json::from_str(&example).unwrap();
        let mut paths = Vec::new();
        leaves(&doc, &mut paths, Vec::new());
        runner(1000)
            .run(&(0..paths.len(), json()), |(i, value)| {
                let mut d = doc.clone();
                let target = paths[i].iter().fold(&mut d, |v, k| match k.parse::<usize>() {
                    Ok(n) if v.is_array() => &mut v[n],
                    _ => &mut v[k.as_str()],
                });
                *target = value;
                json_outcome(d.to_string().as_bytes());
                Ok(())
            })
            .unwrap();
    }
}

// ---- Client API JSON inputs -------------------------------------------------------------------------------------

fn json() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::from),
        any::<f64>().prop_filter("finite", |f| f.is_finite()).prop_map(Value::from),
        any::<String>().prop_map(Value::String),
        prop::sample::select(
            &[
                "0235:1001234567",
                "0235:1001234567' OR '1'='1",
                "0235:１００１２３４５６７",
                "0235:1001234567\u{202E}",
                "AE",
                "ae",
                "https://127.0.0.1/h",
                "https://erp.example.com/h",
                "javascript:alert(1)",
                "\r\nX-Injected: 1",
                "",
            ][..]
        )
        .prop_map(|s| Value::String(s.to_string())),
    ];
    leaf.prop_recursive(3, 24, 5, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..5).prop_map(Value::Array),
            prop::collection::btree_map(
                prop_oneof![
                    prop::sample::select(&["identifier", "name", "country", "url", "__proto__", "id", "status"][..])
                        .prop_map(str::to_string),
                    any::<String>()
                ],
                inner,
                0..5
            )
            .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

/// Bodies shaped like the real ones, with arbitrary values in the known fields.
fn shaped() -> impl Strategy<Value = Value> {
    (json(), json(), json())
        .prop_map(|(a, b, c)| serde_json::json!({ "identifier": a, "name": b, "country": c, "url": a }))
}

fn query() -> impl Strategy<Value = String> {
    prop::collection::vec(
        (
            prop::sample::select(
                &[
                    "direction",
                    "state",
                    "acknowledged",
                    "before",
                    "limit",
                    "participant",
                    "document",
                    "from",
                    "to",
                    "x",
                ][..],
            ),
            prop_oneof![any::<String>(), "[ -~]{0,20}", Just("2026-12-16".to_string()), Just("-1".to_string())],
        ),
        0..5,
    )
    .prop_map(|pairs| {
        let mut s = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in pairs {
            s.append_pair(k, &v);
        }
        s.finish()
    })
}

#[test]
fn json_bodies_and_query_strings_never_get_a_server_error() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let Some(env) = rt.block_on(setup("fz_api")) else {
        eprintln!("DATABASE_URL_TEST not set, skipping");
        return;
    };
    let (client, key) = rt.block_on(env.client("Fuzz", ALL));
    let end_user = format!("/v1/participants/{}/end-user", rt.block_on(env.registered(client, SELLER)));
    let app = fiscenvo_asp::api_app(env.st.clone());
    let send = |method: &str, uri: &str, body: Vec<u8>, ct: &str| -> (StatusCode, Vec<u8>) {
        let Ok(req) = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {key}"))
            .header("Content-Type", ct)
            .body(Body::from(body))
        else {
            return (StatusCode::BAD_REQUEST, vec![]); // not even a valid HTTP request
        };
        rt.block_on(async {
            let res = app.clone().oneshot(req).await.unwrap();
            let status = res.status();
            let bytes = http_body_util::BodyExt::collect(res.into_body()).await.unwrap().to_bytes().to_vec();
            (status, bytes)
        })
    };
    let check = |what: &str, (status, body): (StatusCode, Vec<u8>)| {
        assert!(!status.is_server_error(), "{what}: {status} {}", String::from_utf8_lossy(&body));
    };
    runner(400)
        .run(&(json(), shaped(), query(), prop::collection::vec(any::<u8>(), 0..200)), |(j, s, q, raw)| {
            let record = serde_json::json!({ "legal_name": s["name"], "agreement_date": s["name"], "intermediaries": [],
                                             "address": { "country": s["country"], "text": s["identifier"] } });
            for body in [j.to_string().into_bytes(), record.to_string().into_bytes(), raw.clone()] {
                check("PATCH end user", send("PATCH", &end_user, body, "application/json"));
            }
            for body in [j.to_string().into_bytes(), s.to_string().into_bytes(), raw.clone()] {
                check("POST participants", send("POST", "/v1/participants", body.clone(), "application/json"));
                check("PUT webhook", send("PUT", "/v1/webhook", body, "application/json"));
            }
            for path in [
                "/v1/documents",
                "/v1/lookup",
                "/v1/archive/export",
                "/v1/participants",
                "/v1/usage",
                "/v1/webhook/deliveries",
            ] {
                check(path, send("GET", &format!("{path}?{q}"), vec![], "application/json"));
            }
            check("POST validate", send("POST", "/v1/validate", raw.clone(), "application/xml"));
            check("POST documents", send("POST", "/v1/documents", raw.clone(), "application/xml"));
            for body in [j.to_string().into_bytes(), raw] {
                check("POST validate JSON", send("POST", "/v1/validate", body.clone(), "application/json"));
                check("POST documents JSON", send("POST", "/v1/documents", body, "application/json"));
            }
            Ok(())
        })
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]

async fn client_errors_are_json_as_documented() {
    let env = need_db!(setup("fz_json_errors").await);
    let (_, key) = env.client("Fuzz", ALL).await;
    for (method, path, body) in [
        (reqwest::Method::POST, "/v1/participants", "not json"),
        (reqwest::Method::POST, "/v1/participants", "{\"identifier\": 1}"),
        (reqwest::Method::PATCH, "/v1/participants/x/end-user", "{\"contact\": {}}"),
        (reqwest::Method::PUT, "/v1/webhook", "[]"),
        (reqwest::Method::GET, "/v1/documents?limit=many", ""),
        (reqwest::Method::GET, "/v1/archive/export?from=2026-01-01", ""),
        (reqwest::Method::GET, "/v1/usage?from=2026-01-01&to=x", ""),
        (reqwest::Method::GET, "/v1/webhook/deliveries?limit=many", ""),
        // A JSON document is accepted by /v1/validate (valid: false); submitted, it is a 422 in the error shape.
        (reqwest::Method::POST, "/v1/documents", "{}"),
        (reqwest::Method::POST, "/v1/webhook/test", ""),
    ] {
        let res = env
            .http
            .request(method.clone(), format!("{}{path}", env.api))
            .bearer_auth(&key)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        let status = res.status();
        let v: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap_or(Value::Null);
        assert!(status.is_client_error() && v["error"].is_string(), "{method} {path}: {status} {v}");
    }
    // A document over the limit sent without a declared length (chunked) is refused in the same shape.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let chunk = vec![b' '; 1 << 20];
    for path in ["/v1/documents", "/v1/validate"] {
        let mut s = tokio::net::TcpStream::connect(env.api.trim_start_matches("http://")).await.unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\nContent-Type: application/xml\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
        );
        s.write_all(head.as_bytes()).await.unwrap();
        for _ in 0..=env.st.cfg.max_document_bytes >> 20 {
            let sent = async {
                s.write_all(format!("{:x}\r\n", chunk.len()).as_bytes()).await?;
                s.write_all(&chunk).await?;
                s.write_all(b"\r\n").await
            };
            if sent.await.is_err() {
                break;
            }
        }
        let _ = s.write_all(b"0\r\n\r\n").await;
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), s.read_to_end(&mut answer)).await;
        let answer = String::from_utf8_lossy(&answer);
        assert!(
            answer.starts_with("HTTP/1.1 413") && answer.contains("\"error\":\"payload_too_large\""),
            "{path}: {answer}"
        );
    }
}

// ---- The partner API and the sandbox's own route ---------------------------------------------------------------

/// Bodies shaped like the partner API's, with arbitrary values in the known fields and a few unknown ones.
fn partner_shaped() -> impl Strategy<Value = Value> {
    (json(), json(), json(), json()).prop_map(|(a, b, c, d)| {
        serde_json::json!({ "name": a, "sandbox": b, "scopes": c, "label": d, "identifier": a, "evidence": c,
                            "grace_seconds": d, "url": b })
    })
}

fn partner_query() -> impl Strategy<Value = String> {
    prop::collection::vec(
        (
            prop::sample::select(&["sandbox", "status", "after", "limit", "from", "to", "period", "x"][..]),
            prop_oneof![any::<String>(), "[ -~]{0,20}", Just("2026-12-16".to_string()), Just("true".to_string())],
        ),
        0..5,
    )
    .prop_map(|pairs| {
        let mut s = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in pairs {
            s.append_pair(k, &v);
        }
        s.finish()
    })
}

#[test]
fn partner_bodies_and_query_strings_never_get_a_server_error() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let Some(env) = rt.block_on(setup_with("fz_partner", |c| c.cluster.partner_rate_limit_per_minute = 1_000_000))
    else {
        eprintln!("DATABASE_URL_TEST not set, skipping");
        return;
    };
    let (pkey, client, sandbox_key) = rt.block_on(async {
        let (_, pkey) = env.partner("Fuzz ERP", true).await;
        let (client, key) = env.sandbox_client(&pkey, "Fuzz (test)").await;
        (pkey, client, key)
    });
    let app = fiscenvo_asp::api_app(env.st.clone());
    let send = |key: &str, method: &str, uri: &str, body: Vec<u8>, ct: &str| -> (StatusCode, Vec<u8>) {
        let Ok(req) = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {key}"))
            .header("Content-Type", ct)
            .body(Body::from(body))
        else {
            return (StatusCode::BAD_REQUEST, vec![]);
        };
        rt.block_on(async {
            let res = app.clone().oneshot(req).await.unwrap();
            let status = res.status();
            let bytes = http_body_util::BodyExt::collect(res.into_body()).await.unwrap().to_bytes().to_vec();
            (status, bytes)
        })
    };
    let check = |what: &str, (status, body): (StatusCode, Vec<u8>)| {
        assert!(!status.is_server_error(), "{what}: {status} {}", String::from_utf8_lossy(&body));
    };
    let c = format!("/v1/partner/clients/{client}");
    runner(300)
        .run(
            &(json(), partner_shaped(), partner_query(), prop::collection::vec(any::<u8>(), 0..200)),
            |(j, s, q, raw)| {
                for body in [j.to_string().into_bytes(), s.to_string().into_bytes(), raw.clone()] {
                    for (method, path) in [
                        ("POST", "/v1/partner/clients".to_string()),
                        ("PATCH", c.clone()),
                        ("POST", format!("{c}/keys")),
                        ("POST", format!("{c}/keys/000000000000/rotate")),
                        ("POST", format!("{c}/participants")),
                        ("PATCH", format!("{c}/participants/{client}/end-user")),
                        ("PUT", "/v1/partner/webhook".to_string()),
                    ] {
                        check(
                            &format!("{method} {path}"),
                            send(&pkey, method, &path, body.clone(), "application/json"),
                        );
                    }
                }
                for path in ["/v1/partner/clients".to_string(), "/v1/partner/usage".to_string(), format!("{c}/usage")] {
                    check(&path, send(&pkey, "GET", &format!("{path}?{q}"), vec![], "application/json"));
                }
                check(
                    "POST sandbox inbound",
                    send(&sandbox_key, "POST", "/v1/sandbox/inbound", raw, "application/xml"),
                );
                Ok(())
            },
        )
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partner_client_errors_are_json_as_documented() {
    let env = need_db!(setup("fz_partner_json").await);
    let (_, pkey) = env.partner("Fuzz ERP", true).await;
    let (client, _) = env.sandbox_client(&pkey, "Fuzz (test)").await;
    let c = format!("/v1/partner/clients/{client}");
    for (method, path, body) in [
        (reqwest::Method::POST, "/v1/partner/clients".to_string(), "not json"),
        (reqwest::Method::POST, "/v1/partner/clients".to_string(), "{\"name\": 1}"),
        (reqwest::Method::PATCH, c.clone(), "[]"),
        (reqwest::Method::POST, format!("{c}/keys"), "{\"scopes\": \"all\"}"),
        (reqwest::Method::POST, format!("{c}/keys/000000000000/rotate"), "{\"grace_seconds\": \"soon\"}"),
        (reqwest::Method::POST, format!("{c}/participants"), "{}"),
        (reqwest::Method::PATCH, format!("{c}/participants/x/end-user"), "[]"),
        (reqwest::Method::GET, "/v1/partner/clients?limit=many".to_string(), ""),
        (reqwest::Method::GET, "/v1/partner/usage?from=2026-01-01".to_string(), ""),
        (reqwest::Method::PUT, "/v1/partner/webhook".to_string(), "{\"url\": null}"),
        (reqwest::Method::GET, "/v1/partner/nothing".to_string(), ""),
    ] {
        let res = env
            .http
            .request(method.clone(), format!("{}{path}", env.api))
            .bearer_auth(&pkey)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        let status = res.status();
        let text = res.text().await.unwrap();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let json_error = v["error"].is_string() || (status == 404 && text.is_empty());
        assert!(status.is_client_error() && json_error, "{method} {path}: {status} {text}");
    }
}

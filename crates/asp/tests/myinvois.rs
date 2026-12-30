//! MyInvois (`asp::myinvois`) against a stand-in for IRBM's API that answers as its SDK documents it.
mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use base64::Engine;
use common::fault::{Fault, Proxy};
use common::*;
use fiscenvo_asp::AppState;
use fiscenvo_asp::myinvois::document::{self, Hints};
use fiscenvo_asp::myinvois::{Connection, valid_tax_id};
use peppol::cert::Credentials;
use reqwest::Method as M;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

const MY_SELLER: &str = "0230:01202001234567";
const MY_BUYER: &str = "0230:01201901234567";
/// Its access point is down.
const MY_AWAY: &str = "0230:01202101234567";
const TIN: &str = "C2584563222";

fn malaysian(n: u32) -> String {
    fixture("invoice-my.xml")
        .replace("6f1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d", &Uuid::new_v4().to_string())
        .replace("MY-0001", &format!("MY/{n:04} #&amp;"))
}

struct Submitted {
    uuid: String,
    submission: String,
    number: String,
    issued: String,
    document: String,
    /// What the next looks at it find; the last one stays.
    status: VecDeque<&'static str>,
    error: Value,
    at: OffsetDateTime,
}

#[derive(Default)]
struct Authority {
    documents: Vec<Submitted>,
    logins: usize,
    /// What the next submissions run into.
    script: VecDeque<&'static str>,
    /// The search does not show a document yet.
    unlisted: bool,
    /// The search shows another system's sale of the same number, time, parties and total.
    twin: bool,
    /// The search shows other systems' documents of the number only, of this version.
    others_only: Option<&'static str>,
    /// The search answers without its result, or refuses.
    silent: bool,
    /// The details of a document cannot be had: a firewall is before them.
    no_details: bool,
    /// The cancellation is refused.
    keep: bool,
    /// What the next cancellations are answered with 200, and are not done.
    unkept: VecDeque<&'static str>,
    /// It takes so many submissions and searches a second, and loses every fifth answer to a submission.
    limit: Option<usize>,
    second: (i64, usize),
    submissions: usize,
    turned_away: usize,
    calls: Vec<String>,
}

type Irbm = Arc<Mutex<Authority>>;

impl Authority {
    fn busy(&mut self) -> bool {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        if self.second.0 != now {
            self.second = (now, 0);
        }
        self.second.1 += 1;
        let busy = self.limit.is_some_and(|limit| self.second.1 > limit);
        self.turned_away += usize::from(busy);
        busy
    }
}

fn answer(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
}

fn wait(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap(), [("Retry-After", "1")], axum::Json(body)).into_response()
}

async fn login(State(a): State<Irbm>, headers: HeaderMap, body: String) -> Response {
    assert_eq!(body, "client_id=erp&client_secret=s%26cret&grant_type=client_credentials&scope=InvoicingAPI");
    if headers["onbehalfof"] == "C000" {
        return answer(400, json!({ "error": "invalid_client" }));
    }
    assert_eq!(headers["onbehalfof"], TIN);
    let mut a = a.lock().unwrap();
    a.logins += 1;
    answer(200, json!({ "access_token": format!("token {}", a.logins), "token_type": "Bearer", "expires_in": 3600 }))
}

async fn submissions(State(a): State<Irbm>, headers: HeaderMap, body: String) -> Response {
    let mut a = a.lock().unwrap();
    // Workers that start together may log in twice.
    let token = headers["authorization"].to_str().unwrap().strip_prefix("Bearer token ").unwrap();
    assert!((1..=a.logins).contains(&token.parse().unwrap()));
    if a.busy() {
        return wait(429, json!({}));
    }
    a.submissions += 1;
    let lost = a.limit.is_some() && a.submissions.is_multiple_of(5);
    let does = a.script.pop_front().unwrap_or(if lost { "lose" } else { "Valid" });
    a.calls.push(format!("submit {does}"));
    match does {
        "429" => return wait(429, json!({})),
        "401" => return answer(401, json!({})),
        "422" => return wait(422, json!({ "error": { "code": "DuplicateSubmission", "message": "again" } })),
        "400" => return answer(400, json!({ "error": { "code": "BadStructure", "message": "no" } })),
        "reject" => {
            let error = json!({ "code": "ValidationError", "message": "Validation Error", "target": "MY",
                "details": [{ "code": "CF321", "message": "Issuance date too old", "propertyPath": "Invoice.IssueDate" }] });
            return answer(
                202,
                json!({ "submissionUID": null, "acceptedDocuments": [],
                "rejectedDocuments": [{ "invoiceCodeNumber": "MY", "error": error }] }),
            );
        }
        _ => {}
    }
    let body: Value = serde_json::from_str(&body).unwrap();
    let d = &body["documents"][0];
    let bytes = base64::engine::general_purpose::STANDARD.decode(d["document"].as_str().unwrap()).unwrap();
    let hash: String = peppol::dsig::sha256(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!((d["format"].as_str(), d["documentHash"].as_str()), (Some("JSON"), Some(&*hash)));
    let n = a.documents.len() + 1;
    let status = match does {
        "Invalid" | "DV302" | "repeat" | "repeat of OTHER" | "repeat of BUYER" | "repeat of SELLER" => {
            ["Submitted", "Invalid"]
        }
        "Cancelled" => ["Submitted", "Cancelled"],
        _ => ["Submitted", "Valid"],
    };
    let (uuid, submission) = (format!("UUID{n}"), format!("SUB{n}"));
    // As the SDK gives its text.
    let first = does.strip_prefix("repeat of ").unwrap_or("UUID1");
    let repeats = format!(
        "Duplicated submitted document with UUID {uuid} where the values of configured attributes match with values for the document with UUID: {first}"
    );
    let (code, text) = match does {
        "repeat" | "repeat of OTHER" | "repeat of BUYER" | "repeat of SELLER" => ("DV302", &*repeats),
        "DV302" => ("DV302", "A duplicate"),
        _ => ("CV103", "The TIN is unknown"),
    };
    let error = json!({ "errorCode": "Error03", "error": "Validation failed", "innerError": [
        { "errorCode": code, "error": text, "propertyPath": "Invoice" }] });
    let document = String::from_utf8(bytes).unwrap();
    let v: Value = serde_json::from_str(&document).unwrap();
    let field = |name: &str| v["Invoice"][0][name][0]["_"].as_str().unwrap().to_string();
    assert_eq!(d["codeNumber"], field("ID"));
    a.documents.push(Submitted {
        uuid: uuid.clone(),
        submission: submission.clone(),
        number: d["codeNumber"].as_str().unwrap().into(),
        issued: format!("{}T{}", field("IssueDate"), field("IssueTime")),
        document,
        status: status.into(),
        error,
        at: OffsetDateTime::now_utc(),
    });
    match does {
        "lose" => answer(504, json!({})),
        "empty" => answer(202, json!({ "submissionUID": submission })),
        _ => answer(
            202,
            json!({ "submissionUID": submission, "acceptedDocuments": [{ "uuid": uuid, "invoiceCodeNumber": d["codeNumber"] }],
            "rejectedDocuments": [] }),
        ),
    }
}

fn summary(d: &mut Submitted) -> Value {
    let status = d.status[0];
    if d.status.len() > 1 {
        d.status.pop_front();
    }
    let document: Value = serde_json::from_str(&d.document).unwrap();
    let total = &document["Invoice"][0]["LegalMonetaryTotal"][0]["PayableAmount"][0]["_"];
    let buyer =
        &document["Invoice"][0]["AccountingCustomerParty"][0]["Party"][0]["PartyIdentification"][0]["ID"][0]["_"];
    json!({ "typeVersionName": "1.1", "totalPayableAmount": total, "supplierTIN": TIN, "buyerTIN": buyer, "uuid": d.uuid, "submissionUid": d.submission, "longId": if status == "Valid" { "LONG" } else { "" }, "internalId": d.number, "dateTimeIssued": d.issued,
        "status": status, "dateTimeValidated": "2026-12-15T08:09:10Z" })
}

async fn submission(State(a): State<Irbm>, Path(id): Path<String>) -> Response {
    let mut a = a.lock().unwrap();
    let found: Vec<Value> = a.documents.iter_mut().filter(|d| d.submission == id).map(summary).collect();
    answer(200, json!({ "submissionUid": id, "documentCount": 1, "overallStatus": "x", "documentSummary": found }))
}

async fn search(State(a): State<Irbm>, Query(q): Query<Vec<(String, String)>>) -> Response {
    let get = |name: &str| q.iter().find(|p| p.0 == name).unwrap().1.clone();
    let mut a = a.lock().unwrap();
    if a.busy() {
        return wait(429, json!({}));
    }
    a.calls.push("search".into());
    let time = |name: &str| OffsetDateTime::parse(&get(name), &Rfc3339).unwrap();
    let [from, to, issued_from, issued_to] =
        ["submissionDateFrom", "submissionDateTo", "issueDateFrom", "issueDateTo"].map(time);
    assert!(to - from < time::Duration::days(31));
    if a.unlisted {
        return answer(200, json!({ "result": [], "metadata": { "totalPages": 1, "totalCount": 0 } }));
    }
    if a.silent {
        let refused = json!({ "error": { "errorCode": "BadArgument", "error": "no" } });
        return if a.calls.len().is_multiple_of(2) { answer(400, refused) } else { answer(200, json!({})) };
    }
    // What was asked for is on the second page, after three of the same number: of another time, and of another system.
    let (first, twin) = (get("pageNo") == "1", a.twin);
    let (version, pages) = a.others_only.map_or(("1.1", 2), |version| (version, 1));
    let found: Vec<Value> = (a.documents.iter_mut())
        .filter(|d| from <= d.at && d.at <= to && d.document.contains(&format!("[{{\"_\":\"{}\"", get("documentType"))))
        .filter(|d| (issued_from..issued_to).contains(&at(&d.issued)))
        .flat_map(|d| match first {
            true => {
                let other = |issued: &str, total: f64, buyer: &str| {
                    json!({ "internalId": d.number, "dateTimeIssued": issued, "status": "Valid", "uuid": "OTHER", "submissionUid": "OTHER",
                        "typeVersionName": version, "totalPayableAmount": total, "supplierTIN": TIN, "buyerTIN": buyer })
                };
                if twin {
                    return vec![other(&d.issued, 159.0, "C1234567890")];
                }
                vec![
                    other("2026-12-15T00:00:01Z", 159.0, "C1234567890"),
                    other(&d.issued, 1.0, "C1234567890"),
                    other(&d.issued, 159.0, "C1"),
                ]
            }
            false => vec![summary(d)],
        })
        .collect();
    answer(200, json!({ "result": found, "metadata": { "totalPages": pages, "totalCount": 101 } }))
}

/// The document as it was submitted; another system's is the last one's with a line, a buyer or a seller of its own.
async fn raw(State(a): State<Irbm>, Path(uuid): Path<String>) -> Response {
    let mut a = a.lock().unwrap();
    a.calls.push("raw".into());
    let twin = matches!(&*uuid, "OTHER" | "BUYER" | "SELLER");
    let mut found = a.documents.iter().rev().find(|d| twin || d.uuid == uuid).map(|d| d.document.clone());
    if twin {
        let mut other: Value = serde_json::from_str(&found.unwrap()).unwrap();
        let invoice = &mut other["Invoice"][0];
        let party = |role: &str| format!("/{role}/0/Party/0/PartyIdentification/0/ID/0/_");
        let what = match &*uuid {
            "BUYER" => party("AccountingCustomerParty"),
            "SELLER" => party("AccountingSupplierParty"),
            _ => "/InvoiceLine/0/Item/0/Description/0/_".into(),
        };
        *invoice.pointer_mut(&what).unwrap() = json!("Something else");
        found = Some(other.to_string());
    }
    let submission = a.documents.iter().find(|d| d.uuid == uuid).map(|d| d.submission.clone());
    answer(200, json!({ "uuid": uuid, "submissionUid": submission, "status": "Valid", "document": found }))
}

async fn details(State(a): State<Irbm>, Path(uuid): Path<String>) -> Response {
    let mut a = a.lock().unwrap();
    if a.no_details {
        a.calls.push("no details".into());
        return (StatusCode::FORBIDDEN, "<html><body>Blocked</body></html>").into_response();
    }
    let d = a.documents.iter_mut().find(|d| d.uuid == uuid).unwrap();
    let steps = json!([{ "name": "Structure", "status": "Valid", "error": null }, { "name": "Taxpayer", "status": "Invalid", "error": d.error }]);
    answer(
        200,
        json!({ "uuid": uuid, "status": d.status[0], "validationResults": { "status": "Invalid", "validationSteps": steps } }),
    )
}

async fn cancelled(State(a): State<Irbm>, Path(uuid): Path<String>, axum::Json(body): axum::Json<Value>) -> Response {
    assert_eq!(body, json!({ "status": "cancelled", "reason": "Wrong \"buyer\"" }));
    let mut a = a.lock().unwrap();
    a.calls.push("cancel".into());
    match a.unkept.pop_front() {
        Some("page") => return "<html><body>We will be back soon</body></html>".into_response(),
        Some(code) => {
            let e = json!({ "errorCode": code, "error": "The document is referenced" });
            return answer(200, json!({ "uuid": uuid, "error": e }));
        }
        None => {}
    }
    if a.keep {
        let e = json!({ "code": "OperationPeriodOver", "message": "The time for cancellation has expired" });
        return answer(400, json!({ "error": e }));
    }
    let d = a.documents.iter_mut().find(|d| d.uuid == uuid).unwrap();
    d.status = ["Cancelled"].into();
    answer(200, json!({ "uuid": uuid, "status": "Cancelled" }))
}

/// A Malaysian operator's service, its MyInvois, and the key of its client with both participants.
async fn malaysia(schema: &str) -> Option<(Env, Irbm, String)> {
    let irbm = Irbm::default();
    let (l, api) = bind().await;
    serve(
        l,
        Router::new()
            .route("/connect/token", post(login))
            .route("/api/v1.0/documentsubmissions/", post(submissions))
            .route("/api/v1.0/documentsubmissions/{id}", get(submission))
            .route("/api/v1.0/documents/search", get(search))
            .route("/api/v1.0/documents/{uuid}/details", get(details))
            .route("/api/v1.0/documents/{uuid}/raw", get(raw))
            .route("/api/v1.0/documents/state/{uuid}/state", put(cancelled))
            .with_state(irbm.clone()),
    );
    let validator = international().await;
    let env = setup_with(schema, |c| {
        validator(c);
        c.specifications = fiscenvo_asp::spec::parse_list(["pint-ae", "pint-my"].into_iter()).unwrap();
        c.country = "MY".into();
        c.report_only_endpoints = vec!["0230:EI00000000010".into()];
        c.myinvois = Some(Connection {
            api,
            portal: "https://portal.example".into(),
            client_id: "erp".into(),
            client_secret: "s&cret".into(),
            signer: Some(signer().into()),
        });
        let fiscenvo_asp::config::Directory::Static { path } = &c.directory else { unreachable!() };
        let mut peers: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for p in [MY_SELLER, MY_BUYER] {
            peers[p] = peers[BUYER].clone();
        }
        peers[MY_AWAY] = json!({ "url": "http://127.0.0.1:9/as4", "cert_pem": peers[BUYER]["cert_pem"] });
        std::fs::write(path, peers.to_string()).unwrap();
    })
    .await?;
    let (_, key) = env.client("Kedai", ALL).await;
    for (identifier, tax_id) in [(MY_SELLER, TIN), (MY_BUYER, "exempt")] {
        let body = json!({ "identifier": identifier, "name": "n", "tax_id": tax_id });
        let (code, v) = env.pcall(&key, M::POST, "/v1/participants", body).await;
        assert_eq!((code, &v["tax_id"], &v["country"]), (201, &json!(tax_id), &json!("MY")), "{v}");
    }
    sqlx::query("UPDATE participants SET status = 'registered'").execute(&env.st.db).await.unwrap();
    Some((env, irbm, key))
}

async fn cli(st: &fiscenvo_asp::AppState, cmd: &str, args: &[&str]) -> Result<(), String> {
    fiscenvo_asp::cli::command(st, cmd, &args.iter().map(|a| a.to_string()).collect::<Vec<_>>()).await
}

fn signer() -> Credentials {
    static PEM: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
    let (cert, key) = PEM.get_or_init(|| peppol::testpki::self_signed("Kedai"));
    Credentials::from_pem(cert, key).unwrap()
}

/// What `sign` was given, as IRBM takes the signature off again.
fn unsigned(signed: &str) -> String {
    format!("{}}}]}}", signed.split_once(",\"UBLExtensions\":").unwrap().0)
}

fn at(when: &str) -> OffsetDateTime {
    OffsetDateTime::parse(when, &Rfc3339).unwrap()
}

fn mapped(xml: &str, hints: &Hints) -> Result<Value, Vec<String>> {
    match document::build(xml, TIN, hints, at("2026-12-15T03:00:00Z")) {
        Ok(json) => Ok(serde_json::from_str::<Value>(&json).unwrap()["Invoice"][0].clone()),
        Err(v) => Err(v.into_iter().map(|v| format!("{}: {}", v.rule, v.message)).collect()),
    }
}

#[test]
fn a_pint_document_is_told_in_the_terms_of_myinvois() {
    let xml = malaysian(1);
    let v = mapped(&xml, &Hints::default()).unwrap();
    let ids = |party: &str| -> Vec<(String, String)> {
        let ids = v[party][0]["Party"][0]["PartyIdentification"].as_array().unwrap();
        let text = |v: &Value| v.as_str().unwrap().to_string();
        ids.iter().map(|i| (text(&i["ID"][0]["schemeID"]), text(&i["ID"][0]["_"]))).collect()
    };
    let known = |list: &[(&str, &str)]| -> Vec<(String, String)> {
        list.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    };
    assert_eq!(
        ids("AccountingSupplierParty"),
        known(&[("TIN", TIN), ("BRN", "202001234567"), ("SST", "W10180832000123"), ("TTX", "NA")])
    );
    assert_eq!(
        ids("AccountingCustomerParty"),
        known(&[("TIN", "C1234567890"), ("BRN", "201901234567"), ("SST", "NA")])
    );
    let at = |path: &str| v.pointer(path).unwrap_or_else(|| panic!("{path}: {v}")).clone();
    for (path, value) in [
        ("/ID/0/_", json!("MY/0001 #&")),
        ("/InvoiceTypeCode/0", json!({ "_": "01", "listVersionID": "1.1" })),
        // No time of its own: the start of its day in UTC, which is past.
        ("/IssueDate/0/_", json!("2026-12-15")),
        ("/IssueTime/0/_", json!("00:00:00Z")),
        ("/AccountingSupplierParty/0/Party/0/PostalAddress/0/CountrySubentityCode/0/_", json!("14")),
        ("/AccountingCustomerParty/0/Party/0/PostalAddress/0/CountrySubentityCode/0/_", json!("07")),
        ("/AccountingCustomerParty/0/Party/0/PostalAddress/0/Country/0/IdentificationCode/0/_", json!("MYS")),
        ("/PaymentMeans/0/PaymentMeansCode/0/_", json!("03")),
        ("/TaxTotal/0/TaxAmount/0", json!({ "_": 9, "currencyID": "MYR" })),
        ("/TaxTotal/0/TaxSubtotal/1/TaxCategory/0/ID/0/_", json!("E")),
        ("/TaxTotal/0/TaxSubtotal/1/TaxCategory/0/TaxExemptionReason/0/_", json!("Exempt goods, schedule A")),
        // Ten cost 50, and MyInvois wants the price of one.
        ("/InvoiceLine/0/Price/0/PriceAmount/0/_", json!(5)),
        ("/InvoiceLine/0/ItemPriceExtension/0/Amount/0/_", json!(100)),
        // 10 per cent are a factor of 0.1.
        ("/InvoiceLine/0/AllowanceCharge/0/MultiplierFactorNumeric/0/_", json!(0.1)),
        ("/InvoiceLine/0/TaxTotal/0/TaxSubtotal/0/TaxCategory/0/ID/0/_", json!("01")),
        ("/InvoiceLine/0/TaxTotal/0/TaxAmount/0/_", json!(9)),
        (
            "/InvoiceLine/0/Item/0/CommodityClassification/0/ItemClassificationCode/0",
            json!({ "_": "022", "listID": "CLASS" }),
        ),
        ("/InvoiceLine/1/Item/0/Description/0/_", json!("Buku teks")),
    ] {
        assert_eq!(at(path), value, "{path}");
    }
    // The seller's clock is Malaysia's.
    let timed = xml.replace("</cbc:IssueDate>", "</cbc:IssueDate><cbc:IssueTime>07:30:00</cbc:IssueTime>");
    let v = mapped(&timed, &Hints::default()).unwrap();
    assert_eq!((&v["IssueDate"][0]["_"], &v["IssueTime"][0]["_"]), (&json!("2026-12-14"), &json!("23:30:00Z")));
}

/// What the rules of PINT MY leave open and MyInvois wants in one form.
#[test]
fn the_free_forms_of_pint_my_are_read_as_its_rules_say() {
    let good = malaysian(1);
    let with = |changes: &[(&str, &str)]| {
        let xml = changes.iter().fold(good.clone(), |xml, (from, to)| {
            assert!(xml.contains(from), "{from}");
            xml.replacen(from, to, 1)
        });
        mapped(&xml, &Hints::default())
    };
    const LINE_1: &str = "<cbc:LineExtensionAmount currencyID=\"MYR\">90.00</cbc:LineExtensionAmount>";
    const EXEMPT: &str = "<cbc:ID>E</cbc:ID><cbc:Percent>0</cbc:Percent><cac:TaxScheme>";
    const HUGE: &str = "1000000000000000";
    let after_line_1 = |xml: &str| format!("{LINE_1}{xml}");
    let tax = |subtotal: &str| {
        after_line_1(&format!(
            "<cac:TaxTotal><cbc:TaxAmount currencyID=\"MYR\">9.01</cbc:TaxAmount>{subtotal}</cac:TaxTotal>"
        ))
    };
    let per_unit = |amount: &str| {
        tax(&format!(
            "<cac:TaxSubtotal><cbc:TaxAmount currencyID=\"MYR\">9.00</cbc:TaxAmount><cbc:PerUnitAmount currencyID=\"MYR\">{amount}</cbc:PerUnitAmount><cac:TaxCategory><cbc:ID>TTX</cbc:ID></cac:TaxCategory></cac:TaxSubtotal>"
        ))
    };
    let scheme = |id: &str, scheme: &str| {
        format!(
            "<cac:PartyTaxScheme><cbc:CompanyID>{id}</cbc:CompanyID><cac:TaxScheme><cbc:ID>{scheme}</cbc:ID></cac:TaxScheme></cac:PartyTaxScheme>"
        )
    };
    let prepaid = |amounts: &[&str]| -> String {
        let one = |a: &&str| {
            format!(
                "<cac:PrepaidPayment><cbc:ID>P</cbc:ID><cbc:PaidAmount currencyID=\"MYR\">{a}</cbc:PaidAmount></cac:PrepaidPayment>"
            )
        };
        format!("{}<cac:TaxTotal>", amounts.iter().map(one).collect::<String>())
    };
    let sst = scheme("W10180832000123", "VAT");
    let supplier = "/AccountingSupplierParty/0/Party/0/PartyIdentification";
    for (changes, path, value) in [
        (
            vec![(&*sst, format!("{sst}{}{}", scheme("B10-1", "VAT"), scheme("T-9", "AAL")))],
            format!("{supplier}/2/ID/0/_"),
            json!("W10180832000123;B10-1"),
        ),
        (vec![(&*sst, scheme("T-9", "AAL"))], format!("{supplier}/3/ID/0/_"), json!("T-9")),
        (
            vec![
                (&*scheme(TIN, "GST"), String::new()),
                (
                    "<cac:PostalAddress>",
                    format!(
                        "<cac:PartyIdentification><cbc:ID>{TIN}</cbc:ID></cac:PartyIdentification><cac:PostalAddress>"
                    ),
                ),
            ],
            format!("{supplier}/0/ID/0/_"),
            json!(TIN),
        ),
        (vec![("<cac:TaxTotal>", prepaid(&["10.00", "5.50"]))], "/PrepaidPayment/0/PaidAmount/0/_".into(), json!(15.5)),
        (vec![("<cac:TaxTotal>", prepaid(&["10.00"]))], "/PrepaidPayment/0/ID/0/_".into(), json!("P")),
        // 3 at 10 for 3: not three times the rounded price of one.
        (
            vec![
                (">20<", ">3<".to_string()),
                (">50.00<", ">10.00<".into()),
                (">10</cbc:BaseQuantity>", ">3</cbc:BaseQuantity>".into()),
            ],
            "/InvoiceLine/0/ItemPriceExtension/0/Amount/0/_".into(),
            json!(10),
        ),
        (
            vec![(
                LINE_1,
                after_line_1(
                    "<cac:ItemPriceExtension><cbc:Amount currencyID=\"USD\">7</cbc:Amount></cac:ItemPriceExtension>",
                ),
            )],
            "/InvoiceLine/0/ItemPriceExtension/0/Amount/0/_".into(),
            json!(100),
        ),
        (vec![(LINE_1, tax(""))], "/InvoiceLine/0/TaxTotal/0/TaxAmount/0/_".into(), json!(9.01)),
        // Stated in the accounting currency only.
        (
            vec![(LINE_1, tax("").replace("MYR\">9.01", "USD\">45"))],
            "/InvoiceLine/0/TaxTotal/0/TaxAmount/0".into(),
            json!({ "_": 9, "currencyID": "MYR" }),
        ),
        // The product overflows and the amount does not.
        (
            vec![
                (">20<", format!(">{HUGE}<")),
                (">50.00<", format!(">{HUGE}<")),
                (">10</cbc:BaseQuantity>", format!(">{HUGE}</cbc:BaseQuantity>")),
            ],
            "/InvoiceLine/0/ItemPriceExtension/0/Amount/0/_".into(),
            json!(1_000_000_000_000_000_u64),
        ),
        (
            vec![(LINE_1, per_unit("0.45"))],
            "/InvoiceLine/0/TaxTotal/0/TaxSubtotal/0/BaseUnitMeasure/0".into(),
            json!({ "_": 20, "unitCode": "H87" }),
        ),
        (
            vec![(
                EXEMPT,
                EXEMPT.replace(
                    "<cac:TaxScheme>",
                    "<cbc:TaxExemptionReason>Books</cbc:TaxExemptionReason><cac:TaxScheme>",
                ),
            )],
            "/InvoiceLine/1/TaxTotal/0/TaxSubtotal/0/TaxCategory/0/TaxExemptionReason/0/_".into(),
            json!("Books"),
        ),
    ] {
        let changes: Vec<(&str, &str)> = changes.iter().map(|(a, b)| (*a, b.as_str())).collect();
        let v = with(&changes).unwrap();
        assert_eq!(v.pointer(&path), Some(&value), "{path}: {v}");
    }
    // Papers of customs and the exporter's certificate, told by their type.
    let paper = |kind: &str, id: &str| {
        format!(
            "<cac:AdditionalDocumentReference><cbc:ID>{id}</cbc:ID><cbc:DocumentTypeCode>{kind}</cbc:DocumentTypeCode></cac:AdditionalDocumentReference>"
        )
    };
    let papers: String =
        [("914", "K1-7"), ("FreeTradeAgreement", "ASEAN"), ("K2", "K2-8"), ("CertEx", "EX-9"), ("130", "other")]
            .map(|(kind, id)| paper(kind, id))
            .concat();
    let v = with(&[("<cac:AccountingSupplierParty>", &format!("{papers}<cac:AccountingSupplierParty>"))]).unwrap();
    let told: Vec<_> = (v["AdditionalDocumentReference"].as_array().unwrap().iter())
        .map(|r| ["ID", "DocumentType", "DocumentDescription"].map(|f| r[f][0]["_"].as_str().unwrap_or_default()))
        .collect();
    let expected = [["K1-7", "CustomsImportForm", ""], ["FTA", "FreeTradeAgreement", "ASEAN"], ["K2-8", "K2", ""]];
    assert_eq!(told, expected);
    let exporter = &v["AccountingSupplierParty"][0]["AdditionalAccountID"][0];
    assert_eq!(*exporter, json!({ "_": "EX-9", "schemeAgencyName": "CertEX" }));
    // In dollars, with the rate that MyInvois wants.
    let rate = "<cac:TaxExchangeRate><cbc:SourceCurrencyCode>USD</cbc:SourceCurrencyCode><cbc:TargetCurrencyCode>MYR</cbc:TargetCurrencyCode><cbc:CalculationRate>4.436</cbc:CalculationRate></cac:TaxExchangeRate>";
    let dollars = good.replace("MYR", "USD").replacen("<cac:TaxTotal>", &format!("{rate}<cac:TaxTotal>"), 1);
    let v = mapped(&dollars, &Hints::default()).unwrap();
    assert_eq!(v["TaxExchangeRate"][0]["CalculationRate"][0]["_"], json!(4.436));
    assert_eq!(v["LegalMonetaryTotal"][0]["PayableAmount"][0], json!({ "_": 159, "currencyID": "USD" }));
    // Half a sen of tax on each of two lines is one sen, as it is on their sum.
    let small = [
        (">90.00</cbc:LineExtensionAmount>", ">0.05</cbc:LineExtensionAmount>"),
        (">60.00</cbc:LineExtensionAmount>", ">0.05</cbc:LineExtensionAmount>"),
        (EXEMPT, "<cbc:ID>SA</cbc:ID><cbc:Percent>10</cbc:Percent><cac:TaxScheme>"),
    ];
    let v = with(&small).unwrap();
    let taxes = [0, 1].map(|n| v["InvoiceLine"][n]["TaxTotal"][0]["TaxAmount"][0]["_"].clone());
    assert_eq!(taxes, [json!(0.01), json!(0)]);
    let one = ">0.05</cbc:LineExtensionAmount><cac:TaxTotal><cbc:TaxAmount currencyID=\"MYR\">0.01</cbc:TaxAmount></cac:TaxTotal>";
    let v = with(&[(small[0].0, one), small[1], small[2]]).unwrap();
    let taxes = [0, 1].map(|n| v["InvoiceLine"][n]["TaxTotal"][0]["TaxAmount"][0]["_"].clone());
    assert_eq!(taxes, [json!(0.01), json!(0)], "the first one stated");
    for (stated, expected) in [
        // The second one stated.
        ([small[0], (small[1].0, one), small[2]], [json!(0), json!(0.01)]),
        // More than its rate gives says nothing about the other line.
        ([(small[0].0, &one.replace("0.01", "9")), small[1], small[2]], [json!(9), json!(0.01)]),
        // A tax in dollars is none in ringgit; a free line gets no cent of the others.
        ([(small[0].0, &one.replace("MYR\">0.01", "USD\">1")), (small[1].0, one), small[2]], [json!(0), json!(0.01)]),
        (
            [
                (small[0].0, &one.replace(">0.05<", ">1.05<").replace("0.01", "0.10")),
                (small[1].0, &small[1].1.replace("0.05", "0.00")),
                small[2],
            ],
            [json!(0.1), json!(0)],
        ),
    ] {
        let v = with(&stated).unwrap();
        let taxes = [0, 1].map(|n| v["InvoiceLine"][n]["TaxTotal"][0]["TaxAmount"][0]["_"].clone());
        assert_eq!(taxes, expected);
    }
    let tourism = [
        (
            "<cac:ClassifiedTaxCategory><cbc:ID>SA</cbc:ID><cbc:Percent>10</cbc:Percent>",
            "<cac:ClassifiedTaxCategory><cbc:ID>TTX</cbc:ID>",
        ),
        (LINE_1, &*tax("")),
    ];
    assert!(with(&tourism).unwrap_err().iter().any(|e| e.contains("the tourism tax of line 1 by unit")));
    let night = |unit: &str| {
        let subtotal = format!(
            "<cac:TaxSubtotal><cbc:TaxAmount currencyID=\"MYR\">9.01</cbc:TaxAmount>{unit}<cac:TaxCategory><cbc:ID>TTX</cbc:ID><cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:TaxCategory></cac:TaxSubtotal>"
        );
        with(&[tourism[0], (LINE_1, &tax(&subtotal))])
    };
    assert!(night("").unwrap_err().iter().any(|e| e.contains("the tourism tax of line 1 by unit")));
    let unit = "<cbc:BaseUnitMeasure unitCode=\"DAY\">1</cbc:BaseUnitMeasure><cbc:PerUnitAmount currencyID=\"MYR\">9.01</cbc:PerUnitAmount>";
    let found = night(unit).err().unwrap_or_default();
    assert!(!found.iter().any(|e| e.contains("tourism")), "{found:?}");
    let two = format!(
        "</cac:ClassifiedTaxCategory><cac:ClassifiedTaxCategory>{EXEMPT}</cac:TaxScheme></cac:ClassifiedTaxCategory>"
    );
    for (from, to, says) in [
        ("</cac:ClassifiedTaxCategory>", two, "missing: MyInvois needs the tax of line 1 by category"),
        (LINE_1, per_unit("0.7"), "missing: MyInvois needs the number of units"),
        (">2026-12-15<", ">2026-12-16<".into(), "future: MyInvois takes no document of a day to come"),
    ] {
        let found = with(&[(from, &to)]).unwrap_err();
        assert!(found.iter().any(|f| f.contains(says)), "{says}: {found:?}");
    }
    // It is that day in Malaysia already.
    let tomorrow = good.replace(">2026-12-15<", ">2026-12-16<");
    assert!(document::build(&tomorrow, TIN, &Hints::default(), at("2026-12-15T16:30:00Z")).is_ok());
}

#[test]
fn what_myinvois_would_miss_is_said_before_it_is_asked() {
    let good = malaysian(1);
    let hints = |kind: Option<&str>, id: Option<&str>| Hints {
        myinvois_type: kind.map(str::to_string),
        counterparty_id_type: id.map(str::to_string),
        ..Hints::default()
    };
    let none = Hints::default();
    let without = |a: &str, b: &str| {
        let (i, j) = (good.find(a).unwrap(), good.find(b).unwrap() + b.len());
        format!("{}{}", &good[..i], &good[j..])
    };
    for (xml, hints, rule, mentions) in [
        (without("<cbc:Telephone>+60", "5678</cbc:Telephone>"), &none, "missing", "the supplier's telephone"),
        (without("<cbc:IndustryClass", "</cbc:IndustryClassificationCode>"), &none, "missing", "MSIC"),
        (good.replace("Pulau Pinang", "Bayern"), &none, "state", "the buyer's CountrySubentity \"Bayern\""),
        (good.replace("listID=\"CG\"", "listID=\"HS\""), &none, "missing", "the classification of line 1"),
        (good.replace(TIN, "C999"), &none, "tin", "TIN C999 is not the TIN"),
        (without("<cbc:TaxExemptionReason>", "</cbc:TaxExemptionReason>"), &none, "missing", "tax exemption"),
        (good.replace(">380<", ">388<"), &none, "type", "type 388"),
        (good.clone(), &hints(Some("02"), None), "type", "not a MyInvois document of type 02"),
        (good.clone(), &hints(None, Some("VISA")), "type", "NRIC, PASSPORT or ARMY"),
        (good.replace(">159.00<", ">99999999999999999.00<"), &none, "number", "PayableAmount"),
        (good.replace("MYR", "USD"), &none, "missing", "exchange rate from USD to MYR"),
        (good.replace(">380<", ">383<"), &none, "missing", "the invoice that is adjusted"),
        (good.replace("Buku teks", &"x".repeat(300 * 1024)), &none, "size", "too large"),
    ] {
        let found = mapped(&xml, hints).unwrap_err();
        let of = format!("asp-myinvois-{rule}: ");
        assert!(found.iter().any(|f| f.starts_with(&of) && f.contains(mentions)), "{rule} {mentions}: {found:?}");
    }
    // An extension may call anything an amount.
    let ext = "urn:oasis:names:specification:ubl:schema:xsd:CommonExtensionComponents-2";
    let total = format!(
        "<ext:UBLExtensions xmlns:ext=\"{ext}\"><ext:UBLExtension><ext:ExtensionContent><x:Total xmlns:x=\"urn:x\" currencyID=\"MYR\">1,234.50</x:Total></ext:ExtensionContent></ext:UBLExtension></ext:UBLExtensions><cbc:CustomizationID>"
    );
    assert_eq!(mapped(&good.replacen("<cbc:CustomizationID>", &total, 1), &none), mapped(&good, &none));
    // Two IRBM types share a code of PINT MY: the client tells them apart.
    let original = "<cac:BillingReference><cac:InvoiceDocumentReference><cbc:ID>MY-0</cbc:ID><cbc:UUID>F9D425P6DS7D8IU</cbc:UUID></cac:InvoiceDocumentReference></cac:BillingReference><cac:AccountingSupplierParty>";
    let credit = good.replace(">380<", ">381<").replacen("<cac:AccountingSupplierParty>", original, 1);
    for (asked, kind) in [(None, "02"), (Some("04"), "04")] {
        let v = mapped(&credit, &hints(asked, Some("NRIC"))).unwrap();
        assert_eq!(v["InvoiceTypeCode"][0]["_"], kind);
        let id = &v["AccountingCustomerParty"][0]["Party"][0]["PartyIdentification"][1]["ID"][0]["schemeID"];
        assert_eq!(id, "NRIC");
        let uuid = &v["BillingReference"][0]["InvoiceDocumentReference"][0]["UUID"][0]["_"];
        assert_eq!(uuid, "F9D425P6DS7D8IU");
    }
    for (v, ok) in [
        ("exempt", true),
        ("C2584563222", true),
        ("IG1:202001234567", true),
        ("", false),
        ("C 1", false),
        ("C1:", false),
        ("C12345678901234", false),
    ] {
        assert_eq!(valid_tax_id(v), ok, "{v:?}");
    }
}

/// The SDK's recipe: the signature and the document digest are over the document without its signature, the properties'
/// digest over the QualifyingProperties.
#[test]
fn a_document_is_signed_as_the_sdk_says() {
    let by = signer();
    let json = document::build(&malaysian(1), TIN, &Hints::default(), at("2026-12-15T03:00:00Z")).unwrap();
    let signed = document::sign(&json, &by, at("2026-12-15T03:00:01Z"));
    assert_eq!(unsigned(&signed), json);
    let v: Value = serde_json::from_str(&signed).unwrap();
    let s = v
        .pointer("/Invoice/0/UBLExtensions/0/UBLExtension/0/ExtensionContent/0/UBLDocumentSignatures/0/SignatureInformation/0/Signature/0")
        .unwrap();
    // RSA PKCS #1 v1.5 has one signature for a text.
    assert_eq!(s["SignatureValue"][0]["_"], peppol::dsig::b64(&peppol::dsig::sign(&json, &by.key)));
    let digest = |of: &str| json!(peppol::dsig::b64(&peppol::dsig::sha256(of.as_bytes())));
    let references = &s["SignedInfo"][0]["Reference"];
    assert_eq!(references[1]["DigestValue"][0]["_"], digest(&json));
    let start = signed.find("{\"Target\":\"signature\"").unwrap();
    let end = signed.find("]}],\"KeyInfo\"").unwrap();
    assert_eq!(references[0]["DigestValue"][0]["_"], digest(&signed[start..end]), "{}", &signed[start..end]);
    let properties = &s["Object"][0]["QualifyingProperties"][0]["SignedProperties"][0]["SignedSignatureProperties"][0];
    assert_eq!(properties["SigningTime"][0]["_"], "2026-12-15T03:00:01Z");
    let cert = &properties["SigningCertificate"][0]["Cert"][0];
    assert_eq!(cert["CertDigest"][0]["DigestValue"][0]["_"], peppol::dsig::b64(&peppol::dsig::sha256(&by.cert.der)));
    assert_eq!(cert["IssuerSerial"][0]["X509SerialNumber"][0]["_"], by.cert.serial_decimal());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invoice_is_sent_once_myinvois_has_validated_it() {
    let (env, irbm, key) = need_db!(malaysia("my_valid").await);
    let xml = malaysian(1);
    let (code, v) = env.submit(&key, &xml, Some("k1")).await;
    assert_eq!(
        (code, v["state"].as_str(), v["fta_state"].as_str()),
        (202, Some("validated"), Some("not_required")),
        "{v}"
    );
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(env.doc(&key, &id).await["clearance"]["state"], "queued");
    let clearance = async || env.doc(&key, &id).await["clearance"].clone();
    // Not before: the submission waits, and nothing is on its way to the buyer.
    env.run_jobs().await;
    assert_eq!(clearance().await["state"], "submitted");
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'send'").await, 0);
    assert_eq!(
        env.count("SELECT attempts::int8 FROM jobs WHERE kind = 'clear'").await,
        0,
        "taken: a row of failures is over"
    );
    // "Submitted", it says at the first look, after a row of failures: they are over.
    let failures = "UPDATE jobs SET attempts = max_attempts - 1, last_error = 'HTTP 503', waits_for = 'myinvois' WHERE kind = 'clear'";
    sqlx::query(failures).execute(&env.st.db).await.unwrap();
    env.run_jobs().await;
    let over = "SELECT count(*) FROM jobs WHERE kind = 'clear' AND done_at IS NULL AND attempts = 0 AND last_error IS NULL AND waits_for IS NULL";
    assert_eq!(env.count(over).await, 1);
    let (code, v) =
        env.call(&key, M::POST, &format!("/v1/documents/{id}/cancel"), Some(json!({ "reason": "r" }))).await;
    assert_eq!(code, 409, "{v}");
    let received = "SELECT count(*) FROM documents WHERE direction = 'inbound' AND state = 'validated'";
    env.until("received", async || env.count(received).await == 1).await;
    let c = clearance().await;
    let link = "https://portal.example/UUID1/share/LONG";
    assert_eq!(
        c,
        json!({ "authority": "MyInvois", "state": "valid", "uuid": "UUID1", "link": link, "validated_at": c["validated_at"] })
    );
    assert!(c["validated_at"].as_str().unwrap().starts_with("2026-12-15T08:09:10"), "{c}");
    {
        let a = irbm.lock().unwrap();
        assert_eq!((a.documents.len(), a.logins, a.documents[0].number.as_str()), (1, 1, "MY/0001 #&"));
        let json = unsigned(&a.documents[0].document);
        assert!(a.documents[0].document.contains(&peppol::dsig::b64(&peppol::dsig::sign(&json, &signer().key))));
    }
    // What the buyer has says where to look it up; and it is still the seller's document.
    let sent = env.http.get(format!("{}/v1/documents/{id}/xml", env.api)).bearer_auth(&key).send().await.unwrap();
    let sent = sent.text().await.unwrap();
    let i = sent.find("<cac:AdditionalDocumentReference").unwrap();
    let j = sent.find("</cac:AdditionalDocumentReference>").unwrap() + "</cac:AdditionalDocumentReference>".len();
    for part in
        ["<cbc:ID>UUID1</cbc:ID><cbc:DocumentTypeCode>938<", link, "<cbc:ValidationDate>2026-12-15<", ">08:09:10Z<"]
    {
        assert!(sent[i..j].contains(part), "{part}: {}", &sent[i..j]);
    }
    assert_eq!(format!("{}{}", &sent[..i], &sent[j..]), xml);
    let received: String = {
        let (_, v) = env.get(&key, "/v1/documents?direction=inbound").await;
        let id = v["items"][0]["id"].as_str().unwrap().to_string();
        let r = env.http.get(format!("{}/v1/documents/{id}/xml", env.api)).bearer_auth(&key).send().await.unwrap();
        r.text().await.unwrap()
    };
    assert!(received.contains(link));
    assert_eq!(
        env.submit(&key, &xml, Some("k1")).await.0,
        200,
        "a repeat of the request, though the document has changed"
    );
    // Self-billed: the buyer of the document is the taxpayer.
    let self_billed = malaysian(2)
        .replace("billing-1@my-1", "selfbilling-1@my-1")
        .replace("urn:peppol:bis:billing", "urn:peppol:bis:selfbilling")
        .replace(">380<", ">389<");
    let (code, v) = env.submit(&key, &self_billed, None).await;
    assert_eq!((code, v["state"].as_str()), (202, Some("validated")), "the issuer, the buyer, is exempt: {v}");
    assert!(env.doc(&key, v["id"].as_str().unwrap()).await["clearance"].is_null());
    assert_eq!(irbm.lock().unwrap().documents.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_myinvois_refuses_is_rejected_with_its_reasons() {
    let (env, irbm, key) = need_db!(malaysia("my_invalid").await);
    // What it would miss is said at once, and it is never asked.
    let (code, v) = env.submit(&key, &malaysian(1).replace("Pulau Pinang", "Bayern"), None).await;
    assert_eq!((code, v["errors"][0]["rule"].as_str()), (422, Some("asp-myinvois-state")), "{v}");
    // Refused at once, refused by the validation, then corrected under the same number.
    irbm.lock().unwrap().script = ["reject", "Invalid"].into();
    for (rule, text) in [
        ("myinvois-CF321", "Issuance date too old (Invoice.IssueDate)"),
        ("myinvois-CV103", "The TIN is unknown (Invoice)"),
    ] {
        let (code, v) = env.submit(&key, &malaysian(1), None).await;
        assert_eq!(code, 202, "{v}");
        let id = v["id"].as_str().unwrap();
        // Refused for a reason that cannot be had yet: it may be the one that another document counts.
        if rule == "myinvois-CV103" {
            irbm.lock().unwrap().no_details = true;
            env.until("asked why", async || irbm.lock().unwrap().calls.contains(&"no details".to_string())).await;
            assert_eq!(env.doc(&key, id).await["state"], "validated");
            irbm.lock().unwrap().no_details = false;
        }
        env.until("rejected", async || env.doc(&key, id).await["state"] == "rejected").await;
        let d = env.doc(&key, id).await;
        let error = &d["errors"][0];
        assert_eq!((error["rule"].as_str(), error["message"].as_str()), (Some(rule), Some(text)), "{d}");
        assert_eq!((&d["clearance"]["state"], &d["fta_state"]), (&json!("invalid"), &json!("not_required")), "{d}");
    }
    let (code, v) = env.submit(&key, &malaysian(1), None).await;
    assert_eq!(code, 202, "{v}");
    let id = v["id"].as_str().unwrap();
    env.until("valid", async || env.doc(&key, id).await["clearance"]["state"] == "valid").await;
    // The client's hint makes another document of the same XML.
    let hinted = env.http.post(format!("{}/v1/documents?counterparty_id_type=VISA", env.api)).bearer_auth(&key);
    let r = hinted.header("Content-Type", "application/xml").body(malaysian(7)).send().await.unwrap();
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["errors"][0]["rule"], "asp-myinvois-type", "{v}");
}

/// Whatever happens to an answer, one invoice becomes one valid document at MyInvois.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_answer_makes_no_second_document() {
    let (env, irbm, key) = need_db!(malaysia("my_lost").await);
    let submit = async |n: u32| {
        let (code, v) = env.submit(&key, &malaysian(n), None).await;
        assert_eq!(code, 202, "{v}");
        v["id"].as_str().unwrap().to_string()
    };
    let cleared = async |id: &str| {
        env.until("valid", async || env.doc(&key, id).await["clearance"]["state"] == "valid").await;
        env.doc(&key, id).await["clearance"]["uuid"].as_str().unwrap().to_string()
    };
    let calls = || std::mem::take(&mut irbm.lock().unwrap().calls);
    // Found by the search of the next attempt.
    irbm.lock().unwrap().script = ["lose"].into();
    assert_eq!(cleared(&submit(1).await).await, "UUID1");
    assert_eq!(calls(), ["submit lose", "search", "search", "raw"], "two pages, and what it keeps");
    // An answer that says nothing is no refusal, and a search without its result no permission to submit again.
    {
        let mut a = irbm.lock().unwrap();
        (a.script, a.silent) = (["empty"].into(), true);
    }
    let id = submit(9).await;
    env.until("searched", async || irbm.lock().unwrap().calls.len() >= 3).await;
    assert_eq!(irbm.lock().unwrap().documents.len(), 2);
    irbm.lock().unwrap().silent = false;
    assert_eq!(cleared(&id).await, "UUID2");
    calls();
    // Not listed yet: MyInvois itself refuses the same bytes, and the next search finds it.
    {
        let mut a = irbm.lock().unwrap();
        (a.script, a.unlisted) = (["lose", "422"].into(), true);
    }
    let id = submit(2).await;
    env.until("asked again", async || irbm.lock().unwrap().calls.contains(&"submit 422".to_string())).await;
    irbm.lock().unwrap().unlisted = false;
    assert_eq!(cleared(&id).await, "UUID3");
    calls();
    // Taken a second time, and refused as a duplicate of the first: that one counts.
    {
        let mut a = irbm.lock().unwrap();
        (a.script, a.unlisted, a.no_details) = (["lose", "DV302"].into(), true, true);
    }
    let id = submit(3).await;
    env.until("taken twice", async || irbm.lock().unwrap().documents.len() == 5).await;
    // Until it says why, and the search shows the first one, the document is not called invalid: that one may count.
    for no_details in [true, false] {
        irbm.lock().unwrap().no_details = no_details;
        for _ in 0..3 {
            env.run_jobs().await;
        }
        assert_eq!(env.doc(&key, &id).await["clearance"]["state"], "submitted");
    }
    irbm.lock().unwrap().unlisted = false;
    assert_eq!(cleared(&id).await, "UUID4");
    let same: Vec<String> = irbm.lock().unwrap().documents[3..].iter().map(|d| d.document.clone()).collect();
    assert_eq!(same[0], same[1], "the bytes of an attempt never change");
    calls();
    // Another system's document has the number and the time, for another buyer: ours is the repeat, and refused.
    {
        let mut a = irbm.lock().unwrap();
        (a.script, a.others_only) = (["401", "DV302"].into(), Some("1.0"));
    }
    let id = submit(4).await;
    env.until("submitted", async || env.doc(&key, &id).await["clearance"]["state"] == "submitted").await;
    for _ in 0..3 {
        env.run_jobs().await;
    }
    assert_eq!(env.doc(&key, &id).await["clearance"]["state"], "submitted", "no repeat of another version");
    irbm.lock().unwrap().others_only = Some("1.1");
    env.until("refused", async || env.doc(&key, &id).await["state"] == "rejected").await;
    assert!(env.doc(&key, &id).await.to_string().contains("DV302"));
}

/// The database failed over or was restored without our last record of a submission, and MyInvois has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_submission_that_the_database_forgot_is_found_again() {
    let (env, irbm, key) = need_db!(malaysia("my_forgotten").await);
    let submit = async |n: u32| env.submit(&key, &malaysian(n), None).await.1["id"].as_str().unwrap().to_string();
    let id = submit(1).await;
    let before = "CREATE TABLE before AS SELECT * FROM clearances";
    sqlx::query(before).execute(&env.st.db).await.unwrap();
    env.until("submitted", async || env.doc(&key, &id).await["clearance"]["state"] == "submitted").await;
    for restore in [
        "UPDATE clearances c SET state = b.state, document = b.document, signed = b.signed, attempts = b.attempts,
                attempted_at = b.attempted_at, submission_id = b.submission_id, authority_id = b.authority_id
           FROM before b WHERE b.document_id = c.document_id",
        "UPDATE jobs SET attempts = 0 WHERE kind = 'clear'",
    ] {
        sqlx::query(restore).execute(&env.st.db).await.unwrap();
    }
    // (It names the first one, which its search does not show yet.)
    (irbm.lock().unwrap().script, irbm.lock().unwrap().unlisted) = (["repeat"].into(), true);
    env.until("sent", async || env.doc(&key, &id).await["state"] == "sent").await;
    let c = env.doc(&key, &id).await["clearance"].clone();
    assert_eq!((c["state"].as_str(), c["uuid"].as_str()), (Some("valid"), Some("UUID1")), "the first one counts: {c}");
    assert_eq!(irbm.lock().unwrap().documents.len(), 2);
    // It names none, and nothing shows one. Refused, the number would be free, and the first one may count: never by itself.
    irbm.lock().unwrap().script = ["DV302"].into();
    let id = submit(2).await;
    env.until("submitted", async || env.doc(&key, &id).await["clearance"]["state"] == "submitted").await;
    let later = "UPDATE clearances SET attempted_at = attempted_at - interval '1 day' WHERE state = 'submitted'";
    sqlx::query(later).execute(&env.st.db).await.unwrap();
    for _ in 0..3 {
        env.run_jobs().await;
    }
    assert_eq!(env.doc(&key, &id).await["clearance"]["state"], "submitted");
    let said = "SELECT count(*) FROM jobs WHERE done_at IS NULL AND last_error LIKE '%DV302%'";
    assert_eq!(env.count(said).await, 1, "and the operator can see why");
}

/// MyInvois takes the document at the last attempt, and the worker ends before it has recorded the end of its job.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_lost_at_the_last_attempt_does_not_fail_what_myinvois_has_taken() {
    let (env, _irbm, key) = need_db!(malaysia("my_last_attempt").await);
    let id = env.submit(&key, &malaysian(1), None).await.1["id"].as_str().unwrap().to_string();
    let last = "UPDATE jobs SET attempts = max_attempts - 1 WHERE kind = 'clear'";
    sqlx::query(last).execute(&env.st.db).await.unwrap();
    let job = fiscenvo_asp::jobs::claim(&env.st, 16).await.unwrap().into_iter().find(|j| j.kind == "clear").unwrap();
    assert_eq!(job.attempts, job.max);
    fiscenvo_asp::myinvois::run(&env.st, &job).await;
    assert_eq!(env.doc(&key, &id).await["clearance"]["state"], "submitted");
    sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second' WHERE locked_until IS NOT NULL")
        .execute(&env.st.db)
        .await
        .unwrap();
    env.until("sent", async || env.doc(&key, &id).await["state"] == "sent").await;
}

/// Another system of the taxpayer has given another sale the same number, second and total: its validation is not ours.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_validation_of_another_sale_is_never_taken_for_this_ones() {
    let (env, irbm, key) = need_db!(malaysia("my_twin").await);
    irbm.lock().unwrap().twin = true;
    for (n, script) in [(1, "repeat of OTHER"), (2, "DV302"), (3, "repeat of BUYER"), (4, "repeat of SELLER")] {
        irbm.lock().unwrap().script = [script].into();
        let (_, v) = env.submit(&key, &malaysian(n), None).await;
        let id = v["id"].as_str().unwrap();
        env.until("rejected", async || env.doc(&key, id).await["state"] == "rejected").await;
        let d = env.doc(&key, id).await;
        assert!(d.to_string().contains("DV302") && !d.to_string().contains("\"OTHER\""), "{script}: {d}");
    }
}

/// The buyer's access point refuses what MyInvois has validated: it is cancelled there first, then corrected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_validated_invoice_that_the_buyer_refused_is_cancelled_and_then_corrected() {
    let (env, irbm, key) = need_db!(malaysia("my_correct").await);
    let xml = malaysian(1);
    let first = env.submit(&key, &xml, None).await.1["id"].as_str().unwrap().to_string();
    env.until("sent", async || env.doc(&key, &first).await["state"] == "sent").await;
    let sbdh: String = sqlx::query_scalar("SELECT sbdh_instance_id FROM documents WHERE id = $1::uuid")
        .bind(&first)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let (h, mls) = mls_message("000001", &sbdh, peppol::mls::Code::Rejected);
    let buyers = Credentials::from_pem(&env.ap_cert_pem, env.st.cfg.ap_key_pem.as_deref().unwrap()).unwrap();
    assert_eq!(env.as4_send(&buyers, &h, &mls, &new_message_id()).await.0, 200);
    assert_eq!(env.doc(&key, &first).await["state"], "failed");
    // After 72 hours it counts there for good.
    for (ago, helps) in [("73 hours", "credit_note"), ("71 hours", "correct")] {
        let sql = format!("UPDATE clearances SET validated_at = now() - interval '{ago}'");
        sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&env.st.db).await.unwrap();
        let failure = &env.doc(&key, &first).await["failure"];
        assert_eq!((&failure["code"], &failure["repair"]), (&json!("refused_by_receiver"), &json!(helps)));
    }
    // Both are told the way, the one with the old UUID too.
    let corrected = xml.replace("Buku teks", "Buku latihan");
    let uuid = |xml: &str| xml.split("<cbc:UUID>").nth(1).unwrap()[..36].to_string();
    for xml in [corrected.clone(), corrected.replace(&uuid(&corrected), &Uuid::new_v4().to_string())] {
        let (code, v) = env.submit(&key, &xml, None).await;
        let advice = format!("cancel it (POST /v1/documents/{first}/cancel)");
        assert!(code == 409 && v.to_string().contains(&advice), "{code} {v}");
    }
    let body = Some(json!({ "reason": "Wrong \"buyer\"" }));
    assert_eq!(env.call(&key, M::POST, &format!("/v1/documents/{first}/cancel"), body).await.0, 202);
    env.until("cancelled", async || env.doc(&key, &first).await["clearance"]["state"] == "cancelled").await;
    // The answer to the corrected one is lost: the search shows the cancelled one too, which is not it.
    irbm.lock().unwrap().script = ["lose"].into();
    let (code, v) = env.submit(&key, &corrected, None).await;
    assert_eq!(code, 202, "{v}");
    let second = v["id"].as_str().unwrap();
    env.until("sent", async || env.doc(&key, second).await["state"] == "sent").await;
    assert_eq!(env.doc(&key, second).await["clearance"]["uuid"], "UUID2");
    let d = env.doc(&key, &first).await;
    assert!(d["state"] == "rejected" && d.to_string().contains(&format!("its correction {second}")), "{d}");
}

/// `env` with the worker's calls to MyInvois through a line that can fail, and a timeout that costs a test little.
async fn line_to_myinvois(env: &mut Env) -> Proxy {
    let mut cfg = (*env.st.cfg).clone();
    cfg.http_timeout = LIMIT;
    let connection = cfg.myinvois.as_mut().unwrap();
    let line = Proxy::to(&connection.api).await;
    connection.api = line.url();
    env.st = AppState::with_pool(cfg, env.st.db.clone()).unwrap();
    line
}

const LIMIT: Duration = Duration::from_secs(1);

/// How often MyInvois took each number.
fn taken(irbm: &Irbm) -> Vec<usize> {
    let mut numbers = std::collections::BTreeMap::new();
    irbm.lock().unwrap().documents.iter().for_each(|d| *numbers.entry(d.number.clone()).or_default() += 1);
    numbers.into_values().collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_trouble_on_the_line_to_myinvois_loses_or_doubles_an_invoice() {
    let (mut env, irbm, key) = need_db!(malaysia("my_troubles").await);
    let line = line_to_myinvois(&mut env).await;
    let clearance = async |id: &str| {
        let d = env.doc(&key, id).await;
        (d["state"].as_str().unwrap().to_string(), d["clearance"]["state"].as_str().unwrap().to_string())
    };
    let mut ids = vec![];
    for (n, (what, trouble)) in fault::troubles(LIMIT).into_iter().enumerate() {
        // One is looked at by MyInvois when the trouble starts, the other has yet to get there.
        for (n, wanted) in [(2 * n + 1, "submitted"), (2 * n + 2, "queued")] {
            line.set(if wanted == "queued" { trouble.clone() } else { Fault::None });
            let (code, v) = env.submit(&key, &malaysian(n as u32), None).await;
            assert_eq!(code, 202, "{v}");
            ids.push(v["id"].as_str().unwrap().to_string());
            env.until(wanted, async || clearance(ids.last().unwrap()).await.1 == wanted).await;
        }
        for _ in 0..2 {
            env.run_jobs().await;
        }
        // (The ones before had their chance while this one got there.)
        for id in &ids[2 * n..] {
            let (state, clearance) = clearance(id).await;
            assert!(state == "validated" && clearance != "invalid", "MyInvois {what}: {state}, {clearance}");
        }
        assert_eq!(
            env.count("SELECT count(*) FROM documents WHERE state IN ('failed', 'rejected')").await,
            0,
            "{what}"
        );
    }
    line.set(Fault::None);
    env.until("all of them sent", async || {
        env.count("SELECT count(*) FROM documents WHERE direction = 'outbound' AND state = 'sent'").await
            == ids.len() as i64
    })
    .await;
    assert_eq!(taken(&irbm), vec![1; ids.len()], "each taken once, whatever got no answer");
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, ids.len() as i64);
}

/// What never got there is not looked for afterwards: hundreds may wait, and a search takes five seconds a page.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outage_that_nothing_got_through_costs_no_search() {
    let (mut env, irbm, key) = need_db!(malaysia("my_outage").await);
    let line = line_to_myinvois(&mut env).await;
    line.set(Fault::Down);
    for n in 1..=3 {
        assert_eq!(env.submit(&key, &malaysian(n), None).await.0, 202);
    }
    for _ in 0..3 {
        env.run_jobs().await;
    }
    let never_there = "SELECT count(*) FROM clearances WHERE attempted_at IS NULL AND attempts = 0 AND signed";
    assert_eq!(env.count(never_there).await, 3);
    line.set(Fault::None);
    let sent = "SELECT count(*) FROM documents WHERE direction = 'outbound' AND state = 'sent'";
    env.until("sent", async || env.count(sent).await == 3).await;
    // Logged in as we are now, it is the submission that finds nobody there.
    let (there, mut cfg) = (env.st.clone(), (*env.st.cfg).clone());
    cfg.myinvois.as_mut().unwrap().api = "http://127.0.0.1:9".into();
    env.st = AppState::with_pool(cfg, there.db.clone()).unwrap();
    assert_eq!(env.submit(&key, &malaysian(4), None).await.0, 202);
    for _ in 0..3 {
        env.run_jobs().await;
    }
    assert_eq!(env.count(never_there).await, 1);
    env.st = there;
    env.until("sent", async || env.count(sent).await == 4).await;
    let a = irbm.lock().unwrap();
    assert!(a.documents.len() == 4 && !a.calls.iter().any(|c| c == "search"), "{:?}", a.calls);
}

/// Three workers, and a MyInvois that takes a few requests a second and loses some answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_workers_at_once_and_a_busy_myinvois_make_one_valid_document_of_each_invoice() {
    const N: u32 = 40;
    let (env, irbm, key) = need_db!(malaysia("my_three").await);
    irbm.lock().unwrap().limit = Some(10);
    for n in 1..=N {
        assert_eq!(env.submit(&key, &malaysian(n), None).await.0, 202);
    }
    three_workers(&env, "my_three", async || {
        env.count("SELECT count(*) FROM documents WHERE direction = 'outbound' AND state = 'sent'").await
            == i64::from(N)
    })
    .await;
    assert_eq!(taken(&irbm), vec![1; N as usize]);
    assert_eq!(env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await, i64::from(N));
    let a = irbm.lock().unwrap();
    assert!(a.turned_away > 0 && a.calls.iter().any(|c| c == "submit lose"), "{} {:?}", a.turned_away, a.calls);
}

/// The worker dies between MyInvois's answer and its record of it, and another one takes over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_lost_at_any_step_of_a_clearance_doubles_nothing() {
    const SCHEMA: &str = "my_lost_worker";
    let (env, irbm, key) = need_db!(malaysia(SCHEMA).await);
    for (n, step) in ["SET state = 'submitted'", "SET state = 'valid'"].into_iter().enumerate() {
        let (_, v) = env.submit(&key, &malaysian(n as u32 + 1), None).await;
        let id = v["id"].as_str().unwrap();
        let db = Proxy::start(vec![db_addr()]).await;
        db.set(Fault::StallAt(step.into()));
        let first =
            AppState::with_pool((*env.st.cfg).clone(), pool_through(SCHEMA, &db, &env.st.cfg.cluster).await).unwrap();
        let lost = tokio::spawn(async move {
            // Until it hangs: the first looks at MyInvois come a few seconds apart.
            while fiscenvo_asp::jobs::run_due(&first).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        db.stalled().await;
        db.set(Fault::Down);
        lost.abort();
        sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 minute' WHERE locked_until IS NOT NULL")
            .execute(&env.st.db)
            .await
            .unwrap();
        env.until("another worker finished it", async || env.doc(&key, id).await["state"] == "sent").await;
        assert_eq!(env.doc(&key, id).await["clearance"]["state"], "valid", "{step}");
    }
    assert_eq!(taken(&irbm), [1, 1]);
    assert_eq!(env.count("SELECT count(*) FROM document_events WHERE state = 'sent'").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_or_misconfigured_myinvois_is_waited_for_or_told() {
    let (env, irbm, key) = need_db!(malaysia("my_errors").await);
    irbm.lock().unwrap().script = ["429", "401", "Valid", "400", "400"].into();
    let (_, v) = env.submit(&key, &malaysian(1), None).await;
    let id = v["id"].as_str().unwrap();
    // A worker without the connection (the settings are being rolled out) leaves it to those that have it.
    let cfg = fiscenvo_asp::config::Config { myinvois: None, ..(*env.st.cfg).clone() };
    let without = fiscenvo_asp::AppState::with_pool(cfg, env.st.db.clone()).unwrap();
    fiscenvo_asp::jobs::run_due(&without).await.unwrap();
    assert_eq!(
        env.count("SELECT count(*) FROM jobs WHERE kind = 'clear' AND attempts = 0 AND last_error IS NULL").await,
        1
    );
    env.until("valid", async || env.doc(&key, id).await["clearance"]["state"] == "valid").await;
    assert_eq!(irbm.lock().unwrap().logins, 2, "a new token after the 401");
    let attempts: i32 =
        sqlx::query_scalar("SELECT attempts FROM jobs WHERE kind = 'clear'").fetch_one(&env.st.db).await.unwrap();
    assert!(attempts <= 2, "waiting is no failed attempt: {attempts}");
    // Refused for a reason that is not the document's: failed, until the operator tries again.
    let (_, v) = env.submit(&key, &malaysian(2), None).await;
    let id = v["id"].as_str().unwrap();
    env.until("failed", async || env.doc(&key, id).await["state"] == "failed").await;
    let d = env.doc(&key, id).await;
    assert!(
        d["events"].to_string().contains("MyInvois refused the submission (400): [myinvois-BadStructure] no"),
        "{d}"
    );
    assert_eq!((&d["failure"]["code"], &d["failure"]["repair"]), (&json!("service_error"), &json!("operator")), "{d}");
    cli(&env.st, "document-retry", &[id]).await.unwrap();
    let refusals = "SELECT count(*) FROM document_events WHERE state = 'failed'";
    env.until("refused again", async || env.count(refusals).await == 2).await;
    cli(&env.st, "document-retry", &["--failed-since", "2026-01-01", "--yes"]).await.unwrap();
    env.until("valid", async || env.doc(&key, id).await["clearance"]["state"] == "valid").await;
    // A TIN that did not appoint the operator: said, and tried again.
    let seller: Uuid = sqlx::query_scalar("SELECT id FROM participants WHERE value = $1")
        .bind(MY_SELLER)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    cli(&env.st, "participant-tax-id", &[&seller.to_string(), "C000"]).await.unwrap();
    assert_eq!(env.get(&key, &format!("/v1/participants/{seller}")).await.1["tax_id"], "C000");
    let (_, v) = env.submit(&key, &malaysian(3).replace(TIN, "C000"), None).await;
    env.run_jobs().await;
    let e: Option<String> = sqlx::query_scalar("SELECT last_error FROM jobs WHERE kind = 'clear' AND ref_id = $1")
        .bind(Uuid::parse_str(v["id"].as_str().unwrap()).unwrap())
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    assert!(e.as_deref().unwrap().contains("MyInvois login for C000 (400): invalid_client"), "{e:?}");
    // A taxpayer whose document gets through at a second attempt wakes its own that wait, not this one's.
    cli(&env.st, "participant-tax-id", &[&seller.to_string(), TIN]).await.unwrap();
    let mut own = vec![];
    for n in [4, 5] {
        own.push(env.submit(&key, &malaysian(n), None).await.1["id"].as_str().unwrap().to_string());
    }
    let woken = async |id: &str| -> i16 {
        sqlx::query_scalar("SELECT woken FROM jobs WHERE kind = 'clear' AND ref_id = $1::uuid")
            .bind(id)
            .fetch_one(&env.st.db)
            .await
            .unwrap()
    };
    let wait = "UPDATE jobs SET attempts = 1, wake_from = now(), run_at = now() + interval '1 hour',
                       waits_for = (SELECT 'myinvois:' || c.tax_id FROM clearances c WHERE c.document_id = ref_id)
                 WHERE kind = 'clear' AND done_at IS NULL";
    sqlx::query(wait).execute(&env.st.db).await.unwrap();
    while env.doc(&key, &own[0]).await["clearance"]["state"] != "valid" {
        sqlx::query("UPDATE jobs SET run_at = now() WHERE kind = 'clear' AND ref_id = $1::uuid")
            .bind(&own[0])
            .execute(&env.st.db)
            .await
            .unwrap();
        fiscenvo_asp::jobs::run_due(&env.st).await.unwrap();
    }
    let id = v["id"].as_str().unwrap();
    assert_eq!((woken(&own[1]).await, woken(id).await), (1, 0));
    // Three days without a validation: its client can have it tried again.
    let last = "UPDATE jobs SET attempts = max_attempts - 1 WHERE kind = 'clear' AND ref_id = $1::uuid";
    sqlx::query(last).bind(id).execute(&env.st.db).await.unwrap();
    env.until("given up", async || env.doc(&key, id).await["state"] == "failed").await;
    let failure = &env.doc(&key, id).await["failure"];
    assert_eq!((&failure["code"], &failure["repair"]), (&json!("not_validated"), &json!("retry")), "{failure}");
    let (code, d) = env.call(&key, M::POST, &format!("/v1/documents/{id}/retry"), None).await;
    assert_eq!((code, &d["state"], &d["failure"]), (202, &json!("validated"), &Value::Null), "{d}");
}

/// ARCHIVE_KEYS rotated one replica after the other: the one without the new key leaves the document to the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_without_the_new_archive_key_fails_no_clearance() {
    let (env, _, key) = need_db!(malaysia("my_keys").await);
    let (_, v) = env.submit(&key, &malaysian(1), None).await;
    let id = v["id"].as_str().unwrap();
    let cfg = fiscenvo_asp::config::Config { archive_keys: vec![("other".into(), [7; 32])], ..(*env.st.cfg).clone() };
    fiscenvo_asp::jobs::run_due(&AppState::with_pool(cfg, env.st.db.clone()).unwrap()).await.unwrap();
    let waits =
        "SELECT count(*) FROM jobs WHERE kind = 'clear' AND done_at IS NULL AND last_error LIKE '%ARCHIVE_KEYS%'";
    assert_eq!(env.count(waits).await, 1);
    env.until("sent", async || env.doc(&key, id).await["state"] == "sent").await;
}

/// The operator has ended the connection to MyInvois, as nothing was open: nobody would take what is queued for it now, and
/// with that no service would start any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_queued_for_a_myinvois_that_is_gone() {
    let (env, _, key) = need_db!(malaysia("my_gone").await);
    let submitted = async |n| env.submit(&key, &malaysian(n), None).await.1["id"].as_str().unwrap().to_string();
    let valid = submitted(1).await;
    env.until("sent", async || env.doc(&key, &valid).await["state"] == "sent").await;
    // (Nobody has tried this one: as if MyInvois had been away for as long as its attempts last.)
    let uncleared = submitted(2).await;
    let given_up = format!(
        "UPDATE documents SET state = 'failed' WHERE id = '{uncleared}';
         UPDATE jobs SET done_at = now() WHERE ref_id = '{uncleared}'"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(given_up)).execute(&env.st.db).await.unwrap();
    let guide = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/DEPLOYMENT.md")).unwrap();
    let query = guide.split("**To turn one off**").nth(1).unwrap().split("```sql\n").nth(1).unwrap();
    let query = format!("SELECT count(*) FROM ({}) q", query.split(';').next().unwrap());
    assert_eq!(env.count(&query).await, 1, "the operator could have sent it before");
    for (reason, found) in [("'Wrong buyer'", 2), ("NULL", 1)] {
        let cancelled = format!("UPDATE clearances SET cancel_reason = {reason} WHERE document_id = '{valid}'");
        sqlx::query(sqlx::AssertSqlSafe(cancelled)).execute(&env.st.db).await.unwrap();
        assert_eq!(env.count(&query).await, found, "a cancellation that MyInvois has not answered: {reason}");
    }
    let cfg = fiscenvo_asp::config::Config { myinvois: None, ..(*env.st.cfg).clone() };
    let gone = AppState::with_pool(cfg, env.st.db.clone()).unwrap();
    let (l, api) = bind().await;
    serve(l, fiscenvo_asp::api_app(gone.clone()));
    let cancel = env.http.post(format!("{api}/v1/documents/{valid}/cancel")).bearer_auth(&key);
    let answer = cancel.json(&json!({ "reason": "Wrong buyer" })).send().await.unwrap();
    let (code, said) = (answer.status(), answer.text().await.unwrap());
    assert!(code == 409 && said.contains("not connected to MyInvois any more"), "{code} {said}");
    let shown = env.http.get(format!("{api}/v1/documents/{uncleared}")).bearer_auth(&key).send().await.unwrap();
    let shown: Value = shown.json().await.unwrap();
    assert_eq!(shown["failure"]["repair"], "operator", "nobody takes it there: {shown}");
    // (Nor does anybody read a reason that is none.)
    let many = fiscenvo_asp::ops::cli(&gone, "document-retry", &[uncleared.clone(), "--json".into()], "operator")
        .await
        .unwrap();
    assert!(many.contains("MyInvois is not connected here any more"), "{many}");
    let said = cli(&gone, "document-retry", &[&uncleared]).await.unwrap_err();
    assert!(said.contains("MyInvois is not connected here any more"), "{said}");
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'clear' AND done_at IS NULL").await, 0);
    // (With it the same two go through.)
    cli(&env.st, "document-retry", &[&uncleared]).await.unwrap();
    let cancel = json!({ "reason": "Wrong buyer" });
    assert_eq!(env.call(&key, M::POST, &format!("/v1/documents/{valid}/cancel"), Some(cancel)).await.0, 202);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_validated_document_can_be_cancelled() {
    let (env, irbm, key) = need_db!(malaysia("my_cancel").await);
    let cancel = async |id: &str, reason: &str| {
        env.call(&key, M::POST, &format!("/v1/documents/{id}/cancel"), Some(json!({ "reason": reason }))).await
    };
    // Validated, and cancelled while its buyer could not be reached: the buyer never gets it.
    let (_, v) = env.submit(&key, &malaysian(1).replace(&MY_BUYER[5..], &MY_AWAY[5..]), None).await;
    let id = v["id"].as_str().unwrap();
    env.until("valid", async || env.doc(&key, id).await["clearance"]["state"] == "valid").await;
    // 200 alone cancels nothing. MyInvois says why not: that is its answer; a page is none, and it is asked again.
    irbm.lock().unwrap().unkept = ["ActiveReferencingDocuments", "page"].into();
    assert_eq!(cancel(id, "Wrong \"buyer\"").await.0, 202);
    env.until("refused", async || env.doc(&key, id).await["events"].to_string().contains("ActiveReferencing")).await;
    assert_eq!(cancel(id, "Wrong \"buyer\"").await.0, 202);
    env.until("a page", async || irbm.lock().unwrap().unkept.is_empty()).await;
    let d = env.doc(&key, id).await;
    assert_eq!((&d["state"], &d["clearance"]["state"]), (&json!("validated"), &json!("valid")), "{d}");
    env.until("not sent", async || env.doc(&key, id).await["state"] == "failed").await;
    let d = env.doc(&key, id).await;
    assert_eq!(d["clearance"]["state"], "cancelled");
    assert!(d["events"].to_string().contains("cancelled at the tax authority before it was sent"), "{d}");
    assert_eq!((&d["failure"]["code"], &d["failure"]["repair"]), (&json!("cancelled"), &Value::Null), "{d}");
    // Nobody can say whether it is cancelled until the attempts run out: it waits, and the client asks again.
    let (_, v) = env.submit(&key, &malaysian(5).replace(&MY_BUYER[5..], &MY_AWAY[5..]), None).await;
    let id = v["id"].as_str().unwrap();
    env.until("valid", async || env.doc(&key, id).await["clearance"]["state"] == "valid").await;
    {
        let mut a = irbm.lock().unwrap();
        (a.keep, a.no_details) = (true, true);
    }
    assert_eq!(cancel(id, "Wrong \"buyer\"").await.0, 202);
    sqlx::query("UPDATE jobs SET attempts = max_attempts - 1 WHERE kind = 'clear' AND done_at IS NULL")
        .execute(&env.st.db)
        .await
        .unwrap();
    env.until("given up", async || {
        env.doc(&key, id).await["events"].to_string().contains("request the cancellation again")
    })
    .await;
    for _ in 0..3 {
        env.run_jobs().await;
    }
    let waiting = "SELECT count(*) FROM jobs WHERE kind = 'send' AND done_at IS NULL";
    assert_eq!((env.doc(&key, id).await["state"].as_str(), env.count(waiting).await), (Some("validated"), 1));
    // The operator cannot do that for it: `document-retry` leaves it out, before and after, and `status` names it all the same.
    let said = async |cmd: &str, args: &[&str]| -> Value {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        serde_json::from_str(&fiscenvo_asp::ops::cli(&env.st, cmd, &args, "operator").await.unwrap()).unwrap()
    };
    let asks = "ask its client to request the cancellation again, within 72 hours of the validation";
    let given_up = ["--failed-since", "2026-01-01", "--json"];
    let counted = said("document-retry", &given_up).await;
    let row = counted.as_array().unwrap().iter().find(|r| r["what"] == "clear").unwrap();
    assert_eq!((&row["documents"], &row["left_out"]), (&json!(1), &json!(asks)), "{counted:#}");
    let done = said("document-retry", &[&given_up[..], &["--yes"]].concat()).await;
    let why = done["left_out"].as_array().unwrap().iter().find(|l| l["document"] == id).unwrap();
    assert_eq!((&done["queued"], &why["why"]), (&json!([]), &json!(asks)), "{done:#}");
    let (status, _) = fiscenvo_asp::ops::status(&env.st, true).await.unwrap();
    let status: Value = serde_json::from_str(&status).unwrap();
    let row = &status["given_up"]["rows"][0];
    let reason = row["reason"].as_str().unwrap();
    assert!(row["example"] == id && reason.starts_with(asks) && reason.len() > asks.len() + 2, "{status:#}");
    {
        let mut a = irbm.lock().unwrap();
        (a.keep, a.no_details) = (false, false);
    }
    assert_eq!(cancel(id, "Wrong \"buyer\"").await.0, 202);
    env.until("not sent", async || env.doc(&key, id).await["state"] == "failed").await;
    // Sent already: it is cancelled at MyInvois, when that lets it.
    let (_, v) = env.submit(&key, &malaysian(2), None).await;
    let id = v["id"].as_str().unwrap();
    env.until("sent", async || env.count("SELECT count(*) FROM documents WHERE direction = 'inbound'").await == 1)
        .await;
    assert_eq!(cancel(id, " ").await.0, 400);
    {
        let mut a = irbm.lock().unwrap();
        (a.keep, a.no_details) = (true, true);
    }
    assert_eq!(cancel(id, "Wrong \"buyer\"").await.0, 202);
    assert_eq!(cancel(id, "Wrong \"buyer\"").await.0, 409, "one at a time");
    // Refused, and whether it is cancelled already cannot be seen: asked again, and nothing is said yet.
    env.run_jobs().await;
    assert!(!env.doc(&key, id).await["events"].to_string().contains("OperationPeriodOver"));
    irbm.lock().unwrap().no_details = false;
    env.until("refused", async || env.doc(&key, id).await["events"].to_string().contains("OperationPeriodOver")).await;
    assert_eq!(env.doc(&key, id).await["clearance"]["state"], "valid");
    irbm.lock().unwrap().keep = false;
    assert_eq!(cancel(id, "Wrong \"buyer\"").await.0, 202);
    env.until("cancelled", async || env.doc(&key, id).await["clearance"]["state"] == "cancelled").await;
    let (code, v) = cancel(id, "again").await;
    assert_eq!(code, 409, "{v}");
    let recorded = "SELECT count(*) FROM audit_log WHERE action = 'document.cancel'";
    let recorded = format!("{recorded} AND target = '{id}' AND actor = 'key:{}'", &key[5..17]);
    assert_eq!(env.count(&recorded).await, 2, "whose key asked, of those that were taken");
    assert_eq!(cancel(&Uuid::new_v4().to_string(), "r").await.0, 404);
    // Cancelled in the taxpayer's portal before we saw it valid: over, and no repeat sends it.
    irbm.lock().unwrap().script = ["Cancelled"].into();
    let (_, v) = env.submit(&key, &malaysian(3), None).await;
    let gone = v["id"].as_str().unwrap();
    env.until("cancelled there", async || env.doc(&key, gone).await["state"] == "failed").await;
    let d = env.doc(&key, gone).await;
    assert_eq!(d["clearance"]["state"], "cancelled", "{d}");
    assert!(d["events"].to_string().contains("cancelled at MyInvois before it was sent"), "{d}");
    assert_eq!((&d["failure"]["code"], &d["failure"]["repair"]), (&json!("cancelled"), &Value::Null), "{d}");
    let (code, v) = env.call(&key, M::POST, &format!("/v1/documents/{gone}/retry"), None).await;
    assert!(code == 409 && v["message"].as_str().unwrap().contains("it was cancelled"), "{v}");
    let queued = fiscenvo_asp::pipeline::retry(&env.st, Uuid::parse_str(gone).unwrap()).await.unwrap();
    assert!(queued.is_empty(), "{queued:?}");
    let (_, other) = env.client("Other", ALL).await;
    let path = format!("/v1/documents/{id}/cancel");
    assert_eq!(env.call(&other, M::POST, &path, Some(json!({ "reason": "r" }))).await.0, 404, "somebody else's");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_clears_a_malaysian_participants_documents_is_always_said() {
    let (env, irbm, key) = need_db!(malaysia("my_who").await);
    let add = async |key: &str, body: Value| env.pcall(key, M::POST, "/v1/participants", body).await;
    let other = "0230:01202101234567";
    for (body, mentions) in [
        (json!({ "identifier": other, "name": "n" }), "tax_id is required"),
        (json!({ "identifier": other, "name": "n", "tax_id": "C-1" }), "tax_id is the participant's TIN"),
        (
            json!({ "identifier": "0195:SGUEN201912345K", "name": "n", "country": "SG", "specifications": ["pint-my"], "tax_id": TIN }),
            "for a participant in Malaysia",
        ),
    ] {
        let (code, v) = add(&key, body.clone()).await;
        assert!(code == 400 && v.to_string().contains(mentions), "{body}: {v}");
    }
    // Its buyer is on no network: validated, and done.
    let general = malaysian(1).replace("schemeID=\"0230\">01201901234567", "schemeID=\"0230\">EI00000000010");
    let (code, v) = env.submit(&key, &general, None).await;
    assert_eq!(code, 202, "{v}");
    let id = v["id"].as_str().unwrap();
    env.until("done", async || env.doc(&key, id).await["state"] == "delivered").await;
    assert_eq!(env.count("SELECT count(*) FROM jobs WHERE kind = 'send'").await, 0);
    // A sandbox account's document is checked, and goes nowhere.
    let (_, partner) = env.partner("ERP", false).await;
    let (_, sandbox) = env.sandbox_client(&partner, "Kedai (test)").await;
    for (identifier, tax_id) in [(MY_SELLER, json!(TIN)), (MY_BUYER, json!(null))] {
        let (code, v) = add(&sandbox, json!({ "identifier": identifier, "name": "n", "tax_id": tax_id })).await;
        assert_eq!(code, 201, "{v}");
    }
    let before = irbm.lock().unwrap().documents.len();
    assert_eq!(env.submit(&sandbox, &malaysian(1).replace("Pulau Pinang", "Bayern"), None).await.0, 422);
    let (code, v) = env.submit(&sandbox, &malaysian(1), None).await;
    assert_eq!(code, 202, "{v}");
    let id = v["id"].as_str().unwrap();
    env.until("sent", async || env.doc(&sandbox, id).await["state"] == "delivered").await;
    assert_eq!(irbm.lock().unwrap().documents.len(), before);
    // Without the connection only documents that need none are taken.
    let mut alone = env.st.clone();
    alone.cfg = Arc::new(fiscenvo_asp::config::Config { myinvois: None, ..(*env.st.cfg).clone() });
    let seller: Uuid = sqlx::query_scalar("SELECT id FROM participants WHERE value = $1 AND status = 'registered'")
        .bind(MY_SELLER)
        .fetch_one(&env.st.db)
        .await
        .unwrap();
    let set = async |to: &str| cli(&alone, "participant-tax-id", &[&seller.to_string(), to]).await;
    assert!(set(TIN).await.unwrap_err().contains("not connected to MyInvois"));
    set("exempt").await.unwrap();
    let (code, v) = env.submit(&key, &malaysian(9), None).await;
    assert_eq!(code, 202, "{v}");
    let id = v["id"].as_str().unwrap();
    env.until("sent", async || env.doc(&key, id).await["state"] != "validated").await;
    assert!(env.doc(&key, id).await["clearance"].is_null());
}

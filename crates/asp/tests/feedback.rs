//! What a client hears about a document: what is wrong, where, on which page the rule is, what the rules only advise,
//! and what the next release of them will refuse (docs/API.md, "What is wrong, and what will be").
//!
//! OpenPeppol's own rules cannot be here: these tests have stylesheets of their own in their place, in the same form.
//! Needs DATABASE_URL_TEST (an asp_test_* database); skipped when unset.
mod common;

use std::sync::Arc;

use common::*;
use fiscenvo_asp::{pint, pipeline, rules, spec};
use reqwest::Method as M;
use serde_json::{Value, json};
use time::{Date, Duration, OffsetDateTime};
use uuid::Uuid;

async fn post(env: &Env, key: &str, path: &str, body: impl Into<String>) -> (u16, Value) {
    let body = body.into();
    let kind = if body.starts_with('{') { "application/json" } else { "application/xml" };
    let request = env.http.post(format!("{}{path}", env.api)).bearer_auth(key).header("Content-Type", kind).body(body);
    let res = request.send().await.unwrap();
    (res.status().as_u16(), res.json().await.unwrap())
}

/// The rules of `list`, with the field `with` of each.
fn listed(list: &Value, with: &str) -> Vec<(String, Value)> {
    let items = list.as_array().unwrap().iter();
    items.map(|e| (e["rule"].as_str().unwrap().to_string(), e[with].clone())).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_says_what_is_wrong_and_where() {
    let env = need_db!(setup("feedback_refusal").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let bad = invoice(1).replace(">1050.00</cbc:TaxInclusiveAmount>", ">1050.01</cbc:TaxInclusiveAmount>");
    let (code, d) = env.submit(&key, &bad, None).await;
    assert_eq!(code, 422, "{d}");
    let e = &d["errors"][0];
    let place = (e["rule"].as_str(), e["xpath"].as_str(), e["line"].as_u64());
    let total = "/Invoice/cac:LegalMonetaryTotal/cbc:TaxInclusiveAmount";
    assert_eq!(place, (Some("ibr-co-15"), Some(total), Some(71)), "{d}");
    assert_eq!(e["link"], "https://docs.peppol.eu/poac/ae/v1.0.5/pint-ae/trn-invoice/rule/ibr-co-15/");
    let message = e["message"].as_str().unwrap();
    assert!(message.contains("cbc:TaxInclusiveAmount (IBT-112) must be"), "{message}");
    assert_eq!(d["message"], format!("Rejected: {message}"));
    // It stays with the document, and a validation says the same.
    assert_eq!(env.doc(&key, d["id"].as_str().unwrap()).await["errors"], d["errors"]);
    assert_eq!(post(&env, &key, "/v1/validate", bad).await.1["errors"], d["errors"]);
    // A rule of ours, on a value that no element rule looked at.
    let trn = invoice(2).replace(">1007654321</cbc:EndpointID>", ">100765432100003</cbc:EndpointID>");
    let (_, v) = post(&env, &key, "/v1/validate", trn).await;
    let buyer = "/Invoice/cac:AccountingCustomerParty/cac:Party/cbc:EndpointID";
    let e = &v["errors"][0];
    assert_eq!((&e["rule"], &e["xpath"], &e["line"]), (&json!("asp-ibt-049"), &json!(buyer), &json!(38)), "{v}");
    // Not well-formed: a line is all there is to say.
    let (_, v) = post(&env, &key, "/v1/validate", invoice(3).replace("Oasis Retail<", "Oasis & Retail<")).await;
    assert_eq!((&v["errors"][0]["rule"], &v["errors"][0]["line"]), (&json!("asp-xml"), &json!(39)), "{v}");

    // JSON: the client's own field, not a place in the UBL that it has not written.
    let mut doc: Value = serde_json::from_str(&fixture("../json/standard-invoice.json")).unwrap();
    doc["seller"]["trn"] = json!("100123456700004");
    let (code, d) = post(&env, &key, "/v1/documents", doc.to_string()).await;
    let e = &d["errors"][0];
    assert_eq!((code, &e["rule"], &e["path"]), (422, &json!("ibr-132-ae"), &json!("seller.trn")), "{d}");
    assert!(e["message"].as_str().unwrap().contains("begin with 1 and end with 03"), "{d}");
    assert!(e["link"].as_str().unwrap().ends_with("/rule/ibr-132-ae/"), "{d}");
    assert!(e.get("xpath").is_none() && e.get("line").is_none() && d["warnings"] == json!([]), "{d}");
}

/// Accepted by the PINT AE release before the current one: the client hears why the current one refuses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_of_the_legacy_release_is_taken_with_a_warning() {
    let env = need_db!(setup("feedback_legacy").await);
    let ((_, key), _) = env.seller_and_buyer().await;
    let legacy = fixture("credit-note-legacy-only-1.0.4.xml");
    let (code, d) = env.submit(&key, &legacy, Some("legacy-1")).await;
    assert_eq!((code, &d["pint_version"], &d["errors"]), (202, &json!("1.0.4"), &json!([])), "{d}");
    let from = json!(pint::CURRENT_FROM.to_string());
    assert_eq!(listed(&d["warnings"], "mandatory_from"), [("ibr-198-ae".to_string(), from.clone())], "{d}");
    let w = &d["warnings"][0];
    assert_eq!(
        (&w["severity"], &w["xpath"]),
        (&json!("warning"), &json!("/CreditNote/cac:DiscrepancyResponse[1]")),
        "{w}"
    );
    let begins = format!("Release 1.0.5, mandatory from {}, refuses this: The credit note", pint::CURRENT_FROM);
    assert!(w["message"].as_str().unwrap().starts_with(&begins), "{w}");
    // They are of the check, not of the document: neither a repeat nor the document has them.
    let (code, again) = env.submit(&key, &legacy, Some("legacy-1")).await;
    assert_eq!((code, again.get("warnings")), (200, None), "{again}");
    assert_eq!(env.doc(&key, d["id"].as_str().unwrap()).await.get("warnings"), None);
    let (_, v) = post(&env, &key, "/v1/validate", legacy).await;
    assert_eq!((&v["valid"], &v["warnings"]), (&json!(true), &d["warnings"]), "{v}");
    let (_, v) = post(&env, &key, "/v1/validate", invoice(1)).await;
    assert_eq!((&v["valid"], &v["warnings"]), (&json!(true), &json!([])), "{v}");
    // As JSON: the same, at the client's own field.
    let mut doc: Value = serde_json::from_str(&fixture("../json/credit-note.json")).unwrap();
    doc["number"] = json!("CN-JSON-1");
    doc["uuid"] = json!(Uuid::new_v4());
    doc["credit_note_reasons"] = json!(["DL8.61.1.E", "DL8.61.1.A"]);
    let (_, v) = post(&env, &key, "/v1/validate", doc.to_string()).await;
    let (code, d) = post(&env, &key, "/v1/documents", doc.to_string()).await;
    assert_eq!((code, &d["errors"], &v["warnings"]), (202, &json!([]), &d["warnings"]), "{d}");
    let warning = json!({ "rule": "ibr-198-ae", "severity": "warning", "message": w["message"], "link": w["link"],
                          "mandatory_from": from, "path": "credit_note_reasons" });
    assert_eq!(d["warnings"], json!([warning]), "{d}");
}

/// Rules on the name of an item: the id and the severity of each, and the word that it finds.
fn stylesheet(list: &[(&str, &str, &str)]) -> einvoice_xslt_exec::Executable {
    let named = |(id, flag, name): &(&str, &str, &str)| {
        on_items(id, flag, &format!("contains(cbc:Name, '{name}')"), &format!("an item is called {name}"))
    };
    loaded(&list.iter().map(named).collect::<String>())
}

/// A rule that finds the items for which `wrong` is true.
fn on_items(id: &str, flag: &str, wrong: &str, text: &str) -> String {
    let location = r#"<xsl:attribute name="location"></xsl:attribute>"#;
    let text = format!("<svrl:text>{text}</svrl:text>");
    let finding = format!(r#"<svrl:failed-assert id="{id}" flag="{flag}">{location}{text}</svrl:failed-assert>"#);
    format!(r#"<xsl:if test="{wrong}">{finding}</xsl:if>"#)
}

fn loaded(found: &str) -> einvoice_xslt_exec::Executable {
    rules::stylesheet(&format!(
        r#"<xsl:stylesheet version="2.0" xmlns:xsl="http://www.w3.org/1999/XSL/Transform"
             xmlns:xs="http://www.w3.org/2001/XMLSchema"
             xmlns:svrl="http://purl.oclc.org/dsdl/svrl" xmlns:cbc="{}" xmlns:cac="{}">
           <xsl:template match="/"><svrl:schematron-output><xsl:apply-templates
             select="//cac:Item"/></svrl:schematron-output></xsl:template>
           <xsl:template match="cac:Item">{found}</xsl:template></xsl:stylesheet>"#,
        fiscenvo_asp::ubl::CBC,
        fiscenvo_asp::ubl::CAC,
    ))
    .unwrap()
}

/// A company with a Norwegian seller and an Austrian buyer in BIS Billing 3.
async fn nordic(env: &Env) -> String {
    let (client, key) = env.client("Nordic", ALL).await;
    for (value, country) in [(NO_SELLER, "NO"), (AT_BUYER, "AT")] {
        let id = env.registered(client, value).await;
        let sql = "UPDATE participants SET country = $2, specifications = '{bis-billing-3}' WHERE id = $1";
        sqlx::query(sql).bind(id).bind(country).execute(&env.st.db).await.unwrap();
    }
    key
}

/// A BIS invoice whose item is called `name`.
fn bis(n: u32, name: &str) -> String {
    bis_invoice(n, NO_SELLER, AT_BUYER).replace("<cbc:Name>i<", &format!("<cbc:Name>{name}<"))
}

const BOTH: [&str; 2] = ["pint-ae", "bis-billing-3"];
const ITEM: &str = "/Invoice/cac:InvoiceLine/cac:Item";

/// The next release of a specification's rules is a month away: what it refuses is said today and refuses nothing, and
/// a document can be checked by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_next_rules_are_told_before_their_day() {
    let today = OffsetDateTime::now_utc().date();
    let from: Date = today + Duration::days(30);
    let mut env =
        need_db!(setup_with("feedback_next", |c| c.specifications = spec::parse_list(BOTH.into_iter()).unwrap()).await);
    let bis_spec = spec::parse_list(["bis-billing-3"].into_iter()).unwrap()[0];
    let mut loaded = rules::Rules::default();
    let now = [("T-NOW", "fatal", "BAD"), ("T-ADVICE", "warning", "ADVICE"), ("T-SOON", "warning", "SOON")];
    let next =
        [now[0], now[1], ("T-SOON", "fatal", "SOON"), ("T-NEXT", "fatal", "OLD"), ("BR-CL-23", "fatal", "LATER")];
    loaded.add(bis_spec, false, "3.8", today - Duration::days(100), vec![stylesheet(&now)]);
    loaded.add(bis_spec, false, "3.9", from, vec![stylesheet(&next)]);
    env.st.rules = Arc::new(loaded);
    let (l, api) = bind().await;
    serve(l, fiscenvo_asp::api_app(env.st.clone()));
    env.api = api;
    let key = nordic(&env).await;

    let (code, d) = env.submit(&key, &bis(1, "OLD ADVICE"), None).await;
    assert_eq!((code, &d["state"], &d["errors"]), (202, &json!("validated"), &json!([])), "{d}");
    let expected = [("T-NEXT".to_string(), json!(from.to_string())), ("T-ADVICE".to_string(), Value::Null)];
    assert_eq!(listed(&d["warnings"], "mandatory_from"), expected, "{d}");
    assert!(d["warnings"].as_array().unwrap().iter().all(|w| w["severity"] == "warning" && w["xpath"] == ITEM), "{d}");
    let message = format!("Release 3.9, mandatory from {from}, refuses this: an item is called OLD");
    assert_eq!(d["warnings"][0]["message"], message);
    // What is only advised today and refused then is said once.
    let (_, v) = post(&env, &key, "/v1/validate", bis(3, "SOON")).await;
    assert_eq!(listed(&v["warnings"], "mandatory_from"), [("T-SOON".to_string(), json!(from.to_string()))], "{v}");
    // One that is refused today hears that first.
    let (code, d) = env.submit(&key, &bis(2, "BAD OLD ADVICE"), None).await;
    assert_eq!((code, listed(&d["errors"], "xpath")), (422, vec![("T-NOW".to_string(), json!(ITEM))]), "{d}");
    assert_eq!(listed(&d["warnings"], "severity"), [("T-ADVICE".to_string(), json!("warning"))], "{d}");

    let on = async |day: String, name: &str| post(&env, &key, &format!("/v1/validate?on={day}"), bis(3, name)).await;
    let (_, v) = on(from.to_string(), "OLD ADVICE").await;
    assert_eq!(
        (&v["valid"], listed(&v["errors"], "severity")),
        (&json!(false), vec![("T-NEXT".to_string(), json!("fatal"))]),
        "{v}"
    );
    assert_eq!(listed(&v["warnings"], "mandatory_from"), [("T-ADVICE".to_string(), Value::Null)], "{v}");
    for day in [OffsetDateTime::now_utc().date(), from - Duration::days(1)] {
        let (_, v) = on(day.to_string(), "OLD ADVICE").await;
        assert_eq!(
            (&v["valid"], listed(&v["warnings"], "mandatory_from")),
            (&json!(true), expected.to_vec()),
            "{day}: {v}"
        );
    }
    assert_eq!(on((from + Duration::days(400)).to_string(), "NEW").await.1["valid"], true);
    for wrong in ["tomorrow", "2027-02-30", "22.02.2027"] {
        let (code, v) = on(wrong.into(), "NEW").await;
        assert_eq!((code, &v["message"]), (400, &json!("on is YYYY-MM-DD")), "{v}");
    }
    // The rules of the past are not there: no verdict is better than today's under another name.
    for past in [bis(3, "NEW"), invoice(1)] {
        let yesterday = today - Duration::days(1);
        let (code, v) = post(&env, &key, &format!("/v1/validate?on={yesterday}"), past).await;
        assert_eq!((code, &v["error"]), (400, &json!("bad_request")), "{v}");
        assert!(v["message"].as_str().unwrap().starts_with("on is today or a later day: "), "{v}");
    }
    // The field of a JSON document is looked for by the rules that say it.
    let mut doc: Value = serde_json::from_str(&fixture("../json/bis-billing-3.json")).unwrap();
    doc["lines"][1]["item"]["name"] = json!("LATER");
    let found = vec![("BR-CL-23".to_string(), json!("lines[1].unit_code"))];
    let (_, v) = post(&env, &key, "/v1/validate", doc.to_string()).await;
    assert_eq!((&v["valid"], listed(&v["warnings"], "path")), (&json!(true), found.clone()), "{v}");
    let (_, v) = post(&env, &key, &format!("/v1/validate?on={from}"), doc.to_string()).await;
    assert_eq!((&v["valid"], listed(&v["errors"], "path")), (&json!(false), found), "{v}");
    // PINT AE has no later release: the day changes nothing.
    let (_, v) = post(&env, &key, &format!("/v1/validate?on={from}"), invoice(1)).await;
    assert_eq!((&v["valid"], &v["pint_version"], &v["warnings"]), (&json!(true), &json!("1.0.5"), &json!([])), "{v}");
    // Of what others send us only today's rules count, and nobody pays for more.
    let received = pipeline::validate(&env.st, &bis(4, "OLD ADVICE"), None).await.unwrap();
    assert!(received.verdict.is_ok());
    assert_eq!(received.warnings.iter().map(|w| w.rule.as_str()).collect::<Vec<_>>(), ["T-ADVICE"]);
}

/// The day that a client names is today for the rules that ask for it, as Oman's do of the issue date, and for the
/// search of a JSON field. A submission is of the day on which it comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invoice_of_a_day_to_come_is_checked_as_on_that_day() {
    let later = OffsetDateTime::now_utc().date() + Duration::days(20);
    let mut env =
        need_db!(setup_with("feedback_day", |c| c.specifications = spec::parse_list(BOTH.into_iter()).unwrap()).await);
    let from_the_future =
        on_items("T-FUTURE", "fatal", "xs:date(//cbc:IssueDate) gt xs:date(current-dateTime())", "too early");
    let of_the_day = format!("contains(cbc:Name, 'DATED') and xs:date(current-dateTime()) = xs:date('{later}')");
    let of_the_day = on_items("BR-CL-23", "fatal", &of_the_day, "of this day");
    let mut official = rules::Rules::default();
    let bis_spec = spec::parse_list(["bis-billing-3"].into_iter()).unwrap()[0];
    let since = later - Duration::days(100);
    official.add(bis_spec, false, "3.8", since, vec![loaded(&(from_the_future + &of_the_day))]);
    env.st.rules = Arc::new(official);
    let (l, api) = bind().await;
    serve(l, fiscenvo_asp::api_app(env.st.clone()));
    env.api = api;
    let key = nordic(&env).await;

    let dated = bis(1, "i").replace("2026-12-15", &later.to_string());
    let future = json!([("T-FUTURE".to_string(), "fatal")]);
    for (day, expected) in [(None, &future), (Some(later - Duration::days(1)), &future), (Some(later), &json!([]))] {
        let on = day.map(|day| format!("?on={day}")).unwrap_or_default();
        let (_, v) = post(&env, &key, &format!("/v1/validate{on}"), dated.clone()).await;
        assert_eq!(&json!(listed(&v["errors"], "severity")), expected, "{day:?}: {v}");
    }
    let (code, d) = env.submit(&key, &dated, None).await;
    assert_eq!((code, &json!(listed(&d["errors"], "severity"))), (422, &future), "{d}");
    let mut doc: Value = serde_json::from_str(&fixture("../json/bis-billing-3.json")).unwrap();
    doc["lines"][1]["item"]["name"] = json!("DATED");
    let (_, v) = post(&env, &key, &format!("/v1/validate?on={later}"), doc.to_string()).await;
    assert_eq!(listed(&v["errors"], "path"), [("BR-CL-23".to_string(), json!("lines[1].unit_code"))], "{v}");
    assert_eq!(post(&env, &key, "/v1/validate", doc.to_string()).await.1["valid"], true);
}

/// The operator's own validation service in place of the rules: its warnings are passed on, and it knows no other day.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_validation_service_warns_too_and_knows_only_today() {
    let (l, url) = bind().await;
    let answer = |axum::extract::RawQuery(q): axum::extract::RawQuery| async move {
        let q = q.unwrap_or_default();
        let named =
            url::form_urlencoded::parse(q.as_bytes()).find(|(k, _)| k == "customization").map(|(_, v)| v.into_owned());
        let errors = json!([{ "rule": "W-1", "severity": "warning", "message": "m" }]);
        axum::Json(json!({ "customization": named, "errors": errors }))
    };
    serve(l, axum::Router::new().route("/validate", axum::routing::post(answer)));
    let env = setup_with("feedback_service", |c| {
        c.specifications = spec::parse_list(BOTH.into_iter()).unwrap();
        c.validator_url = Some(format!("{url}/validate"));
    });
    let env = need_db!(env.await);
    let key = nordic(&env).await;
    let (code, d) = env.submit(&key, &bis(1, "i"), None).await;
    let warning = json!([{ "rule": "W-1", "severity": "warning", "message": "m" }]);
    assert_eq!((code, &d["warnings"]), (202, &warning), "{d}");
    let later = OffsetDateTime::now_utc().date() + Duration::days(30);
    for doc in [bis(2, "i"), invoice(1).replace("INV-2026-0001", &Uuid::new_v4().to_string())] {
        let (code, v) = post(&env, &key, "/v1/validate", doc.clone()).await;
        assert_eq!((code, &v["valid"], &v["warnings"]), (200, &json!(true), &warning), "{v}");
        let (code, v) = post(&env, &key, &format!("/v1/validate?on={later}"), doc).await;
        assert_eq!((code, &v["error"]), (400, &json!("bad_request")), "{v}");
        assert!(v["message"].as_str().unwrap().contains("validation service"), "{v}");
    }
    assert_eq!(env.call(&key, M::GET, "/v1/documents", None).await.1["items"].as_array().unwrap().len(), 1);
}

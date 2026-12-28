//! Optional: the official OpenPeppol artefacts run by a validation service of the operator's, as a second stage for
//! PINT AE and instead of `rules` for the other specifications, at `VALIDATOR_URL` (docs/ARCHITECTURE.md, "Validation"). Contract: `POST` the XML to
//! `VALIDATOR_URL?pint=<version>` (the PINT AE release whose artefacts to run, `asp::pint::VERSIONS`; a service
//! that ignores it runs its own), answer `200` with `{"errors":[{"rule":"…","severity":"fatal","message":"…"}]}`
//! (empty when valid; one with the severity `warning` refuses nothing). A document of another specification goes to
//! `VALIDATOR_URL?customization=<CustomizationID>`, and the answer names it (`"customization"`): a service that did not
//! run its artefacts gives no verdict.

use serde::Deserialize;

use crate::AppState;
use crate::ubl::{Found, Violation, fatal};

#[derive(Deserialize)]
struct Item {
    rule: String,
    #[serde(default)]
    severity: String,
    message: String,
}

#[derive(Deserialize)]
struct Answer {
    errors: Vec<Item>,
}

/// What the answer under another specification than PINT AE holds besides.
#[derive(Deserialize)]
struct Named {
    customization: String,
}

/// Largest answer read from the validation service.
const MAX_ANSWER: usize = 4 * 1024 * 1024;

/// The service's verdict for the current PINT AE version (see [`official_for`]).
pub async fn official(st: &AppState, url: &str, xml: &str) -> Result<Found, String> {
    official_for(st, url, xml, crate::pint::CURRENT).await
}

/// The service's verdict under PINT AE `version`, or why there is none (transport, status, answer): the caller
/// retries, never rejects.
pub async fn official_for(st: &AppState, url: &str, xml: &str, version: &str) -> Result<Found, String> {
    ask(&st.local_http, url, xml, ("pint", version)).await
}

/// The service's verdict under another specification than PINT AE, named by its CustomizationID.
pub async fn official_customization(st: &AppState, url: &str, xml: &str, id: &str) -> Result<Found, String> {
    ask(&st.local_http, url, xml, ("customization", id)).await
}

async fn ask(http: &reqwest::Client, url: &str, xml: &str, (kind, rules): (&str, &str)) -> Result<Found, String> {
    let mut target = reqwest::Url::parse(url).map_err(|_| "VALIDATOR_URL is not a URL".to_string())?;
    target.query_pairs_mut().append_pair(kind, rules);
    let res = http
        .post(target)
        .header("Content-Type", "application/xml")
        .body(xml.to_string())
        .send()
        .await
        .map_err(crate::net::why)?;
    let other = kind == "customization";
    // A 202 of a service that is not done yet is no verdict.
    if !res.status().is_success() || other && res.status() != reqwest::StatusCode::OK {
        return Err(format!("HTTP {}", res.status()));
    }
    let body = crate::net::capped(res, MAX_ANSWER).await?;
    let a: Answer = serde_json::from_slice(&body).map_err(|e| format!("unreadable answer: {e}"))?;
    if other && !serde_json::from_slice::<Named>(&body).is_ok_and(|n| n.customization == rules) {
        return Err(format!("the answer does not say it checked {rules}"));
    }
    let mut found = Found::default();
    for i in a.errors {
        let v = Violation { message: i.message, ..fatal(&i.rule, "") };
        match i.severity.to_ascii_lowercase().as_str() {
            "warning" | "warn" => found.warnings.push(Violation { severity: "warning", ..v }),
            "information" | "info" => {}
            // Our own rules do not back these up: an unknown severity refuses.
            _ if other || matches!(i.severity.as_str(), "" | "fatal" | "error") => found.errors.push(v),
            _ => {}
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use axum::extract::RawQuery;

    /// The service is told which release to validate against, and answers in the documented shape.
    #[tokio::test]
    async fn the_version_goes_to_the_validation_service() {
        let app = axum::Router::new().route(
            "/validate",
            axum::routing::post(|RawQuery(q): RawQuery| async move {
                let rule = if q.as_deref() == Some("pint=1.0.4") { "ibr-185-ae" } else { "unexpected" };
                format!(
                    r#"{{"errors":[{{"rule":"{rule}","severity":"fatal","message":"m"}},{{"rule":"w","severity":"warning","message":"m"}}]}}"#
                )
            }),
        );
        let app = app.route("/unnamed", axum::routing::post(|| async { r#"[[], "urn:x"]"# }));
        let app = app.route(
            "/severities",
            axum::routing::post(|| async {
                let all = ["fatal", "error", "", "FATAL", "new", "warning", "WARN", "info", "information"];
                let errors = all.map(|s| serde_json::json!({ "rule": s, "severity": s, "message": "m" }));
                axum::Json(serde_json::json!({ "customization": "urn:x", "errors": errors }))
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/validate", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let rules = |found: &[super::Violation]| found.iter().map(|v| (v.rule.clone(), v.severity)).collect::<Vec<_>>();
        let found = super::ask(&reqwest::Client::new(), &url, "<Invoice/>", ("pint", "1.0.4")).await.unwrap();
        assert_eq!(rules(&found.errors), [("ibr-185-ae".to_string(), "fatal")]);
        assert_eq!(rules(&found.warnings), [("w".to_string(), "warning")]);
        assert!(
            super::ask(&reqwest::Client::new(), &format!("{url}x"), "<Invoice/>", ("pint", "1.0.5")).await.is_err()
        );
        // It answered without naming the specification: its rules may be another one's.
        let other = super::ask(&reqwest::Client::new(), &url, "<Invoice/>", ("customization", "urn:x")).await;
        assert!(other.unwrap_err().contains("urn:x"));
        let unnamed = url.replace("/validate", "/unnamed");
        assert!(super::ask(&reqwest::Client::new(), &unnamed, "<Invoice/>", ("customization", "urn:x")).await.is_err());
        // Without rules of our own behind it, only a severity known to be harmless lets a document pass.
        let severities = url.replace("/validate", "/severities");
        for (asked, refuse) in [
            (("pint", "1.0.4"), &["fatal", "error", ""][..]),
            (("customization", "urn:x"), &["fatal", "error", "", "FATAL", "new"]),
        ] {
            let found = super::ask(&reqwest::Client::new(), &severities, "<Invoice/>", asked).await.unwrap();
            assert_eq!(found.errors.iter().map(|v| v.rule.as_str()).collect::<Vec<_>>(), refuse, "{asked:?}");
            assert_eq!(found.warnings.iter().map(|v| v.rule.as_str()).collect::<Vec<_>>(), ["warning", "WARN"]);
        }
    }
}

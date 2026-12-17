//! Optional second validation stage: the official OpenPeppol artefacts (UBL XSD + PINT AE Schematron) run by a
//! validation service at `VALIDATOR_URL` (docs/ARCHITECTURE.md, "Validation"). Contract: `POST` the XML to
//! `VALIDATOR_URL?pint=<version>` (the PINT AE release whose artefacts to run, `asp::pint::VERSIONS`; a service
//! that ignores it runs its own), answer `200` with `{"errors":[{"rule":"…","severity":"fatal","message":"…"}]}`
//! (empty when valid).

use serde::Deserialize;

use crate::AppState;
use crate::ubl::Violation;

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

/// Largest answer read from the validation service.
const MAX_ANSWER: usize = 4 * 1024 * 1024;

/// The service's verdict for the current PINT AE version (see [`official_for`]).
pub async fn official(st: &AppState, url: &str, xml: &str) -> Result<Vec<Violation>, String> {
    official_for(st, url, xml, crate::pint::CURRENT).await
}

/// The service's verdict under PINT AE `version`, or why there is none (transport, status, answer): the caller
/// retries, never rejects.
pub async fn official_for(st: &AppState, url: &str, xml: &str, version: &str) -> Result<Vec<Violation>, String> {
    ask(&st.local_http, url, xml, version).await
}

async fn ask(http: &reqwest::Client, url: &str, xml: &str, version: &str) -> Result<Vec<Violation>, String> {
    let mut target = reqwest::Url::parse(url).map_err(|_| "VALIDATOR_URL is not a URL".to_string())?;
    target.query_pairs_mut().append_pair("pint", version);
    let res = http
        .post(target)
        .header("Content-Type", "application/xml")
        .body(xml.to_string())
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status()));
    }
    let body = crate::net::capped(res, MAX_ANSWER).await?;
    let a: Answer = serde_json::from_slice(&body).map_err(|e| format!("unreadable answer: {e}"))?;
    Ok(a.errors
        .into_iter()
        .filter(|i| i.severity.is_empty() || i.severity == "fatal" || i.severity == "error")
        .map(|i| Violation { rule: i.rule, severity: "fatal", message: i.message })
        .collect())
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
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/validate", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let found = super::ask(&reqwest::Client::new(), &url, "<Invoice/>", "1.0.4").await.unwrap();
        assert_eq!(found.iter().map(|v| v.rule.as_str()).collect::<Vec<_>>(), ["ibr-185-ae"], "warnings dropped");
        assert!(super::ask(&reqwest::Client::new(), &format!("{url}x"), "<Invoice/>", "1.0.5").await.is_err());
    }
}

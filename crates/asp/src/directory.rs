//! The Peppol Directory (specification 1.1.1, chapter 6): its indexer is told that one of our participants has a business
//! card to read (`ap::business_card`), a new or a changed one, or has none any more. The identifier is all that goes there,
//! and the indexer works through what it is told in its own time.
//!
//! Its servers (directory.peppol.eu and test-directory.peppol.eu, seen on 2026-12-27) speak TLS 1.2 and ask for our
//! certificate only once they have read the path of the request, by renegotiation. rustls does not renegotiate, so this one
//! call goes through s2n-tls.

use peppol::sbdh::Id;
use peppol::smp;
use s2n_tls::config::Config;
use s2n_tls::enums::ClientAuthType;
use s2n_tls::error::Error;
use s2n_tls::renegotiate::RenegotiateResponse;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::{Position, Url};

use crate::{AppState, net};

/// The head of an answer is a few hundred bytes.
const MAX_HEAD: usize = 64 * 1024;

/// Tells the indexer about a participant; `listed`: it has a card to read. Nobody is told without the SML, where the indexer
/// looks for our SMP.
pub async fn tell(st: &AppState, participant: &Id, listed: bool) -> Result<(), String> {
    if net::in_sandbox() {
        return Err(crate::sandbox::REFUSED.into());
    }
    let (Some(indexer), Some(_)) = (&st.cfg.directory_api_url, &st.cfg.sml_smp_id) else {
        tracing::info!(participant = %participant.value, listed, "the Peppol Directory is not told: it or the SML is off");
        return Ok(());
    };
    let (Some(cert), Some(key)) = (&st.cfg.smp_cert_pem, &st.cfg.smp_key_pem) else {
        return Err("SMP_CERT_PATH and SMP_KEY_PATH are required".into());
    };
    let (method, path, body) = match listed {
        true => ("PUT", String::new(), participant.uri()),
        false => ("DELETE", smp::encode(participant), String::new()),
    };
    let url = Url::parse(&format!("{indexer}/{path}")).map_err(|e| format!("DIRECTORY_API_URL: {e}"))?;
    let request = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: Fiscenvo-ASP\r\nContent-Type: text/plain; charset=UTF-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        url.path(),
        &url[Position::BeforeHost..Position::AfterPort],
        body.len()
    );
    let tls = tls(cert, key, st.cfg.sml_test_ca_pem.as_deref()).map_err(|e| format!("our SMP certificate: {e}"))?;
    let answer = tokio::time::timeout(st.cfg.http_timeout, call(&url, tls, &request));
    let (status, said) = answer.await.map_err(|_| "no answer in time")??;
    // The specification has no other success; a page of something in front of the indexer is none.
    if status == "204" { Ok(()) } else { Err(format!("answered {status}: {said}")) }
}

/// Our certificate is the SMP's, as at the SML; trusted is what the system trusts, and SML_TEST_CA_PATH.
fn tls(cert: &str, key: &str, test_ca: Option<&str>) -> Result<Config, Error> {
    let mut tls = Config::builder();
    tls.set_security_policy(&s2n_tls::security::DEFAULT_TLS13)?;
    tls.load_pem(cert.as_bytes(), key.as_bytes())?;
    tls.set_client_auth_type(ClientAuthType::Optional)?;
    tls.set_renegotiate_callback(RenegotiateResponse::Schedule)?;
    // It would pause for up to 30 s after an error, against who times how a secret is decrypted: none is sent here.
    tls.set_max_blinding_delay(0)?;
    // (Where the library looks by itself, most systems have nothing.)
    if let Some(roots) = openssl_probe::probe().cert_file {
        tls.trust_location(Some(&roots), None)?;
    }
    if let Some(ca) = test_ca {
        tls.trust_pem(ca.as_bytes())?;
    }
    tls.build()
}

/// One request on a connection of its own (they are rare), written whole before the answer is read, as a renegotiation needs
/// it: the answer's status, and what came with its head.
async fn call(url: &Url, tls: Config, request: &str) -> Result<(String, String), String> {
    let host = url.host_str().unwrap_or_default();
    let tcp = tokio::net::TcpStream::connect((host, url.port_or_known_default().unwrap_or(443))).await;
    let tcp = tcp.map_err(|e| format!("no connection: {e}"))?;
    let connected = s2n_tls_tokio::TlsConnector::new(tls).connect(host, tcp).await;
    let mut server = connected.map_err(|e| format!("TLS: {e}"))?;
    server.write_all(request.as_bytes()).await.map_err(|e| e.to_string())?;
    server.flush().await.map_err(|e| e.to_string())?;
    let mut answer = Vec::with_capacity(4096);
    loop {
        let read = server.read_buf(&mut answer).await;
        if let Some((head, said)) = String::from_utf8_lossy(&answer).split_once("\r\n\r\n") {
            let status = head.split_whitespace().nth(1).unwrap_or_default().to_string();
            return Ok((status, said.chars().filter(|c| !c.is_control()).take(300).collect()));
        }
        return Err(match (read, server.as_ref().alert()) {
            (Ok(1..), _) if answer.len() < MAX_HEAD => continue,
            // About our certificate, mostly: UnknownCA, CertificateRevoked.
            (_, Some(alert)) => format!("TLS alert {:?}", rustls::AlertDescription::from(alert)),
            (Err(e), None) => e.to_string(),
            (Ok(_), None) => "no HTTP answer".into(),
        });
    }
}

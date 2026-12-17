//! What clients and partners send the API besides documents: the Authorization header (every key kind; a key
//! parses as one kind at most), JSON bodies (participants, webhooks, the partner API's), query strings, webhook
//! URLs, identifiers, and the webhook signature header a receiver checks. Never panics; a URL that passes the
//! check is public http(s) without credentials.
#![no_main]
use fiscenvo_asp::{api, crypto, net, partner, ubl, webhooks};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = serde_json::from_slice::<api::NewParticipant>(data);
    let _ = serde_json::from_slice::<api::Webhook>(data);
    let _ = serde_json::from_slice::<partner::NewClient>(data);
    let _ = serde_json::from_slice::<partner::ClientUpdate>(data);
    let _ = serde_json::from_slice::<partner::NewKey>(data);
    let _ = serde_json::from_slice::<partner::Rotation>(data);
    let _ = serde_json::from_slice::<partner::PartnerParticipant>(data);
    let _ = serde_json::from_slice::<partner::PartnerWebhook>(data);
    let Ok(text) = std::str::from_utf8(data) else { return };
    let _ = crypto::parse_api_key(&[7u8; 32], text);
    // A key parses as at most one kind.
    let kinds = ["fasp_", "fasp_test_", "fasp_partner_"].map(|p| crypto::parse_key(&[7u8; 32], p, text).is_some());
    assert!(kinds.iter().filter(|k| **k).count() <= 1, "{text}");
    let _ = fiscenvo_asp::sandbox::lookup(text);
    let _ = crypto::verify_webhook(b"secret", text, b"{}", 1_800_000_000, 300);
    let _ = ubl::valid_uae_participant(text);
    let _ = peppol::sbdh::Id::parse(text);
    if let Ok(u) = webhooks::check_url(text, false) {
        let parsed = url::Url::parse(&u).expect("the stored URL parses");
        assert_eq!(parsed.scheme(), "https", "{u}");
        assert!(parsed.username().is_empty() && parsed.password().is_none(), "no credentials in {u}");
    }
    if let Ok(u) = net::check_target(text, false) {
        assert!(matches!(u.scheme(), "http" | "https"));
        if let Some(url::Host::Ipv4(ip)) = u.host() {
            assert!(net::is_public(ip.into()), "{u}");
        }
    }
    let _ = fiscenvo_asp::sml::answer_fault(text);
    let _ = fiscenvo_asp::pint::parse_versions(text);
});

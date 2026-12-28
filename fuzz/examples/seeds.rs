//! Writes the seed corpus (fuzz/corpus/<target>/): fixtures, the real-world catalogue's variants
//! (docs/REAL-WORLD-ERRORS.md) and generated AS4, MLS, SMP and OCSP messages. `cargo run --release --example seeds`.

use std::path::Path;

use peppol::as4::{self, EbmsError};
use peppol::mls::{Code, Issue, Mls};
use peppol::sbdh::Id;

fn put(target: &str, name: &str, data: &[u8]) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus").join(target);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), data).unwrap();
}

fn with_ct(ct: &str, body: &[u8]) -> Vec<u8> {
    [ct.as_bytes(), b"\n", body].concat()
}

fn main() {
    let f = fiscenvo_asp_fuzz::fixture();
    let fx = |n: &str| {
        std::fs::read_to_string(format!("{}/../crates/asp/tests/fixtures/{n}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    };
    let invoice = fx("invoice.xml");
    // UBL: the fixtures and the catalogue's ERP export variants.
    let mut ubl = vec![
        ("invoice", invoice.clone()),
        ("credit-note", fx("credit-note.xml")),
        ("invoice-usd", fx("invoice-usd.xml")),
        ("invoice-1.0.4", fx("invoice-1.0.4.xml")),
        ("rw01-bom", format!("\u{feff}{invoice}")),
        ("rw03-latin1", invoice.replace("UTF-8", "ISO-8859-1")),
        ("rw05-crlf", invoice.replace('\n', "\r\n")),
        ("rw06-prefixes", invoice.replace("<Invoice xmlns=", "<ns0:Invoice xmlns:ns0=").replace("</Invoice>", "</ns0:Invoice>")),
        ("rw07-no-namespace", invoice.replace(" xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:Invoice-2\"", "")),
        ("rw12-decimal-comma", invoice.replace(">1050.00<", ">1050,00<")),
        ("rw14-currency", invoice.replace("<cbc:DocumentCurrencyCode>AED", "<cbc:DocumentCurrencyCode>USD")),
        (
            "attachment",
            invoice.replace(
                "<cac:AccountingSupplierParty>",
                "<cac:AdditionalDocumentReference><cbc:ID>a</cbc:ID><cac:Attachment><cbc:EmbeddedDocumentBinaryObject mimeCode=\"application/pdf\" filename=\"a.pdf\">JVBERi0x\nLjcK</cbc:EmbeddedDocumentBinaryObject></cac:Attachment></cac:AdditionalDocumentReference><cac:AccountingSupplierParty>",
            ),
        ),
    ];
    let h = fiscenvo_asp_fuzz::header("0235:1001234567", "0235:1007654321");
    let sbd = peppol::sbdh::wrap(&h, &invoice);
    ubl.push(("sbd", sbd.clone()));
    for (n, x) in &ubl {
        put("ubl", n, x.as_bytes());
        put("xml", n, x.as_bytes());
    }
    put("sbdh", "invoice", sbd.as_bytes());
    // JSON documents: the guide's examples and the every-field catalogues (refused as a whole, so the fuzzer starts
    // from both sides of the checks).
    let pint_ae = ["standard-invoice", "credit-note", "foreign-currency"];
    let bis = ["bis-billing-3", "bis-credit-note", "bis-self-billing", "bis-intra-community"];
    for n in pint_ae.into_iter().chain(bis).chain(["xrechnung", "nlcius"]) {
        let j = std::fs::read(format!("{}/../crates/asp/tests/json/{n}.json", env!("CARGO_MANIFEST_DIR"))).unwrap();
        put("json_document", n, &j);
    }
    put("json_document", "fields", fiscenvo_asp::json_doc::FIELDS.as_bytes());
    put("json_document", "fields.en16931", fiscenvo_asp::json_doc::FIELDS_EN16931.as_bytes());
    // AS4: the real message, its receipt, errors.
    let (ct, body) = &f.message;
    put("as4_receive", "message", &with_ct(ct, body));
    put("mime", "message", &with_ct(ct, body));
    put("mime", "foreign", b"Multipart/Related; boundary=uuid:1; type=\"application/soap+xml\"\npreamble\r\n--uuid:1\r\nContent-Type: application/soap+xml\r\n\r\n<e/>\r\n--uuid:1\r\ncontent-id: <p1>\r\nContent-Transfer-Encoding: base64\r\n\r\naGk=\r\n--uuid:1--\r\n");
    put("as4_receive", "receipt", &with_ct(as4::SOAP_CT, f.receipt.as_bytes()));
    let err = as4::build_error(&f.receiver, Some(&f.sent.message_id), &EbmsError::not_serviced(), "r.test");
    put("as4_receive", "error", &with_ct(as4::SOAP_CT, err.as_bytes()));
    put("xml", "receipt", f.receipt.as_bytes());
    put("as4_mutate", "none", b"");
    put("as4_mutate", "one", &[10, 200, 0, b'x']);
    put("as4_response", "receipt", &[[0u8].as_slice(), f.receipt.as_bytes()].concat());
    put("as4_response", "edited", &[1u8]);
    put("as4_response", "signed-error", &[[0u8].as_slice(), err.as_bytes()].concat());
    let unsigned = as4::build_unsigned_error(Some(&f.sent.message_id), &EbmsError::decrypt(), "r.test");
    put("as4_response", "unsigned-error", &[[0u8].as_slice(), unsigned.as_bytes()].concat());
    // MLS.
    for (n, code, issues) in [
        ("ap", Code::Accepted, vec![]),
        (
            "re",
            Code::Rejected,
            vec![Issue { location: "NA".into(), description: "[ibr-001] x".into(), reason: "BV".into() }],
        ),
    ] {
        let m = Mls {
            id: "m-1".into(),
            sender_spid: "000001".into(),
            receiver_spid: "000002".into(),
            code,
            description: None,
            reference: "ref-1".into(),
            issues,
            issue_date: "2026-12-16".into(),
            issue_time: "10:00:00Z".into(),
        };
        put("mls", n, peppol::mls::build(&m).as_bytes());
        put("xml", &format!("mls-{n}"), peppol::mls::build(&m).as_bytes());
    }
    // SMP.
    let p = Id::participant("0235:1007654321");
    let d = h.document_type.clone();
    put("smp", "group", peppol::smp::service_group_xml("https://smp.test", &p, std::slice::from_ref(&d)).as_bytes());
    let signed = peppol::smp::signed_metadata_xml(
        &f.receiver,
        &p,
        &d,
        std::slice::from_ref(&h.process),
        "https://ap.test/as4",
        "https://ap.test/as4",
        &f.receiver.cert,
    );
    put("smp", "signed", signed.as_bytes());
    let redirect = format!(
        "<ServiceMetadata xmlns=\"{}\"><Redirect href=\"https://other.test/x\"><CertificateUID>CN=x</CertificateUID></Redirect></ServiceMetadata>",
        peppol::smp::SMP_NS
    );
    put("smp", "redirect", peppol::smp::sign(&f.receiver, &redirect).as_bytes());
    put("smp", "naptr", b"!^.*$!https://smp.test/!");
    put("xml", "smp-signed", signed.as_bytes());
    // Certificates and OCSP.
    put("cert", "der", &f.receiver.cert.der);
    put("cert", "base64", f.receiver.cert.base64().as_bytes());
    // Found by fuzzing: PEM armour whose END marker starts inside the BEGIN marker.
    put("cert", "end-inside-begin", b"-----BEGIN CERTIFICATE-----END CERTIFICATE-----");
    put("ocsp", "edited", &[1u8]);
    // API inputs.
    for (n, x) in [
        ("participant", "{\"identifier\":\"0235:1001234567\",\"name\":\"Falcon\",\"country\":\"AE\"}"),
        ("webhook", "{\"url\":\"https://erp.example.com/hooks\"}"),
        ("key", "fasp_0123456789ab_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"),
        ("signature", "t=1800000000,v1=00ff"),
        ("url-private", "https://169.254.169.254/latest/meta-data"),
        ("url-v6", "https://[64:ff9b::a9fe:a9fe]/"),
        ("participant-id", "iso6523-actorid-upis::0235:1007654321"),
        ("versions", "1.0.5,1.0.4"),
    ] {
        put("api_inputs", n, x.as_bytes());
    }
    println!("seeds written to fuzz/corpus/");
}

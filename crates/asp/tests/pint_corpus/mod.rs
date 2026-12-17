//! Only our fixtures and generated UBL are used here. Every edit starts from a known document.
use super::Corpus;
use peppol::xml::Document;

const INVOICE: &str = include_str!("../fixtures/invoice-1.0.4.xml");
const CREDIT: &str = include_str!("../fixtures/credit-note-legacy-only-1.0.4.xml");
const USD: &str = include_str!("../fixtures/invoice-usd.xml");
const FULL_INVOICE: &str = include_str!("full-invoice.xml");
const FULL_CREDIT: &str = include_str!("full-credit-note.xml");

struct Group<'a> {
    cases: &'a mut Corpus,
    prefix: String,
    credit: bool,
    self_billed: bool,
}

impl Group<'_> {
    fn add(&mut self, label: &str, xml: String) {
        let id = format!("{}/{label}", self.prefix);
        assert!(self.cases.insert(id.clone(), xml).is_none(), "{id}");
    }

    fn profile(&self, xml: &str) -> String {
        if self.self_billed {
            xml.replace(":billing", ":selfbilling")
                .replace("TypeCode>380", "TypeCode>389")
                .replace("TypeCode>381", "TypeCode>261")
        } else {
            xml.to_owned()
        }
    }

    fn sweep(&mut self, base: &str, tag: &str) {
        let doc = Document::parse(base).unwrap();
        for n in 0..doc.nodes.len() {
            let Some(el) = doc.element(n) else { continue };
            if n == doc.root {
                continue;
            }
            let name = &el.local;
            let (start, end) = el.span;
            let raw = doc.raw(n);
            let edit = |s: &str| format!("{}{}{}", &base[..start], s, &base[end..]);
            let id = format!("{tag}-{n}-{name}");
            // The legacy S subtotal expression aborts on a missing taxable amount.
            // Use a zero-rated subtotal for this deletion so both engines produce SVRL.
            let removed = edit("");
            self.add(&format!("{id}-drop"), if name == "TaxableAmount" { category(&removed, "Z") } else { removed });
            // Repeating RegistrationName via PartyLegalEntity can abort the legacy stylesheet.
            if name != "PartyLegalEntity" {
                self.add(&format!("{id}-twice"), edit(&raw.repeat(2)));
            }
            // Order: swapped with the next sibling of another name.
            let siblings: Vec<_> = doc.children(doc.parent(n).unwrap()).collect();
            let at = siblings.iter().position(|&s| s == n).unwrap();
            if let Some(&next) = siblings.get(at + 1)
                && doc.el(next).local != *name
            {
                let (from, to) = doc.el(next).span;
                self.add(
                    &format!("{id}-swap"),
                    format!("{}{}{}{raw}{}", &base[..start], doc.raw(next), &base[end..from], &base[to..]),
                );
            }
            if doc.children(n).next().is_some() {
                // Element-only content: an element the schema does not know, and text.
                let close = raw.rfind("</").unwrap();
                let inside = |s: &str| edit(&format!("{}{s}{}", &raw[..close], &raw[close..]));
                self.add(&format!("{id}-alien"), inside("<cbc:Alien>1</cbc:Alien>"));
                self.add(&format!("{id}-text"), inside("x"));
                continue;
            }
            let inner = &raw[raw.find('>').unwrap() + 1..raw.rfind('<').unwrap()];
            let value =
                |v: &str| edit(&format!("{}{}{}", &raw[..=raw.find('>').unwrap()], v, &raw[raw.rfind('<').unwrap()..]));
            self.add(&format!("{id}-empty"), value(""));
            self.add(&format!("{id}-bad"), value("!"));
            // White space around a value: XML white space (trimmed by normalize-space and the schema's facets
            // only), and a no-break space (trimmed by neither).
            for (i, padded) in
                [format!(" {inner} "), format!("\n\t{inner}\n"), format!("{inner}&#xA0;"), "&#xA0;".to_string()]
                    .iter()
                    .enumerate()
            {
                self.add(&format!("{id}-ws{i}"), value(padded));
            }
            if (name.ends_with("Code") || name.ends_with("ID")) && inner.to_lowercase() != inner {
                self.add(&format!("{id}-lower"), value(&inner.to_lowercase()));
            }
            // The lexical forms of the leaf's schema type at their edges.
            let probes: &[&str] = if name.ends_with("Date") {
                &["+2026-12-15", "-2026-12-15", "0000-12-15", "2026-12-15Z", "2026-12-15+14:00", "2026-12-15+14:30"]
            } else if name.ends_with("Time") {
                &["25:00:00", "24:00:00", "23:59:60", "10:30", "10:30:00.5Z", "not-a-time"]
            } else if name.ends_with("Indicator") {
                &["TRUE", "0", "1"]
            } else if name.ends_with("BinaryObject") {
                &["YQ=", "YR==", "YQ = =", "Y\nQ==", "YWJj"]
            } else {
                &[]
            };
            for (i, probe) in probes.iter().enumerate() {
                self.add(&format!("{id}-lexical{i}"), value(probe));
            }
            self.add(&format!("{id}-alien-attr"), edit(&raw.replacen('>', " alien=\"1\">", 1)));
            if name.ends_with("Amount")
                || name.ends_with("Quantity")
                || matches!(name.as_str(), "Percent" | "CalculationRate")
            {
                for (i, s) in ["0", "-1", "1.005", "19.9999999"].iter().enumerate() {
                    if *s != doc.text(n) {
                        self.add(&format!("{id}-num{i}"), value(s));
                    }
                }
            }
            for a in &el.attrs {
                let key = &a.local;
                let attr = format!(" {key}=\"{}\"", a.value);
                for (i, to) in [
                    "".to_owned(),
                    format!(" {key}=\"INVALID\""),
                    format!(" {key}=\"EUR\""),
                    format!(" {key}=\" {} \"", a.value),
                    format!(" {key}=\"{}&#xA0;\"", a.value),
                ]
                .into_iter()
                .enumerate()
                {
                    self.add(&format!("{id}-{key}-{i}"), edit(&raw.replace(&attr, &to)));
                }
            }
        }
    }

    fn combinations(&mut self, base: &str) {
        let line = if self.credit { "CreditNoteLine" } else { "InvoiceLine" };
        let open = format!("<cac:{line}>");
        let close = format!("</cac:{line}>");
        for code in ["Z", "E", "O", "N", "AE"] {
            // An S line for 1000 + 50 VAT, plus a second line for 1000 with no VAT due.
            let other = category(base, code);
            let subtotal = other.split_once("<cac:TaxSubtotal>").unwrap().1.split_once("</cac:TaxSubtotal>").unwrap().0;
            let row =
                other.split_once(&open).unwrap().1.split_once(&close).unwrap().0.replacen("<cbc:ID>1", "<cbc:ID>2", 1);
            let (header, tail) = base.split_once(&open).unwrap();
            let header = header
                .replace(">1050.00<", ">2050.00<")
                .replace(">1000.00</cbc:LineExtensionAmount>", ">2000.00</cbc:LineExtensionAmount>")
                .replace(">1000.00</cbc:TaxExclusiveAmount>", ">2000.00</cbc:TaxExclusiveAmount>")
                .replace(
                    "</cac:TaxSubtotal>",
                    &format!("</cac:TaxSubtotal><cac:TaxSubtotal>{subtotal}</cac:TaxSubtotal>"),
                );
            let mixed = format!("{header}{open}{}", tail.replace(&close, &format!("{close}{open}{row}{close}")));
            self.add(&format!("mixed-{code}"), mixed.clone());
            self.add(&format!("mixed-{code}-wrong"), mixed.replace(">2050.00<", ">2049.99<"));
        }
        // Exercise both signs independently, so accidentally interchanging them cannot cancel out.
        for doc in [true, false] {
            for charge in [true, false] {
                let both = adjustment("S", "5", true, doc);
                let split = both.find("</cac:AllowanceCharge>").unwrap() + "</cac:AllowanceCharge>".len();
                let single = if charge { &both[split..] } else { &both[..split] };
                let (base_net, tax, inclusive) =
                    if charge { ("1010", "50.50", "1060.50") } else { ("990", "49.50", "1039.50") };
                let mut adjusted = base
                    .replace(">50.00<", &format!(">{tax}<"))
                    .replace(">1050.00<", &format!(">{inclusive}<"))
                    .replace(">1000.00<", &format!(">{base_net}<"));
                if doc {
                    let total = if charge { "ChargeTotalAmount" } else { "AllowanceTotalAmount" };
                    adjusted = adjusted
                        .replacen("<cac:TaxTotal>", &format!("{single}<cac:TaxTotal>"), 1)
                        .replace(
                            &format!(">{base_net}</cbc:LineExtensionAmount>"),
                            ">1000.00</cbc:LineExtensionAmount>",
                        )
                        .replace(
                            "<cbc:PayableAmount",
                            &format!(r#"<cbc:{total} currencyID="AED">10</cbc:{total}><cbc:PayableAmount"#),
                        );
                    let (header, _) = adjusted.split_once(&open).unwrap();
                    let (_, original) = base.split_once(&open).unwrap();
                    adjusted = format!("{header}{open}{original}");
                } else {
                    adjusted = adjusted.replace("<cac:Item>", &format!("{single}<cac:Item>"));
                }
                let id = format!("single-doc-{doc}-charge-{charge}");
                self.add(&id, adjusted.clone());
                self.add(&format!("{id}-wrong"), adjusted.replace(">10</cbc:Amount>", ">10.03</cbc:Amount>"));
            }
        }
        self.add(
            "header-order",
            base.replace("<cbc:IssueDate>2026-12-15</cbc:IssueDate>", "").replacen(
                "<cbc:UUID>",
                "<cbc:IssueDate>2026-12-15</cbc:IssueDate><cbc:UUID>",
                1,
            ),
        );
        for (i, t) in ["24:00:00", "24:00:01", "12:00:00+15:01", "10:59:60Z", "00:00:00.123456789123Z", "02:03:04"]
            .iter()
            .enumerate()
        {
            self.add(&format!("time-{i}"), base.replace("10:30:00+04:00", t));
        }
        for (i, x) in ["0", "-1", "1.005", "0.005", "9.9999"].iter().enumerate() {
            self.add(
                &format!("prepaid-{i}"),
                base.replace(
                    "<cbc:PayableAmount",
                    &format!(r#"<cbc:PrepaidAmount currencyID="AED">{x}</cbc:PrepaidAmount><cbc:PayableAmount"#),
                ),
            );
        }
        self.add(
            "tax-included",
            base.replace(
                "<cac:TaxSubtotal>",
                "<cbc:TaxIncludedIndicator>true</cbc:TaxIncludedIndicator><cac:TaxSubtotal>",
            )
            .replace(">1000.00</cbc:TaxExclusiveAmount>", ">1050</cbc:TaxExclusiveAmount>"),
        );
    }

    fn variants(&mut self, base: &str) {
        for code in ["S", "Z", "E", "O", "AE", "N", "X"] {
            let xml = category(base, code);
            self.add(&format!("vat-{code}"), xml.clone());
            self.add(
                &format!("vat-{code}-rate"),
                xml.replace(
                    &format!("<cbc:ID>{code}</cbc:ID>"),
                    &format!("<cbc:ID>{code}</cbc:ID><cbc:Percent>7</cbc:Percent>"),
                )
                .replace("</cbc:Percent><cbc:Percent>5", "")
                .replace("</cbc:Percent><cbc:Percent>0", ""),
            );
            self.add(
                &format!("vat-{code}-mismatch"),
                base.replacen("<cbc:ID>S</cbc:ID>", &format!("<cbc:ID>{code}</cbc:ID>"), 1),
            );
            self.add(
                &format!("vat-{code}-no-rate"),
                xml.replace("<cbc:Percent>5</cbc:Percent>", "").replace("<cbc:Percent>0</cbc:Percent>", ""),
            );
            self.add(
                &format!("vat-{code}-base"),
                xml.replace(">1000.00</cbc:TaxableAmount>", ">900</cbc:TaxableAmount>"),
            );
            self.add(&format!("vat-{code}-tax"), xml.replace("</cbc:TaxAmount>", "1</cbc:TaxAmount>"));
            // Category codes as written: the breakdown's and the line's.
            self.add(
                &format!("vat-{code}-padded"),
                xml.replacen(&format!("<cbc:ID>{code}</cbc:ID>"), &format!("<cbc:ID> {code} </cbc:ID>"), 1),
            );
            self.add(
                &format!("vat-{code}-padded-margin"),
                xml.replace("00000000</cbc:ProfileExecutionID>", "00100000</cbc:ProfileExecutionID>")
                    .replace(&format!("<cbc:ID>{code}</cbc:ID>"), &format!("<cbc:ID> {code} </cbc:ID>")),
            );
            self.add(
                &format!("vat-{code}-line"),
                base.replace(
                    "<cac:ClassifiedTaxCategory><cbc:ID>S",
                    &format!("<cac:ClassifiedTaxCategory><cbc:ID>{code}"),
                ),
            );
            for level in ["line", "doc"] {
                for (i, (rate, details)) in [("5", true), ("0", true), ("", false), ("0", false)].iter().enumerate() {
                    let ac = adjustment(code, rate, *details, level == "doc");
                    let at = if level == "line" { "<cac:Item>" } else { "<cac:TaxTotal>" };
                    let mut with = xml.replacen(at, &format!("{ac}{at}"), 1);
                    if level == "doc" {
                        with = with.replace("<cbc:PayableAmount",r#"<cbc:AllowanceTotalAmount currencyID="AED">10</cbc:AllowanceTotalAmount><cbc:ChargeTotalAmount currencyID="AED">10</cbc:ChargeTotalAmount><cbc:PayableAmount"#);
                    }
                    self.add(&format!("vat-{code}-{level}-{i}"), with);
                }
            }
        }
        for (i,(from,to)) in [
            ("00000000</cbc:ProfileExecutionID>","11111111</cbc:ProfileExecutionID>"),
            ("00000000</cbc:ProfileExecutionID>","00000100</cbc:ProfileExecutionID>"),
            ("00000000</cbc:ProfileExecutionID>","01000000</cbc:ProfileExecutionID>"),
            ("@ae-1","@ae-1*"),("@ae-1","@ae-1:extension"),(":bis:",":other:"),(":bis:billing",":bis:selfbilling"),
            ("2026-12-15","2026-02-29"),("2026-12-15","2026-12-15Z"),("2026-12-15","2026-12-15+04:00"),
            ("100123456700003","100123456700001"),("100765432100003","123456789012303"),
            ("1001234567</cbc:EndpointID>","9900000097</cbc:EndpointID>"),
            ("1007654321</cbc:EndpointID>","９000000099</cbc:EndpointID>"),
            ("S</cbc:CommodityCode>","B</cbc:CommodityCode>"),("S</cbc:CommodityCode>","G</cbc:CommodityCode>"),
            ("schemeAgencyID=\"TL\"","schemeAgencyID=\"PAS\""),("schemeAgencyID=\"TL\"","schemeAgencyID=\"EID\""),
            ("<cbc:PaymentMeansCode>30","<cbc:PaymentMeansCode>ZZ"),("false</cbc:ChargeIndicator>","1</cbc:ChargeIndicator>"),
            (">250</cbc:PriceAmount>",">250.005</cbc:PriceAmount>"),(">250</cbc:PriceAmount>",">250.0051</cbc:PriceAmount>"),
            (">1000.00</cbc:TaxableAmount>",">999.98</cbc:TaxableAmount>"),
            ("<cbc:PayableAmount",r#"<cbc:PrepaidAmount currencyID="AED">10</cbc:PrepaidAmount><cbc:PayableRoundingAmount currencyID="AED">10</cbc:PayableRoundingAmount><cbc:PayableAmount"#),
        ].into_iter().enumerate() {
            if base.contains(from){ self.add(&format!("change-{i}"),base.replace(from,to)); }
        }
        for scheme in [
            "0007", "0088", "0192", "0184", "0208", "0201", "0210", "0211", "0151", "9960", "0251", "0249", "0250",
            "9999",
        ] {
            self.add(
                &format!("scheme-{scheme}"),
                base.replace("schemeID=\"0235\"", &format!("schemeID=\"{scheme}\""))
                    .replace("1001234567</cbc:EndpointID>", "IT1</cbc:EndpointID>"),
            );
        }
        for code in ["380", "381", "383", "389", "261", "480", "81", "0"] {
            let name = if self.credit { "CreditNoteTypeCode" } else { "InvoiceTypeCode" };
            let doc = Document::parse(base).unwrap();
            let id = doc.child(doc.root, fiscenvo_asp::ubl::CBC, name).unwrap();
            self.add(&format!("type-{code}"), base.replace(doc.raw(id), &format!("<cbc:{name}>{code}</cbc:{name}>")));
            // Most rules compare the type code as written, ibr-cl-01 after normalize-space.
            let padded = format!("<cbc:{name}> {code} </cbc:{name}>");
            self.add(&format!("type-{code}-padded"), base.replace(doc.raw(id), &padded));
            self.add(&format!("type-{code}-padded-exempt"), category(base, "E").replace(doc.raw(id), &padded));
        }
        for endpoint in ["9900000097", "9900000098", "9900000099", "1000000000", "900", "abc"] {
            let xml = base.replace("1007654321</cbc:EndpointID>", &format!("{endpoint}</cbc:EndpointID>"));
            self.add(&format!("buyer-{endpoint}"), xml.clone());
            self.add(
                &format!("buyer-{endpoint}-untyped"),
                xml.replace("schemeAgencyID=\"TL\" schemeAgencyName=\"Abu Dhabi DED\"", ""),
            );
            self.add(&format!("buyer-{endpoint}-no-tax"), remove_last(&xml, "PartyTaxScheme"));
            self.add(&format!("buyer-{endpoint}-no-legal"), remove_last(&xml, "PartyLegalEntity"));
        }
        let line = if self.credit { "CreditNoteLine" } else { "InvoiceLine" };
        let (_, tail) = base.split_once(&format!("<cac:{line}>")).unwrap();
        let body = tail.split_once(&format!("</cac:{line}>")).unwrap().0;
        let mut seed = 0xace5_2026u32;
        for i in 0..36 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let count = 2 + seed % 8;
            let price = 1 + (seed >> 8) % 10_000;
            let mut xml = base.split_once(&format!("<cac:{line}>")).unwrap().0.to_string();
            let replace_amounts = |s: &str, n: u32| {
                s.replace(">1000.00<", &format!(">{}<", n * 100))
                    .replace(">50.00<", &format!(">{}<", n * 5))
                    .replace(">1050.00<", &format!(">{}<", n * 105))
            };
            xml = replace_amounts(&xml, count * price);
            for j in 1..=count {
                let row = replace_amounts(body, price)
                    .replace(">250<", &format!(">{}<", price * 25))
                    .replace(">1</cbc:ID>", &format!(">{j}</cbc:ID>"));
                xml.push_str(&format!("<cac:{line}>{row}</cac:{line}>"));
            }
            xml.push_str(&format!("</{}>", if self.credit { "CreditNote" } else { "Invoice" }));
            self.add(&format!("lines-{i}"), xml);
        }
    }
}

fn remove_last(xml: &str, local: &str) -> String {
    let a = xml.rfind(&format!("<cac:{local}>")).unwrap();
    let b = xml.rfind(&format!("</cac:{local}>")).unwrap() + local.len() + 7;
    format!("{}{}", &xml[..a], &xml[b..])
}

fn category(base: &str, code: &str) -> String {
    if code == "S" {
        return base.to_owned();
    }
    let rate = match code {
        "E" | "O" => "",
        "Z" => "<cbc:Percent>0</cbc:Percent>",
        _ => "<cbc:Percent>5</cbc:Percent>",
    };
    let reason = if code == "E" { "<cbc:TaxExemptionReasonCode>EX</cbc:TaxExemptionReasonCode>" } else { "" };
    let mut xml = base
        .replace("<cbc:ID>S</cbc:ID><cbc:Percent>5</cbc:Percent>", &format!("<cbc:ID>{code}</cbc:ID>{rate}{reason}"))
        .replace(">50.00<", ">0<")
        .replace(">1050.00<", ">1000.00<");
    if matches!(code, "E" | "O") {
        xml = xml.replace("TypeCode>380", "TypeCode>480").replace("TypeCode>381", "TypeCode>81");
    }
    if code == "E" {
        xml = remove_last(&xml, "TaxTotal");
    }
    if code == "AE" {
        xml=xml.replace("<cac:AdditionalItemIdentification>",r#"<cac:StandardItemIdentification><cbc:ID schemeID="0160">123</cbc:ID></cac:StandardItemIdentification><cac:AdditionalItemIdentification>"#).replace("<cbc:CommodityCode>","<cbc:NatureCode>DL8.48.8.2</cbc:NatureCode><cbc:CommodityCode>");
    }
    xml
}

fn adjustment(code: &str, rate: &str, details: bool, doc: bool) -> String {
    let percent = if rate.is_empty() { String::new() } else { format!("<cbc:Percent>{rate}</cbc:Percent>") };
    let reason =
        if code == "E" && details { "<cbc:TaxExemptionReasonCode>EX</cbc:TaxExemptionReasonCode>" } else { "" };
    let tax = if doc {
        format!(
            "<cac:TaxCategory><cbc:ID>{code}</cbc:ID>{percent}{reason}<cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:TaxCategory>"
        )
    } else {
        String::new()
    };
    [false,true].map(|charge|{
        let why=if details {format!("<cbc:AllowanceChargeReasonCode>{}</cbc:AllowanceChargeReasonCode>",if charge{"FC"}else{"95"})}else{String::new()};
        format!(r#"<cac:AllowanceCharge><cbc:ChargeIndicator>{charge}</cbc:ChargeIndicator>{why}<cbc:MultiplierFactorNumeric>10</cbc:MultiplierFactorNumeric><cbc:Amount currencyID="AED">10</cbc:Amount><cbc:BaseAmount currencyID="AED">100</cbc:BaseAmount>{tax}</cac:AllowanceCharge>"#)
    }).concat()
}

pub fn generate(version: &str) -> Corpus {
    let mut cases = Corpus::new();
    for self_billed in [false, true] {
        for credit in [false, true] {
            let prefix = format!(
                "{}/{}",
                if self_billed { "self" } else { "billing" },
                if credit { "creditnote" } else { "invoice" }
            );
            let mut group = Group { cases: &mut cases, prefix, credit, self_billed };
            let base = group.profile(if credit { CREDIT } else { INVOICE }).replace(
                "<cac:DiscrepancyResponse><cbc:ResponseCode>DL8.61.1.B</cbc:ResponseCode></cac:DiscrepancyResponse>",
                "",
            );
            group.add("base", base.clone());
            group.add(
                "current",
                group.profile(if credit {
                    include_str!("../fixtures/credit-note.xml")
                } else {
                    include_str!("../fixtures/invoice.xml")
                }),
            );
            group.sweep(&base, "fixture");
            // Every optional group the rules read, in every place UBL allows it, each element swept.
            let full = group.profile(if credit { FULL_CREDIT } else { FULL_INVOICE });
            group.add("full", full.clone());
            group.sweep(&full, "full");
            group.variants(&base);
            group.combinations(&base);
            group.optional(&base);
            // The legacy name checks require a singleton and abort instead of emitting SVRL.
            if version != "1.0.4" {
                let names = "<cac:PartyName><cbc:Name>B</cbc:Name></cac:PartyName>".repeat(2);
                group.add(
                    "representative-names",
                    base.replace(
                        "<cac:PaymentMeans>",
                        &format!("<cac:TaxRepresentativeParty>{names}</cac:TaxRepresentativeParty><cac:PaymentMeans>"),
                    ),
                );
                for (i, name) in ["Falcon", "Oasis"].iter().enumerate() {
                    group.add(&format!("double-name-{i}"),base.replace(&format!("<cbc:RegistrationName>{name}"),&format!("<cbc:RegistrationName>Second</cbc:RegistrationName></cac:PartyLegalEntity><cac:PartyLegalEntity><cbc:RegistrationName>{name}")));
                }
            }
            {
                let mut usd = group.profile(USD).replace(
                    "<cac:CommodityClassification>",
                    concat!(
                        r#"<cac:AdditionalItemIdentification><cbc:ID schemeID="SAC">998313</cbc:ID>"#,
                        "</cac:AdditionalItemIdentification><cac:CommodityClassification>"
                    ),
                );
                if credit {
                    let (_, tail) = usd.split_once("<cbc:DocumentCurrencyCode>").unwrap();
                    let (header, refs) = base.split_once("<cbc:DocumentCurrencyCode>").unwrap();
                    let refs = refs
                        .split_once("</cbc:BuyerReference>")
                        .unwrap()
                        .1
                        .split_once("<cac:AccountingSupplierParty>")
                        .unwrap()
                        .0;
                    let tail = tail
                        .replace("InvoiceLine", "CreditNoteLine")
                        .replace("InvoicedQuantity", "CreditedQuantity")
                        .replace("</Invoice>", "</CreditNote>")
                        .replace("</cbc:BuyerReference>", &format!("</cbc:BuyerReference>{refs}"));
                    usd = format!("{header}<cbc:DocumentCurrencyCode>{tail}");
                }
                group.sweep(&usd, "foreign");
                for currency in ["USD", "EUR", "KWD", "JPY", "UYW", "XXX", "XXY", "AED"] {
                    for decimals in 2..=5 {
                        let amount = format!(">1050.{:0decimals$}<", 0);
                        group.add(
                            &format!("fx-{currency}-{decimals}"),
                            usd.replace("USD", currency).replace(">1050.00<", &amount),
                        );
                    }
                }
            }
        }
    }
    let mut unique = std::collections::HashSet::new();
    // Deterministic keys, so the same cases survive on every run.
    let state = std::hash::BuildHasherDefault::<std::hash::DefaultHasher>::default();
    cases.retain(|_, xml| unique.insert(std::hash::BuildHasher::hash_one(&state, xml.as_str())));
    assert!(cases.len() >= 2000);
    cases
}

impl Group<'_> {
    fn optional(&mut self, base: &str) {
        let credit = self.credit;
        let header = "<cac:AccountingSupplierParty>";
        let parties = "<cac:PaymentMeans>";
        let line = "<cac:Item>";
        let item = "<cac:AdditionalItemIdentification>";
        let notes = "<cbc:Note>A</cbc:Note>".repeat(2);
        let names = "<cac:PartyName><cbc:Name>B</cbc:Name></cac:PartyName>".repeat(2);
        let ids = r#"<cac:PartyIdentification><cbc:ID schemeID="bad">AB</cbc:ID></cac:PartyIdentification>"#.repeat(2);
        let companies =
            r#"<cac:PartyLegalEntity><cbc:CompanyID schemeID="bad">AA</cbc:CompanyID></cac:PartyLegalEntity>"#
                .repeat(2);
        let lines = "<cac:AddressLine><cbc:Line>A</cbc:Line></cac:AddressLine>".repeat(2);
        let vat="<cac:PartyTaxScheme><cbc:CompanyID>3</cbc:CompanyID><cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:PartyTaxScheme>".repeat(2);
        let period = "<cac:InvoicePeriod><cbc:StartDate>2026-03-01</cbc:StartDate><cbc:EndDate>2026-02-01</cbc:EndDate></cac:InvoicePeriod>";
        let mut insert = |label: &str, at: &str, fragment: &str| {
            assert!(base.contains(at), "{at}");
            self.add(label, base.replacen(at, &format!("{fragment}{at}"), 1));
        };
        insert("payee", parties, &format!("<cac:PayeeParty>{ids}{names}{companies}</cac:PayeeParty>"));
        insert("payee-empty", parties, "<cac:PayeeParty/>");
        insert(
            "representative",
            parties,
            &format!(
                "<cac:TaxRepresentativeParty><cac:PartyName><cbc:Name>A</cbc:Name></cac:PartyName><cac:PostalAddress>{lines}<cac:Country><cbc:IdentificationCode>AE</cbc:IdentificationCode></cac:Country></cac:PostalAddress>{vat}</cac:TaxRepresentativeParty>"
            ),
        );
        insert("representative-empty", parties, "<cac:TaxRepresentativeParty/>");
        insert(
            "representative-address",
            parties,
            &format!(
                "<cac:TaxRepresentativeParty><cac:PostalAddress>{lines}</cac:PostalAddress></cac:TaxRepresentativeParty>"
            ),
        );
        insert(
            "delivery",
            parties,
            &format!(
                r#"<cac:Delivery><cac:DeliveryLocation><cbc:ID schemeID="bad">A</cbc:ID><cac:Address>{lines}</cac:Address></cac:DeliveryLocation><cac:DeliveryParty>{names}</cac:DeliveryParty></cac:Delivery><cac:Delivery/><cac:DeliveryTerms/>"#
            ),
        );
        insert(
            "delivery-ae",
            parties,
            "<cac:Delivery><cac:DeliveryLocation><cac:Address><cac:Country><cbc:IdentificationCode>AE</cbc:IdentificationCode></cac:Country></cac:Address></cac:DeliveryLocation></cac:Delivery>",
        );
        insert(
            "agent",
            parties,
            "<cac:SellerSupplierParty><cac:Party><cac:PartyIdentification><cbc:ID>1</cbc:ID></cac:PartyIdentification></cac:Party></cac:SellerSupplierParty>",
        );
        insert("card",parties,&"<cac:PaymentMeans><cbc:PaymentMeansCode>48</cbc:PaymentMeansCode><cac:CardAccount><cbc:PrimaryAccountNumberID>1</cbc:PrimaryAccountNumberID><cbc:NetworkID>A</cbc:NetworkID></cac:CardAccount><cac:PaymentMandate><cbc:ID>1</cbc:ID></cac:PaymentMandate></cac:PaymentMeans>".repeat(2));
        insert(
            "bank",
            "</cac:PayeeFinancialAccount>",
            &format!(
                "<cac:FinancialInstitutionBranch><cac:Address>{lines}</cac:Address></cac:FinancialInstitutionBranch>"
            ),
        );
        insert(
            "terms",
            "<cac:TaxTotal>",
            &format!(
                "<cac:PaymentTerms><cbc:PaymentMeansID>1</cbc:PaymentMeansID><cbc:PaymentMeansID>2</cbc:PaymentMeansID>{notes}</cac:PaymentTerms>"
            ),
        );
        insert("seller-ids", "<cac:PartyName>", &ids.replace("bad", "SEPA"));
        insert("buyer-ids", "<cac:PartyName><cbc:Name>Oasis", &ids);
        insert(
            "buyer-address",
            "<cac:Country><cbc:IdentificationCode>AE</cbc:IdentificationCode></cac:Country>\n      </cac:PostalAddress>\n      <cac:PartyTaxScheme>\n        <cbc:CompanyID>100765432100003",
            &lines,
        );
        insert("payee-missing-name", parties, &format!("<cac:PayeeParty>{ids}</cac:PayeeParty>"));
        insert(
            "representative-missing-address",
            parties,
            &format!("<cac:TaxRepresentativeParty>{vat}</cac:TaxRepresentativeParty>"),
        );
        insert(
            "reference-no-invoice",
            header,
            "<cac:BillingReference><cac:CreditNoteDocumentReference><cbc:ID>1</cbc:ID></cac:CreditNoteDocumentReference></cac:BillingReference>",
        );
        insert(
            "period-other",
            if credit { "<cac:DiscrepancyResponse>" } else { header },
            "<cac:InvoicePeriod><cbc:Description>A</cbc:Description></cac:InvoicePeriod>",
        );
        insert(
            "line-period-other",
            line,
            "<cac:InvoicePeriod><cbc:Description>A</cbc:Description></cac:InvoicePeriod>",
        );
        insert(
            "totals-scale",
            "<cbc:PayableAmount",
            r#"<cbc:AllowanceTotalAmount currencyID="AED">0.000</cbc:AllowanceTotalAmount><cbc:ChargeTotalAmount currencyID="AED">0.000</cbc:ChargeTotalAmount>"#,
        );
        insert(
            "seller-company",
            "<cac:PartyLegalEntity>",
            r#"<cac:PartyLegalEntity><cbc:CompanyID schemeAgencyID="EID">1</cbc:CompanyID></cac:PartyLegalEntity>"#,
        );
        insert(
            "buyer-company",
            "<cac:PartyLegalEntity>\n        <cbc:RegistrationName>Oasis",
            r#"<cac:PartyLegalEntity><cbc:CompanyID schemeAgencyID="EID">1</cbc:CompanyID></cac:PartyLegalEntity>"#,
        );
        insert("seller-tax", "<cac:PartyTaxScheme>", &vat);
        insert(
            "seller-legal",
            "</cac:PartyLegalEntity>",
            "<cbc:CompanyLegalForm>A</cbc:CompanyLegalForm></cac:PartyLegalEntity><cac:PartyLegalEntity><cbc:CompanyLegalForm>B</cbc:CompanyLegalForm>",
        );
        insert("period", if credit { "<cac:DiscrepancyResponse>" } else { header }, &period.repeat(2));
        insert(
            "period-reason",
            if credit { "<cac:DiscrepancyResponse>" } else { header },
            "<cac:InvoicePeriod><cbc:DescriptionCode>OTH</cbc:DescriptionCode><cbc:DescriptionCode>BAD</cbc:DescriptionCode></cac:InvoicePeriod>",
        );
        insert("period-empty", if credit { "<cac:DiscrepancyResponse>" } else { header }, "<cac:InvoicePeriod/>");
        insert("notes", "<cbc:DocumentCurrencyCode>", &notes);
        insert(
            "tax-point",
            if credit { "<cbc:CreditNoteTypeCode>" } else { "<cbc:DocumentCurrencyCode>" },
            "<cbc:TaxPointDate>2026-12-15</cbc:TaxPointDate>",
        );
        insert("billing-reference", header, "<cac:BillingReference/>");
        for name in [
            "DespatchDocumentReference",
            "ReceiptDocumentReference",
            "ContractDocumentReference",
            "OriginatorDocumentReference",
            "ProjectReference",
        ] {
            if name == "ProjectReference" && credit {
                continue;
            }
            insert(name, header, &format!("<cac:{name}><cbc:ID>1</cbc:ID></cac:{name}>").repeat(2));
        }
        insert("attachment",header,&r#"<cac:AdditionalDocumentReference><cbc:ID schemeID="INVALID">1</cbc:ID><cbc:DocumentTypeCode>130</cbc:DocumentTypeCode><cbc:DocumentDescription>A</cbc:DocumentDescription><cbc:DocumentDescription>B</cbc:DocumentDescription><cac:Attachment><cbc:EmbeddedDocumentBinaryObject mimeCode="bad">YQ==</cbc:EmbeddedDocumentBinaryObject></cac:Attachment></cac:AdditionalDocumentReference>"#.repeat(2));
        insert("line-period", line, &period.repeat(2));
        insert("line-period-empty", line, "<cac:InvoicePeriod/>");
        insert("line-note", if credit { "<cbc:CreditedQuantity" } else { "<cbc:InvoicedQuantity" }, &notes);
        insert(
            "line-order",
            line,
            &"<cac:OrderLineReference><cbc:LineID>1</cbc:LineID></cac:OrderLineReference>".repeat(2),
        );
        insert(
            "line-despatch",
            line,
            &"<cac:DespatchLineReference><cbc:LineID>1</cbc:LineID></cac:DespatchLineReference>".repeat(2),
        );
        for code in ["130", "50"] {
            insert(&format!("line-ref-{code}"),line,&format!("<cac:DocumentReference><cbc:ID>1</cbc:ID><cbc:DocumentTypeCode>{code}</cbc:DocumentTypeCode></cac:DocumentReference>").repeat(2));
        }
        insert(
            "item-property",
            "</cac:Item>",
            "<cac:AdditionalItemProperty><cbc:Name>A</cbc:Name></cac:AdditionalItemProperty>",
        );
        insert(
            "origin",
            "<cac:CommodityClassification>",
            "<cac:OriginCountry><cbc:IdentificationCode>ZZ</cbc:IdentificationCode></cac:OriginCountry>",
        );
        insert("standard", item, "<cac:StandardItemIdentification><cbc:ID>1</cbc:ID></cac:StandardItemIdentification>");
        insert(
            "standard-invalid",
            item,
            r#"<cac:StandardItemIdentification><cbc:ID schemeID="INVALID">1</cbc:ID></cac:StandardItemIdentification>"#,
        );
        insert(
            "classification",
            "</cac:CommodityClassification>",
            "<cbc:ItemClassificationCode>A</cbc:ItemClassificationCode>",
        );
        insert(
            "classification-invalid",
            "</cac:CommodityClassification>",
            r#"<cbc:ItemClassificationCode listID="BAD">A</cbc:ItemClassificationCode>"#,
        );
        for code in ["DL8.48.8.3", "INVALID"] {
            insert(
                &format!("nature-{code}"),
                "<cbc:CommodityCode>",
                &format!("<cbc:NatureCode>{code}</cbc:NatureCode>"),
            );
        }
        if !credit {
            insert(
                "prepaid",
                "<cac:TaxTotal>",
                r#"<cac:PrepaidPayment><cbc:PaidAmount currencyID="ZZZ">10</cbc:PaidAmount></cac:PrepaidPayment>"#,
            );
        }
        for (i,reason) in ["","<cbc:AllowanceChargeReasonCode>BAD</cbc:AllowanceChargeReasonCode>","<cbc:AllowanceChargeReason>One</cbc:AllowanceChargeReason><cbc:AllowanceChargeReason>Two</cbc:AllowanceChargeReason>"].iter().enumerate() {
            let ac=adjustment("S","5",true,true).replace("<cbc:AllowanceChargeReasonCode>95</cbc:AllowanceChargeReasonCode>",reason).replace("<cbc:AllowanceChargeReasonCode>FC</cbc:AllowanceChargeReasonCode>",reason);
            for (j,mutation) in [
                ac.replace(">100<",">101<"),
                ac.replace(">100<",">100.1<"),
                ac.replace("<cbc:MultiplierFactorNumeric>10</cbc:MultiplierFactorNumeric>",""),
                ac.replace("<cbc:ID>S</cbc:ID>",""),
                ac.replace("<cbc:Percent>5</cbc:Percent>","<cbc:TaxExemptionReason>A</cbc:TaxExemptionReason><cbc:TaxExemptionReason>B</cbc:TaxExemptionReason>"),
            ].iter().enumerate() {
                insert(&format!("adjust-{i}-{j}"),"<cac:TaxTotal>",mutation);
            }
        }
        let exempt = category(base, "E");
        self.add("scope-no-category", remove_last(&exempt, "ClassifiedTaxCategory"));
        self.add(
            "agent-no-tax",
            base.replace("00000000</cbc:ProfileExecutionID>", "00000100</cbc:ProfileExecutionID>")
                .replace("<cbc:CompanyID>100123456700003</cbc:CompanyID>", ""),
        );
        for scheme in ["0249", "0250", "0251"] {
            self.add(&format!("icd-{scheme}"), base.replacen("<cac:PartyName>",&format!(r#"<cac:PartyIdentification><cbc:ID schemeID="{scheme}">1</cbc:ID></cac:PartyIdentification><cac:PartyName>"#),1));
        }
        let adjustment = adjustment("E", "0", true, true);
        self.add(
            "exempt-no-code",
            exempt.replacen(
                "<cac:TaxTotal>",
                &format!(
                    "{}<cac:TaxTotal>",
                    adjustment.replace("<cbc:TaxExemptionReasonCode>EX</cbc:TaxExemptionReasonCode>", "")
                ),
                1,
            ),
        );
        self.add(
            "exempt-no-adjustment-reason",
            exempt.replacen(
                "<cac:TaxTotal>",
                &format!(
                    "{}<cac:TaxTotal>",
                    adjustment
                        .replace("<cbc:AllowanceChargeReasonCode>95</cbc:AllowanceChargeReasonCode>", "")
                        .replace("<cbc:AllowanceChargeReasonCode>FC</cbc:AllowanceChargeReasonCode>", "")
                ),
                1,
            ),
        );
        let n = category(base, "N");
        let subtotal = n.split_once("<cac:TaxSubtotal>").unwrap().1.split_once("</cac:TaxSubtotal>").unwrap().0;
        self.add(
            "duplicate-n",
            n.replace(
                "</cac:TaxSubtotal>",
                &format!("</cac:TaxSubtotal><cac:TaxSubtotal>{subtotal}</cac:TaxSubtotal>"),
            ),
        );
        let no_reason = category(base, "E").replace("<cbc:TaxExemptionReasonCode>EX</cbc:TaxExemptionReasonCode>", "");
        self.add("no-exemption", no_reason);
        self.add("exemption",base.replace("<cbc:Percent>5</cbc:Percent>","<cbc:Percent>5</cbc:Percent><cbc:TaxExemptionReason>A</cbc:TaxExemptionReason><cbc:TaxExemptionReason>B</cbc:TaxExemptionReason>"));
        self.add("no-buyer-vat", remove_last(&category(base, "AE"), "PartyTaxScheme"));
        self.add("no-buyer-id", remove_last(&category(base, "E"), "PartyLegalEntity"));
        self.add(
            "scope-flags",
            category(base, "E").replace("00000000</cbc:ProfileExecutionID>", "01110000</cbc:ProfileExecutionID>"),
        );
        self.add("no-seller-id",base.replace("<cbc:CompanyID>100123456700003</cbc:CompanyID>","").replace(r#"<cbc:CompanyID schemeAgencyID="TL" schemeAgencyName="Dubai Department of Economy and Tourism">1234567</cbc:CompanyID>"#,""));
        self.add("despatch-conflict",base.replace(header,&format!("<cac:DespatchDocumentReference><cbc:ID>A</cbc:ID></cac:DespatchDocumentReference>{header}")).replace(line,&format!("<cac:DespatchLineReference><cbc:LineID>1</cbc:LineID><cac:DocumentReference><cbc:ID>1</cbc:ID></cac:DocumentReference></cac:DespatchLineReference>{line}")));
        // 1.0.4 computes allowance and charge amounts in doubles: 1.15 x 50 % is 0.57 there, 0.58 in decimals.
        for (i, amount) in ["0.57", "0.575", "0.58"].iter().enumerate() {
            for charge in [false, true] {
                let ac = self::adjustment("S", "5", true, true)
                    .replace(">10</cbc:Amount>", &format!(">{amount}</cbc:Amount>"))
                    .replace(">100</cbc:BaseAmount>", ">1.15</cbc:BaseAmount>")
                    .replace(">10</cbc:MultiplierFactorNumeric>", ">50</cbc:MultiplierFactorNumeric>");
                let split = ac.find("</cac:AllowanceCharge>").unwrap() + "</cac:AllowanceCharge>".len();
                let one = if charge { &ac[split..] } else { &ac[..split] };
                self.add(
                    &format!("double-{i}-{charge}"),
                    base.replacen("<cac:TaxTotal>", &format!("{one}<cac:TaxTotal>"), 1),
                );
            }
        }
        // A line net amount that rounds differently in doubles: 3 x 0.1 is 0.30000000000000004.
        for (i, net) in ["0.3", "0.30", "0.31"].iter().enumerate() {
            let line = base
                .replace(">4</cbc:InvoicedQuantity>", ">3</cbc:InvoicedQuantity>")
                .replace(">4</cbc:CreditedQuantity>", ">3</cbc:CreditedQuantity>")
                .replace(">250</cbc:PriceAmount>", ">0.1</cbc:PriceAmount>")
                .replace(">250</cbc:BaseAmount>", ">0.1</cbc:BaseAmount>")
                .replacen(">1000.00</cbc:LineExtensionAmount>", &format!(">{net}</cbc:LineExtensionAmount>"), 2);
            self.add(&format!("line-double-{i}"), line);
        }
        // Half a cent in doubles: 25 x 1881.5954 is 47039.884999... (47039.88 in 1.0.4's rounding, .89 in decimals).
        for (i, net) in ["47039.88", "47039.885", "47039.89", "47039.87", "47039.9"].iter().enumerate() {
            let line = base
                .replace(">4</cbc:InvoicedQuantity>", ">25</cbc:InvoicedQuantity>")
                .replace(">4</cbc:CreditedQuantity>", ">25</cbc:CreditedQuantity>")
                .replace(">250</cbc:PriceAmount>", ">1881.5954</cbc:PriceAmount>")
                .replace(">250</cbc:BaseAmount>", ">1881.5954</cbc:BaseAmount>")
                .replacen(">1000.00</cbc:LineExtensionAmount>", &format!(">{net}</cbc:LineExtensionAmount>"), 2);
            self.add(&format!("line-half-cent-{i}"), line);
            for charge in [false, true] {
                let ac = self::adjustment("S", "5", true, true)
                    .replace(">10</cbc:Amount>", &format!(">{net}</cbc:Amount>"))
                    .replace(">100</cbc:BaseAmount>", ">1881.5954</cbc:BaseAmount>")
                    .replace(">10</cbc:MultiplierFactorNumeric>", ">2500</cbc:MultiplierFactorNumeric>");
                let split = ac.find("</cac:AllowanceCharge>").unwrap() + "</cac:AllowanceCharge>".len();
                let one = if charge { &ac[split..] } else { &ac[..split] };
                self.add(
                    &format!("half-cent-{i}-{charge}"),
                    base.replacen("<cac:TaxTotal>", &format!("{one}<cac:TaxTotal>"), 1),
                );
            }
        }
        // The disclosed agent: several identifiers, any of which differs from the seller's TRN.
        let agent = |ids: &[&str]| {
            let ids: String = ids
                .iter()
                .map(|id| format!("<cac:PartyIdentification><cbc:ID>{id}</cbc:ID></cac:PartyIdentification>"))
                .collect();
            base.replace("00000000</cbc:ProfileExecutionID>", "00000100</cbc:ProfileExecutionID>").replacen(
                parties,
                &format!("<cac:SellerSupplierParty><cac:Party>{ids}</cac:Party></cac:SellerSupplierParty>{parties}"),
                1,
            )
        };
        self.add("agents-first-same", agent(&["100123456700003", "100999999900003"]));
        self.add("agents-all-same", agent(&["100123456700003", "100123456700003"]));
        // The seller's legal entity split in two: the company id in one, the registration name in the other.
        let split = base.replace(
            "<cbc:RegistrationName>Falcon Trading L.L.C</cbc:RegistrationName>",
            "</cac:PartyLegalEntity><cac:PartyLegalEntity><cbc:RegistrationName>Falcon Trading L.L.C</cbc:RegistrationName>",
        );
        self.add("seller-legal-split", split.clone());
        for (i, name) in ["Falcon Trading L.L.C", "Falcon Payments"].iter().enumerate() {
            let payee =
                format!("<cac:PayeeParty><cac:PartyName><cbc:Name>{name}</cbc:Name></cac:PartyName></cac:PayeeParty>");
            self.add(
                &format!("seller-legal-split-payee-{i}"),
                split.replacen(parties, &format!("{payee}{parties}"), 1),
            );
        }
        // A standard rated allowance on a line of a zero rated document, with an empty standard rated breakdown.
        let zero = category(base, "Z");
        let s_line = zero.replace(
            "<cac:Item>",
            r#"<cac:AllowanceCharge><cbc:ChargeIndicator>false</cbc:ChargeIndicator><cbc:AllowanceChargeReasonCode>95</cbc:AllowanceChargeReasonCode><cbc:Amount currencyID="AED">0</cbc:Amount><cac:TaxCategory><cbc:ID>S</cbc:ID><cbc:Percent>5</cbc:Percent><cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:TaxCategory></cac:AllowanceCharge><cac:Item>"#,
        );
        let empty_s = r#"<cac:TaxSubtotal><cbc:TaxableAmount currencyID="AED">0</cbc:TaxableAmount><cbc:TaxAmount currencyID="AED">0</cbc:TaxAmount><cac:TaxCategory><cbc:ID>S</cbc:ID><cbc:Percent>5</cbc:Percent><cac:TaxScheme><cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:TaxCategory></cac:TaxSubtotal>"#;
        self.add("line-allowance-s", s_line.clone());
        self.add(
            "line-allowance-s-breakdown",
            s_line.replacen("</cac:TaxTotal>", &format!("{empty_s}</cac:TaxTotal>"), 1),
        );
        let at = if credit { "<cac:DiscrepancyResponse>" } else { header };
        self.add(
            "bounds",
            base.replacen(at, &format!("{period}{at}"), 1)
                .replace(line, &format!("{}{line}", period.replace("03-01", "01-01").replace("02-01", "04-01"))),
        );
    }
}

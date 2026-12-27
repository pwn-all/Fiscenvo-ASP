//! One document of every specification but PINT AE, written for these tests and valid under each release of its
//! official rules (tests/official_rules.rs).

use fiscenvo_asp::spec;
use fiscenvo_asp::ubl::{CAC, CBC, Kind};

pub struct Sample {
    pub spec: &'static str,
    pub self_billed: bool,
    /// Its currency, tax category and rate.
    money: (&'static str, &'static str, u32),
    tax_scheme: &'static str,
    pub seller: Party,
    pub buyer: Party,
}

pub struct Party {
    pub endpoint: &'static str,
    pub country: &'static str,
    /// Its PartyTaxScheme elements: CompanyID and TaxScheme.
    tax: &'static [(&'static str, &'static str)],
    /// PartyLegalEntity/CompanyID, with its scheme when it has one.
    legal: &'static str,
}

const fn party(
    endpoint: &'static str,
    country: &'static str,
    tax: &'static [(&'static str, &'static str)],
    legal: &'static str,
) -> Party {
    Party { endpoint, country, tax, legal }
}

const NO: Party =
    party("0192:991825827", "NO", &[("NO991825827MVA", "VAT"), ("Foretaksregisteret", "TAX")], "0192:991825827");
const AT: Party = party("9914:ATU12345675", "AT", &[("ATU12345675", "VAT")], "");
const DE: Party = party("9930:DE123456788", "DE", &[("DE123456788", "VAT")], "");
const NL: Party = party("0106:12345678", "NL", &[("NL123456789B01", "VAT")], "0106:12345678");
const NL_BUYER: Party = party("0190:00000001234567890123", "NL", &[], "0190:00000001234567890123");
const SG: Party = party("0195:SGUEN201912345K", "SG", &[("M90367395P", "GST")], "201912345K");
const SG_BUYER: Party = party("0195:SGUEN53012345D", "SG", &[], "");
const MY: Party =
    party("0230:01202001234567", "MY", &[("C2584563222", "GST"), ("W10180832000123", "VAT")], "202001234567");
const MY_BUYER: Party = party("0230:01201901234567", "MY", &[("C1234567890", "GST")], "201901234567");
const AU: Party = party("0151:51824753556", "AU", &[("51824753556", "GST")], "0151:51824753556");
const NZ: Party = party("0088:9429041234563", "NZ", &[("123456789", "GST")], "0088:9429041234563");
const JP: Party = party("0221:T7000012050002", "JP", &[("T7000012050002", "VAT")], "");
const JP_BUYER: Party = party("0188:7000012050002", "JP", &[], "0188:7000012050002");
const OM: Party = party("0248:OM1234567890", "OM", &[("OM1234567890", "VAT")], "112345678900003");
const OM_BUYER: Party = party("0248:OM1345678901", "OM", &[("OM1345678901", "VAT")], "112345679000001");
const SK: Party = party("0245:2020317068", "SK", &[("SK2020317068", "VAT")], "");
const SK_BUYER: Party = party("0245:2020317079", "SK", &[("SK2020317079", "VAT")], "");

pub static SAMPLES: [Sample; 15] = [
    sample("bis-billing-3", false, ("EUR", "S", 25), "VAT", NO, AT),
    sample("bis-billing-3", true, ("EUR", "S", 25), "VAT", NO, AT),
    sample("xrechnung", false, ("EUR", "S", 19), "VAT", DE, AT),
    sample("nlcius", false, ("EUR", "S", 21), "VAT", NL, NL_BUYER),
    sample("pint-eu", false, ("EUR", "S", 20), "VAT", AT, DE),
    sample("pint-sg", false, ("SGD", "SR", 9), "GST", SG, SG_BUYER),
    sample("pint-my", false, ("MYR", "SA", 10), "VAT", MY, MY_BUYER),
    sample("pint-my", true, ("MYR", "SA", 10), "VAT", MY, MY_BUYER),
    sample("pint-aunz", false, ("AUD", "S", 10), "GST", AU, NZ),
    sample("pint-aunz", true, ("NZD", "S", 15), "GST", NZ, AU),
    sample("pint-jp", false, ("JPY", "S", 10), "VAT", JP, JP_BUYER),
    sample("pint-jp", true, ("JPY", "S", 10), "VAT", JP, JP_BUYER),
    sample("pint-jp-nontax", false, ("JPY", "S", 0), "VAT", JP_BUYER, JP),
    sample("pint-om", false, ("OMR", "S", 5), "VAT", OM, OM_BUYER),
    sample("pint-om", true, ("OMR", "S", 5), "VAT", OM, OM_BUYER),
];

/// A domestic Slovak sale: reported, unlike the samples above in its specification.
pub static SLOVAK: Sample = sample("bis-billing-3", false, ("EUR", "S", 23), "VAT", SK, SK_BUYER);

const fn sample(
    spec: &'static str,
    self_billed: bool,
    money: (&'static str, &'static str, u32),
    tax_scheme: &'static str,
    seller: Party,
    buyer: Party,
) -> Sample {
    Sample { spec, self_billed, money, tax_scheme, seller, buyer }
}

impl Sample {
    pub fn spec(&self) -> &'static spec::Spec {
        spec::parse_list([self.spec].into_iter()).unwrap()[0]
    }

    /// The document numbered `n` (at least 1); None when the specification has no such kind.
    pub fn document(&self, kind: Kind, n: u32) -> Option<String> {
        let (doctype, process) = self.spec().document_type(kind, self.self_billed)?;
        let customization = doctype.value.split_once("##").unwrap().1.strip_suffix("::2.1").unwrap();
        let (currency, category, rate) = self.money;
        // Yen have no decimals.
        let show = |cents: u32| match currency {
            "JPY" => format!("{}", cents / 100),
            _ => format!("{}.{:02}", cents / 100, cents % 100),
        };
        let amount =
            |name: &str, cents: u32| format!("<cbc:{name} currencyID=\"{currency}\">{}</cbc:{name}>", show(cents));
        let scheme = format!("<cac:TaxScheme><cbc:ID>{}</cbc:ID></cac:TaxScheme>", self.tax_scheme);
        let tax_category = format!("<cbc:ID>{category}</cbc:ID><cbc:Percent>{rate}</cbc:Percent>{scheme}");
        // What only Oman asks for.
        let om = |xml: &'static str| if self.spec == "pint-om" { xml } else { "" };
        let party = |role: &str, p: &Party| {
            let id = |tag: &str, id: &str| match id.split_once(':') {
                Some((s, v)) => format!("<cbc:{tag} schemeID=\"{s}\">{v}</cbc:{tag}>"),
                None if id.is_empty() => String::new(),
                None => format!("<cbc:{tag}>{id}</cbc:{tag}>"),
            };
            let tax: String = p
                .tax
                .iter()
                .map(|(v, s)| format!("<cac:PartyTaxScheme><cbc:CompanyID>{v}</cbc:CompanyID><cac:TaxScheme><cbc:ID>{s}</cbc:ID></cac:TaxScheme></cac:PartyTaxScheme>"))
                .collect();
            format!(
                "<cac:{role}><cac:Party>{}<cac:PostalAddress><cbc:StreetName>Street 1</cbc:StreetName>{}<cbc:CityName>City</cbc:CityName>\
                 <cbc:PostalZone>1234</cbc:PostalZone>{}<cac:Country><cbc:IdentificationCode>{}</cbc:IdentificationCode></cac:Country></cac:PostalAddress>{tax}\
                 <cac:PartyLegalEntity><cbc:RegistrationName>{role}</cbc:RegistrationName>{}</cac:PartyLegalEntity>\
                 <cac:Contact><cbc:Name>Contact</cbc:Name><cbc:Telephone>+49 30 123456</cbc:Telephone><cbc:ElectronicMail>a@b.example</cbc:ElectronicMail></cac:Contact></cac:Party></cac:{role}>",
                id("EndpointID", p.endpoint),
                om("<cbc:AdditionalStreetName>Block 1</cbc:AdditionalStreetName>"),
                om("<cac:AddressLine><cbc:Line>Office 1</cbc:Line></cac:AddressLine>"),
                p.country,
                id("CompanyID", p.legal),
            )
        };
        let (root, code, quantity) = match (kind, self.self_billed) {
            (Kind::Invoice, sb) => (
                "Invoice",
                if self.spec == "pint-jp-nontax" {
                    480
                } else if sb {
                    389
                } else {
                    380
                },
                "Invoiced",
            ),
            (Kind::CreditNote, sb) => ("CreditNote", if sb { 261 } else { 381 }, "Credited"),
        };
        let line = |id: u32, name: &str, units: u32, price: u32| {
            format!(
                "<cac:{root}Line><cbc:ID>{id}</cbc:ID><cbc:{quantity}Quantity unitCode=\"H87\">{units}</cbc:{quantity}Quantity>{}\
                 <cac:Item><cbc:Name>{name}</cbc:Name>{}<cac:ClassifiedTaxCategory>{tax_category}</cac:ClassifiedTaxCategory></cac:Item>\
                 <cac:Price>{}</cac:Price>{}</cac:{root}Line>",
                amount("LineExtensionAmount", units * price),
                om(
                    "<cac:AdditionalItemIdentification><cbc:ID schemeName=\"CC\">000000</cbc:ID></cac:AdditionalItemIdentification>\
                    <cac:ItemSpecificationDocumentReference><cbc:ID schemeName=\"MP\">00000000</cbc:ID>\
                    <cbc:DocumentTypeCode>S</cbc:DocumentTypeCode></cac:ItemSpecificationDocumentReference>"
                ),
                amount("PriceAmount", price),
                if self.spec == "pint-om" {
                    let tax = units * price * rate / 100;
                    let (gross, tax) = (amount("Amount", units * price + tax), amount("TaxAmount", tax));
                    format!(
                        "<cac:ItemPriceExtension>{gross}<cac:TaxTotal>{tax}</cac:TaxTotal></cac:ItemPriceExtension>"
                    )
                } else {
                    String::new()
                },
            )
        };
        let (net, tax) = (15_000, 150 * rate);
        let xml = format!(
            "<{root} xmlns=\"urn:oasis:names:specification:ubl:schema:xsd:{root}-2\" xmlns:cac=\"{CAC}\" xmlns:cbc=\"{CBC}\">\
             <cbc:CustomizationID>{customization}</cbc:CustomizationID><cbc:ProfileID>{}</cbc:ProfileID><cbc:ID>S-{n}</cbc:ID>\
             <cbc:UUID>{}</cbc:UUID><cbc:IssueDate>2026-12-15</cbc:IssueDate>{}<cbc:{root}TypeCode{}>{code}</cbc:{root}TypeCode>\
             <cbc:DocumentCurrencyCode>{currency}</cbc:DocumentCurrencyCode><cbc:BuyerReference>r</cbc:BuyerReference>\
             <cac:InvoicePeriod><cbc:StartDate>2026-12-01</cbc:StartDate><cbc:EndDate>2026-12-15</cbc:EndDate></cac:InvoicePeriod>\
             <cac:BillingReference><cac:InvoiceDocumentReference><cbc:ID>P-{n}</cbc:ID>{}</cac:InvoiceDocumentReference></cac:BillingReference>\
             {}{}<cac:PaymentMeans><cbc:PaymentMeansCode>30</cbc:PaymentMeansCode><cac:PayeeFinancialAccount><cbc:ID>DE75512108001245126199</cbc:ID></cac:PayeeFinancialAccount></cac:PaymentMeans>\
             <cac:PaymentTerms><cbc:Note>30 days</cbc:Note></cac:PaymentTerms>\
             <cac:TaxTotal>{}<cac:TaxSubtotal>{}{}<cac:TaxCategory>{tax_category}</cac:TaxCategory></cac:TaxSubtotal></cac:TaxTotal>\
             <cac:LegalMonetaryTotal>{}{}{}{}</cac:LegalMonetaryTotal>{}{}</{root}>",
            process.value,
            uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, n.to_string().as_bytes()),
            om("<cbc:IssueTime>09:00:00</cbc:IssueTime>"),
            // BTOM-001: a full tax invoice, a self-billed one.
            om(if self.self_billed { " name=\"10100000000000000000\"" } else { " name=\"10000000000000000000\"" }),
            om("<cbc:UUID>97dce5ad-63eb-56db-a4e9-4c49ba06916c</cbc:UUID><cbc:IssueDate>2026-12-01</cbc:IssueDate>\
                <cbc:DocumentStatusCode>CAN</cbc:DocumentStatusCode>"),
            party("AccountingSupplierParty", &self.seller),
            party("AccountingCustomerParty", &self.buyer),
            amount("TaxAmount", tax),
            amount("TaxableAmount", net),
            amount("TaxAmount", tax),
            amount("LineExtensionAmount", net),
            amount("TaxExclusiveAmount", net),
            amount("TaxInclusiveAmount", net + tax),
            amount("PayableAmount", net + tax),
            line(1, "One", 2, 5_000),
            line(2, "Two", 1, 5_000),
        );
        Some(if self.spec == "pint-om" { own_uuid(&xml) } else { xml })
    }
}

/// An Omani document with the UUID that its country computes for it, in place of the one it has.
pub fn own_uuid(xml: &str) -> String {
    let (before, rest) = xml.split_once("<cbc:UUID>").unwrap();
    let bare = format!("{before}{}", rest.split_once("</cbc:UUID>").unwrap().1);
    let whole = fiscenvo_asp::corner5::omani_uuid(&bare).unwrap().unwrap();
    whole.replacen(&format!("<cbc:UUID xmlns:cbc=\"{CBC}\">"), "<cbc:UUID>", 1)
}

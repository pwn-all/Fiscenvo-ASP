//! The JSON fields that the official rules of BIS Billing 3.0, XRechnung and NLCIUS are about. Every rule of the
//! releases in `rules`, whether it refuses or advises, is here or among those that are about no one field or that no
//! document we write can break (`every_official_rule_has_its_json_field`, tests/official_rules.rs).

const TAX_IDS: &[&str] = &["seller.vat_id", "buyer.vat_id", "tax_representative.vat_id"];
/// Whichever of them carries the scheme; an identifier goes with its scheme.
const IDENTIFIERS: &[&str] = &[
    "seller.endpoint",
    "buyer.endpoint",
    "seller.identifiers[]",
    "buyer.identifiers[]",
    "payee.identifier",
    "seller.legal_registration",
    "buyer.legal_registration",
    "payee.legal_registration_id",
];
/// (Left out: a good one with a line would be the reason of the whole category, and hide a wrong one after it.)
const REASONS: &[&str] = &[
    "-lines[].vat.exemption_reason_code",
    "-allowances[].vat.exemption_reason_code",
    "-charges[].vat.exemption_reason_code",
];
/// (Left out: the Dutch rules advise against any.)
const REASON_CODES: &[&str] = &[
    "-allowances[].reason_code",
    "-charges[].reason_code",
    "-lines[].allowances[].reason_code",
    "-lines[].charges[].reason_code",
];
const RATES: &[&str] = &["lines[].vat.rate", "allowances[].vat.rate", "charges[].vat.rate"];
const LINE_RATE: &[&str] = &["lines[].vat.rate"];
const ALLOWANCE_RATE: &[&str] = &["allowances[].vat.rate"];
const CHARGE_RATE: &[&str] = &["charges[].vat.rate"];
const SELLER_VAT_ID: &[&str] = &["seller.vat_id"];

/// Rules → the fields they may concern, as in `CANDIDATES`. With `-` before it a field is put out of the way by leaving
/// it out, as the rule wants it, and not by a good value.
pub const CANDIDATES: &[(&str, &[&str])] = &[
    // Header and references.
    ("BR-CL-01 PEPPOL-EN16931-P0100 PEPPOL-EN16931-P0101 PEPPOL-EN16931-P0112 BR-NL-7 BR-NL-8", &["type_code"]),
    ("BR-DE-17 DE-R-017 IS-R-001", &["type_code"]),
    ("BR-CL-04", &["currency"]),
    ("BR-CL-03 PEPPOL-EN16931-CL007", &["currency", "vat_accounting.currency"]),
    ("BR-CL-05 BR-CO-15 PEPPOL-EN16931-R005 BR-NL-19", &["vat_accounting.currency"]),
    ("BR-NL-33", &["vat_accounting.vat_total"]),
    ("BR-NL-20", &["tax_point_date"]),
    ("BR-CO-03 BR-CL-06 PEPPOL-EN16931-CL006 BR-NL-21", &["tax_point_date_code"]),
    ("BR-CL-07", &["invoiced_object.scheme"]),
    ("BR-CL-08", &["note"]),
    ("BR-29", &["billing_period"]),
    ("PEPPOL-EN16931-R003 DE-R-015 BR-DE-15 BR-NL-2", &["buyer_reference"]),
    ("NL-R-009 BR-NL-13", &["order_reference"]),
    ("NL-R-001 BR-NL-9 BR-DE-26 DE-R-026 SK-R-001", &["preceding_invoices"]),
    ("BR-NL-24", &["preceding_invoices[].issue_date"]),
    ("IS-R-009", &["due_date"]),
    ("GR-R-001-1 GR-R-001-2 GR-R-001-3 GR-R-001-4 GR-R-001-5 GR-R-001-6 GR-R-001-7", &["number"]),
    // Parties.
    ("BR-CL-25 PEPPOL-EN16931-CL008 PEPPOL-COMMON-R046", &["seller.endpoint", "buyer.endpoint"]),
    ("GR-R-009", &["seller.endpoint"]),
    ("GR-R-010", &["buyer.endpoint"]),
    ("BR-CO-09 PEPPOL-COMMON-R056-2 PEPPOL-COMMON-R058 PEPPOL-COMMON-R062 BR-NL-38-2", TAX_IDS),
    (
        "PEPPOL-COMMON-R040 PEPPOL-COMMON-R041 PEPPOL-COMMON-R042 PEPPOL-COMMON-R043 PEPPOL-COMMON-R044 \
         PEPPOL-COMMON-R045 PEPPOL-COMMON-R047 PEPPOL-COMMON-R049 PEPPOL-COMMON-R050 PEPPOL-COMMON-R052 \
         PEPPOL-COMMON-R053 PEPPOL-COMMON-R054 PEPPOL-COMMON-R055 PEPPOL-COMMON-R056-1 PEPPOL-COMMON-R057 \
         PEPPOL-COMMON-R059 BR-NL-36 BR-NL-37 BR-NL-38-1 BR-NL-39",
        IDENTIFIERS,
    ),
    ("BR-CL-10", &["seller.identifiers[].scheme", "buyer.identifiers[].scheme", "payee.identifier.scheme"]),
    ("DK-R-013", &["seller.identifiers[].scheme", "buyer.identifiers[].scheme"]),
    (
        "BR-CL-11",
        &["seller.legal_registration.scheme", "buyer.legal_registration.scheme", "payee.legal_registration_scheme"],
    ),
    (
        "BR-CL-14",
        &[
            "seller.address.country",
            "buyer.address.country",
            "tax_representative.address.country",
            "delivery.address.country",
        ],
    ),
    ("UBL-SR-16", &["buyer.identifiers"]),
    // One creditor of a direct debit, which a mandate names too.
    ("UBL-SR-29", &["seller.identifiers", "buyer.identifiers", "payee.identifier"]),
    ("BR-17", &["payee.name", "payee.identifier"]),
    ("UBL-SR-19 UBL-SR-20 UBL-SR-21", &["payee.name"]),
    // A seller without VAT (O) has no VAT identifier to give.
    ("BR-CO-26 DK-R-002 IS-R-002 NL-R-003 BR-NL-1 SE-R-003 SE-R-004 SE-R-013", &["seller.legal_registration"]),
    ("IS-R-004 NL-R-005 BR-NL-10", &["buyer.legal_registration"]),
    ("DK-R-014", &["seller.legal_registration.scheme"]),
    ("DK-R-017", &["buyer.legal_registration.scheme"]),
    ("IT-R-001 SE-R-005 NO-R-002 BR-NL-25", &["seller.tax_registration_id"]),
    ("BR-NL-26", &["seller.legal_form"]),
    ("GR-R-002", &["seller.trade_name"]),
    ("GR-R-005", &["buyer.trade_name"]),
    ("GR-R-006", &["buyer.vat_id"]),
    ("IT-R-002 SK-R-002", &["seller.address.street"]),
    ("IT-R-003 DE-R-003 BR-DE-3 SK-R-003", &["seller.address.city"]),
    ("IT-R-004 DE-R-004 BR-DE-4 SK-R-004", &["seller.address.postal_code"]),
    ("IS-R-003 NL-R-002 BR-NL-3", &["seller.address"]),
    ("SK-R-005", &["buyer.address.street"]),
    ("DE-R-008 BR-DE-8 SK-R-006", &["buyer.address.city"]),
    ("DE-R-009 BR-DE-9 SK-R-007", &["buyer.address.postal_code"]),
    ("IS-R-005 NL-R-004 BR-NL-4", &["buyer.address"]),
    ("NL-R-006 BR-NL-5", &["tax_representative.address"]),
    ("BR-NL-27-1", &["seller.address.line"]),
    ("BR-NL-27-2", &["buyer.address.line"]),
    ("BR-NL-27-3", &["tax_representative.address.line"]),
    ("BR-NL-27-4", &["delivery.address.line"]),
    ("BR-NL-28-1", &["seller.address.subdivision"]),
    ("BR-NL-28-2", &["buyer.address.subdivision"]),
    ("BR-NL-28-3", &["tax_representative.address.subdivision"]),
    ("BR-NL-28-4", &["delivery.address.subdivision"]),
    ("DE-R-002 BR-DE-2", &["seller.contact"]),
    ("DE-R-005 BR-DE-5", &["seller.contact.name"]),
    ("DE-R-006 BR-DE-6 DE-R-027 BR-DE-27", &["seller.contact.telephone"]),
    ("DE-R-007 BR-DE-7 DE-R-028 BR-DE-28", &["seller.contact.email"]),
    // Delivery and payment.
    ("BR-IC-12", &["delivery.address"]),
    ("DE-R-010 BR-DE-10", &["delivery.address.city"]),
    ("DE-R-011 BR-DE-11", &["delivery.address.postal_code"]),
    ("BR-CL-26", &["delivery.location.scheme"]),
    ("DE-R-001 BR-DE-1 NL-R-007 BR-NL-11", &["payment_means"]),
    ("BR-CL-16 UBL-SR-47 DK-R-005 NL-R-008 BR-NL-12 SE-R-011 SE-R-012", &["payment_means[].code"]),
    ("UBL-SR-46 BR-NL-29", &["payment_means[].name"]),
    ("UBL-SR-44 DK-R-009 DK-R-011", &["payment_means[].payment_id"]),
    // The reference and the account at once: either may be the wrong one, or both.
    ("DK-R-008 DK-R-010", &["payment_means[]"]),
    ("BR-61 DE-R-023-1 BR-DE-23-a DK-R-006 IS-R-006 IS-R-007", &["payment_means[].account"]),
    ("DE-R-019 BR-DE-19 SE-R-007 SE-R-008 SE-R-009 SE-R-010", &["payment_means[].account.id"]),
    ("BR-NL-30", &["payment_means[].account.name"]),
    ("BR-NL-31", &["payment_means[].account.branch"]),
    ("UBL-SR-54 DE-R-024-1 BR-DE-24-a", &["payment_means[].card"]),
    ("BR-51", &["payment_means[].card.number"]),
    ("UBL-SR-55 PEPPOL-EN16931-R061 DE-R-025-1 BR-DE-25-a DK-R-007", &["payment_means[].mandate"]),
    ("DE-R-023-2 BR-DE-23-b", &["-payment_means[].card", "-payment_means[].mandate"]),
    ("DE-R-024-2 BR-DE-24-b", &["-payment_means[].account", "-payment_means[].mandate"]),
    ("DE-R-025-2 BR-DE-25-b", &["-payment_means[].account", "-payment_means[].card"]),
    ("DE-R-030 BR-DE-30", &["payment_means[].mandate.creditor_id"]),
    ("DE-R-031 BR-DE-31 DE-R-020 BR-DE-20", &["payment_means[].mandate.payer_account"]),
    ("DE-R-018 BR-DE-18", &["payment_terms"]),
    // Allowances and charges.
    ("BR-33 BR-CO-21", &["allowances[].reason"]),
    ("BR-38 BR-CO-22", &["charges[].reason"]),
    ("BR-42 BR-CO-23", &["lines[].allowances[].reason"]),
    ("BR-44 BR-CO-24", &["lines[].charges[].reason"]),
    ("DK-R-004", &["charges[].reason", "lines[].charges[].reason"]),
    ("BR-CL-19 PEPPOL-EN16931-CL002", &["allowances[].reason_code", "lines[].allowances[].reason_code"]),
    ("BR-CL-20 PEPPOL-EN16931-CL003", &["charges[].reason_code", "lines[].charges[].reason_code"]),
    ("BR-NL-32-1 BR-NL-32-2 BR-NL-32-3", REASON_CODES),
    // VAT. What says that there is none needs the seller's identifiers, or must not have any (O).
    ("BR-S-02 BR-S-03 BR-S-04 BR-Z-02 BR-Z-03 BR-Z-04 BR-E-02 BR-E-03 BR-E-04 BR-G-02 BR-G-03 BR-G-04", SELLER_VAT_ID),
    ("BR-AF-02 BR-AF-03 BR-AF-04 BR-IG-02 BR-IG-03 BR-IG-04 BR-AG-02 BR-AG-03 BR-AG-04", SELLER_VAT_ID),
    ("BR-IP-02 BR-IP-03 BR-IP-04 NO-R-001 GR-R-003 GR-S-011 SE-R-001 SE-R-002 DE-R-016 BR-DE-16", SELLER_VAT_ID),
    ("BR-AE-02 BR-AE-03 BR-AE-04 BR-IC-02 BR-IC-03 BR-IC-04", &["seller.vat_id", "buyer.vat_id"]),
    ("BR-O-02 BR-O-03 BR-O-04", &["-seller.vat_id", "-buyer.vat_id", "-tax_representative.vat_id"]),
    ("BR-S-05 BR-Z-05 BR-E-05 BR-AE-05 BR-G-05 BR-IC-05 BR-O-05", LINE_RATE),
    ("BR-AF-05 BR-AG-05 BR-IG-05 BR-IP-05", LINE_RATE),
    ("BR-S-06 BR-Z-06 BR-E-06 BR-AE-06 BR-G-06 BR-IC-06 BR-O-06", ALLOWANCE_RATE),
    ("BR-AF-06 BR-AG-06 BR-IG-06 BR-IP-06", ALLOWANCE_RATE),
    ("BR-S-07 BR-Z-07 BR-E-07 BR-AE-07 BR-G-07 BR-IC-07 BR-O-07", CHARGE_RATE),
    ("BR-AF-07 BR-AG-07 BR-IG-07 BR-IP-07", CHARGE_RATE),
    ("BR-CO-17 SE-R-006", RATES),
    ("BR-O-12", &["lines[].vat.category"]),
    ("BR-O-13", &["allowances[].vat.category"]),
    ("BR-O-14", &["charges[].vat.category"]),
    ("BR-CL-22 BR-NL-35", REASONS),
    // Lines.
    ("BR-30", &["lines[].period"]),
    ("PEPPOL-EN16931-R110", &["lines[].period.start_date"]),
    ("PEPPOL-EN16931-R111", &["lines[].period.end_date"]),
    ("BR-CL-23", &["lines[].unit_code"]),
    ("BR-CL-15", &["lines[].item.origin_country"]),
    ("BR-CL-13", &["lines[].item.classifications[].list_id"]),
    ("DK-R-003", &["lines[].item.classifications"]),
    ("BR-64 BR-CL-21", &["lines[].item.standard_id.scheme"]),
    // Supporting documents.
    ("BR-CL-24 PEPPOL-EN16931-CL001", &["attachments[].mime_code"]),
    ("DE-R-022 BR-DE-22", &["attachments[].filename"]),
    ("DE-R-T02 BR-TMP-2", &["attachments[].uri"]),
    ("GR-R-004-1 GR-R-008-2 GR-R-008-3 GR-S-008-1", &["attachments"]),
    ("GR-R-004-2 IS-R-008 IS-R-010", &["attachments[].id"]),
];

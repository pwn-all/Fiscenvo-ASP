//! Membership tests for ISO and UN code values used in the two releases.
//! Compact groups encode a common prefix followed by allowed final characters.
use super::rules::{Node, Rules};
use crate::ubl::{CAC, CBC, WS};
use peppol::xml::Document;

fn member(value: &str, groups: &str) -> bool {
    if !value.is_ascii() || value.len() < 2 {
        return false;
    }
    let (prefix, end) = value.split_at(value.len() - 1);
    groups
        .split_ascii_whitespace()
        .any(|g| g.strip_prefix(prefix).and_then(|s| s.strip_prefix(':')).is_some_and(|s| s.contains(end)))
}

/// ISO 3166-1 alone: the PINT list adds Northern Ireland and Kosovo.
pub(crate) fn iso_country(code: &str) -> bool {
    !matches!(code, "XI" | "1A") && country(code)
}

pub(super) fn country(code: &str) -> bool {
    member(
        code,
        "A:DEFGILMOQRSTUWXZ B:ABDEFGHIJLMNOQRSTVWYZ C:ACDFGHIKLMNORUVWXYZ D:EJKMOZ E:CEGHRST
        F:IJKMOR G:ABDEFGHILMNPQRSTUWY H:KMNRTU I:DELMNOQRST J:EMOP K:EGHIMNPRWYZ L:ABCIKRSTUVY
        M:ACDEFGHKLMNOPQRSTUVWXYZ N:ACEFGILOPRUZ O:M P:AEFGHKLMNRSTWY Q:A R:EOSUW S:ABCDEGHIJKLMNORSTVXYZ
        T:CDFGHJKLMNORTVWZ U:AGMSYZ V:ACEGINU W:FS X:I Y:ET Z:AMW 1:A",
    )
}

// Group ISO 4217 codes by final letter. Both pinned releases accept XXX.
fn currency(s: &str) -> bool {
    let [a, b, c] = s.as_bytes() else { return false };
    if *a == b'X' {
        return member(s, "XA:FGU XB:ABCD XC:DG XD:R XO:F XP:DFT XS:U XT:S XU:A XX:X");
    }
    let pairs = match c {
        b'A' => "AOMG",
        b'B' => "BOETPARUTH",
        b'C' => "CRSV",
        b'D' => "AEAMAUBBBHBMBNBSBZCADZFJGMGYHKIQJMJOKWKYLRLYMAMKNANZRSSBSGSRTNTTTWUSVEVN",
        b'E' => "CHCVSL",
        b'F' => "BICDCHCLDJGNHUKMRW",
        b'G' => "AWHTPYSDZW",
        b'H' => "CNUA",
        b'I' => "UY",
        b'K' => "CZDKISLAMMMWNOPGSE",
        b'L' => "ALBRGEHNLSMDSZ",
        b'M' => "BA",
        b'N' => "AFAZBTBYERMXMZNGPEPLROSTUS",
        b'O' => "NI",
        b'P' => "BWCLCOCUDOEGFKGBGILBMOPHSHSSSYTO",
        b'Q' => "GT",
        b'R' => "EUIDINIRKHLKMUMVMYNPOMPKQASASCYEZA",
        b'S' => "ARGHILKEKGSOTJTZUZVE",
        b'T' => "BDKZMNTMWS",
        b'U' => "COMRUY",
        b'V' => "BOMXVU",
        b'W' => "CHKPKRUYZM",
        b'X' => "UG",
        b'Y' => "CNJPTR",
        _ => return false,
    };
    pairs.as_bytes().as_chunks::<2>().0.contains(&[*a, *b])
}

fn icd(s: &str, legacy: bool) -> bool {
    s.len() == 4 && digits(s) && matches!(s.parse::<u16>(), Ok(2..=91 | 93..=102 | 104..=180 | 183..=248))
        || !legacy && matches!(s, "0249" | "0250" | "0251")
}

pub(crate) fn is_eas_scheme(s: &str) -> bool {
    eas(s, false)
}

/// Submission-policy validation for cross-border Peppol participant endpoints (non-`0235`):
/// requires a valid EAS scheme (never `0242` SPIS), 1..=50 graphic ASCII characters, and
/// scheme-specific length/checksum rules for major fixed-format ISO 6523 ICD schemes (e.g.
/// `0088` GS1 GLN requires exact 13 ASCII digits plus valid GS1 Mod-10 check digit).
pub(crate) fn valid_foreign_endpoint(scheme: &str, val: &str) -> bool {
    if scheme == "0242"
        || !is_eas_scheme(scheme)
        || val.is_empty()
        || val.len() > 50
        || !val.bytes().all(|b| b.is_ascii_graphic())
    {
        return false;
    }
    match scheme {
        "0088" => val.len() == 13 && checksum(val, true),
        "0002" => (val.len() == 9 || val.len() == 14) && digits(val),
        "0007" => val.len() == 10 && digits(val),
        "0106" => val.len() == 8 && digits(val),
        "0151" => {
            val.len() == 11
                && digits(val)
                && val
                    .bytes()
                    .zip([10, 1, 3, 5, 7, 9, 11, 13, 15, 17, 19])
                    .map(|(b, w)| i32::from(b - b'0') * w)
                    .sum::<i32>()
                    % 89
                    == 10
        }
        "0184" => val.len() == 10 && val.strip_prefix("DK").is_some_and(digits),
        "0192" => val.len() == 9 && checksum(val, false),
        "0201" => val.len() == 6 && val.bytes().all(|b| b.is_ascii_alphanumeric()),
        "0208" => {
            val.len() == 10
                && digits(val)
                && val.starts_with(['0', '1'])
                && val[..8].parse::<u32>().is_ok_and(|n| val[8..].parse() == Ok(97 - n % 97))
        }
        "0210" | "9907" => italian_tax(val),
        "0211" | "9906" => italian_vat_digits(val.strip_prefix("IT").or_else(|| val.strip_prefix("it")).unwrap_or(val)),
        _ => true,
    }
}

fn eas(s: &str, legacy: bool) -> bool {
    s.len() == 4
        && digits(s)
        && matches!(
            s.parse::<u16>(),
            Ok(
                2
                | 7
                | 9
                | 37
                | 60
                | 88
                | 96
                | 97
                | 106
                | 130
                | 135
                | 142
                | 151
                | 154
                | 158
                | 177
                | 183
                | 184
                | 188
                | 190..=193
                | 195
                | 196
                | 198..=202
                | 204
                | 208..=213
                | 215
                | 216
                | 218
                | 221
                | 230
                | 235
                | 240
                | 242
                | 244..=246
                | 248
                | 9910
                | 9913..=9915
                | 9918..=9920
                | 9922..=9953
                | 9957
                | 9959,
            )
        )
        || !legacy && s == "9960"
}

fn payment(s: &str) -> bool {
    s == "ZZZ"
        || matches!(s.as_bytes(), [b'Z', b'0', b'1'..=b'8'])
        || (!s.starts_with('0') && digits(s) && matches!(s.parse::<u8>(), Ok(1..=68 | 70 | 74..=78 | 91..=98)))
}

pub(super) fn charge_reason(s: &str) -> bool {
    member(s,"A:AJU C:ADGST D:L E:GPR F:CHI H:DH I:DFRS K:O L:1AF M:IL O:A P:ACL R:EFHV S:AGHMU T:TV V:12 W:H Y:Y
        AA:ACDEFHISTVYZ AB:ABCDFKLNRSTU AC:FGHIJKLMS AD:CEJKLMNOPQRTWYZ AE:ABCDFHIJKLMNOPSTUVWXYZ
        CA:BDEFIJKLMNOPQRSTUVWXYZ DA:BCDFGHIJKLMNOPQ FA:ABC GA:A HA:A IA:AB LA:AB MA:E NA:A PA:A PR:V RA:BCDF SA:ADEI TA:BC XA:A ZZ:Z")
}

fn classification(s: &str) -> bool {
    matches!(
        s.as_bytes(),
        [b'A' | b'B', b'A'..=b'Z']
            | [b'S', b'S' | b'T', b'A'..=b'Z']
            | [b'S', b'U', b'A'..=b'M']
            | [b'S', b'R', b'S'..=b'Z']
            | [b'T', b'S', b'N'..=b'U']
    ) || member(
        s,
        "C:CGLRV D:RW E:CFN EM:D F:S G:BNS GM:N H:S I:BNSTZ M:AFNP N:B O:N P:DLOV PP:I Q:S R:CNUY S:AGKNST T:G U:AP V:NPSX ZZ:Z",
    )
}

fn reference_scheme(s: &str) -> bool {
    if matches!(s.as_bytes(), [b'A', b'A'..=b'X', b'A'..=b'Z']) {
        return s <= "AXU"
            && !matches!(s, "ACM" | "ACS" | "ADH" | "ADR" | "ADS" | "AHW" | "ANZ" | "AOB" | "AOC" | "AXT");
    }
    member(s,"A:CEFPUV B:ACDEHMNORTW C:DGHKMNPRSTUVWZ D:ABILMQR E:ABDEINQRTX F:CFINOSTVX G:ACDN H:S I:ABILPSTV
        J:BE L:ABCIOS M:ABFGHRS N:AF O:HINPR P:BCDEFIKLPQRSWY R:ACEFRT S:ABDEFHIMNPQSWZ T:BEFILNP U:CNO V:ACMNPRSTV W:EMNRSY X:ACP
        BT:P CA:STUVWXYZ CB:AB CE:CD CF:EFO CK:N CM:R CN:O CO:F CR:N CS:T DA:N EE:P ER:N FL:W GD:N HW:B IC:AEO IN:BNO
        LA:NR LR:C MR:N MS:S MW:B PO:R RC:N RE:N SE:A SR:N ST:A TC:R TI:N UA:R UC:N UR:I VG:R VO:NR ZZ:Z")
}

// UN/ECE Recommendations 20 and 21. Numeric families have reserved gaps.
fn unit(s: &str) -> bool {
    if let &[family, tens @ b'0'..=b'9', ones @ b'0'..=b'9'] = s.as_bytes() {
        let n = (tens - b'0') * 10 + ones - b'0';
        return match family {
            b'A' => n >= 10 && !matches!(n,25|46|50..=52|57|58|60..=67|72|77..=83|92),
            b'B' => n >= 10 && !matches!(n, 36..=40 | 51 | 65),
            b'C' => n >= 10 && !matches!(n, 77 | 98),
            b'D' => (3..=95).contains(&n) && !matches!(n,5..=9|14|28|35|37..=40|64|66|67|70..=72|75|76|79|84|90|92),
            b'E' => n >= 1 && !matches!(n, 2..=6 | 11 | 13 | 24 | 26 | 29),
            b'F' => n >= 1 && n != 9,
            b'G' => n >= 1 && !matches!(n, 2 | 3 | 7 | 22),
            b'H' => n >= 3 && !matches!(n, 17 | 78 | 86 | 97),
            b'J' => n >= 10 && !matches!(n, 11 | 37 | 77 | 80 | 86 | 88 | 89 | 94),
            b'K' => n >= 10 && !matches!(n, 24 | 25 | 29 | 44 | 56 | 57 | 72),
            b'L' => n >= 10 && !matches!(n, 22 | 61 | 62 | 97),
            b'M' => n >= 10 && !matches!(n, 28 | 54),
            b'N' | b'P' => n >= 10,
            b'Q' => (10..=42).contains(&n),
            b'X' => matches!(n, 43 | 44),
            b'Z' => n == 11,
            _ => false,
        };
    }
    member(s,"1:01345I 2:01234578ABCGHIJKLMNPQRUXYZ 3:34578BC 4:01CGHKLMNOPQRTUWX 5:6789ABEJ 6:01 7:47 8:01579 9:1
       A:23456789ABDEHIKLQSYZ B:13478BP C:03789G D:1256BDGJNT E:4ABQ F:CFHLPRS G:23BEFJLMOPQV H:ACHM I:AEUV J:2EKM
       K:1236ABIJLORTWX L:2ADFHKMNOPRSY M:14579CD N:13AFLTUX O:ANT P:125DIOQRS Q:3ABR R:19HMPT S:34GQRWX T:03IP U:12BC V:AP W:2ABEGM X:1 Z:9PZ
       AC:RT AM:HP AN:N AP:Z AS:MU AT:M AW:G BA:R BF:T BH:P BI:L BL:DL BP:M BQ:L BT:U BU:AI CC:T CD:L CE:LN CG:M CK:G CL:FT CM:KQT CN:PT CO:U CT:GMN CU:R CW:AI
       DA:ADY DB:MW DE:C DL:T DM:AKOQT DP:CRT DR:AIL DT:N DW:T DZ:NP FA:HR FB:M FI:T FN:U FO:T FT:KQ GB:Q GD:W GF:I GG:R GI:ACIP GL:DIL GR:MNO GW:H HA:D HB:AX HD:W HE:A HG:M HI:U HK:M HL:T HM:OQT HP:A HT:Z HU:R HW:E
       IN:HKQ IS:D IU:G JN:T JO:U JP:S JW:L KA:T KB:A KC:C KD:W KE:L KG:MS KH:YZ KI:CP KJ:O KL:KX KM:AHKQT KN:IMST KP:AHOP KS:DH KT:N KU:R KV:ART KW:HNOSTY LA:C LB:RT LE:F LP:A LT:NR LU:BMX
       MA:HLMRW MB:EFR MC:U MG:M MH:Z MI:KLNOU MK:DMW ML:DT MM:KQT MN:DJ MO:N MP:A MQ:DHMSW MR:DMW MS:K MT:KQRSZ MV:A MW:H NA:R NC:L NE:W NI:LU NM:3IP NP:T NT:U OD:EGKM OH:M ON:Z OP:M OZ:AI
       PA:L PF:L PG:L PL:A PT:DILN QA:N QT:DILR RO:M RP:MS SA:N SC:OR SE:CT SI:E SM:3I SQ:R ST:CIKLNW SY:R TA:HN TI:CP TK:M TM:S TN:E TP:IR TQ:D TR:L TS:T TT:S VL:T WC:D WE:BE WH:R WS:D WT:T YD:KQ YR:D
       X1:ABDFGW X2:C X3:AH X4:ABCDFGH X5:HLM X6:HP X7:AB X8:ABC XA:ABCDEFGHIJLMPTV XB:4ABCDEFGHIJKLMNOPQRSTUVWXYZ XC:ABCDEFGHIJKLMNOPQRSTUVWXYZ XD:ABCGHIJKLMNPRSTUVWXY XE:CDEFGHIN XF:BCDEILOPRTWX XG:BILRUYZ XH:ABCGNR XI:ABCDEFGHKLNZ XJ:BCGRTY XK:GI XL:EGTUVZ XM:ABCERSTWX XN:AEFGSTUV XO:123456789ABCDEFGHIJKLMNPQRSTUVWXYZ XP:1234ABCDEFGHIJKLNOPRTUVXYZ XQ:ABCDFGHJKLMNPQRS XR:DGJKLOTZ XS:ABCDEHIKLMOPSTUVWXYZ XT:1BCDEGIKLNORSTUVWYZ XU:CN XV:AGIKLNOPQRSY XW:ABCDFGHJKLMNPQRSTUVWXYZ XX:ABCDFGHJK XY:ABCDFGHJKLMNPQRSTVWXYZ XZ:ABCDFGHJKLMNPQRSTUVWXYZ")
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn checksum(s: &str, gln: bool) -> bool {
    if !digits(s) {
        return false;
    }
    let mut reversed = s.bytes().rev().map(|b| u32::from(b - b'0'));
    let check = reversed.next().unwrap_or_default();
    let modulus = if gln { 10 } else { 11 };
    let mut sum = check;
    for (i, d) in reversed.enumerate() {
        let weight = if gln { 1 + 2 * ((i + 1) % 2) } else { 2 + i % 6 };
        sum = (sum + d * weight as u32) % modulus;
    }
    sum == 0 && (gln || s.bytes().any(|b| b != b'0'))
}

fn italian_tax(s: &str) -> bool {
    if s.len() == 11 {
        return digits(s);
    }
    s.len() == 16
        && s.bytes().enumerate().all(|(i, b)| match i {
            0..=5 | 8 | 15 => b.is_ascii_alphabetic(),
            11..=13 => true,
            _ => b.is_ascii_digit(),
        })
}
fn italian_vat(s: &str) -> bool {
    let Some(n) = s.strip_prefix("IT").or_else(|| s.strip_prefix("it")) else { return true };
    italian_vat_digits(n)
}

fn italian_vat_digits(n: &str) -> bool {
    n.len() == 11
        && digits(n)
        && n.bytes()
            .enumerate()
            .map(|(i, b)| {
                let d = (b - b'0') * (1 + (i % 2) as u8);
                u32::from(d / 10 + d % 10)
            })
            .sum::<u32>()
            % 10
            == 0
}

/// 1.0.4 puts the empty-element rule (ibr-079) late in its pattern: an empty element that an earlier rule of the
/// same pattern matches gets that rule instead.
fn claimed_before_empty_check(n: Node<'_>) -> bool {
    let p = n.parent();
    let (parent, grand, great) = (p.name(), p.parent().name(), p.parent().parent().name());
    let accounting = |x: &str| matches!(x, "AccountingSupplierParty" | "AccountingCustomerParty");
    let line = |x: &str| matches!(x, "InvoiceLine" | "CreditNoteLine");
    let scheme = n.attr("schemeID").is_some_and(|s| {
        matches!(s, "0088" | "0007" | "0192" | "0184" | "0208" | "0201" | "0210" | "9907" | "0211" | "9906" | "0151")
    });
    match n.name() {
        "EndpointID" => scheme || parent == "Party" && accounting(grand),
        "CompanyID" => scheme,
        "ID" => {
            scheme && parent == "PartyIdentification"
                || parent == "StandardItemIdentification" && grand == "Item" && line(great)
        }
        "Party" => accounting(parent),
        "PostalAddress" => parent == "Party" && accounting(grand) || parent == "TaxRepresentativeParty",
        "Address" => {
            parent == "DeliveryLocation" && grand == "Delivery"
                || parent == "FinancialInstitutionBranch" && grand == "PayeeFinancialAccount" && great == "PaymentMeans"
        }
        "ItemClassificationCode" => parent == "CommodityClassification" && grand == "Item" && line(great),
        "InvoicePeriod"
        | "PayeeParty"
        | "PaymentTerms"
        | "BillingReference"
        | "TaxRepresentativeParty"
        | "TaxCurrencyCode" => true,
        name => name.ends_with("BinaryObject"),
    }
}

impl Rules<'_> {
    fn identifier(&mut self, scheme: &str, raw: &str) {
        let s = raw.trim_matches(WS);
        match scheme {
            "0088" => self.require("ibr-068", checksum(s, true)),
            "0007" => self.require("ibr-127", s.len() == 10 && s.parse::<f64>().is_ok_and(|v| !v.is_nan())),
            "0192" => self.require("ibr-069", s.len() == 9 && checksum(s, false)),
            "0184" => self.require("ibr-070", raw.len() == 10 && raw.strip_prefix("DK").is_some_and(digits)),
            "0208" => self.require(
                "ibr-113",
                s.len() == 10
                    && digits(s)
                    && (self.legacy || s.starts_with(['0', '1']))
                    && s[..8].parse::<u32>().is_ok_and(|n| s[8..].parse() == Ok(97 - n % 97)),
            ),
            "0201" => self.require("ibr-114", s.len() == 6 && s.bytes().all(|b| b.is_ascii_alphanumeric())),
            "0210" | "9907" => self.require("ibr-115", italian_tax(s)),
            "0211" | "9906" => self.require("ibr-116", italian_vat(s)),
            "0151" => self.require(
                "ibr-120",
                s.len() == 11
                    && digits(s)
                    && s.bytes()
                        .zip([10, 1, 3, 5, 7, 9, 11, 13, 15, 17, 19])
                        .map(|(b, w)| i32::from(b - b'0') * w)
                        .sum::<i32>()
                        % 89
                        == 10,
            ),
            _ => {}
        }
    }
    pub fn codes(&mut self, doc: &Document) {
        self.section = "UBL values and code lists";
        for i in 0..doc.nodes.len() {
            let Some(el) = doc.element(i) else { continue };
            let n = Node::new(doc, i);
            let name = n.name();
            let parent = n.parent();
            if n.empty() && !(self.legacy && claimed_before_empty_check(n)) {
                self.require("ibr-079", false);
            }
            // 1.0.4 checks the seller's and buyer's postal addresses with earlier rules of the same pattern instead.
            let accounting = |x: &str| matches!(x, "AccountingSupplierParty" | "AccountingCustomerParty");
            if el.ns.as_deref() == Some(CAC)
                && (name == "PostalAddress"
                    && !(self.legacy && parent.name() == "Party" && accounting(parent.parent().name()))
                    || (!self.legacy
                        && name == "Address"
                        && parent.name() == "DeliveryLocation"
                        && parent.parent().name() == "Delivery"))
            {
                self.require(
                    "ibr-128-ae",
                    n.group("Country").value("IdentificationCode") != "AE"
                        || matches!(
                            n.value("CountrySubentity").as_str(),
                            "AUH" | "DXB" | "SHJ" | "UAQ" | "FUJ" | "AJM" | "RAK"
                        ),
                );
            }
            if el.ns.as_deref() != Some(CBC) {
                continue;
            }
            if let Some(scheme) = n.attr("schemeID") {
                let s = scheme.trim_matches(WS);
                let valid = icd(s, self.legacy);
                match (parent.name(), name) {
                    (_, "EndpointID") => self.require("ibr-cl-25", eas(s, self.legacy)),
                    ("PartyIdentification", "ID") => self.require(
                        "ibr-cl-10",
                        valid
                            || s == "SEPA"
                                && (parent.parent().name() == "PayeeParty"
                                    || parent.parent().parent().name() == "AccountingSupplierParty"),
                    ),
                    ("PartyLegalEntity", "CompanyID") => self.require("ibr-cl-11", valid),
                    ("StandardItemIdentification", "ID") => self.require("ibr-cl-21", valid),
                    ("DeliveryLocation", "ID") => self.require("ibr-cl-26", valid),
                    ("AdditionalDocumentReference" | "DocumentReference", "ID")
                        if parent.value("DocumentTypeCode") == "130" =>
                    {
                        self.require("ibr-cl-07", reference_scheme(s))
                    }
                    _ => {}
                }
                // In 1.0.5 an empty identifier gets only ibr-079 (the first rule of the same pattern).
                if (matches!(name, "EndpointID" | "CompanyID")
                    || name == "ID" && parent.name() == "PartyIdentification")
                    && (self.legacy || !n.empty())
                {
                    self.identifier(scheme, &n.text());
                }
            }
            match name {
                "DocumentCurrencyCode" => self.require("ibr-cl-04", currency(n.text().trim_matches(WS))),
                "TaxCurrencyCode" => self.require("ibr-cl-05", currency(n.text().trim_matches(WS))),
                "IdentificationCode" if parent.name() == "Country" => {
                    self.require("ibr-cl-14", country(n.text().trim_matches(WS)))
                }
                "IdentificationCode" if parent.name() == "OriginCountry" => {
                    self.require("ibr-cl-15", country(n.text().trim_matches(WS)))
                }
                "PaymentMeansCode" => self.require("ibr-cl-16", payment(n.text().trim_matches(WS))),
                "InvoicedQuantity" | "CreditedQuantity" | "BaseQuantity" => {
                    self.require("ibr-cl-23", n.attr("unitCode").is_none_or(|s| unit(s.trim_matches(WS))))
                }
                "ItemClassificationCode" => {
                    self.require("ibr-cl-13", n.attr("listID").is_none_or(|s| classification(s.trim_matches(WS))))
                }
                "DescriptionCode" if parent.name() == "InvoicePeriod" => self.require(
                    "ibr-005-ae",
                    matches!(
                        n.text().trim_matches(WS),
                        "DLY" | "WKY" | "Q15" | "MTH" | "Q45" | "Q60" | "QTR" | "YRL" | "HYR" | "OTH"
                    ),
                ),
                "NatureCode" => self.require(
                    "ibr-006-ae",
                    matches!(
                        n.text().trim_matches(WS),
                        "DL8.48.8.1" | "DL8.48.8.2" | "DL8.48.3.1" | "DL8.48.3.2" | "DL8.48.3.3"
                    ) || !self.legacy && n.text().trim_matches(WS) == "DL8.48.8.3",
                ),
                "IssueDate" | "DueDate" | "TaxPointDate" | "StartDate" | "EndDate" | "ActualDeliveryDate"
                | "ReceivedDate" | "InstallmentDueDate" => self.require(
                    "ibr-073",
                    n.text().len() == 10 || self.legacy && matches!(name, "ReceivedDate" | "InstallmentDueDate"),
                ),
                "ID" if matches!(parent.name(), "TaxCategory" | "ClassifiedTaxCategory") => {
                    let code = n.text();
                    self.require("ibr-139-ae", matches!(code.trim_matches(WS), "S" | "AE" | "Z" | "O" | "E" | "N"));
                    self.require("ibr-116-ae", !self.flags[2] || code.trim_matches(WS) == "N");
                    self.require(
                        "ibr-122-ae",
                        !self.scope
                            || matches!(code.trim_matches(WS), "O" | "E")
                            || self.legacy && code.trim_matches(WS) == "Z",
                    );
                }
                "CalculationRate" => {
                    let raw = n.text();
                    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
                    self.require(
                        "ibr-002-ae",
                        raw.split_once('.')
                            .map_or_else(|| digits(&raw), |(whole, f)| digits(whole) && digits(f) && f.len() <= 6),
                    );
                }
                "EmbeddedDocumentBinaryObject" => {
                    if self.legacy || !n.empty() {
                        self.require("ibr-074", n.attr("mimeCode").is_some());
                        self.require("ibr-075", n.attr("filename").is_some());
                    }
                    self.require(
                        "ibr-cl-24",
                        n.attr("mimeCode").is_none_or(|s| {
                            matches!(
                                s,
                                "application/pdf"
                                    | "image/png"
                                    | "image/jpeg"
                                    | "text/csv"
                                    | "application/xml"
                                    | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                                    | "application/vnd.oasis.opendocument.spreadsheet"
                            )
                        }),
                    );
                }
                "PaidAmount" | "PerUnitAmount" if self.legacy => {}
                "Amount"
                | "BaseAmount"
                | "PriceAmount"
                | "PaidAmount"
                | "PerUnitAmount"
                | "TaxAmount"
                | "TaxableAmount"
                | "LineExtensionAmount"
                | "TaxExclusiveAmount"
                | "TaxInclusiveAmount"
                | "AllowanceTotalAmount"
                | "ChargeTotalAmount"
                | "PrepaidAmount"
                | "PayableRoundingAmount"
                | "PayableAmount" => {
                    let s = n.attr("currencyID").unwrap_or_default();
                    self.require("ibr-cl-03", currency(s.trim_matches(WS)));
                    // The document currency as written; any amount within an item price extension is exempt.
                    let doc_currency = self.currency.clone();
                    let check = !n.within("ItemPriceExtension")
                        && (!matches!(name, "TaxAmount" | "TaxableAmount")
                            || parent.name() == "TaxSubtotal"
                                && parent.parent().field("TaxAmount").attr("currencyID")
                                    == Some(doc_currency.as_str()));
                    self.require("ibr-126", !check || s == doc_currency);
                }
                _ => {}
            }
        }
    }
}

#[test]
fn revision_and_boundary_codes() {
    for code in ["0249", "0250", "0251"] {
        assert!(!icd(code, true));
        assert!(icd(code, false));
    }
    assert!(eas("9960", false) && !eas("9960", true));
    assert!(currency("KWD") && currency("AED") && !currency("ZZZ"));
    assert!(unit("HUR") && unit("C62") && unit("XBX") && !unit("EUR"));
    assert!(checksum("4006381333931", true));
    assert!(!checksum("4006381333930", true));
}

/// Every code list against the official one (genericode) of each release, exactly: each listed code accepted and
/// every other value of the domain refused. Runs where the official artefacts are cached (`make pint-diff`,
/// `make official` download them); skipped otherwise.
#[test]
fn code_lists_equal_the_official_ones() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.cache/official");
    let alnum: Vec<char> = ('A'..='Z').chain('0'..='9').collect();
    let upper: Vec<char> = ('A'..='Z').collect();
    let words = |alphabet: &[char], lens: &[usize]| -> Vec<String> {
        let mut out = vec![String::new()];
        let mut all = Vec::new();
        for len in 1..=*lens.iter().max().unwrap() {
            out = out.iter().flat_map(|p| alphabet.iter().map(move |c| format!("{p}{c}"))).collect();
            if lens.contains(&len) {
                all.extend(out.iter().cloned());
            }
        }
        all
    };
    for version in ["1.0.5", "1.0.4"] {
        let dir = root.join(format!("pint-ae-{version}/trn-invoice/codelist"));
        if !dir.exists() {
            eprintln!("{} not cached, skipping", dir.display());
            return;
        }
        let list = |file: &str| -> std::collections::BTreeSet<String> {
            let text = std::fs::read_to_string(dir.join(file)).unwrap();
            text.split("<gc:Value ColumnRef=\"id\">")
                .skip(1)
                .map(|v| v.split("<gc:SimpleValue>").nth(1).unwrap().split('<').next().unwrap().trim().to_string())
                .collect()
        };
        let cases: [(&str, fn(&str) -> bool, Vec<String>); 4] = [
            ("ISO4217.gc", currency, words(&upper, &[3])),
            ("UNECERec20.gc", unit, words(&alnum, &[2, 3])),
            ("UNCL1153.gc", reference_scheme, words(&upper, &[2, 3])),
            ("UNCL7143.gc", classification, words(&upper, &[2, 3])),
        ];
        for (file, accepts, domain) in cases {
            let official = list(file);
            let wrong: Vec<&String> = official.iter().filter(|c| !accepts(c)).collect();
            assert!(wrong.is_empty(), "{version} {file}: official codes refused: {wrong:?}");
            // The executable rules are the oracle: the 1.0.4 Schematron's currency list has XXX, its genericode
            // file does not.
            let schematron_only = |c: &str| version == "1.0.4" && file == "ISO4217.gc" && c == "XXX";
            let extra: Vec<&String> =
                domain.iter().filter(|c| accepts(c) && !official.contains(*c) && !schematron_only(c)).collect();
            assert!(extra.is_empty(), "{version} {file}: accepted but not official: {extra:?}");
        }
        let countries = list("ISO3166.gc");
        for c in words(&upper, &[2]) {
            assert_eq!(country(&c), countries.contains(&c), "{version} ISO3166 {c}");
        }
    }
}

/// The PINT AE rules on an identifier by its scheme: one that is right, then one that is not.
#[test]
fn an_identifier_follows_the_rule_of_its_scheme() {
    let fixture = include_str!("../../tests/fixtures/invoice.xml");
    let broken = |scheme: &str, value: &str| -> Vec<String> {
        let buyer = "schemeID=\"0235\">1007654321</cbc:EndpointID>";
        assert!(fixture.contains(buyer));
        let xml = fixture.replace(buyer, &format!("schemeID=\"{scheme}\">{value}</cbc:EndpointID>"));
        let (u, doc) = crate::ubl::read(&xml).unwrap();
        crate::pint::check(crate::pint::CURRENT, &u, &doc).into_iter().map(|v| v.rule).collect()
    };
    for (rule, scheme, right, wrong) in [
        ("ibr-068", "0088", "4006381333931", "4006381333930"),
        ("ibr-127", "0007", "5560360793", "556036079"),
        ("ibr-069", "0192", "991825827", "991825828"),
        ("ibr-070", "0184", "DK13585628", "1358562800"),
        ("ibr-113", "0208", "0202239951", "0202239952"),
        ("ibr-114", "0201", "UFABCD", "UFABC"),
        ("ibr-115", "0210", "RSSMRA85T10A562S", "RSSMRA85T10A56"),
        ("ibr-116", "0211", "IT00743110157", "IT00743110158"),
        ("ibr-120", "0151", "51824753556", "51824753557"),
    ] {
        assert!(!broken(scheme, right).iter().any(|r| r == rule), "{rule}: {right}");
        assert!(broken(scheme, wrong).iter().any(|r| r == rule), "{rule}: {wrong}");
    }
}

#[test]
fn identifier_check_digits() {
    // Norway's organisation number (mod 11): DFØ, a Peppol participant since 2012.
    assert!(checksum("991825827", false) && !checksum("991825828", false) && !checksum("000000000", false));
    assert!(!checksum("99182582X", false));
    // Italy: partita IVA (Luhn-like) with or without the IT prefix; codice fiscale shape.
    assert!(italian_vat("IT00743110157") && italian_vat("it00488410010") && italian_vat("00743110157"));
    assert!(!italian_vat("IT00743110158") && !italian_vat("IT0074311015") && !italian_vat("ITABCDEFGHIJK"));
    assert!(italian_tax("00743110157") && italian_tax("RSSMRA85T10A562S"));
    assert!(!italian_tax("RSSMRA85T10A56") && !italian_tax("1SSMRA85T10A562S") && !italian_tax("RSSMRA85T1XA562S"));
    // Cross-border submission policy (`valid_foreign_endpoint`) enforces strict 11-digit Italian VAT check
    // with or without IT/it prefix for 0211 and 9906, rejecting bogus short values like 0211:0 / 9906:0.
    assert!(valid_foreign_endpoint("0211", "IT00743110157"));
    assert!(valid_foreign_endpoint("0211", "it00488410010"));
    assert!(valid_foreign_endpoint("0211", "00743110157"));
    assert!(!valid_foreign_endpoint("0211", "0"));
    assert!(!valid_foreign_endpoint("9906", "0"));
    assert!(!valid_foreign_endpoint("0211", "00743110158"));
    assert!(!valid_foreign_endpoint("0211", "IT00743110158"));
    assert!(!valid_foreign_endpoint("0211", "XX00743110157"));
    assert!(!valid_foreign_endpoint("0211", "0074311015"));
    assert!(italian_vat_digits("00743110157") && !italian_vat_digits("0") && !italian_vat_digits("00743110158"));
    // The other schemes with a form of their own; one right, then wrong by a digit, a letter or the length.
    for (scheme, right, wrong) in [
        ("0002", &["552100554", "55210055400013"][..], &["5521005540", "55210055A"][..]),
        ("0007", &["5560360793"], &["556036079", "55603607AB"]),
        ("0088", &["4006381333931"], &["4006381333930", "400638133393"]),
        ("0106", &["39013481"], &["3901348", "3901348A"]),
        ("0151", &["51824753556"], &["51824753557", "5182475355", "5182475355A"]),
        ("0184", &["DK13585628"], &["13585628", "DK1358562A", "DK135856280"]),
        ("0192", &["991825827"], &["991825828"]),
        ("0201", &["UFABCD"], &["UFABC", "UF-BCD"]),
        ("0208", &["0202239951"], &["0202239952", "2202239951", "020223995"]),
        ("0210", &["RSSMRA85T10A562S"], &["RSSMRA85T10A56"]),
        ("9914", &["ATU12345678"], &["", "ATU 12345678"]),
        ("0242", &[], &["000001"]),
        ("0000", &[], &["1"]),
    ] {
        for v in right {
            assert!(valid_foreign_endpoint(scheme, v), "{scheme}:{v}");
        }
        for v in wrong {
            assert!(!valid_foreign_endpoint(scheme, v), "{scheme}:{v}");
        }
    }
    // Payment means (UNCL4461 subset of the releases).
    assert!(payment("30") && payment("58") && payment("ZZZ") && payment("Z01"));
    assert!(!payment("0") && !payment("030") && !payment("69") && !payment("99") && !payment("Z09"));
}

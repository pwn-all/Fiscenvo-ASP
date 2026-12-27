//! The form of participant identifiers by scheme: what the OpenPeppol code list 9.8 ("Participant identifier
//! schemes", validation rules and structure) and the functions of the official Schematron (BIS Billing 3.1.0: `u:gln`,
//! `u:mod11`, `u:mod97-0208`, `u:checkSEOrgnr`, `u:abn`, `u:check-lux-0240`) say, and nothing more. A mistyped number
//! is refused when it is claimed; whether the number is the claimant's is for the operator to verify.
//!
//! A scheme for which neither gives a rule (the national VAT schemes among them) is not checked here.

/// The digits of an all-digit string of this length.
fn digits(s: &str, len: usize) -> Option<Vec<u32>> {
    (s.len() == len && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.bytes().map(|b| u32::from(b - b'0')).collect())
}

fn weighted(d: &[u32], weights: &[u32]) -> u32 {
    d.iter().zip(weights).map(|(d, w)| d * w).sum()
}

/// `(11 - sum mod 11) mod 11` is the check digit; a remainder of 1 has none, so no such number exists.
fn mod11(d: &[u32], weights: &[u32]) -> bool {
    (11 - weighted(d, weights) % 11) % 11 == d[weights.len()]
}

/// Luhn, from the right.
fn luhn(d: &[u32]) -> bool {
    let double = |x: u32| if x > 4 { 2 * x - 9 } else { 2 * x };
    d.iter().rev().enumerate().map(|(i, x)| if i % 2 == 1 { double(*x) } else { *x }).sum::<u32>() % 10 == 0
}

/// Japan's corporate number: the first digit is `9 - (sum of the others, 1 and 2 alternating from the right) mod 9`.
fn japan(s: &str) -> bool {
    digits(s, 13).is_some_and(|d| {
        let sum: u32 = d[1..].iter().rev().enumerate().map(|(i, x)| x * (1 + i as u32 % 2)).sum();
        9 - sum % 9 == d[0]
    })
}

fn estonia(d: &[u32]) -> bool {
    let check = |from: usize| (0..7).map(|i| ((i + from) % 9 + 1) as u32 * d[i]).sum::<u32>() % 11;
    let c = match check(0) {
        10 => check(2) % 10,
        c => c,
    };
    matches!(d[0], 1 | 7 | 8 | 9) && c == d[7]
}

fn luxembourg(d: &[u32]) -> bool {
    let kind = d[4] * 10 + d[5];
    let remainder = weighted(d, &[5, 4, 3, 2, 7, 6, 5, 4, 3, 2]) % 11;
    let first = (11 - remainder) % 11;
    let second = (12 - remainder) % 11;
    (20..=99).contains(&kind) && (d[10] == first || kind == 24 && d[10] == second)
}

fn alphanumeric(s: &str, len: std::ops::RangeInclusive<usize>) -> bool {
    len.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// `DE` and nine digits, then an optional `-` and five digits, then an optional `.` and 1 to 8 characters.
fn german_economic_id(s: &str) -> bool {
    let (number, suffix) = s.split_once('.').map_or((s, None), |(n, x)| (n, Some(x)));
    let (number, feature) = number.split_once('-').map_or((number, None), |(n, f)| (n, Some(f)));
    number.strip_prefix("DE").is_some_and(|n| digits(n, 9).is_some())
        && feature.is_none_or(|f| digits(f, 5).is_some())
        && suffix.is_none_or(|x| alphanumeric(x, 1..=8))
}

/// 2 to 12 digits, an optional part of up to 30 characters, two check digits, joined by hyphens.
fn leitweg_id(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    let (coarse, fine, check) = match parts[..] {
        [c, k] => (c, "", k),
        [c, f, k] => (c, f, k),
        _ => return false,
    };
    let number = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    (2..=12).contains(&coarse.len())
        && number(coarse)
        && (fine.is_empty() || alphanumeric(fine, 1..=30))
        && check.len() == 2
        && number(check)
}

/// What a value of this scheme must look like, when it does not. Letters count in either case, as participant
/// identifiers do.
pub fn check(scheme: &str, value: &str) -> Result<(), &'static str> {
    let v = value.to_ascii_uppercase();
    let is = |len: usize, rule: fn(&[u32]) -> bool| digits(&v, len).is_some_and(|d| rule(&d));
    let any = |_: &[u32]| true;
    let after = |prefix: &str, len: usize, rule: fn(&[u32]) -> bool| {
        v.strip_prefix(prefix).and_then(|n| digits(n, len)).is_some_and(|d| rule(&d))
    };
    let (ok, expected) = match scheme {
        // La Poste's establishments have no check digit in their last five: the company's part is checked.
        "0002" => {
            (is(9, luhn) || is(14, |d| luhn(&d[..9])), "a SIREN (9 digits) or SIRET (14 digits) with its check digit")
        }
        "0007" => (is(10, luhn), "10 digits with their check digit, without a hyphen"),
        "0009" => (is(14, any), "14 digits"),
        "0060" => (is(9, any), "9 digits"),
        "0088" => (
            is(13, |d| weighted(d, &[1, 3, 1, 3, 1, 3, 1, 3, 1, 3, 1, 3, 1]).is_multiple_of(10)),
            "a GLN: 13 digits with their check digit",
        ),
        "0096" => (is(10, any), "10 digits"),
        "0106" => (is(8, any), "8 digits"),
        "0151" => (
            is(11, |d| (weighted(d, &[10, 1, 3, 5, 7, 9, 11, 13, 15, 17, 19]) + 89 - 10).is_multiple_of(89)),
            "an ABN: 11 digits with their check digits",
        ),
        "0158" => (
            // The register's own rule for remainders 0 and 1 is not in the code list; both digits it can mean pass.
            is(8, |d| {
                let r = weighted(d, &[8, 7, 6, 5, 4, 3, 2]) % 11;
                d[7] == (11 - r) % 10 || r == 0 && d[7] == 0
            }),
            "8 digits with their check digit",
        ),
        "0183" => (after("CHE", 9, |d| mod11(d, &[5, 4, 3, 2, 7, 6, 5, 4])), "CHE and 9 digits with their check digit"),
        // No check digit in the code list: numbers without one are issued.
        "0184" => (is(8, |d| d[0] != 0), "8 digits, without DK"),
        "0188" => (japan(&v), "a corporate number: 13 digits with their check digit"),
        "0190" => (is(20, any), "an OIN: 20 digits"),
        "0191" => (is(8, estonia), "8 digits with their check digit"),
        // The code list prints seven weights for eight digits; the Schematron has all eight.
        "0192" => (
            is(9, |d| d.iter().any(|x| *x != 0) && mod11(d, &[3, 2, 7, 6, 5, 4, 3, 2])),
            "9 digits with their check digit",
        ),
        // IMDA's registration guide (2026-12-07): SGUEN, SGUXN, SGGST and SGTST, of which the code list's rule has one.
        "0195" => (v.starts_with("SG") && alphanumeric(&v, 6..=30), "SGUEN and the UEN, like SGUEN198304567K"),
        "0196" => (is(10, |d| mod11(d, &[3, 2, 7, 6, 5, 4, 3, 2])), "a kennitala: 10 digits, without a hyphen"),
        "0198" => (
            after("DK", 8, |d| weighted(d, &[2, 7, 6, 5, 4, 3, 2, 1]).is_multiple_of(11)),
            "DK and 8 digits with their check digit",
        ),
        "0199" => (
            alphanumeric(&v, 20..=20)
                && v.bytes().fold(0u32, |r, b| {
                    let n = if b.is_ascii_digit() { u32::from(b - b'0') } else { u32::from(b - b'A') + 10 };
                    (r * if n > 9 { 100 } else { 10 } + n) % 97
                }) == 1,
            "an LEI: 20 characters with their check digits",
        ),
        "0200" => (
            // A remainder of 10 goes to a second round that the code list does not describe: not checked.
            is(9, |d| matches!(weighted(d, &[1, 2, 3, 4, 5, 6, 7, 8]) % 11, r if r == 10 || r == d[8])),
            "9 digits with their check digit",
        ),
        "0201" => (alphanumeric(&v, 6..=6), "6 letters and digits"),
        "0204" => (leitweg_id(&v), "a Leitweg-ID, like 991-33333TEST-33"),
        "0208" => (
            is(10, |d| {
                let n = |r: &[u32]| r.iter().fold(0, |n, x| n * 10 + x);
                d[0] < 2 && 97 - n(&d[..8]) % 97 == n(&d[8..])
            }),
            "an enterprise number: 10 digits starting with 0 or 1, with their check digits",
        ),
        "0211" => (after("IT", 11, luhn), "IT and 11 digits with their check digit"),
        "0216" => (
            v.strip_prefix("0037").and_then(|r| r.split_at_checked(8)).is_some_and(|(id, unit)| {
                digits(id, 8).is_some_and(|d| mod11(&d, &[7, 9, 10, 5, 8, 4, 2]))
                    && (unit.is_empty() || alphanumeric(unit, 1..=5))
            }),
            "0037, the 8 digits of the business ID without a hyphen, and at most 5 more characters",
        ),
        "0218" => (is(9, any) || is(11, any), "9 or 11 digits"),
        "0221" => (v.strip_prefix('T').is_some_and(japan), "T and 13 digits with their check digit"),
        // MDEC, "Malaysia Peppol ID" 1.8.
        "0230" => (
            v.split_at_checked(2)
                .is_some_and(|(k, n)| digits(k, 2).is_some_and(|d| d != [0, 0]) && alphanumeric(n, 1..=48)),
            "two digits for the kind of number (01: SSM) and the number, like 01201901123456",
        ),
        "0240" => (is(11, luxembourg), "a matricule: 11 digits with their check digit"),
        "0244" => (is(13, any), "13 digits"),
        "0245" => (
            is(10, |d| (1..=7).contains(&d[0]) && d.iter().fold(0, |r, x| (r * 10 + x) % 11) == 0),
            "a DIČ: 10 digits, divisible by 11",
        ),
        "0246" => (german_economic_id(&v), "DE and 9 digits, like DE123456789 or DE123456789-00001.HQ"),
        // The last one may be an X (PINT OM 1.0.2, IBR-182-OM).
        "0248" => (
            after("OM", 10, any)
                || v.strip_suffix('X').is_some_and(|v| v.strip_prefix("OM").is_some_and(|n| digits(n, 9).is_some())),
            "OM and 10 digits, the last of which may be an X",
        ),
        // The Schematron's format (BIS Billing 3.1.0, PEPPOL-COMMON-R056).
        "9944" => (
            v.strip_prefix("NL")
                .and_then(|r| r.split_once('B'))
                .is_some_and(|(n, b)| digits(n, 9).is_some() && digits(b, 2).is_some()),
            "a Dutch VAT number, like NL123456789B01",
        ),
        _ => (true, ""),
    };
    if ok { Ok(()) } else { Err(expected) }
}

#[cfg(test)]
mod tests {
    use super::check;

    /// Right ones are the code list's own examples, the registers' published ones or well-known companies'; each
    /// wrong one differs in a digit, the length or the form.
    #[test]
    fn every_scheme_with_a_rule() {
        for (scheme, right, wrong) in [
            (
                "0002",
                &["784301772", "78430177200025", "35600000000048"][..],
                &["784301773", "78430177", "78430177A"][..],
            ),
            ("0007", &["2120000787", "5560360793"], &["2120000788", "556036-0793", "556036079"]),
            ("0009", &["78430177200025"], &["7843017720002"]),
            ("0060", &["812810734"], &["81281073", "81281073X"]),
            ("0088", &["1548079098355", "4006381333931"], &["1548079098356", "154807909835"]),
            ("0096", &["1234567890"], &["123456789"]),
            ("0106", &["12345678"], &["1234567", "1234567X"]),
            ("0151", &["51824753556"], &["51824753557", "5182475355"]),
            ("0158", &["31322832", "35757442"], &["31322833", "3132283"]),
            ("0183", &["CHE116281710", "che116281710"], &["CHE116281711", "116281710"]),
            ("0184", &["12345678"], &["DK12345678", "02345678"]),
            ("0188", &["7000012050002"], &["8000012050002", "700001205000"]),
            ("0190", &["00000001820029336000"], &["0000000182002933600"]),
            ("0191", &["10137025"], &["10137026", "20137025"]),
            ("0192", &["991825827", "745707327"], &["991825828", "000000000", "99182582"]),
            (
                "0195",
                &["SGUEN198304567K", "sguenT08GB0001A", "SGUXN198304567K001"],
                &["198304567K", "SGUEN 198304567K"],
            ),
            ("0196", &["5402697509"], &["5402697519", "540269-7509"]),
            ("0198", &["DK13585628"], &["DK13585629", "13585628"]),
            ("0199", &["529900T8BM49AURSDO55"], &["529900T8BM49AURSDO56", "529900T8BM49AURSDO5"]),
            ("0200", &["111963319"], &["111963318", "11196331"]),
            ("0201", &["UFABCD"], &["UFABC", "UF-BCD"]),
            (
                "0204",
                &["991-33333TEST-33", "04011000-12345-03", "991-01"],
                &["991", "9-33", "991-33333TEST-3", "991-a_b-33", "a91-1-33"],
            ),
            ("0208", &["0202239951"], &["0202239952", "2202239951", "202239951"]),
            ("0211", &["IT00743110157"], &["IT00743110158", "00743110157"]),
            (
                "0216",
                &["003704944842", "003704944842TST01"],
                &["003704944843", "04944842", "003704944842TST012", "0037049448-2"],
            ),
            ("0218", &["40003032949", "123456789"], &["4000303294"]),
            ("0221", &["T7000012050002"], &["7000012050002", "T7000012050003"]),
            ("0230", &["01201901123456"], &["201901123456X-", "0120190112345-", "01", "é1", "00201901123456"]),
            (
                "0240",
                &["20102453205", "20102453206", "19992222223"],
                &["20102453207", "19992222224", "20101053205", "2010245320"],
            ),
            ("0244", &["2510112345678"], &["251011234567"]),
            ("0245", &["2020317068"], &["2020317069", "8020317069", "202031706"]),
            (
                "0246",
                &["DE123456789", "DE123456789-00001", "DE123456789-00001.HQ", "DE123456789.HQ"],
                &["123456789", "DE123456789-1", "DE123456789."],
            ),
            ("0248", &["OM1100003554", "om1100003554", "OM110000355X"], &["1100003554", "OM110000355", "OM11000035X"]),
            ("9944", &["NL123456789B01"], &["123456789B01", "NL123456789"]),
            ("9925", &["BE0202239951", "no rule in the list"], &[]),
        ] {
            for v in right {
                assert_eq!(check(scheme, v), Ok(()), "{scheme}:{v}");
            }
            for v in wrong {
                assert!(check(scheme, v).is_err(), "{scheme}:{v}");
            }
        }
    }

    /// One wrong digit is always found where the check digit is a mod 11 with distinct weights or a Luhn.
    #[test]
    fn a_wrong_digit_is_found() {
        for (scheme, right) in [
            ("0007", "2120000787"),
            ("0088", "1548079098355"),
            ("0151", "51824753556"),
            ("0192", "991825827"),
            ("0208", "0202239951"),
            ("0245", "2020317068"),
        ] {
            for i in 0..right.len() {
                for c in b'0'..=b'9' {
                    let mut v = right.as_bytes().to_vec();
                    v[i] = c;
                    let v = String::from_utf8(v).unwrap();
                    assert_eq!(check(scheme, &v).is_ok(), v == right, "{scheme}:{v}");
                }
            }
        }
    }
}

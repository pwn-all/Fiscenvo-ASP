//! Legal and operational deadlines (checked 16 December 2026):
//!
//! * Transmission: an e-invoice or e-credit note must be issued and transmitted within 14 Business Days from the
//!   Date of Business Transaction (MD 243/2025 Art. 6(5) as replaced by MD 197/2026, in force 1 October 2026).
//!   A Business Day is any day except weekends and official holidays of the Federal Government (MD 243/2025
//!   Art. 1); the UAE federal weekend is Saturday and Sunday; the holidays change every year
//!   (`BUSINESS_HOLIDAYS`). The Date of Business Transaction is the earlier of the transaction and the payment,
//!   which the invoice does not always carry; its issue date is never earlier, so a document late by its issue
//!   date is late. A late document is still sent and reported (the obligation stays the issuer's), with a note.
//! * Reporting to the FTA: UAE PASR (2025.06.10, Annexure Items 2, 3, 4) mandates C2 send the Tax Data Document
//!   (TDD) to C5 within 15 minutes for domestic, cross-border, and no-exchange scenarios (`FTA_REPORTING_DEADLINE_MINUTES`,
//!   default `15`; backwards-compatible `FTA_REPORTING_DEADLINE_HOURS`), alerting through `asp_fta_reports_overdue`.
//! * Message Level Status (MLS): UAE PASR (2025.06.10, Annexure Item 1) mandates MLS receipt by C2 within 10 minutes
//!   of C2 transmission (`MLS_DEADLINE_MINUTES`, default `10`; C3 grace delay `MLS_GRACE_SECONDS`, default `300`),
//!   alerting through `asp_mls_overdue`.
//! * Transaction log and archive retention: UAE PASR (2025.06.10, Annexure Item 5) mandates 7 years (`RETENTION_YEARS`,
//!   default and minimum `7`).

use time::{Date, Weekday};

/// The last day a document of a transaction on `from` may be transmitted: `days` Business Days after it; None
/// past the last date there is (an issue date near 9999-12-31).
pub fn last_business_day(from: Date, days: u32, holidays: &[Date]) -> Option<Date> {
    let mut d = from;
    let mut left = days;
    while left > 0 {
        d = d.next_day()?;
        if !matches!(d.weekday(), Weekday::Saturday | Weekday::Sunday) && !holidays.contains(&d) {
            left -= 1;
        }
    }
    Some(d)
}

/// Whether a document issued on `issue_date` (YYYY-MM-DD) and transmitted on `today` is past the transmission
/// deadline; `None` when the date does not parse or the deadline is past the calendar.
pub fn transmitted_late(issue_date: &str, today: Date, days: u32, holidays: &[Date]) -> Option<Date> {
    let fmt = time::macros::format_description!("[year]-[month]-[day]");
    let issued = Date::parse(issue_date, fmt).ok()?;
    let last = last_business_day(issued, days, holidays)?;
    (today > last).then_some(last)
}

/// `BUSINESS_HOLIDAYS`: comma-separated dates (YYYY-MM-DD).
pub fn parse_holidays(v: &str) -> Result<Vec<Date>, String> {
    let fmt = time::macros::format_description!("[year]-[month]-[day]");
    v.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Date::parse(s, fmt).map_err(|_| format!("BUSINESS_HOLIDAYS: {s} is not a date (YYYY-MM-DD)")))
        .collect()
}

#[cfg(test)]
mod tests {
    use time::macros::date;

    use super::*;

    #[test]
    fn fourteen_business_days_skip_weekends_and_holidays() {
        // Thursday 2027-01-07: 14 business days later is Wednesday 2027-01-27 (two weekends skipped).
        assert_eq!(last_business_day(date!(2027 - 01 - 07), 14, &[]), Some(date!(2027 - 01 - 27)));
        // A holiday in between moves it one business day.
        assert_eq!(last_business_day(date!(2027 - 01 - 07), 14, &[date!(2027 - 01 - 12)]), Some(date!(2027 - 01 - 28)));
        // A Friday transaction: the count starts on Monday.
        assert_eq!(last_business_day(date!(2027 - 01 - 08), 1, &[]), Some(date!(2027 - 01 - 11)));
        // Past the last date there is: no deadline, not a panic.
        assert_eq!(last_business_day(date!(9999 - 12 - 31), 14, &[]), None);
        assert_eq!(transmitted_late("9999-12-31", date!(2027 - 01 - 07), 14, &[]), None);
        assert_eq!(transmitted_late("2027-01-07", date!(2027 - 01 - 27), 14, &[]), None);
        assert_eq!(transmitted_late("2027-01-07", date!(2027 - 01 - 28), 14, &[]), Some(date!(2027 - 01 - 27)));
        assert_eq!(transmitted_late("07/01/2027", date!(2027 - 03 - 01), 14, &[]), None);
        assert_eq!(parse_holidays("2027-01-01, 2027-12-02").unwrap(), [date!(2027 - 01 - 01), date!(2027 - 12 - 02)]);
        assert!(parse_holidays("2027-13-01").is_err());
        assert!(parse_holidays("").unwrap().is_empty());
    }
}

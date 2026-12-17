//! Monthly Peppol Reporting: every transmission is recorded; after each month the TSR and EUSR are built
//! (crate `peppol::reporting`) and sent over Peppol to OpenPeppol, within the 15 days the operational
//! guideline allows.

use peppol::reporting::{self, Transmission};
use peppol::sbdh::{self, Header, Id};
use uuid::Uuid;

use crate::AppState;
use crate::jobs::Outcome;
use crate::transport;

pub const JOB: (&str, i32) = ("peppol_report", 30);

/// Records an outgoing transmission, in the transaction that records its result (so a retry cannot count it
/// twice).
pub async fn record_tx_in(
    conn: &mut sqlx::PgConnection,
    peer: &str,
    doctype: &Id,
    process: &Id,
    c1: Option<&str>,
    end_user: Option<(&str, &str)>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO transmissions (direction, other_ap, doctype, process, c1_country, end_user, end_user_country) VALUES ('tx', $1, $2, $3, $4, $5, $6)",
    )
    .bind(peer)
    .bind(doctype.uri())
    .bind(process.uri())
    .bind(c1)
    .bind(end_user.map(|e| e.0))
    .bind(end_user.map(|e| e.1))
    .execute(conn)
    .await?;
    Ok(())
}

/// Records an incoming transmission that has no end user (an MLS).
pub async fn record_rx_in(conn: &mut sqlx::PgConnection, peer: &str, h: &Header) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO transmissions (direction, other_ap, doctype, process, c1_country) VALUES ('rx', $1, $2, $3, $4)",
    )
    .bind(peer)
    .bind(h.document_type.uri())
    .bind(h.process.uri())
    .bind(&h.country_c1)
    .execute(conn)
    .await?;
    Ok(())
}

/// First and last day of the month `period` (YYYY-MM).
pub fn month(period: &str) -> Option<(time::Date, time::Date)> {
    let (y, m) = period.split_once('-')?;
    let month = time::Month::try_from(m.parse::<u8>().ok()?).ok()?;
    let start = time::Date::from_calendar_date(y.parse().ok()?, month, 1).ok()?;
    let end = time::Date::from_calendar_date(start.year(), month, start.month().length(start.year())).ok()?;
    Some((start, end))
}

/// The TSR and EUSR for a month, from the recorded transmissions: counted by the primary (a replica may lag
/// behind the month's last transmissions), grouped there (one row per distinct combination, not per message).
pub async fn build(st: &AppState, period: &str) -> Result<(String, String), String> {
    let (start, end) = month(period).ok_or("period is YYYY-MM")?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(String, String, String, String, String, Option<String>, Option<String>, Option<String>, Option<String>, i64)> = sqlx::query_as(
        "SELECT direction, other_ap, doctype, process, transport, c1_country, c4_country, end_user, end_user_country, count(*)
         FROM transmissions WHERE at >= $1 AND at < $2 GROUP BY 1, 2, 3, 4, 5, 6, 7, 8, 9",
    )
    .bind(start.midnight().assume_utc())
    .bind(end.next_day().ok_or("date overflow")?.midnight().assume_utc())
    .fetch_all(&st.db)
    .await
    .map_err(|e| e.to_string())?;
    let txs: Vec<Transmission> = rows
        .into_iter()
        .filter_map(|(dir, ap, dt, pr, tp, c1, c4, user, user_c, n)| {
            Some(Transmission {
                incoming: dir == "rx",
                other_ap: ap,
                doctype: Id::parse(&dt)?,
                process: Id::parse(&pr)?,
                transport: tp,
                c1_country: c1,
                c4_country: c4,
                end_user: user.map(|u| (u, user_c.unwrap_or_else(|| "AE".into()))),
                count: n as u64,
            })
        })
        .collect();
    let reporter = st.ap_cert.common_name().unwrap_or_default();
    let (s, e) = (start.to_string(), end.to_string());
    Ok((reporting::tsr(&reporter, &s, &e, &txs), reporting::eusr(&reporter, &s, &e, &txs)))
}

/// A month's reports are built this long into the next month: transmissions recorded in transactions that were
/// still open at midnight are in by then (the guideline allows 15 days).
pub const BUILD_DELAY_SECS: i64 = 2 * 3600;

/// Queues last month's report once (called daily).
pub async fn schedule(st: &AppState) -> Result<(), sqlx::Error> {
    let mut tx = st.db.begin().await?;
    schedule_in(&mut tx).await?;
    tx.commit().await?;
    st.wake.notify_one();
    Ok(())
}

/// [`schedule`] in the caller's transaction: the period row and its job together, or neither (a period row
/// without a job is never sent); a period already queued is left alone. Last month by the database's clock (UTC),
/// not this worker's; built [`BUILD_DELAY_SECS`] later.
pub async fn schedule_in(tx: &mut sqlx::PgConnection) -> Result<bool, sqlx::Error> {
    let id = Uuid::new_v4();
    let fresh = sqlx::query(
        "INSERT INTO peppol_reports (id, period) VALUES ($1, to_char((now() AT TIME ZONE 'UTC') - interval '1 month', 'YYYY-MM'))
         ON CONFLICT (period) DO NOTHING",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if fresh {
        crate::pipeline::enqueue_in(tx, JOB, id, BUILD_DELAY_SECS).await?;
    }
    Ok(fresh)
}

/// Builds and sends both reports for a queued period. A database that does not answer is a retry, never "sent";
/// the period is marked sent in the transaction that ends the job.
pub async fn send(st: &AppState, job: &crate::jobs::Job) -> Outcome {
    let id = job.ref_id;
    let row: Option<(String, Option<time::OffsetDateTime>)> =
        match sqlx::query_as("SELECT period, sent_at FROM peppol_reports WHERE id = $1")
            .bind(id)
            .fetch_optional(&st.db)
            .await
        {
            Ok(r) => r,
            Err(e) => return crate::jobs::db(e),
        };
    let Some((period, None)) = row else { return Outcome::Done };
    let (tsr, eusr) = match build(st, &period).await {
        Ok(v) => v,
        Err(e) => return Outcome::Retry(e),
    };
    let sender = Id::participant(&format!("0242:{}", st.spid));
    let receiver = Id::participant(&st.cfg.peppol_reporting_receiver);
    for (xml, doctype, ns, root) in [
        (tsr, reporting::tsr_document_type(), reporting::TSR_NS, "TransactionStatisticsReport"),
        (eusr, reporting::eusr_document_type(), reporting::EUSR_NS, "EndUserStatisticsReport"),
    ] {
        let h = Header {
            sender: sender.clone(),
            receiver: receiver.clone(),
            document_type: doctype.clone(),
            process: reporting::process(),
            // Stable per period and report, so a retry after a lost receipt is recognisable.
            instance_id: Uuid::new_v5(&id, root.as_bytes()).to_string(),
            standard: ns.into(),
            type_version: if root.starts_with("End") { "1.1" } else { "1.0" }.into(),
            doc_type: root.into(),
            created: crate::rfc3339(time::OffsetDateTime::now_utc()),
            country_c1: Some("AE".into()),
            mls_to: None,
            mls_type: None,
        };
        let sent = transport::send(
            st,
            (id, root),
            &sender,
            &receiver,
            &doctype,
            &reporting::process(),
            sbdh::wrap(&h, &xml).into_bytes(),
        )
        .await;
        // A duplicate notice: the network has this report, unless the receiver refused it before (then it is final).
        if let Err(e) = crate::jobs::duplicate(st, (id, root), sent).await {
            return e.into();
        }
    }
    let recorded = async {
        let mut tx = st.db.begin().await?;
        crate::jobs::fence_done(&mut tx, job).await?;
        sqlx::query("UPDATE peppol_reports SET sent_at = now() WHERE id = $1").bind(id).execute(&mut *tx).await?;
        tx.commit().await
    };
    match recorded.await {
        Ok(()) => Outcome::Done,
        Err(e) => crate::jobs::db(e),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn months() {
        let (s, e) = super::month("2026-02").unwrap();
        assert_eq!((s.to_string(), e.to_string()), ("2026-02-01".into(), "2026-02-28".into()));
        assert_eq!(super::month("2028-02").unwrap().1.to_string(), "2028-02-29");
        assert!(super::month("2026-13").is_none());
    }
}

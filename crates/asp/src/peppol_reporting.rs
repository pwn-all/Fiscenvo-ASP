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
/// twice). End users are counted by their identifier, which has no case.
pub async fn record_tx_in(
    conn: &mut sqlx::PgConnection,
    peer: &str,
    doctype: &Id,
    process: &Id,
    c1: Option<&str>,
    end_user: Option<(&str, &str)>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO transmissions (direction, other_ap, doctype, process, c1_country, end_user, end_user_country) VALUES ('tx', $1, $2, $3, $4, lower($5), $6)",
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

/// Records an incoming transmission that has no end user (an MLS). Per SPOG on MLS 1.0.0 §10–10.1, MLS
/// messages are included in TSR (with `SenderCountry` from the MLS SBDH `COUNTRY_C1` and `ReceiverCountry` set to
/// this service provider's country) and excluded from EUSR (`end_user` is NULL).
pub async fn record_rx_in(
    conn: &mut sqlx::PgConnection,
    peer: &str,
    h: &Header,
    c4_country: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO transmissions (direction, other_ap, doctype, process, c1_country, c4_country) VALUES ('rx', $1, $2, $3, $4, $5)",
    )
    .bind(peer)
    .bind(h.document_type.uri())
    .bind(h.process.uri())
    .bind(&h.country_c1)
    .bind(c4_country)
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
                end_user: user.map(|u| (u, user_c.unwrap_or_else(|| st.cfg.country.clone()))),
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

/// Queues last month's report, and again what is not sent yet (called daily).
pub async fn schedule(st: &AppState) -> Result<(), sqlx::Error> {
    let mut tx = st.db.begin().await?;
    schedule_in(&mut tx, &st.cfg.peppol_reporting_receiver).await?;
    tx.commit().await?;
    st.wake.notify_one();
    Ok(())
}

/// [`schedule`] in the caller's transaction: the period row (with its locked reporting receiver) and its job
/// together, or neither; a period already queued or sent is left alone. Last
/// month by the database's clock (UTC), not this worker's; built [`BUILD_DELAY_SECS`] later.
pub async fn schedule_in(tx: &mut sqlx::PgConnection, receiver: &str) -> Result<bool, sqlx::Error> {
    let id = Uuid::new_v4();
    let fresh = sqlx::query(
        "INSERT INTO peppol_reports (id, period, receiver) VALUES ($1, to_char((now() AT TIME ZONE 'UTC') - interval '1 month', 'YYYY-MM'), $2)
         ON CONFLICT (period) DO NOTHING",
    )
    .bind(id)
    .bind(receiver)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if fresh {
        crate::pipeline::enqueue_in(tx, JOB, id, BUILD_DELAY_SECS).await?;
    }
    queue_unsent_in(tx, receiver, None).await?;
    Ok(fresh)
}

/// Gives the reports whose job ended without sending them another one: those of the last twelve months, each day, or that of
/// one `period` for the operator.
pub(crate) async fn queue_unsent_in(
    tx: &mut sqlx::PgConnection,
    receiver: &str,
    period: Option<&str>,
) -> Result<(), sqlx::Error> {
    // Not each day one that OpenPeppol has refused, for the operator to see to: a signed error is recorded, a passing one
    // too, and only after those does the job go on until its attempts run out. As long as nothing of it is there it goes
    // where the setting says today.
    let unsent: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE peppol_reports r
            SET receiver = CASE WHEN tsr_sent_at IS NULL AND eusr_sent_at IS NULL
                                     AND NOT EXISTS (SELECT 1 FROM peer_acceptances a WHERE a.ref_id = r.id)
                                THEN $1 ELSE receiver END
          WHERE sent_at IS NULL
            AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.ref_id = r.id AND j.done_at IS NULL)
            AND (period = $2 OR $2 IS NULL
                 AND period >= to_char((now() AT TIME ZONE 'UTC') - interval '12 months', 'YYYY-MM')
                 AND (NOT EXISTS (SELECT 1 FROM peer_refusals p WHERE p.ref_id = r.id)
                      OR (SELECT attempts >= max_attempts
                            FROM (SELECT id, attempts, max_attempts FROM jobs WHERE kind = 'peppol_report' AND ref_id = r.id
                                  UNION ALL SELECT id, attempts, max_attempts FROM job_history WHERE ref_id = r.id) ended
                           ORDER BY id DESC LIMIT 1)))
          RETURNING id",
    )
    .bind(receiver)
    .bind(period)
    .fetch_all(&mut *tx)
    .await?;
    for id in unsent {
        crate::pipeline::enqueue_in(tx, JOB, id, 0).await?;
    }
    Ok(())
}

/// The envelope of a report to `receiver`, by the name of its root element; None when that is neither of the two.
pub(crate) fn envelope(st: &AppState, root: &str, receiver: &str, instance_id: String) -> Option<Header> {
    let (document_type, standard, type_version) = match root {
        "TransactionStatisticsReport" => (reporting::tsr_document_type(), reporting::TSR_NS, "1.0"),
        "EndUserStatisticsReport" => (reporting::eusr_document_type(), reporting::EUSR_NS, "1.1"),
        _ => return None,
    };
    Some(Header {
        sender: Id::participant(&format!("0242:{}", st.spid)),
        receiver: Id::participant(receiver),
        document_type,
        process: reporting::process(),
        instance_id,
        standard: standard.into(),
        type_version: type_version.into(),
        doc_type: root.into(),
        created: crate::rfc3339(time::OffsetDateTime::now_utc()),
        country_c1: Some(st.cfg.country.clone()),
        mls_to: None,
        mls_type: None,
    })
}

/// Builds and sends both reports for a queued period. A database that does not answer is a retry, never "sent";
/// each report's delivery is recorded under the job's lease alongside the reporting receiver so a retry after
/// EUSR fails transiently does not re-send an already delivered TSR and cannot split the pair across receivers if
/// `PEPPOL_REPORTING_RECEIVER` changes mid-flight. The period is marked sent in the transaction that ends the job.
pub async fn send(st: &AppState, job: &crate::jobs::Job) -> Outcome {
    let id = job.ref_id;
    #[allow(clippy::type_complexity)]
    let row: Option<(
        String,
        Option<time::OffsetDateTime>,
        Option<time::OffsetDateTime>,
        Option<time::OffsetDateTime>,
        Option<String>,
    )> = match sqlx::query_as(
        "SELECT period, sent_at, tsr_sent_at, eusr_sent_at, receiver FROM peppol_reports WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&st.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return crate::jobs::db(e),
    };
    let Some((period, None, tsr_sent_at, eusr_sent_at, saved_receiver)) = row else { return Outcome::Done };
    let (tsr, eusr) = match build(st, &period).await {
        Ok(v) => v,
        Err(e) => return Outcome::Retry(e),
    };
    let receiver_str = saved_receiver.as_deref().unwrap_or(&st.cfg.peppol_reporting_receiver);
    for (xml, root, already_sent, col) in [
        (tsr, "TransactionStatisticsReport", tsr_sent_at.is_some(), "tsr_sent_at"),
        (eusr, "EndUserStatisticsReport", eusr_sent_at.is_some(), "eusr_sent_at"),
    ] {
        if already_sent {
            continue;
        }
        let already_accepted = match transport::accepted(st, (id, root)).await {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(transport::AcceptanceError::Db(e)) => return crate::jobs::db(e),
            Err(transport::AcceptanceError::Vault(e)) => {
                tracing::error!(error = %e, %id, transmission = root, "could not open stored receipt acceptance");
                return Outcome::Retry("stored receipt acceptance cannot be opened".into());
            }
        };
        if !already_accepted {
            // Stable per period and report, so a retry after a lost receipt is recognisable.
            let instance = Uuid::new_v5(&id, root.as_bytes()).to_string();
            let h = envelope(st, root, receiver_str, instance).expect("both reports have one");
            let ep = match transport::resolve(st, &h.receiver, &h.document_type, &h.process).await {
                Ok(ep) => ep,
                Err(e) => return crate::jobs::unfound(e),
            };
            let sent = transport::post(
                st,
                (id, root),
                &ep,
                &h.sender,
                &h.receiver,
                &h.document_type,
                &h.process,
                sbdh::wrap(&h, &xml).into_bytes(),
            )
            .await;
            // A duplicate notice: the network has this report, unless the receiver refused it before (then it is final).
            if let Err(e) = crate::jobs::duplicate(st, (id, root), sent).await {
                return e.into();
            }
        }
        if col == "tsr_sent_at" {
            let checkpointed = async {
                let mut tx = st.db.begin().await?;
                crate::jobs::fence(&mut tx, job).await?;
                sqlx::query(
                    "UPDATE peppol_reports SET tsr_sent_at = COALESCE(tsr_sent_at, now()), receiver = COALESCE(receiver, $2) WHERE id = $1",
                )
                .bind(id)
                .bind(receiver_str)
                .execute(&mut *tx)
                .await?;
                tx.commit().await
            };
            if let Err(e) = checkpointed.await {
                return crate::jobs::db(e);
            }
        }
    }
    let recorded = async {
        let mut tx = st.db.begin().await?;
        crate::jobs::fence_done(&mut tx, job).await?;
        sqlx::query(
            "UPDATE peppol_reports SET tsr_sent_at = COALESCE(tsr_sent_at, now()), eusr_sent_at = COALESCE(eusr_sent_at, now()), receiver = COALESCE(receiver, $2), sent_at = now() WHERE id = $1",
        )
        .bind(id)
        .bind(receiver_str)
        .execute(&mut *tx)
        .await?;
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

//! A document that has no receipt ten minutes after its sending began: its client is told, once, why that is and when it is
//! tried next (Peppol Service Level Requirements 1.0.1, 7: "shall inform the affected end-user on the non-delivery within"
//! 10 minutes), and `GET /v1/documents/{id}` says so as long as it lasts.
//!
//! The `send` job is asleep by then, for hours perhaps, or hangs in an attempt, or its worker has died. So another job
//! (`pipeline::JOB_DELAY`) waits for the moment, and any worker runs it. It is queued once an attempt has failed; a document
//! that gets through at the first one, as nearly all do, has none.

use std::time::Duration;

use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::jobs::{self, Job, Outcome, open_job, present_transmission};
use crate::pipeline::{self, Conn, JOB_DELAY};
use crate::transport;

/// The tenth minute is for the queue and the webhook.
const TOLD_AFTER: Duration = Duration::from_secs(9 * 60);
/// A sending that nobody looks at again before this much of its time is over is watched too, though it has not failed: it
/// hangs, its receiver is busy with our other messages, or it waits for somebody.
pub(crate) const WATCHED_FROM: Duration = Duration::from_secs(8 * 60);

/// Has the client of a `send` job's document told in time; called whenever the job was put back (`failed`: after an attempt
/// that failed), and while it runs for long. Once for each sending: `pipeline::retry_with` begins another.
pub(crate) async fn watch(st: &AppState, job: &Job, failed: bool) {
    if job.kind != pipeline::JOB_SEND.0 {
        return;
    }
    let queued = sqlx::query(
        "INSERT INTO jobs (kind, ref_id, max_attempts, run_at, priority, client_id)
         SELECT $2, j.ref_id, $3, j.created_at + make_interval(secs => $4), $5, j.client_id
           FROM jobs j JOIN documents d ON d.id = j.ref_id
          WHERE j.id = $1 AND ($6 OR greatest(j.run_at, now()) > j.created_at + make_interval(secs => $7))
            AND d.delayed_at IS NULL
         ON CONFLICT (kind, ref_id) WHERE done_at IS NULL DO NOTHING",
    )
    .bind(job.id)
    .bind(JOB_DELAY.0)
    .bind(JOB_DELAY.1)
    .bind(TOLD_AFTER.as_secs_f64())
    .bind(pipeline::priority(JOB_DELAY.0))
    .bind(failed)
    .bind(WATCHED_FROM.as_secs_f64())
    .execute(&st.db);
    // The next attempt tries again.
    if let Err(e) = crate::answered(st.cfg.cluster.job_lease / 3, queued).await {
        tracing::warn!(document = %job.ref_id, error = %e, "watching a document that has not arrived yet");
    }
}

/// What the `send` job of a document is at.
#[derive(sqlx::FromRow)]
struct Sending {
    created_at: OffsetDateTime,
    age_secs: f64,
    first_attempt_at: Option<OffsetDateTime>,
    /// None: an attempt is under way.
    next_attempt_at: Option<OffsetDateTime>,
    waits_for: Option<String>,
    failed: bool,
}

impl Sending {
    async fn of(conn: &mut Conn, document: Uuid) -> Result<Option<Sending>, sqlx::Error> {
        sqlx::query_as(concat!(
            "SELECT created_at, extract(epoch FROM now() - created_at)::float8 AS age_secs, first_attempt_at,
                    CASE WHEN locked_until > now() THEN NULL ELSE greatest(run_at, now()) END AS next_attempt_at,
                    waits_for, last_error IS NOT NULL AS failed
               FROM jobs WHERE kind = 'send' AND ref_id = $1 AND ",
            open_job!()
        ))
        .bind(document)
        .fetch_optional(conn)
        .await
    }

    fn reason(&self) -> String {
        reason(self.waits_for.as_deref(), self.failed)
    }
}

/// Why a document has not arrived, in words for the client: `jobs.last_error` has addresses and the state of this
/// service in it. `failed`: an attempt has.
pub(crate) fn reason(waits_for: Option<&str>, failed: bool) -> String {
    match waits_for.map(|who| who.split_once(':').unwrap_or((who, ""))) {
        Some(("ap", name)) => match name.strip_suffix(transport::TOO_LARGE) {
            Some(name) => format!("the receiver's access point {name} takes no message of this size"),
            None => format!("the receiver's access point {name} does not answer, or answers with an error"),
        },
        Some((transport::CERTIFICATE, _)) => {
            "a certificate of the receiver's provider is not valid, and its operator has to replace it".into()
        }
        Some((transport::REGISTRATION, _)) => "the Peppol directory does not know the receiver".into(),
        // The SML or the receiver's SMP.
        Some(_) => "the Peppol directory does not answer, so nobody knows the receiver's access point".into(),
        None if failed => "a problem of this service, which its operator has to solve".into(),
        None => "the receiver's access point has not taken it yet".into(),
    }
}

/// The job: tells the client, unless the document has arrived, has failed or was given up meanwhile.
pub(crate) async fn run(st: &AppState, job: &Job) -> Outcome {
    let told = async {
        let mut tx = st.db.begin().await?;
        jobs::fence_done(&mut tx, job).await?;
        if let Some(s) = Sending::of(&mut tx, job.ref_id).await? {
            let early = TOLD_AFTER.as_secs_f64() - s.age_secs;
            // A sandbox account need not wait so long to see it (`sandbox::ANSWERS_LATE`).
            if early > 0.0 && !job.sandbox {
                return Ok(Outcome::NotYet(Duration::from_secs_f64(early)));
            }
            // Not one whose receipt is only not recorded yet, nor one whose cancellation its client waits for. (Nor one
            // told already: a `watch` beside the job before this one could not see that yet.)
            let waits = sqlx::query(concat!(
                "UPDATE documents d SET delayed_at = now(), send_tried_at = coalesce($2, send_tried_at), updated_at = now()
                  WHERE id = $1 AND delayed_at IS NULL AND state = 'validated' AND NOT report_only AND receipt IS NULL
                    AND NOT EXISTS (SELECT 1 FROM peer_acceptances WHERE ref_id = d.id AND transmission = ",
                present_transmission!(),
                ")
                    AND NOT EXISTS (SELECT 1 FROM clearances WHERE document_id = d.id AND cancel_reason IS NOT NULL)"
            ))
            .bind(job.ref_id)
            .bind(s.first_attempt_at)
            .execute(&mut *tx)
            .await?;
            if waits.rows_affected() == 1 {
                let next = match s.next_attempt_at {
                    Some(at) => {
                        format!("the next attempt is at {}", crate::rfc3339(at.replace_nanosecond(0).unwrap_or(at)))
                    }
                    None => "it is being tried at this moment".into(),
                };
                let detail = format!("not delivered yet: {}; {next}", s.reason());
                pipeline::record_event_in(&mut tx, st, job.ref_id, "delayed", Some(&detail)).await?;
            }
        }
        tx.commit().await?;
        st.wake.notify_one();
        Ok::<_, sqlx::Error>(Outcome::Done)
    };
    told.await.unwrap_or_else(jobs::db)
}

/// As `GET /v1/documents/{id}` shows it, for a document whose client was told.
pub(crate) async fn view(st: &AppState, document: Uuid) -> Result<Option<Value>, sqlx::Error> {
    let sending = Sending::of(&mut *st.db.acquire().await?, document).await?;
    Ok(sending.map(|s| {
        json!({ "since": crate::rfc3339(s.created_at), "reason": s.reason(),
                "next_attempt_at": s.next_attempt_at.map(crate::rfc3339) })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_says_whose_turn_it_is_and_names_no_address() {
        for (waits_for, failed, says) in [
            (Some("ap:POP000123"), true, "access point POP000123 does not answer"),
            (Some("ap:POP000123 (HTTP 413)"), true, "access point POP000123 takes no message of this size"),
            (Some("smp:smp.example.com:8443"), true, "directory does not answer"),
            (Some("sml"), true, "directory does not answer"),
            (Some(transport::CERTIFICATE), true, "a certificate of the receiver's provider"),
            (Some(transport::REGISTRATION), true, "does not know the receiver"),
            (None, true, "a problem of this service"),
            (None, false, "has not taken it yet"),
        ] {
            let sending = Sending {
                created_at: OffsetDateTime::UNIX_EPOCH,
                age_secs: 0.0,
                first_attempt_at: None,
                next_attempt_at: None,
                waits_for: waits_for.map(Into::into),
                failed,
            };
            let said = sending.reason();
            assert!(said.contains(says) && !said.contains("example.com"), "{waits_for:?}: {said}");
        }
    }
}

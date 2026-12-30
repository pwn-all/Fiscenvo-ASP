//! Why a document has failed, as its client reads it (docs/API.md, "Why a document has failed"): a code for software, a
//! sentence for people, what the other side has said, and what can be done about it. The first three are kept with the
//! document by whatever makes it fail, sealed like an event; the last depends on what has become of the document since.
//! The events say more, addresses and errors of this service among it: nothing of that is here.

use peppol::mls::Mls;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::pipeline::Conn;
use crate::{AppState, corner5, delay, pipeline};

/// Every way into `state` `failed`, and those of the report into `fta_state` `failed` or `rejected` (`Failure` in
/// docs/openapi.yaml).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    /// By a status message (MLS `RE`).
    RefusedByReceiver,
    /// By its issuer, or at the tax authority before it was sent.
    Cancelled,
    ReceiverNotOnPeppol,
    /// It is registered, and its entry cannot be used.
    ReceiverUnreachable,
    /// By a signed ebMS error: the message, whatever is in it.
    RefusedByAccessPoint,
    /// The attempts ran out, as somebody on the way does not answer.
    NotDelivered,
    /// The attempts ran out before the tax authority had validated it (`myinvois`).
    NotValidated,
    /// Something is wrong here, with the document or with its report.
    ServiceError,
    ReportRefused,
    ReportNotDelivered,
}

/// What the other side has said, in its own words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reason {
    /// Of a status message (`SV`, `BV`, `BW`, `FD`) or of an ebMS error (`EBMS:0004`).
    pub code: Option<String>,
    pub text: String,
    /// Where in the document, when it says so.
    pub location: Option<String>,
}

impl Reason {
    pub(crate) fn new(code: Option<&str>, text: &str) -> Reason {
        Reason { code: code.map(str::to_string), text: text.into(), location: None }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    code: Code,
    message: String,
    reasons: Vec<Reason>,
}

/// Characters of a reason: somebody else's words, which go into every list.
const MAX_TEXT: usize = 1000;

impl Failure {
    fn new(code: Code, message: impl Into<String>) -> Failure {
        Failure { code, message: message.into(), reasons: vec![] }
    }

    pub(crate) fn because(mut self, said: impl IntoIterator<Item = Reason>) -> Failure {
        let short = |text: String| text.chars().take(MAX_TEXT).collect::<String>();
        let said = said.into_iter().take(crate::rules::MAX_FINDINGS);
        self.reasons = said
            .map(|r| Reason { code: r.code.map(short), text: short(r.text), location: r.location.map(short) })
            .collect();
        self
    }

    pub(crate) fn refused_by_receiver(said: impl IntoIterator<Item = Reason>) -> Failure {
        Failure::new(Code::RefusedByReceiver, "The receiver's access point has refused the document").because(said)
    }

    pub(crate) fn cancelled() -> Failure {
        Failure::new(Code::Cancelled, "It was cancelled by its issuer")
    }

    pub(crate) fn cancelled_at_the_authority() -> Failure {
        Failure::new(Code::Cancelled, "It was cancelled at the tax authority before it was sent")
    }

    pub(crate) fn receiver_not_on_peppol() -> Failure {
        let message = "The receiver is not on Peppol, or not registered there for this document";
        Failure::new(Code::ReceiverNotOnPeppol, message)
    }

    pub(crate) fn receiver_unreachable() -> Failure {
        let message =
            "The receiver is registered on Peppol, and its entry there cannot be used: its provider has to mend that";
        Failure::new(Code::ReceiverUnreachable, message)
    }

    pub(crate) fn refused_by_access_point(said: Reason) -> Failure {
        let message = "The receiver's access point does not take the message: its provider has to see to that";
        Failure::new(Code::RefusedByAccessPoint, message).because([said])
    }

    /// The attempts ran out, and `who` did not answer the last one (`jobs.waits_for`; None: it is ours).
    pub(crate) fn unsent(who: Option<&str>) -> Failure {
        let why = delay::reason(who, true);
        match who {
            Some(_) => Failure::new(Code::NotDelivered, format!("It could not be delivered in three days: {why}")),
            None => Failure::new(Code::ServiceError, format!("It could not be sent: {why}")),
        }
    }

    /// `reporter`: whose report it is.
    pub(crate) fn report_refused(reporter: &str) -> Failure {
        let message = format!("The report of this document was refused by {}", authority(reporter));
        Failure::new(Code::ReportRefused, message)
    }

    /// Of a document whose validation by the tax authority `self` has prevented.
    pub(crate) fn of_clearance(self) -> Failure {
        match self.code {
            Code::ServiceError => self,
            _ => Failure::new(Code::NotValidated, "MyInvois has not validated it, and so it was not sent"),
        }
    }

    /// Of a report that `self` has kept from arriving.
    pub(crate) fn of_report(self, reporter: &str) -> Failure {
        let message = format!("The report of this document could not be delivered to {}", authority(reporter));
        match self.code {
            Code::ServiceError => Failure::new(Code::ServiceError, format!("{message}: {}", delay::reason(None, true))),
            _ => Failure { reasons: self.reasons, ..Failure::new(Code::ReportNotDelivered, message) },
        }
    }

    /// As it is kept in `column`.
    pub(crate) fn sealed(&self, st: &AppState, id: Uuid, column: &str) -> Vec<u8> {
        st.vault.seal(&format!("doc:{id}:{column}"), &serde_json::to_vec(self).unwrap_or_default())
    }
}

/// The reasons in a status message.
pub(crate) fn said(m: &Mls) -> impl Iterator<Item = Reason> {
    let issues = m.issues.iter().map(|i| {
        let location = Some(i.location.clone()).filter(|l| l != "NA");
        Reason { location, ..Reason::new(Some(&i.reason), &i.description) }
    });
    m.description.iter().map(|d| Reason::new(None, d)).chain(issues)
}

/// Who gets the reports of `reporter`.
fn authority(reporter: &str) -> String {
    corner5::of(reporter).map_or("IRAS".into(), |a| format!("the {}", a.name))
}

/// The document is about to fail of this (`pipeline::transition_in`, in the same transaction). One that has arrived or
/// failed already stays as it is.
pub(crate) async fn keep_in(conn: &mut Conn, st: &AppState, id: Uuid, failure: &Failure) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE documents SET failure = $2 WHERE id = $1 AND state IN ('received', 'validated', 'sent')")
        .bind(id)
        .bind(failure.sealed(st, id, "failure"))
        .execute(conn)
        .await
        .map(|_| ())
}

/// The receiver's status message refuses the document. One that had been given up is refused from now on (with the
/// time: else `levels::answered_sometime` takes it for one that an older node has seen), and one that was cancelled
/// stays so.
pub(crate) async fn keep_refusal_in(conn: &mut Conn, st: &AppState, id: Uuid, m: &Mls) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE documents SET failure = $2, undelivered = undelivered AND state <> 'failed',
                mls_received_at = coalesce(mls_received_at, now())
          WHERE id = $1 AND state NOT IN ('delivered', 'rejected')
            AND (undelivered OR NOT (mls_rejected OR report_stands))",
    )
    .bind(id)
    .bind(Failure::refused_by_receiver(said(m)).sealed(st, id, "failure"))
    .execute(conn)
    .await
    .map(|_| ())
}

/// Its report is about to fail of this.
pub(crate) async fn keep_of_report_in(
    conn: &mut Conn,
    st: &AppState,
    id: Uuid,
    failure: &Failure,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE documents SET fta_failure = $2 WHERE id = $1")
        .bind(id)
        .bind(failure.sealed(st, id, "fta_failure"))
        .execute(conn)
        .await
        .map(|_| ())
}

/// The columns of `documents` that [`Row`] has beside those of every view of a document, for `concat!` into a query.
/// MyInvois lets a document be cancelled for 72 hours: from then on its clearance is `final`. (No plain `EXISTS`: for a
/// page of a list PostgreSQL would rather read the reports of all documents once.)
#[macro_export]
macro_rules! failure_columns {
    () => {
        "failure, fta_failure, mls_rejected, report_stands, undelivered, send_unanswered,
         send_no + tdd_attempt + tdd_withdraw_attempt AS sent_anew,
         CASE state WHEN 'failed' THEN
             (SELECT CASE WHEN c.state = 'valid' AND c.validated_at < now() - interval '72 hours' THEN 'final' ELSE c.state END
                FROM clearances c WHERE c.document_id = documents.id) END AS clearance,
         CASE WHEN state = 'failed' AND (mls_rejected OR report_stands) AND NOT undelivered THEN
             EXISTS (SELECT 1 FROM audit_log l WHERE l.client_id = documents.client_id AND l.action = 'document.cancel'
                        AND l.at BETWEEN documents.created_at AND documents.updated_at + interval '1 hour'
                        AND l.target = documents.id::text AND l.detail = '{}') ELSE false END AS cancelled,
         CASE state WHEN 'failed' THEN
             (SELECT coalesce(bool_and(a.mls_code = 'RE'), false) FROM tdd_attempts a
               WHERE a.document_id = documents.id AND a.report_no = documents.tdd_report_no AND a.kind <> 'W') ELSE false END AS report_refused,
         CASE fta_state WHEN 'failed' THEN
             (SELECT coalesce(bool_or(a.refusal IS NOT NULL AND a.unanswered IS DISTINCT FROM 0), false) FROM tdd_attempts a
               WHERE a.document_id = documents.id AND a.attempt_no = documents.tdd_attempt AND a.kind <> 'W') ELSE false END AS report_may_be_there"
    };
}

/// What the failure of a document depends on now.
#[derive(sqlx::FromRow)]
pub struct Row {
    direction: String,
    state: String,
    fta_state: String,
    sender: String,
    receiver: String,
    failure: Option<Vec<u8>>,
    fta_failure: Option<Vec<u8>>,
    mls_rejected: bool,
    report_stands: bool,
    undelivered: bool,
    send_unanswered: Option<i32>,
    /// How often the document, its report or a withdrawal of that began anew, as another message.
    sent_anew: i32,
    clearance: Option<String>,
    /// The audit log says that its issuer has cancelled it: release 2.1.0 wrote no `failure`. (An entry with a `detail`
    /// is a request to MyInvois. The time, which is that of the change, spares a list the client's other
    /// cancellations.)
    cancelled: bool,
    /// Corner 5 has refused the report of a document that has failed.
    report_refused: bool,
    /// Corner 5's access point has refused a report that has failed, and an earlier attempt had no answer.
    report_may_be_there: bool,
}

/// So often a client has something sent anew: all of it stays in the evidence of the document, which is put together in
/// memory.
const MOST_SENT_ANEW: i32 = 20;

impl Row {
    /// What has failed, and what can be done about it (None: nothing has).
    fn failure(&self, st: &AppState, id: Uuid) -> Option<(Failure, Option<&'static str>)> {
        let kept = |column: &str, sealed: &Option<Vec<u8>>| -> Option<Failure> {
            let opened = st.vault.open(&format!("doc:{id}:{column}"), sealed.as_deref()?);
            // (A replica may not have the key yet, and a later release knows more codes.)
            serde_json::from_slice(&opened.ok()?).ok()
        };
        let failure = match (self.state.as_str(), self.fta_state.as_str()) {
            // (Nobody waits for the report of one that was replaced; that of a received one which was refused here is owed.)
            ("rejected", _) if self.direction == pipeline::OUTBOUND => return None,
            // Else a node of the release before has made it fail anew since, or cancelled it.
            ("failed", _) => kept("failure", &self.failure).filter(|f| match f.code {
                Code::RefusedByReceiver => !self.undelivered && !self.cancelled,
                Code::Cancelled => !self.undelivered,
                _ => !self.refused(),
            }),
            (_, fta @ ("rejected" | "failed")) => kept("fta_failure", &self.fta_failure)
                .filter(|f| (f.code == Code::ReportRefused) == (fta == "rejected")),
            _ => return None,
        };
        let failure = failure.unwrap_or_else(|| self.unrecorded());
        // (Nobody here takes it to MyInvois or IRAS any more: `pipeline::retry_in`.)
        let uncleared = matches!(self.clearance.as_deref(), Some("queued" | "submitted")) && st.cfg.myinvois.is_none();
        let unreported = self.reporter().starts_with("0195:")
            && ["pending", "failed"].contains(&self.fta_state.as_str())
            && st.cfg.iras.is_none();
        let nowhere = |who: &str| who == "retry" && (uncleared || unreported);
        let repair = self.repair(failure.code).map(|who| if nowhere(who) { "operator" } else { who });
        Some((failure, repair))
    }

    /// By its receiver, or cancelled: not to be sent any more.
    fn refused(&self) -> bool {
        (self.mls_rejected || self.report_stands) && !self.undelivered
    }

    fn reporter(&self) -> &str {
        if self.direction == pipeline::OUTBOUND { &self.sender } else { &self.receiver }
    }

    /// What an older release has made fail: it kept no more than the state.
    fn unrecorded(&self) -> Failure {
        let (code, message) = match (self.state.as_str(), self.fta_state.as_str()) {
            ("failed", _) if self.refused() && self.cancelled => return Failure::cancelled(),
            ("failed", _) if self.refused() => {
                (Code::RefusedByReceiver, "The receiver's access point has refused the document, or it was cancelled")
            }
            ("failed", _) => (Code::NotDelivered, "It could not be delivered"),
            (_, "rejected") => {
                (Code::ReportRefused, "The tax authority has refused the report of this document, or its withdrawal")
            }
            _ => (Code::ReportNotDelivered, "The report of this document could not be delivered to the tax authority"),
        };
        Failure::new(code, format!("{message}: its events say more"))
    }

    fn repair(&self, code: Code) -> Option<&'static str> {
        // As `pipeline::replace_refused_in` has it: not in the UAE, nor where the document counts at MyInvois for good.
        let number_is_free = !crate::ubl::is_uae(&self.sender) && self.clearance.as_deref() != Some("final");
        match code {
            Code::RefusedByReceiver if number_is_free => Some("correct"),
            Code::RefusedByReceiver => Some("credit_note"),
            Code::Cancelled => (number_is_free && self.mls_rejected).then_some("correct"),
            _ if self.clearance.as_deref() == Some("cancelled") => None,
            // An earlier attempt had no answer: it may be there, and would be refused as a repeat again.
            Code::RefusedByAccessPoint if self.send_unanswered != Some(0) => Some("operator"),
            Code::ReportNotDelivered if self.report_may_be_there => Some("operator"),
            Code::ServiceError => Some("operator"),
            // IRAS takes a correction from the seller's accounts only.
            Code::ReportRefused => corner5::of(self.reporter()).map(|_| "operator"),
            Code::ReceiverNotOnPeppol
            | Code::ReceiverUnreachable
            | Code::RefusedByAccessPoint
            | Code::NotDelivered
            | Code::NotValidated
            | Code::ReportNotDelivered => Some(self.needs_a_look().map_or("retry", |_| "operator")),
        }
    }

    /// Corner 5 has refused the report of a document that has failed, and another one goes out with it when it is sent
    /// again: not with a Slovak one, whose report stands.
    fn owes_another_report(&self) -> bool {
        self.report_refused && corner5::of(&self.sender).is_some_and(|a| a.withdraws_refused)
    }

    /// Why only the operator has it sent again, if so.
    fn needs_a_look(&self) -> Option<&'static str> {
        if self.owes_another_report() {
            return Some(REPORT_REFUSED);
        }
        (self.sent_anew >= MOST_SENT_ANEW)
            .then_some("it was sent anew too often: your service provider has to look at it first")
    }

    /// As the API and the webhooks show it.
    pub(crate) fn view(&self, st: &AppState, id: Uuid) -> Value {
        let shown = self.failure(st, id);
        shown.map_or(
            Value::Null,
            |(f, repair)| json!({ "code": f.code, "message": f.message, "reasons": f.reasons, "repair": repair }),
        )
    }

    fn not_again(&self, st: &AppState, id: Uuid) -> Option<&'static str> {
        let Some((failure, repair)) = self.failure(st, id) else {
            return Some(match self.state.as_str() {
                "rejected" => "it was refused by validation, or a corrected one has taken its place",
                _ => "nothing of it has failed: it is on its way, or has arrived",
            });
        };
        match (failure.code, repair) {
            (Code::RefusedByReceiver, Some("correct")) => {
                Some("its receiver has refused it: submit the corrected document under the same number")
            }
            (Code::RefusedByReceiver, _) => Some(
                "its receiver has refused it, and its number stays taken: issue a credit note, or another document",
            ),
            (Code::Cancelled, _) => Some("it was cancelled"),
            (Code::ReportRefused, None) => {
                Some("IRAS has refused it: that is corrected at IRAS itself, from the seller's accounts")
            }
            (Code::ReportRefused, _) => Some(REPORT_REFUSED),
            (_, None) => Some("it was cancelled at the tax authority"),
            _ => self.needs_a_look(),
        }
    }
}

const REPORT_REFUSED: &str =
    "the tax authority has refused its report: your service provider has to look at that first";

async fn row_in(conn: &mut Conn, id: Uuid) -> Result<Row, sqlx::Error> {
    let row = concat!(
        "SELECT direction, state, fta_state, sender, receiver, ",
        failure_columns!(),
        " FROM documents WHERE id = $1"
    );
    sqlx::query_as(row).bind(id).fetch_one(conn).await
}

/// [`Row::owes_another_report`].
pub(crate) async fn owes_another_report_in(conn: &mut Conn, id: Uuid) -> Result<bool, sqlx::Error> {
    Ok(row_in(conn, id).await?.owes_another_report())
}

/// The failure of a document as a transaction has just left it.
pub(crate) async fn view_in(conn: &mut Conn, st: &AppState, id: Uuid) -> Result<Value, sqlx::Error> {
    Ok(row_in(conn, id).await?.view(st, id))
}

/// Why its client cannot have a document sent again, if so.
pub(crate) async fn not_again_in(
    conn: &mut Conn,
    st: &AppState,
    id: Uuid,
) -> Result<Option<&'static str>, sqlx::Error> {
    Ok(row_in(conn, id).await?.not_again(st, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    const UAE: &str = "0235:1001234567";
    const OMANI: &str = "0248:OM1100000001";
    const SINGAPOREAN: &str = "0195:SGUEN201234567A";
    const SLOVAK: &str = "0245:2020317068";

    /// Of a document of ours that has failed.
    fn row(sender: &str) -> Row {
        Row {
            direction: pipeline::OUTBOUND.into(),
            state: "failed".into(),
            fta_state: "not_required".into(),
            sender: sender.into(),
            receiver: "0235:1007654321".into(),
            failure: None,
            fta_failure: None,
            mls_rejected: false,
            report_stands: false,
            undelivered: false,
            send_unanswered: None,
            sent_anew: 0,
            clearance: None,
            cancelled: false,
            report_refused: false,
            report_may_be_there: false,
        }
    }

    #[test]
    fn what_helps_depends_on_the_country_and_on_what_has_become_of_it() {
        use Code::*;
        // Its number is free again, but for the UAE's and what counts at MyInvois for good.
        let clearance = |state: &str| Row { clearance: Some(state.into()), ..row("0230:C12345678901") };
        assert_eq!(row(UAE).repair(RefusedByReceiver), Some("credit_note"));
        assert_eq!(row(OMANI).repair(RefusedByReceiver), Some("correct"));
        assert_eq!(clearance("valid").repair(RefusedByReceiver), Some("correct"));
        assert_eq!(clearance("final").repair(RefusedByReceiver), Some("credit_note"));
        let cancelled = |sender| Row { mls_rejected: true, ..row(sender) };
        assert_eq!(cancelled(UAE).repair(Cancelled), None);
        assert_eq!(cancelled(OMANI).repair(Cancelled), Some("correct"));
        assert_eq!(clearance("cancelled").repair(Cancelled), None);
        assert_eq!(clearance("cancelled").repair(NotDelivered), None);
        // Whether it may be there although it was refused.
        for (unanswered, helps) in [(Some(0), "retry"), (Some(1), "operator"), (None, "operator")] {
            let row = Row { send_unanswered: unanswered, ..row(UAE) };
            assert_eq!(row.repair(RefusedByAccessPoint), Some(helps), "{unanswered:?}");
        }
        for code in [ReceiverNotOnPeppol, ReceiverUnreachable, NotDelivered, NotValidated, ReportNotDelivered] {
            assert_eq!(row(UAE).repair(code), Some("retry"), "{code:?}");
        }
        for code in [ServiceError, ReportRefused] {
            assert_eq!(row(OMANI).repair(code), Some("operator"), "{code:?}");
        }
        assert_eq!(row(SINGAPOREAN).repair(ReportRefused), None);
        assert_eq!(Row { report_may_be_there: true, ..row(UAE) }.repair(ReportNotDelivered), Some("operator"));
        // Corner 5 has refused the report, and another one would go out with the document: not in Slovakia.
        for (sender, helps) in [(UAE, "operator"), (OMANI, "operator"), (SLOVAK, "retry")] {
            let row = Row { report_refused: true, ..row(sender) };
            assert_eq!((row.repair(NotDelivered), row.repair(ReceiverUnreachable)), (Some(helps), Some(helps)));
        }
        for (times, helps) in [(19, "retry"), (20, "operator")] {
            let row = Row { sent_anew: times, ..row(UAE) };
            assert_eq!((row.repair(NotDelivered), row.repair(ReportNotDelivered)), (Some(helps), Some(helps)));
        }
    }

    #[test]
    fn what_an_older_release_made_fail_has_a_code_too() {
        let says = |row: Row| row.unrecorded().code;
        assert_eq!(says(row(UAE)), Code::NotDelivered);
        assert_eq!(says(Row { mls_rejected: true, undelivered: true, ..row(UAE) }), Code::NotDelivered);
        assert_eq!(says(Row { mls_rejected: true, ..row(UAE) }), Code::RefusedByReceiver);
        assert_eq!(says(Row { report_stands: true, ..row(SLOVAK) }), Code::RefusedByReceiver);
        assert_eq!(says(Row { mls_rejected: true, cancelled: true, ..row(UAE) }), Code::Cancelled);
        let report = |fta: &str| Row { state: "delivered".into(), fta_state: fta.into(), ..row(UAE) };
        assert_eq!(says(report("rejected")), Code::ReportRefused);
        assert_eq!(says(report("failed")), Code::ReportNotDelivered);
    }

    #[test]
    fn what_is_too_large_for_its_receiver_says_so() {
        let failure = Failure::unsent(Some("ap:PAE000001 (HTTP 413)"));
        let says = "It could not be delivered in three days: the receiver's access point PAE000001 takes no message of this size";
        assert_eq!((failure.code, failure.message.as_str()), (Code::NotDelivered, says));
    }

    #[test]
    fn other_peoples_words_are_shortened() {
        let long = Reason { location: Some("/".repeat(2000)), ..Reason::new(Some("BV"), &"x".repeat(2000)) };
        let failure = Failure::refused_by_receiver(std::iter::repeat_n(long, 500));
        assert_eq!(failure.reasons.len(), crate::rules::MAX_FINDINGS);
        assert_eq!(
            (failure.reasons[0].text.len(), failure.reasons[0].location.as_ref().map(String::len)),
            (1000, Some(1000))
        );
    }

    /// Of a report: whose it is, and what somebody else has said; a problem of this service stays one.
    #[test]
    fn a_report_fails_for_the_authority_that_wants_it() {
        let refused = Failure::refused_by_access_point(Reason::new(Some("EBMS:0004"), "no")).of_report(UAE);
        assert_eq!((refused.code, refused.reasons.len()), (Code::ReportNotDelivered, 1));
        assert_eq!(refused.message, "The report of this document could not be delivered to the FTA");
        assert_eq!(Failure::unsent(Some("ap:POP000773")).of_report(OMANI).code, Code::ReportNotDelivered);
        let ours = Failure::unsent(None).of_report(SINGAPOREAN);
        assert_eq!(ours.code, Code::ServiceError);
        assert!(ours.message.contains("to IRAS: a problem of this service"), "{}", ours.message);
    }

    #[test]
    fn every_code_is_in_the_reference_and_in_the_guide() {
        use Code::*;
        let all = [
            RefusedByReceiver,
            Cancelled,
            ReceiverNotOnPeppol,
            ReceiverUnreachable,
            RefusedByAccessPoint,
            NotDelivered,
            NotValidated,
            ServiceError,
            ReportRefused,
            ReportNotDelivered,
        ];
        let guide = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/API.md")).unwrap();
        let reference: Value = serde_json::from_str(crate::api::OPENAPI).unwrap();
        let reference = &reference["components"]["schemas"]["Failure"]["properties"]["code"]["description"];
        let reference = reference.as_str().unwrap();
        for code in all {
            // (A new one does not compile until it is here.)
            match code {
                RefusedByReceiver | Cancelled | ReceiverNotOnPeppol | ReceiverUnreachable | RefusedByAccessPoint => {}
                NotDelivered | NotValidated | ServiceError | ReportRefused | ReportNotDelivered => {}
            }
            let name = json!(code);
            let name = name.as_str().unwrap();
            assert!(reference.contains(&format!("* `{name}`: ")), "docs/openapi.yaml lacks {name}");
            assert!(guide.contains(&format!("\n| `{name}` | ")), "docs/API.md lacks {name}");
        }
        assert_eq!((reference.matches("\n* `").count(), all.len()), (all.len(), 10), "and no other");
    }
}

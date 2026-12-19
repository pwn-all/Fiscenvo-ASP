//! Peppol Message Level Status 1.1.0 (<https://docs.peppol.eu/edelivery/specs/mls/v1.1.0/mls/spec/>): the UBL
//! ApplicationResponse C3 sends back to C2 about a business document's delivery.

use crate::sbdh::Id;
use crate::xml::{Document, esc, esc_attr};

pub const AR_NS: &str = "urn:oasis:names:specification:ubl:schema:xsd:ApplicationResponse-2";
pub const CBC: &str = "urn:oasis:names:specification:ubl:schema:xsd:CommonBasicComponents-2";
pub const CAC: &str = "urn:oasis:names:specification:ubl:schema:xsd:CommonAggregateComponents-2";
pub const CUSTOMIZATION_ID: &str = "urn:peppol:edec:mls:1.0";
pub const PROFILE_ID: &str = "urn:peppol:edec:mls";

pub fn document_type() -> Id {
    Id::new(
        "busdox-docid-qns",
        "urn:oasis:names:specification:ubl:schema:xsd:ApplicationResponse-2::ApplicationResponse##urn:peppol:edec:mls:1.0::2.1",
    )
}

pub fn process() -> Id {
    Id::new("cenbii-procid-ubl", PROFILE_ID)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    /// Delivered to C4 with confirmation.
    Accepted,
    /// Forwarded towards C4 without confirmation.
    AcknowledgedOnly,
    /// Not delivered.
    Rejected,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Code::Accepted => "AP",
            Code::AcknowledgedOnly => "AB",
            Code::Rejected => "RE",
        }
    }
}

/// One rejection reason: location (`NA` when unknown), text, and reason code (SV, BV, BW, FD).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub location: String,
    pub description: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mls {
    pub id: String,
    /// SPID values (scheme 0242) of C3 (sender) and C2 (receiver).
    pub sender_spid: String,
    pub receiver_spid: String,
    pub code: Code,
    pub description: Option<String>,
    /// SBDH InstanceIdentifier of the business document this answers.
    pub reference: String,
    pub issues: Vec<Issue>,
    pub issue_date: String,
    pub issue_time: String,
}

pub fn build(m: &Mls) -> String {
    let desc =
        m.description.as_ref().map(|d| format!("<cbc:Description>{}</cbc:Description>", esc(d))).unwrap_or_default();
    let lines: String = m
        .issues
        .iter()
        .map(|i| {
            format!(
                "<cac:LineResponse><cac:LineReference><cbc:LineID>{}</cbc:LineID></cac:LineReference><cac:Response><cbc:Description>{}</cbc:Description><cac:Status><cbc:StatusReasonCode>{}</cbc:StatusReasonCode></cac:Status></cac:Response></cac:LineResponse>",
                esc(&i.location),
                esc(&i.description),
                esc(&i.reason)
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ApplicationResponse xmlns=\"{AR_NS}\" xmlns:cac=\"{CAC}\" xmlns:cbc=\"{CBC}\"><cbc:CustomizationID>{CUSTOMIZATION_ID}</cbc:CustomizationID><cbc:ProfileID>{PROFILE_ID}</cbc:ProfileID><cbc:ID>{}</cbc:ID><cbc:IssueDate>{}</cbc:IssueDate><cbc:IssueTime>{}</cbc:IssueTime><cac:SenderParty><cbc:EndpointID schemeID=\"0242\">{}</cbc:EndpointID></cac:SenderParty><cac:ReceiverParty><cbc:EndpointID schemeID=\"0242\">{}</cbc:EndpointID></cac:ReceiverParty><cac:DocumentResponse><cac:Response><cbc:ResponseCode>{}</cbc:ResponseCode>{desc}</cac:Response><cac:DocumentReference><cbc:ID>{}</cbc:ID></cac:DocumentReference>{lines}</cac:DocumentResponse></ApplicationResponse>\n",
        esc(&m.id),
        esc(&m.issue_date),
        esc(&m.issue_time),
        esc_attr(&m.sender_spid),
        esc(&m.receiver_spid),
        m.code.as_str(),
        esc(&m.reference),
    )
}

pub fn parse(xml: &str) -> Result<Mls, String> {
    let d = Document::parse(xml).map_err(|e| e.0)?;
    let r = d.root;
    if !d.is(r, AR_NS, "ApplicationResponse") {
        return Err("not an ApplicationResponse".into());
    }
    let t = |p: usize, ns: &str, l: &str| -> Result<String, String> {
        d.one_child(p, ns, l).map(|n| d.text(n).trim().to_string()).map_err(|e| e.0)
    };
    if t(r, CBC, "CustomizationID")? != CUSTOMIZATION_ID {
        return Err("not a Peppol MLS".into());
    }
    if t(r, CBC, "ProfileID")? != PROFILE_ID {
        return Err("MLS ProfileID must be urn:peppol:edec:mls".into());
    }
    let non_empty = |name: &str, v: String| -> Result<String, String> {
        if v.is_empty() { Err(format!("MLS {name} is empty")) } else { Ok(v) }
    };
    let ep = |party: &str| -> Result<String, String> {
        let p = d.one_child(r, CAC, party).map_err(|e| e.0)?;
        let n = d.one_child(p, CBC, "EndpointID").map_err(|e| e.0)?;
        if d.attr(n, None, "schemeID") != Some("0242") {
            return Err(format!("MLS {party}/EndpointID must have schemeID=\"0242\""));
        }
        non_empty(&format!("{party}/EndpointID"), d.text(n).trim().to_string())
    };
    let dr = d.one_child(r, CAC, "DocumentResponse").map_err(|e| e.0)?;
    let resp = d.one_child(dr, CAC, "Response").map_err(|e| e.0)?;
    let code = match t(resp, CBC, "ResponseCode")?.as_str() {
        "AP" => Code::Accepted,
        "AB" => Code::AcknowledgedOnly,
        "RE" => Code::Rejected,
        other => return Err(format!("unknown MLS response code {other}")),
    };
    let description = d.child(resp, CBC, "Description").map(|n| d.text(n).trim().to_string()).filter(|s| !s.is_empty());
    let mut issues = Vec::new();
    for lr in d.children_named(dr, CAC, "LineResponse") {
        let loc =
            d.child(lr, CAC, "LineReference").map(|n| t(n, CBC, "LineID")).transpose()?.unwrap_or_else(|| "NA".into());
        for rsp in d.children_named(lr, CAC, "Response") {
            let reason =
                d.child(rsp, CAC, "Status").map(|s| t(s, CBC, "StatusReasonCode")).transpose()?.unwrap_or_default();
            let desc = d.child(rsp, CBC, "Description").map(|n| d.text(n).trim().to_string()).unwrap_or_default();
            if reason.is_empty() || desc.is_empty() {
                return Err("MLS LineResponse requires non-empty StatusReasonCode and Description".into());
            }
            issues.push(Issue { location: loc.clone(), description: desc, reason });
        }
    }
    if code == Code::Rejected && description.is_none() && issues.is_empty() {
        return Err("MLS RE requires a Response Description or at least one LineResponse".into());
    }
    Ok(Mls {
        id: non_empty("ID", t(r, CBC, "ID")?)?,
        sender_spid: ep("SenderParty")?,
        receiver_spid: ep("ReceiverParty")?,
        code,
        description,
        reference: non_empty(
            "DocumentReference/ID",
            t(d.one_child(dr, CAC, "DocumentReference").map_err(|e| e.0)?, CBC, "ID")?,
        )?,
        issues,
        issue_date: non_empty("IssueDate", t(r, CBC, "IssueDate")?)?,
        issue_time: non_empty("IssueTime", t(r, CBC, "IssueTime")?)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let m = Mls {
            id: "3f64739a-72eb-4d27-b835-5fd1ba504a7b".into(),
            sender_spid: "000001".into(),
            receiver_spid: "000002".into(),
            code: Code::Rejected,
            description: Some("The document was rejected because it failed validation".into()),
            reference: "90f14eff-3705-4869-ad3c-caae270a234e".into(),
            issues: vec![Issue {
                location: "NA".into(),
                description: "[ibr-co-15] totals <mismatch>".into(),
                reason: "BV".into(),
            }],
            issue_date: "2026-12-16".into(),
            issue_time: "10:00:00Z".into(),
        };
        assert_eq!(parse(&build(&m)).unwrap(), m);
    }

    #[test]
    fn rejects_invalid_profile_scheme_or_empty_rejection_reason() {
        let m = Mls {
            id: "3f64739a-72eb-4d27-b835-5fd1ba504a7b".into(),
            sender_spid: "000001".into(),
            receiver_spid: "000002".into(),
            code: Code::Rejected,
            description: Some("Validation failed".into()),
            reference: "90f14eff-3705-4869-ad3c-caae270a234e".into(),
            issues: vec![],
            issue_date: "2026-12-16".into(),
            issue_time: "10:00:00Z".into(),
        };
        let valid = build(&m);
        assert!(parse(&valid).is_ok());
        assert!(parse(&valid.replace(PROFILE_ID, "urn:wrong")).is_err());
        assert!(parse(&valid.replacen("schemeID=\"0242\"", "schemeID=\"0235\"", 1)).is_err());
        assert!(parse(&valid.replace("<cbc:Description>Validation failed</cbc:Description>", "")).is_err());
    }
}

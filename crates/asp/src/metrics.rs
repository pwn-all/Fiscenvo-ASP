//! Metrics in the Prometheus text format, on each service's internal ops listener. Counters are per process
//! (Prometheus sums the replicas); the queue gauges come from the database, so every worker reports the same
//! cluster-wide numbers (use `max` across replicas, not `sum`) — they drive autoscaling of the workers.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Upper bounds (seconds) of the latency histogram buckets.
const BUCKETS: [f64; 15] = [0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0];

#[derive(Default)]
pub struct Histogram {
    counts: [AtomicU64; 15],
    count: AtomicU64,
    /// Sum in microseconds.
    sum_us: AtomicU64,
}

impl Histogram {
    pub fn observe(&self, secs: f64) {
        if let Some(i) = BUCKETS.iter().position(|b| secs <= *b) {
            self.counts[i].fetch_add(1, Ordering::Relaxed);
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_us.fetch_add((secs * 1e6) as u64, Ordering::Relaxed);
    }

    fn render(&self, name: &str, help: &str, out: &mut String) {
        out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} histogram\n"));
        self.render_series(name, "", out);
    }

    /// One labelled series (`labels` like `kind="send",`) without the HELP/TYPE lines.
    fn render_series(&self, name: &str, labels: &str, out: &mut String) {
        let mut cumulative = 0;
        for (b, c) in BUCKETS.iter().zip(&self.counts) {
            cumulative += c.load(Ordering::Relaxed);
            out.push_str(&format!("{name}_bucket{{{labels}le=\"{b}\"}} {cumulative}\n"));
        }
        let n = self.count.load(Ordering::Relaxed);
        let plain = labels.trim_end_matches(',');
        let braces = if plain.is_empty() { String::new() } else { format!("{{{plain}}}") };
        out.push_str(&format!("{name}_bucket{{{labels}le=\"+Inf\"}} {n}\n{name}_count{braces} {n}\n"));
        out.push_str(&format!("{name}_sum{braces} {}\n", self.sum_us.load(Ordering::Relaxed) as f64 / 1e6));
    }
}

#[derive(Default)]
pub struct Metrics {
    pub submitted: AtomicU64,
    pub rejected: AtomicU64,
    pub received: AtomicU64,
    pub as4_sent: AtomicU64,
    pub as4_send_failed: AtomicU64,
    pub as4_inbound_refused: AtomicU64,
    pub as4_inbound_second: AtomicU64,
    pub as4_receipts_late: AtomicU64,
    pub tdd_reported: AtomicU64,
    pub mls_sent: AtomicU64,
    pub webhooks_delivered: AtomicU64,
    pub webhooks_failed: AtomicU64,
    pub jobs_failed: AtomicU64,
    pub jobs_done: AtomicU64,
    pub jobs_retried: AtomicU64,
    pub jobs_deferred: AtomicU64,
    /// Not exported: no job waits for anybody to answer, as far as this process has looked (`jobs::answers`; only workers look).
    pub nobody_waits: AtomicBool,
    /// Nor this: this worker does not reach the object store, and takes no job that needs it (`jobs::job_kinds`).
    pub store_away: AtomicBool,
    pub lease_expiries: AtomicU64,
    pub leases_lost: AtomicU64,
    pub leases_released: AtomicU64,
    pub rate_limited: AtomicU64,
    pub quota_refused: AtomicU64,
    pub requests_shed: AtomicU64,
    pub leader_terms: AtomicU64,
    pub is_leader: AtomicU64,
    pub singleton_runs: AtomicU64,
    pub connections_refused: AtomicU64,
    pub late_transmissions: AtomicU64,
    pub slow_clients_cut: AtomicU64,
    pub revocation_ocsp: AtomicU64,
    pub revocation_crl: AtomicU64,
    pub revocation_soft_failed: AtomicU64,
    pub send_latency: Histogram,
    /// Per job kind: [`JOB_KINDS`].
    pub job_latency: [Histogram; 5],
    pub validate_latency: Histogram,
    pub as4_build_latency: Histogram,
    pub as4_receive_latency: Histogram,
}

/// Job kinds with their own latency series; anything else is "other".
pub const JOB_KINDS: [&str; 5] = ["send", "report", "mls", "webhook", "other"];

impl Metrics {
    pub fn job(&self, kind: &str) -> &Histogram {
        let i = JOB_KINDS.iter().position(|k| *k == kind).unwrap_or(JOB_KINDS.len() - 1);
        &self.job_latency[i]
    }
}

pub fn inc(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

/// Seconds until `cert` expires (negative once it has): the alert "certificate expiring within 30 days".
pub fn certificate_expiry(cert: &peppol::cert::Cert) -> f64 {
    cert.validity().1 as f64 - crate::now_secs() as f64
}

/// The expiry gauge of the certificates this process uses (`crate::certificates`).
pub fn render_certificates(certs: &[(String, &peppol::cert::Cert)], out: &mut String) {
    out.push_str("# HELP asp_certificate_expiry_seconds Seconds until the certificate expires (negative: expired)\n# TYPE asp_certificate_expiry_seconds gauge\n");
    for (which, c) in certs {
        out.push_str(&format!("asp_certificate_expiry_seconds{{certificate=\"{which}\"}} {}\n", certificate_expiry(c)));
    }
}

/// What the operator has to do about end users (`end_user::to_do`), from the database like the queue's gauges.
pub fn render_end_users((incomplete, due): (i64, i64), out: &mut String) {
    for (name, help, v) in [
        (
            "asp_end_users_incomplete",
            "Participants taken on whose end user's record lacks something that Peppol requires (production only)",
            incomplete,
        ),
        (
            "asp_end_users_due",
            "Participants taken on whose end user nobody has checked for a year, or since a change (production only)",
            due,
        ),
    ] {
        *out += &format!("# HELP {name} {help}\n# TYPE {name} gauge\n{name} {v}\n");
    }
}

/// `ops::removals_overdue`, from the database like the queue's gauges.
pub fn render_removals(overdue: usize, out: &mut String) {
    let name = "asp_participants_removal_overdue";
    let help = "Participants whose removal is not done within the working days that their country allows";
    *out += &format!("# HELP {name} {help}\n# TYPE {name} gauge\n{name} {overdue}\n");
}

/// The work queue as autoscaling sees it.
pub struct Queue {
    pub open: i64,
    pub ready: i64,
    pub running: i64,
    pub oldest_ready_secs: f64,
    /// Age of the oldest open job that carries a document or its report, waiting ones included.
    pub oldest_document_secs: f64,
    /// The same of status messages (MLS): apart, as one may wait for weeks until its access point can be found.
    pub oldest_mls_secs: f64,
    /// Documents whose sending began more than ten minutes ago and is not over (their clients know: `delay`). Not those whose
    /// receiver is not on Peppol, so far or ever (`jobs::reported_only`): nothing is wrong with them.
    pub documents_delayed: i64,
    pub dead_7d: i64,
    /// Days until the first partitioned table runs out of partitions.
    pub partitions_ahead_days: f64,
    /// Documents whose FTA report is not confirmed within FTA_REPORTING_DEADLINE_MINUTES.
    pub fta_overdue: i64,
    /// Documents whose report or its withdrawal a tax authority has refused, and not mended since. Not those of IRAS,
    /// which are the seller's to mend (`ops::refused`).
    pub fta_refused: i64,
    /// Documents awaiting or missing an MLS response past MLS_DEADLINE_MINUTES.
    pub mls_overdue: i64,
    /// Registered participants that the SML's DNS did not show at our SMP (`sml::check`).
    pub unpublished: i64,
}

pub async fn queue(
    db: impl sqlx::PgExecutor<'_>,
    fta_deadline: std::time::Duration,
    mls_deadline: std::time::Duration,
) -> Option<Queue> {
    #[allow(clippy::type_complexity)]
    let r: Result<(i64, i64, i64, f64, f64, f64, i64, i64, f64, i64, i64, i64, i64), _> = sqlx::query_as(
        "SELECT count(*),
                count(*) FILTER (WHERE run_at <= now() AND attempts < max_attempts AND (locked_until IS NULL OR locked_until < now())),
                count(*) FILTER (WHERE locked_until >= now()),
                coalesce(extract(epoch FROM now() - min(run_at) FILTER (WHERE run_at <= now() AND attempts < max_attempts
                    AND (locked_until IS NULL OR locked_until < now())))::float8, 0),
                coalesce(extract(epoch FROM now() - min(created_at)
                    FILTER (WHERE kind IN ('send', 'clear', 'report', 'report_withdraw', 'iras')))::float8, 0),
                coalesce(extract(epoch FROM now() - min(created_at) FILTER (WHERE kind = 'mls'))::float8, 0),
                count(*) FILTER (WHERE kind = 'send' AND created_at < now() - interval '10 minutes'
                    AND waits_for IS DISTINCT FROM 'registration'),
                (SELECT count(*) FROM jobs WHERE done_at > now() - interval '7 days' AND last_error IS NOT NULL),
                (SELECT coalesce(min(extract(epoch FROM upper - now()) / 86400), 0)::float8
                 FROM (SELECT max(upper_bound) AS upper FROM asp_partitions GROUP BY parent) t),
                (SELECT count(*) FROM (
                    SELECT id FROM documents
                     WHERE fta_state = 'pending' AND NOT sandbox
                       AND CASE WHEN direction = 'outbound' AND starts_with(sender, '0195:') THEN sent_at
                                WHEN tdd_attempt > 0 OR mls_rejected THEN updated_at ELSE created_at END
                           < now() - make_interval(secs => $1)
                    UNION
                    SELECT id FROM documents
                     WHERE tdd_withdraw_requested_at IS NOT NULL
                       AND tdd_withdraw_sent_at IS NULL
                       AND fta_state NOT IN ('withdrawn', 'not_required')
                       AND NOT sandbox
                       AND tdd_withdraw_requested_at < now() - make_interval(secs => $1)
                 ) fta_overdue),
                (SELECT count(*) FROM documents
                  WHERE fta_state = 'rejected' AND NOT sandbox
                    AND NOT (direction = 'outbound' AND (state = 'rejected' OR starts_with(sender, '0195:')))),
                (SELECT count(*) FROM (
                    SELECT id FROM documents
                     WHERE direction = 'outbound' AND NOT report_only AND state = 'sent'
                       AND NOT sandbox AND positive_mls_expected AND lower(receiver) LIKE '0235:%'
                       AND coalesce(sent_at, created_at) < now() - make_interval(secs => $2)
                    UNION
                    SELECT id FROM documents
                     WHERE direction = 'outbound' AND NOT report_only AND state = 'sent'
                       AND NOT sandbox AND positive_mls_expected AND receiver LIKE '0248:%' AND sender LIKE '0248:%'
                       AND coalesce(sent_at, created_at) < now() - make_interval(secs => $2)
                    UNION
                    SELECT id FROM documents
                     WHERE fta_state = 'reported' AND NOT sandbox AND NOT (direction = 'outbound' AND state = 'rejected')
                       AND coalesce(tdd_withdraw_sent_at, tdd_sent_at, created_at)
                           < now() - make_interval(secs => $2)
                    UNION
                    SELECT id FROM documents
                     WHERE direction = 'inbound' AND mls_required AND mls_sent_at IS NULL
                       AND NOT sandbox AND created_at < now() - make_interval(secs => $2)
                 ) mls_overdue),
                (SELECT count(*) FROM participants WHERE unpublished AND status = 'registered')
         FROM jobs WHERE done_at IS NULL",
    )
    .bind(fta_deadline.as_secs_f64())
    .bind(mls_deadline.as_secs_f64())
    .fetch_one(db)
    .await;
    let (
        open,
        ready,
        running,
        oldest_ready_secs,
        oldest_document_secs,
        oldest_mls_secs,
        documents_delayed,
        dead_7d,
        partitions_ahead_days,
        fta_overdue,
        fta_refused,
        mls_overdue,
        unpublished,
    ) = r.ok()?;
    Some(Queue {
        open,
        ready,
        running,
        oldest_ready_secs,
        oldest_document_secs,
        oldest_mls_secs,
        documents_delayed,
        dead_7d,
        partitions_ahead_days,
        fta_overdue,
        fta_refused,
        mls_overdue,
        unpublished,
    })
}

impl Metrics {
    pub fn render(&self, service: &str, queue: Option<Queue>) -> String {
        let version = env!("CARGO_PKG_VERSION");
        let mut out = format!(
            "# HELP asp_service_info The service this process runs, and its release\n# TYPE asp_service_info gauge\nasp_service_info{{service=\"{service}\",version=\"{version}\"}} 1\n"
        );
        for (name, help, v) in [
            ("asp_documents_submitted_total", "Documents submitted by clients", &self.submitted),
            ("asp_documents_rejected_total", "Submitted documents rejected by validation", &self.rejected),
            ("asp_documents_received_total", "Business documents received over Peppol", &self.received),
            ("asp_as4_sent_total", "AS4 messages delivered with a valid receipt", &self.as4_sent),
            ("asp_as4_send_failed_total", "AS4 sending attempts that failed", &self.as4_send_failed),
            (
                "asp_as4_inbound_refused_total",
                "Inbound AS4 messages answered with an ebMS error, or with HTTP 413",
                &self.as4_inbound_refused,
            ),
            (
                "asp_as4_inbound_second_certificate_total",
                "Inbound AS4 messages encrypted to PEPPOL_AP_SECOND_CERT_PATH, from access points that signed them",
                &self.as4_inbound_second,
            ),
            (
                "asp_as4_receipts_late_total",
                "Receipts for inbound Peppol messages that took more than two seconds after their last byte",
                &self.as4_receipts_late,
            ),
            ("asp_tdd_reported_total", "Tax Data Documents delivered to the FTA's corner 5", &self.tdd_reported),
            ("asp_mls_sent_total", "Message Level Status messages sent", &self.mls_sent),
            ("asp_webhooks_delivered_total", "Webhook deliveries answered with 2xx", &self.webhooks_delivered),
            ("asp_webhooks_failed_total", "Webhook delivery attempts that failed", &self.webhooks_failed),
            ("asp_jobs_failed_total", "Job attempts that failed", &self.jobs_failed),
            ("asp_jobs_done_total", "Jobs finished successfully", &self.jobs_done),
            ("asp_jobs_retried_total", "Job attempts that failed and will be retried", &self.jobs_retried),
            (
                "asp_jobs_deferred_total",
                "Jobs put back without a failure: a full quota, no room for a large document, an answer that says not yet",
                &self.jobs_deferred,
            ),
            (
                "asp_job_lease_expiries_total",
                "Jobs taken over after their worker's lease expired",
                &self.lease_expiries,
            ),
            ("asp_job_leases_lost_total", "Running jobs whose lease another worker took over", &self.leases_lost),
            ("asp_job_leases_released_total", "Jobs handed back unfinished at shutdown", &self.leases_released),
            ("asp_rate_limited_total", "API requests refused by the cluster-wide rate limit", &self.rate_limited),
            ("asp_quota_refused_total", "Requests refused by a cluster-wide concurrency quota", &self.quota_refused),
            (
                "asp_requests_shed_total",
                "Requests answered 503 at once: MAX_CONCURRENT_REQUESTS in progress, or no room for their data",
                &self.requests_shed,
            ),
            ("asp_leader_terms_total", "Times this process became the leader", &self.leader_terms),
            ("asp_singleton_runs_total", "Periodic singleton task runs by this process", &self.singleton_runs),
            (
                "asp_documents_late_total",
                "Documents submitted after the transmission deadline (TRANSMISSION_DEADLINE_BUSINESS_DAYS)",
                &self.late_transmissions,
            ),
            (
                "asp_connections_refused_total",
                "Connections closed at once: MAX_CONNECTIONS or MAX_CONNECTIONS_PER_IP reached",
                &self.connections_refused,
            ),
            (
                "asp_slow_clients_cut_total",
                "Connections and requests cut off: request head too slow, idle too long, body below BODY_MIN_RATE",
                &self.slow_clients_cut,
            ),
            ("asp_revocation_ocsp_total", "Certificates whose status OCSP decided", &self.revocation_ocsp),
            ("asp_revocation_crl_total", "Certificates whose status a CRL decided", &self.revocation_crl),
            (
                "asp_revocation_soft_failed_total",
                "Certificates accepted without a revocation status (soft-fail, test stage)",
                &self.revocation_soft_failed,
            ),
        ] {
            out += &format!("# HELP {name} {help}\n# TYPE {name} counter\n{name} {}\n", v.load(Ordering::Relaxed));
        }
        out += &format!(
            "# HELP asp_leader Whether this process holds the leader lease\n# TYPE asp_leader gauge\nasp_leader {}\n",
            self.is_leader.load(Ordering::Relaxed)
        );
        self.send_latency.render("asp_as4_send_seconds", "Time to deliver one AS4 message (receipt checked)", &mut out);
        out.push_str("# HELP asp_job_seconds Time one job attempt took, per kind\n# TYPE asp_job_seconds histogram\n");
        for (kind, h) in JOB_KINDS.iter().zip(&self.job_latency) {
            h.render_series("asp_job_seconds", &format!("kind=\"{kind}\","), &mut out);
        }
        self.validate_latency.render("asp_validate_seconds", "Time to validate one document", &mut out);
        self.as4_build_latency.render(
            "asp_as4_build_seconds",
            "Time to sign, compress and encrypt one AS4 message",
            &mut out,
        );
        self.as4_receive_latency.render(
            "asp_as4_receive_seconds",
            "Time to verify, decrypt and unpack one inbound AS4 message",
            &mut out,
        );
        if let Some(q) = queue {
            for (name, help, v) in [
                ("asp_jobs_due", "Jobs not finished (waiting, backing off or running)", q.open as f64),
                ("asp_jobs_ready", "Jobs that could run now (queue depth for autoscaling)", q.ready as f64),
                ("asp_jobs_running", "Jobs held under a live lease", q.running as f64),
                ("asp_jobs_oldest_ready_seconds", "Age of the oldest job that could run now", q.oldest_ready_secs),
                (
                    "asp_documents_oldest_open_seconds",
                    "Age of the oldest document or report still to be sent, cleared or reported (waiting ones too)",
                    q.oldest_document_secs,
                ),
                (
                    "asp_mls_oldest_open_seconds",
                    "Age of the oldest status message (MLS) still to be sent (waiting ones too)",
                    q.oldest_mls_secs,
                ),
                (
                    "asp_documents_delayed",
                    "Documents whose sending has been open for more than ten minutes",
                    q.documents_delayed as f64,
                ),
                ("asp_jobs_dead", "Jobs that ran out of attempts in the last 7 days", q.dead_7d as f64),
                (
                    "asp_partitions_ahead_days",
                    "Days until a partitioned table has no partition for new rows (alert below 31)",
                    q.partitions_ahead_days,
                ),
                (
                    "asp_fta_reports_overdue",
                    "Documents whose pending FTA report was not delivered within FTA_REPORTING_DEADLINE_MINUTES",
                    q.fta_overdue as f64,
                ),
                (
                    "asp_fta_reports_refused",
                    "Documents whose report to a tax authority other than IRAS, or its withdrawal, the authority refused, and nobody mended",
                    q.fta_refused as f64,
                ),
                (
                    "asp_mls_overdue",
                    "Documents awaiting or missing an MLS response past MLS_DEADLINE_MINUTES",
                    q.mls_overdue as f64,
                ),
                (
                    "asp_participants_unpublished",
                    "Registered participants for which the SML's DNS did not name our SMP at the last daily check",
                    q.unpublished as f64,
                ),
            ] {
                out += &format!("# HELP {name} {help}\n# TYPE {name} gauge\n{name} {v}\n");
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn histogram_buckets_are_cumulative() {
        let m = super::Metrics::default();
        m.send_latency.observe(0.01);
        m.send_latency.observe(0.3);
        m.send_latency.observe(100.0);
        let out = m.render("worker", None);
        assert!(out.contains("asp_as4_send_seconds_bucket{le=\"0.05\"} 1\n"), "{out}");
        assert!(out.contains("asp_as4_send_seconds_bucket{le=\"0.5\"} 2\n"));
        assert!(out.contains("asp_as4_send_seconds_bucket{le=\"+Inf\"} 3\n"));
        assert!(out.contains(concat!(
            "asp_service_info{service=\"worker\",version=\"",
            env!("CARGO_PKG_VERSION"),
            "\"} 1\n"
        )));
        assert!(!out.contains("asp_jobs_ready"), "queue gauges only where jobs run");
        m.job("send").observe(0.2);
        m.job("smp_register").observe(0.2);
        let out = m.render("worker", None);
        assert!(out.contains("asp_job_seconds_bucket{kind=\"send\",le=\"0.25\"} 1\n"), "{out}");
        assert!(out.contains("asp_job_seconds_count{kind=\"other\"} 1\n"));
        assert!(out.contains("asp_validate_seconds_count 0\n"));
    }
}

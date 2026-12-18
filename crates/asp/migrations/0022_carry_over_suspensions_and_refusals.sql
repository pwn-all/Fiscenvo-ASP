-- Carry over state recorded before migrations 0020 and 0021:
-- 1. Suspensions made before `clients.operator_suspended` existed (0020) were stored in `clients.disabled`. Keep a
--    partner's own suspension in `disabled`, and mark every other one (clients without a partner, clients whose
--    latest suspension/reactivation audit line is the operator's, or without one) as `operator_suspended` too.
--    `disabled` stays true so pre-0020 API replicas (which check only `disabled`) never reactivate suspended
--    accounts during a rolling upgrade or rollback; operator reactivation clears both flags when no partner
--    suspension stands (`partner::set_suspended_in`).
-- 2. Refusals recorded in `jobs.peer_refused` and `job_history.peer_refused` (0017) before `peer_refusals` existed
--    (0021) are copied into `peer_refusals` for single-transmission jobs (`send`, `report`), so a later EBMS:4001
--    after upgrade or `document-retry` still counts as refused. Multi-transmission jobs (`mls`, `peppol_report`)
--    did not record which transmission was refused in the single boolean, so they are not guessed.
-- Data-only DML (no DDL locks); idempotent. Drain workers older than migration 0021 before applying this migration
-- so legacy workers do not write to `jobs.peer_refused` after the backfill.
SET LOCAL lock_timeout = '5s';

UPDATE clients c
SET operator_suspended = true
WHERE c.disabled AND NOT c.operator_suspended
  AND (
    c.partner_id IS NULL
    OR COALESCE(
      (SELECT a.actor = 'operator' AND a.action = 'client.suspended'
         FROM audit_log a
        WHERE a.client_id = c.id AND a.action IN ('client.suspended', 'client.reactivated')
        ORDER BY a.id DESC
        LIMIT 1),
      true
    )
  );

INSERT INTO peer_refusals (ref_id, transmission)
SELECT j.ref_id,
       CASE j.kind
           WHEN 'send' THEN 'document'
           WHEN 'report' THEN 'tdd'
       END AS transmission
FROM (
    SELECT kind, ref_id FROM jobs WHERE peer_refused AND kind IN ('send', 'report')
    UNION
    SELECT kind, ref_id FROM job_history WHERE peer_refused AND kind IN ('send', 'report')
) j
ON CONFLICT (ref_id, transmission) DO NOTHING;

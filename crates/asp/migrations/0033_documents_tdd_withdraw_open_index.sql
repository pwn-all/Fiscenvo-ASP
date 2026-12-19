-- no-transaction
-- Count outbound documents awaiting delivery of a Withdraw TDD past FTA_REPORTING_DEADLINE_MINUTES
-- (asp_fta_reports_overdue) without scanning historical rows. Built without blocking writes; if the build
-- fails, see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY documents_tdd_withdraw_open
    ON documents (tdd_withdraw_requested_at)
    WHERE tdd_withdraw_requested_at IS NOT NULL AND tdd_withdraw_sent_at IS NULL AND NOT sandbox;

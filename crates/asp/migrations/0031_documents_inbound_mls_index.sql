-- no-transaction
-- Count inbound documents whose required MLS has not been sent past MLS_DEADLINE_MINUTES
-- (asp_mls_overdue), including exhausted MLS jobs, without scanning historical rows.
-- Built without blocking writes; if the build fails, see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY documents_mls_inbound_open
    ON documents (created_at)
    WHERE direction = 'inbound' AND mls_required AND mls_sent_at IS NULL AND NOT sandbox;

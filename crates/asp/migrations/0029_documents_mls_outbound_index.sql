-- no-transaction
-- Count outbound domestic UAE documents awaiting a C3 MLS past MLS_DEADLINE_MINUTES (asp_mls_overdue)
-- without scanning historical rows. Built without blocking writes; if the build fails,
-- see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY documents_mls_outbound_open
    ON documents (created_at)
    WHERE direction = 'outbound' AND NOT report_only AND state = 'sent' AND NOT sandbox AND lower(receiver) LIKE '0235:%';

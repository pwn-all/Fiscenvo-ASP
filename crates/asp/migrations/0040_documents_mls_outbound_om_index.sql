-- no-transaction
-- Oman's counterpart of documents_mls_outbound_open (0029): documents awaiting a C3 MLS past MLS_DEADLINE_MINUTES. Built
-- without blocking writes; if the build fails, see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY documents_mls_outbound_open_om
    ON documents (created_at)
    WHERE direction = 'outbound' AND NOT report_only AND state = 'sent' AND NOT sandbox AND receiver LIKE '0248:%';

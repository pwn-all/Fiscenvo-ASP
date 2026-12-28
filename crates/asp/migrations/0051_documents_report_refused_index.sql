-- no-transaction
-- The documents whose report, or its withdrawal, a tax authority has refused (asp::ops::status, `asp_fta_reports_refused`):
-- counted at every scrape. Few are. Built without blocking writes; if the build fails, see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY documents_report_refused ON documents (created_at) WHERE fta_state = 'rejected';

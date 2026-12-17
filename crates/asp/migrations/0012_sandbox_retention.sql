-- no-transaction
-- The leader's sandbox cleanup (asp::sandbox::cleanup) finds sandbox documents past their retention date without
-- walking the production documents kept for years. Built without blocking writes.
CREATE INDEX CONCURRENTLY documents_sandbox_retention ON documents (retain_until) WHERE sandbox;

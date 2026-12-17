-- no-transaction
-- An account's documents in (created_at, id) order: lists without a direction filter, usage counts and archive
-- exports page through them without sorting the account's whole history. Built without blocking writes; if the
-- build fails, see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY documents_client_created ON documents (client_id, created_at, id);

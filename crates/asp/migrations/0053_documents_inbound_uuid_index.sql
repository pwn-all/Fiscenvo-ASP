-- no-transaction
-- The received documents by their UUID, which somebody quotes who looks for one (asp::ops, `document-find`). Built
-- without blocking writes; if the build fails, see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY documents_inbound_uuid ON documents (doc_uuid) WHERE direction = 'inbound';

-- no-transaction
-- The documents that documents_outbound_uuid (0002) leaves out, by the UUID that somebody quotes who looks for one
-- (asp::ops, `document-find`): the received ones, and those of ours that a correction has replaced or MyInvois has
-- refused. Built without blocking writes; if the build fails, see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY documents_inbound_or_rejected_uuid ON documents (doc_uuid)
    WHERE direction = 'inbound' OR state = 'rejected';

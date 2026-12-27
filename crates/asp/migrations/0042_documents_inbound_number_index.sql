-- no-transaction
-- The document that a received one repeats in another envelope (asp::pipeline::store_inbound), looked for with every document
-- received. Built without blocking writes; if the build fails, see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY documents_inbound_number ON documents (client_id, number) WHERE direction = 'inbound';

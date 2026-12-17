-- no-transaction
-- A partner's clients, newest first (the partner API's list). Built without blocking writes.
CREATE INDEX CONCURRENTLY clients_partner ON clients (partner_id, created_at, id) WHERE partner_id IS NOT NULL;

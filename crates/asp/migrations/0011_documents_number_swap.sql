-- 0010's index replaces 0007's under its old name (the code names it). Dropping an index locks its table for a
-- moment: never wait long for that lock.
SET LOCAL lock_timeout = '5s';
DROP INDEX documents_outbound_number;
ALTER INDEX documents_outbound_number_live RENAME TO documents_outbound_number;

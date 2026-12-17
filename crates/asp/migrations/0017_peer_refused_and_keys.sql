-- Each statement here takes a strong lock for a moment only: never wait long for it.
SET LOCAL lock_timeout = '5s';

-- 0016's index replaces the uniqueness of verified participants under its old name.
DROP INDEX participants_value;
ALTER INDEX participants_value_live RENAME TO participants_value;

-- The partner of a client (0009) refers to a partner: checked without blocking writes to clients.
ALTER TABLE clients VALIDATE CONSTRAINT clients_partner_id_fkey;

-- A receiving access point's refusal of a job's message, remembered for the job's life and its history: a later
-- signed EBMS:4001 DuplicateDetected about the same message then means "it refused it", not "it has it", whatever
-- other errors came in between (`last_error` holds only the latest). Copied by `fiscenvo-asp document-retry`.
ALTER TABLE jobs ADD COLUMN peer_refused boolean NOT NULL DEFAULT false;
ALTER TABLE job_history ADD COLUMN peer_refused boolean NOT NULL DEFAULT false;

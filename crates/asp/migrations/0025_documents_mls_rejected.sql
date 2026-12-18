-- Record when an outbound document's `failed` state or an FTA report's `rejected` state came from a
-- business rejection (MLS RE), so evidence reconciliation and operator retries preserve that verdict
-- rather than treating it as an exhausted transport failure.
SET LOCAL lock_timeout = '5s';
ALTER TABLE documents ADD COLUMN IF NOT EXISTS mls_rejected boolean NOT NULL DEFAULT false;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS fta_mls_rejected boolean NOT NULL DEFAULT false;

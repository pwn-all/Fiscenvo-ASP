-- Track TDD resubmission attempts (TDT-006 = 'R') and Withdraw TDD transmissions (TDT-006 = 'W')
-- separately from the initial TDD evidence so original receipts remain intact and retries use
-- distinct transmission keys in peer_acceptances. Additive only; safe for rolling upgrades.
SET LOCAL lock_timeout = '5s';
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_attempt integer NOT NULL DEFAULT 0;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_withdraw bytea;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_withdraw_instance_id text;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_withdraw_receipt bytea;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_withdraw_peer_ap text;

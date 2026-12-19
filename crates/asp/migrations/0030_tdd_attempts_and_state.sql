-- Preserve immutable per-attempt TDD evidence (S/F/R/W), track withdraw MLS rejection,
-- withdrawal request clocks, AS4 message IDs and signed reference digests for certification,
-- transmission timestamps separately from document creation, and lock inbound MLS outcomes
-- before dispatch. Pure fast additive DDL (no multi-row UPDATE while holding table locks);
-- bounded 5 000-row batched online backfills run separately after migration in `migrate_with`.
SET LOCAL lock_timeout = '5s';

ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_withdraw_attempt integer NOT NULL DEFAULT 0;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_withdraw_mls_rejected boolean NOT NULL DEFAULT false;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_withdraw_requested_at timestamptz;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS sent_at timestamptz;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_dispatched_at timestamptz;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_sent_at timestamptz;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_withdraw_dispatched_at timestamptz;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_withdraw_sent_at timestamptz;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_as4_message_id text;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_withdraw_as4_message_id text;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS sent_ref_digests jsonb;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_ref_digests jsonb;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS tdd_withdraw_ref_digests jsonb;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS positive_mls_expected boolean NOT NULL DEFAULT true;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS mls_required boolean NOT NULL DEFAULT false;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS mls_sent_at timestamptz;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS mls_outcome text;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS mls_target text;
ALTER TABLE documents ADD COLUMN IF NOT EXISTS mls_instance_id text;

CREATE TABLE IF NOT EXISTS tdd_attempts (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    document_id uuid NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
    attempt_no integer NOT NULL,
    kind text NOT NULL CHECK (kind IN ('S', 'F', 'R', 'W')),
    transmission_key text NOT NULL,
    instance_id text NOT NULL,
    as4_message_id text,
    ref_digests jsonb,
    peer_ap text,
    xml bytea NOT NULL,
    receipt bytea,
    dispatched_at timestamptz,
    sent_at timestamptz,
    mls_code text CHECK (mls_code IS NULL OR mls_code IN ('AP', 'AB', 'RE')),
    mls_at timestamptz,
    mls_detail bytea,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (document_id, transmission_key)
);

CREATE INDEX IF NOT EXISTS tdd_attempts_document_idx ON tdd_attempts (document_id, created_at, attempt_no);
CREATE UNIQUE INDEX IF NOT EXISTS tdd_attempts_instance_idx ON tdd_attempts (instance_id);

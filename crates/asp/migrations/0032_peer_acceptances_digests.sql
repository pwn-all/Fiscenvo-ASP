-- Store the SHA-256 non-repudiation reference digests of each accepted AS4 transmission alongside its
-- durable acceptance record so crash/storage-outage reconciliation preserves full certification evidence.
-- Single-table additive DDL only.
SET LOCAL lock_timeout = '5s';

ALTER TABLE peer_acceptances ADD COLUMN IF NOT EXISTS ref_digests jsonb;

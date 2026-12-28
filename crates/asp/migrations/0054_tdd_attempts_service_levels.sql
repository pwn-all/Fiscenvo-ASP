-- The same as 0049 of each attempt at a report to a tax authority. NULL in what an older release has sent.
-- as4_timestamp: when it went out for the first time and may have arrived, by its own AS4 timestamp (dispatched_at: the
--   last time).
-- envelope_bytes: its SBDH envelope, uncompressed; not that of the document, whose attachments a report leaves out.
SET LOCAL lock_timeout = '5s';

ALTER TABLE tdd_attempts
    ADD COLUMN as4_timestamp timestamptz,
    ADD COLUMN envelope_bytes integer;

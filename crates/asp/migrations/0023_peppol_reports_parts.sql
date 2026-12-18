-- Record TSR and EUSR delivery separately alongside the reporting receiver they were sent to, so a retry after
-- EUSR fails transiently does not re-send an already delivered TSR, and a mid-flight change of
-- PEPPOL_REPORTING_RECEIVER cannot split a month's pair across two receivers.
-- Nullable columns: a catalogue change, no table rewrite.
SET LOCAL lock_timeout = '5s';
ALTER TABLE peppol_reports
    ADD COLUMN tsr_sent_at timestamptz,
    ADD COLUMN eusr_sent_at timestamptz,
    ADD COLUMN receiver text;

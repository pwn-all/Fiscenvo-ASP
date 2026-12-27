-- Reports of other countries than the UAE (asp::corner5).
-- report_stands: the receiver's access point refused the document, but its report is only replaced (by the corrected
-- document's) or taken back (when the client cancels it); mls_rejected would take it back at once.
-- tdd_uuid: the report's own UUID when the document corrects another one, whose report it replaces; else the document's id.
-- mls_type: what the envelope asked its receiver for (MLS_TYPE then): a retry and IRAS get the same envelope.
SET LOCAL lock_timeout = '5s';

ALTER TABLE documents
    ADD COLUMN report_stands boolean NOT NULL DEFAULT false,
    ADD COLUMN tdd_uuid uuid,
    ADD COLUMN mls_type text;

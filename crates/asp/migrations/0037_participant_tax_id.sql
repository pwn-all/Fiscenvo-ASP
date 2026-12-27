-- Where a tax authority clears documents before they are exchanged (Malaysia), the number the participant's own are
-- cleared under: `TIN` or `TIN:registration number`, or `exempt`. NULL: no such duty.
SET LOCAL lock_timeout = '5s';

ALTER TABLE participants ADD COLUMN tax_id text;

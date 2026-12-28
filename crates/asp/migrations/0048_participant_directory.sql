-- The name and country of a participant are published: as a business card in our SMP, and with it in the Peppol Directory.
-- Not for those registered before: nobody asked them (`participant-directory` of the operator).
SET LOCAL lock_timeout = '5s';

ALTER TABLE participants ADD COLUMN directory boolean NOT NULL DEFAULT false;

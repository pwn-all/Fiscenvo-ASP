-- The Peppol specifications a participant exchanges (asp::spec): PINT AE for everyone registered before. A
-- constant default, so no row is rewritten.
SET LOCAL lock_timeout = '5s';

ALTER TABLE participants ADD COLUMN specifications text[] NOT NULL DEFAULT '{pint-ae}';

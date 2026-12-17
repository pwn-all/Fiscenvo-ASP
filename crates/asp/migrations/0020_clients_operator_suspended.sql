-- The operator's suspension of a client, apart from its partner's (`disabled`): a request is refused while either
-- holds, and a partner lifts only its own. A column with a constant default: a catalogue change, no table rewrite.
SET LOCAL lock_timeout = '5s';
ALTER TABLE clients ADD COLUMN operator_suspended boolean NOT NULL DEFAULT false;

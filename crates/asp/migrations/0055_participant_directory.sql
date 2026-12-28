-- directory: the name and country of a participant are published: as a business card in our SMP, and with it in the
-- Peppol Directory. Not for those registered before: nobody asked them (`participant-directory` of the operator).
-- in_directory: whether the Directory has an entry of ours for it, as far as it has confirmed (asp::directory). NULL:
-- it was told something, and may have done it without an answer that reached us. What it still has to hear follows from
-- both columns and from the status, also after a node of the release before has changed that.
SET LOCAL lock_timeout = '5s';

ALTER TABLE participants
    ADD COLUMN directory boolean NOT NULL DEFAULT false,
    ADD COLUMN in_directory boolean DEFAULT false;

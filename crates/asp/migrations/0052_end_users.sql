-- The end user behind a participant (asp::end_user): who the company is, what it agreed to, and the operator's checks
-- of that. Every version of the record and every check is a row that stays; `content` is sealed JSON (the whole
-- record, or what it was checked against). On the participant, in clear, what lists and gauges need: the names of what
-- its record has, the last check, and when the next one is due. Both times NULL: nobody has checked it (everybody
-- registered before), so it is due at once.
-- removed_why: why the operator has taken the participant off the network (asp::ops); its client reads it.
SET LOCAL lock_timeout = '5s';

ALTER TABLE participants
    ADD COLUMN end_user_items text[] NOT NULL DEFAULT '{}',
    ADD COLUMN checked_at timestamptz,
    ADD COLUMN check_due timestamptz,
    ADD COLUMN removed_why text;

CREATE TABLE end_user_history (
    id             uuid PRIMARY KEY,
    n              bigserial,       -- the order they were stored in: after a failover the clock may be behind
    participant_id uuid NOT NULL REFERENCES participants (id),
    at             timestamptz NOT NULL DEFAULT clock_timestamp(),
    actor          text NOT NULL,   -- as in audit_log
    event          text NOT NULL CHECK (event IN ('record', 'check')),
    content        bytea NOT NULL
);
CREATE INDEX end_user_history_participant ON end_user_history (participant_id, n);

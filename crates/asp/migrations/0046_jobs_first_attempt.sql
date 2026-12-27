-- When a job was first tried (asp::jobs::claim), for the log and for the operator once something has not arrived for a day.
SET LOCAL lock_timeout = '5s';

ALTER TABLE jobs ADD COLUMN first_attempt_at timestamptz;

-- A receiving access point's signed refusal of one of our messages, by the transmission it refused: `ref_id` and
-- `transmission` are what our ebMS MessageId is made from (a document and "document", "tdd" or "mls-<code>"; a
-- monthly report period and its report's name), so every attempt of one message has the same key. A later signed
-- EBMS:4001 DuplicateDetected about that message then means "it refused it", not "it has it", whatever happened to
-- the job in between: recorded when the refusal arrives, kept as long as the document (the retention purge), across
-- the operator's retries and the job history's retention. It replaces jobs.peer_refused and job_history.peer_refused
-- (0017), which are no longer read or written. A new table: no lock on an existing one.
SET LOCAL lock_timeout = '5s';
CREATE TABLE peer_refusals (
    ref_id        uuid NOT NULL,
    transmission  text NOT NULL,
    refused_at    timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (ref_id, transmission)
);

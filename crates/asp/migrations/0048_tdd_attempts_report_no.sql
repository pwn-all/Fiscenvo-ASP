-- report_no: which of its document's reports an attempt belongs to (documents.tdd_report_no, 0047).
-- unanswered: how many times it went out, less the signed refusals. At 0 without a receipt, corner 5's access point has refused
-- it each time, and does not have it. Null: it has not gone out, or nobody counted (release 2.0.0 sent it).
-- refusal: the last of them that was counted (a worker writes it down until the database answers).
SET LOCAL lock_timeout = '5s';

ALTER TABLE tdd_attempts
    ADD COLUMN report_no integer NOT NULL DEFAULT 0,
    ADD COLUMN unanswered integer,
    ADD COLUMN refusal uuid;

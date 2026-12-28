-- Which of its document's reports an attempt belongs to (documents.tdd_report_no, 0047).
SET LOCAL lock_timeout = '5s';

ALTER TABLE tdd_attempts ADD COLUMN report_no integer NOT NULL DEFAULT 0;

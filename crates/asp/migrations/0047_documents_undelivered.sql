-- undelivered: a document that could not be delivered for good (its receiver did not answer for days, refused the message, or
-- is not on Peppol any more). Its report is treated like that of a refused one (mls_rejected, report_stands), but it may be
-- sent again.
-- tdd_kind: the type code of the report in progress, where it is not the one that tdd_attempt stands for (R after the
-- first): a report that corner 5 never answered goes again as what it was, and one after a withdrawal is a new one (S).
SET LOCAL lock_timeout = '5s';

ALTER TABLE documents
    ADD COLUMN undelivered boolean NOT NULL DEFAULT false,
    ADD COLUMN tdd_kind text;

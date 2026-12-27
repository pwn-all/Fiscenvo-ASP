-- Whom a failed job waits for (an access point, an SMP, the SML's DNS, a webhook endpoint, a tax authority's service; NULL:
-- nobody). Once they answer another job this one is due at once, but not before `wake_from` (asp::jobs::answers); `woken`
-- counts how often that was so.
SET LOCAL lock_timeout = '5s';

ALTER TABLE jobs ADD COLUMN waits_for text, ADD COLUMN wake_from timestamptz, ADD COLUMN woken smallint NOT NULL DEFAULT 0;

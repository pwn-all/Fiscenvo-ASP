-- The country of the participant that sends a document, as it was verified when the document was submitted
-- (COUNTRY_C1 and the Peppol statistics). NULL for older documents: the worker asks `participants`, as before.
SET LOCAL lock_timeout = '5s';

ALTER TABLE documents ADD COLUMN sender_country text;

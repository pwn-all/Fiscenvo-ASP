-- Who a document is between and how much it asks for, as the UBL says it: the names of seller and buyer, the currency, the
-- total to pay and the due date (pipeline::overview), for the list of documents and the webhook of a received one. Sealed
-- JSON, as errors is: personal and business data. NULL: stored before this column was there, or refused when it was
-- submitted or received. One that was accepted, and replaced or refused later, keeps it.
SET LOCAL lock_timeout = '5s';

ALTER TABLE documents ADD COLUMN overview bytea;

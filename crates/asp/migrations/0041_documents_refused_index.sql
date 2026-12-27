-- no-transaction
-- The refused document that a new one under the same number corrects (asp::pipeline::replace_refused_in), looked for with
-- every submission outside the UAE. Few documents are refused by their receiver.
CREATE INDEX CONCURRENTLY documents_refused ON documents (client_id, number)
    WHERE direction = 'outbound' AND state = 'failed' AND (mls_rejected OR report_stands);

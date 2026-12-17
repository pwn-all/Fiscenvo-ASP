-- One accepted outbound document per issuer, kind and number: an ERP that exports an invoice again
-- under a new UUID after a timeout must not send and report a second tax invoice with the same number.
-- Documents stored before this migration are left as they are (they may already hold such duplicates).
DO $$
BEGIN
    EXECUTE format(
        'CREATE UNIQUE INDEX documents_outbound_number ON documents (lower(sender), kind, number)
         WHERE direction = %L AND state <> %L AND number IS NOT NULL AND created_at >= %L',
        'outbound', 'rejected', now());
END
$$;

-- no-transaction
-- Sandbox participants (status 'sandbox') are never published, so they hold nobody's TIN: the uniqueness of
-- verified participants leaves them out. Built without blocking writes; 0017 puts it in place of the index it
-- replaces.
CREATE UNIQUE INDEX CONCURRENTLY participants_value_live ON participants (lower(value))
    WHERE status NOT IN ('deleted', 'unverified', 'sandbox');

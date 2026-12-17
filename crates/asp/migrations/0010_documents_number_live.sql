-- no-transaction
-- One accepted outbound document per issuer, kind and number (0007), for production documents only: a
-- sandbox account may claim any TIN, so its test invoices must never block the real company's numbers (sandbox
-- numbers are checked per account, in asp::pipeline). 0007's index covers documents from the moment it was
-- applied, which is never before 2026-12-16; this one covers documents from that date on. Built without
-- blocking writes; 0011 drops the index it replaces. If the build fails, see docs/OPERATIONS.md, "Migrations".
CREATE UNIQUE INDEX CONCURRENTLY documents_outbound_number_live ON documents (lower(sender), kind, number)
    WHERE direction = 'outbound' AND state <> 'rejected' AND number IS NOT NULL AND NOT sandbox
      AND created_at >= '2026-12-16 00:00:00+00';

-- no-transaction
-- Look up the latest open or completed job for a transmission during signed-receipt acceptance
-- without scanning retained completed jobs. Built without blocking writes; if the build fails,
-- see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY jobs_transmission_lookup
    ON jobs (kind, ref_id, (done_at IS NULL) DESC, id DESC);

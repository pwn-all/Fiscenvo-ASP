-- no-transaction
-- The jobs that wait for somebody (asp::jobs::answers), looked for whenever somebody answers. Built without blocking writes;
-- if the build fails, see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY jobs_waiting ON jobs (waits_for, run_at) WHERE done_at IS NULL AND waits_for IS NOT NULL;

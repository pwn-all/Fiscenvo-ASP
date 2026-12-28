-- no-transaction
-- The jobs that somebody's answer makes due (asp::jobs::answers), without those that one has woken already: after a long
-- outage each answer would read through all of those. Takes the place of jobs_waiting (0044; 0057). Built without blocking
-- writes; if the build fails, see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY jobs_to_wake ON jobs (waits_for, run_at)
    WHERE done_at IS NULL AND waits_for IS NOT NULL AND run_at > wake_from;

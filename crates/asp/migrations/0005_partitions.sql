-- Time partitioning of the append-only tables that grow with traffic: document_events (every state
-- change of every document: the audit trail), transmissions (one row per Peppol message sent or received: the
-- Peppol Reporting data), webhook_events, and job_history (finished jobs, moved out of the work queue).
-- Monthly range partitions on the time column; the leader creates them ahead (asp::partitions) and the retention
-- purge drops whole months instead of deleting rows.
--
-- Existing rows are not copied: each existing table becomes the partition "<table>_legacy" covering everything
-- before the next month (catalogue changes plus one index build for the new primary key; no rewrite), and it is
-- dropped like any other partition once everything in it is past retention.
--
-- Not partitioned, on purpose: documents (each has its own retention date, 30 days for refused submissions, and
-- unique keys over all time: idempotency key, invoice UUID, SBDH ids), as4_received (duplicate detection needs
-- (peer, MessageId) unique over all time; purged by its received_at index), singleton_runs ((task, period) must
-- be unique: it fences the leader; small), jobs (the queue: updated in place, one open job per object).

-- Partitions of each partitioned table with their bounds (NULL lower bound: MINVALUE), in the current schema.
CREATE VIEW asp_partitions AS
SELECT parent.relname::text AS parent,
       child.relname::text AS partition,
       substring(pg_get_expr(child.relpartbound, child.oid) FROM $$FROM \('([^']+)'\)$$)::timestamptz AS lower_bound,
       substring(pg_get_expr(child.relpartbound, child.oid) FROM $$TO \('([^']+)'\)$$)::timestamptz AS upper_bound
FROM pg_inherits i
JOIN pg_class parent ON parent.oid = i.inhparent
JOIN pg_class child ON child.oid = i.inhrelid
WHERE parent.relkind = 'p' AND parent.relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = current_schema());

CREATE FUNCTION asp_partition_existing(tbl text, col text, pk text) RETURNS void LANGUAGE plpgsql AS $fn$
DECLARE
    next_month timestamptz := date_trunc('month', now(), 'UTC') + interval '1 month';
BEGIN
    EXECUTE format('ALTER TABLE %I RENAME TO %I', tbl, tbl || '_legacy');
    EXECUTE format('ALTER TABLE %I RENAME CONSTRAINT %I TO %I', tbl || '_legacy', tbl || '_pkey', tbl || '_legacy_pkey');
    EXECUTE format('CREATE TABLE %I (LIKE %I INCLUDING DEFAULTS) PARTITION BY RANGE (%I)', tbl, tbl || '_legacy', col);
    EXECUTE format('ALTER TABLE %I ADD PRIMARY KEY (%s, %I)', tbl, pk, col);
    -- The legacy partition gets the same primary key (an index build; the rows stay where they are).
    EXECUTE format('ALTER TABLE %I DROP CONSTRAINT %I, ADD PRIMARY KEY (%s, %I)', tbl || '_legacy', tbl || '_legacy_pkey', pk, col);
    EXECUTE format('ALTER TABLE %I ATTACH PARTITION %I FOR VALUES FROM (MINVALUE) TO (%L)', tbl, tbl || '_legacy', next_month);
END
$fn$;

-- document_events: no foreign key to documents. A purged document does not delete its events row by row
-- (no ON DELETE CASCADE); its events go with their month, which is dropped only when none of its documents is left.
ALTER TABLE document_events DROP CONSTRAINT document_events_document_id_fkey;
ALTER INDEX document_events_doc RENAME TO document_events_legacy_doc;
SELECT asp_partition_existing('document_events', 'created_at', 'id');
CREATE INDEX document_events_doc ON document_events (document_id, id);
ALTER SEQUENCE document_events_id_seq OWNED BY document_events.id;

ALTER INDEX transmissions_at RENAME TO transmissions_legacy_at;
SELECT asp_partition_existing('transmissions', 'at', 'id');
CREATE INDEX transmissions_at ON transmissions (at);
ALTER SEQUENCE transmissions_id_seq OWNED BY transmissions.id;

ALTER INDEX webhook_events_created RENAME TO webhook_events_legacy_created;
SELECT asp_partition_existing('webhook_events', 'created_at', 'id');
ALTER TABLE webhook_events ADD FOREIGN KEY (client_id) REFERENCES clients(id);
CREATE INDEX webhook_events_created ON webhook_events (created_at);

DROP FUNCTION asp_partition_existing(text, text, text);

-- Finished jobs leave the queue for this table a week after they finished (the dead-letter window of
-- asp_jobs_dead), so the queue holds open work and recent history only.
CREATE TABLE job_history (
    id            bigint NOT NULL,
    kind          text NOT NULL,
    ref_id        uuid NOT NULL,
    client_id     uuid NOT NULL,
    priority      smallint NOT NULL,
    attempts      integer NOT NULL,
    max_attempts  integer NOT NULL,
    reclaims      integer NOT NULL,
    last_error    text,
    traceparent   text,
    run_at        timestamptz NOT NULL,
    created_at    timestamptz NOT NULL,
    done_at       timestamptz NOT NULL,
    PRIMARY KEY (id, done_at)
) PARTITION BY RANGE (done_at);
CREATE INDEX job_history_ref ON job_history (ref_id);
-- Everything finished before this month, then monthly partitions (asp::partitions creates the following ones).
DO $$
DECLARE
    m timestamptz := date_trunc('month', now(), 'UTC') + interval '1 month';
BEGIN
    EXECUTE format('CREATE TABLE job_history_legacy PARTITION OF job_history FOR VALUES FROM (MINVALUE) TO (%L)', m);
END
$$;

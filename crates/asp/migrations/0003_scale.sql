-- Horizontal scaling: every replica of every service shares this state; nothing that must agree
-- lives in a process. Tables holding only throw-away state (rate limits, concurrency slots, the shared cache)
-- are UNLOGGED: no WAL, much cheaper to update, emptied after a crash or failover, which only resets limits and
-- caches.

-- Work queue: a claim gives the job a lease (a fencing token, `lease`) until `locked_until`, extended by the
-- worker's heartbeat; a worker that dies loses the lease when it expires and another worker takes the job
-- (`reclaims` counts that). Only the holder of the current lease can record a result. Lanes per priority and
-- client give every client its share of each claim (one client's flood does not starve the others).
ALTER TABLE jobs ADD COLUMN client_id uuid NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000';
ALTER TABLE jobs ADD COLUMN priority smallint NOT NULL DEFAULT 5;
ALTER TABLE jobs ADD COLUMN lease uuid;
ALTER TABLE jobs ADD COLUMN reclaims integer NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN traceparent text;
DROP INDEX jobs_due;
CREATE INDEX jobs_lanes ON jobs (priority, client_id, run_at) WHERE done_at IS NULL;
CREATE INDEX jobs_open_ref ON jobs (ref_id) WHERE done_at IS NULL;
CREATE INDEX jobs_done ON jobs (done_at) WHERE done_at IS NOT NULL;
-- At most one open job of a kind per object: a repeated enqueue is a no-op.
CREATE UNIQUE INDEX jobs_one_open ON jobs (kind, ref_id) WHERE done_at IS NULL;

-- Leader election for singleton periodic tasks: one row per role; `token` grows with every change of holder
-- and fences the work of a stale leader.
CREATE TABLE leader_leases (
    name        text PRIMARY KEY,
    holder      text NOT NULL,
    token       bigint NOT NULL,
    expires_at  timestamptz NOT NULL
);
-- One row per run of a periodic task and period, written in the run's transaction: a period runs once, even
-- when a stale leader wakes up.
CREATE TABLE singleton_runs (
    task    text NOT NULL,
    period  text NOT NULL,
    holder  text NOT NULL,
    token   bigint NOT NULL,
    at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (task, period)
);

-- Cluster-wide rate limits: one token bucket per API key (capacity RATE_LIMIT_PER_MINUTE, refilled at that
-- rate), updated atomically by one statement per request.
CREATE UNLOGGED TABLE rate_buckets (
    key         text PRIMARY KEY,
    tokens      double precision NOT NULL,
    updated_at  timestamptz NOT NULL,
    allowed     boolean NOT NULL
);

-- Cluster-wide concurrency quotas (per client, per peer access point): a slot is a row with an expiry, so a
-- replica that dies holding slots frees them when they expire.
CREATE UNLOGGED TABLE quota_slots (
    key         text NOT NULL,
    slot        integer NOT NULL,
    holder      uuid NOT NULL,
    expires_at  timestamptz NOT NULL,
    PRIMARY KEY (key, slot)
);

-- Shared cache behind each replica's own (SMP lookups, CRLs, OCSP answers, signed SMP answers). Values are
-- checked again when read: correctness never depends on what a cache holds.
CREATE UNLOGGED TABLE shared_cache (
    key           text PRIMARY KEY,
    value         bytea NOT NULL,
    refresh_after timestamptz NOT NULL,
    expires_at    timestamptz NOT NULL
);
CREATE INDEX shared_cache_expires ON shared_cache (expires_at);

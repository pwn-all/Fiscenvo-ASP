-- The archives of official validation rules that the enabled specifications need (asp::rules), known by their SHA-256:
-- `migrate` fetches them once, every replica reads them from here.
SET LOCAL lock_timeout = '5s';

CREATE TABLE rule_archives (
    sha256 text PRIMARY KEY,
    name text NOT NULL,
    content bytea NOT NULL,
    stored_at timestamptz NOT NULL DEFAULT now()
);

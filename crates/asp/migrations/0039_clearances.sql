-- A document's clearance by the tax authority before it is sent (asp::myinvois). `document` (sealed) is what the
-- authority gets: unsigned until `signed`, then the exact bytes every attempt repeats;
-- `attempted_at` is the first of the `attempts` that may have reached the authority.
SET LOCAL lock_timeout = '5s';

CREATE TABLE clearances (
    document_id uuid PRIMARY KEY REFERENCES documents (id) ON DELETE CASCADE,
    state text NOT NULL DEFAULT 'queued' CHECK (state IN ('queued', 'submitted', 'valid', 'invalid', 'cancelled')),
    tax_id text NOT NULL,
    document bytea NOT NULL,
    signed boolean NOT NULL DEFAULT false,
    attempts integer NOT NULL DEFAULT 0,
    attempted_at timestamptz,
    submission_id text,
    authority_id text UNIQUE,
    link text,
    validated_at timestamptz,
    cancel_reason bytea
);

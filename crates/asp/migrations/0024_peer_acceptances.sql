-- Record durable signed acceptance in a separate table from `peer_refusals`: once a receiver returns a verified
-- signed AS4 Receipt for (ref_id, transmission), acceptance is monotonic — a later signed error or overlapping
-- attempt cannot downgrade it back to refused or flip a delivered document to failed, and older workers reading
-- `peer_refusals` never misinterpret an acceptance row as a refusal. The sealed receipt and transmission metadata
-- are stored alongside acceptance so crash or storage-outage recovery still reconciles through the normal
-- completion path without losing delivery evidence or monthly reporting.
-- New table only: no lock on existing tables.
SET LOCAL lock_timeout = '5s';
CREATE TABLE peer_acceptances (
    ref_id uuid NOT NULL,
    transmission text NOT NULL,
    as4_message_id text NOT NULL,
    peer_ap text NOT NULL,
    receipt bytea NOT NULL,
    accepted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (ref_id, transmission)
);

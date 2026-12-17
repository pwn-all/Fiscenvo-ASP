-- Fiscenvo-ASP schema. Document contents, status details, evidence and webhook payloads are stored sealed
-- (XChaCha20-Poly1305, key ring from ARCHIVE_KEYS); only what queries need stays in clear: identifiers,
-- states, dates.

CREATE TABLE clients (
    id              uuid PRIMARY KEY,
    name            text NOT NULL,
    webhook_url     text,
    webhook_secret  bytea,              -- sealed
    disabled        boolean NOT NULL DEFAULT false,
    created_at      timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE api_keys (
    id            text PRIMARY KEY,     -- public part of the key
    client_id     uuid NOT NULL REFERENCES clients(id),
    hash          bytea NOT NULL,       -- HMAC-SHA256(API_KEY_PEPPER, secret)
    scopes        text[] NOT NULL,
    label         text,
    created_at    timestamptz NOT NULL DEFAULT now(),
    revoked_at    timestamptz,
    last_used_at  timestamptz
);

CREATE TABLE participants (
    id             uuid PRIMARY KEY,
    client_id      uuid NOT NULL REFERENCES clients(id),
    scheme         text NOT NULL,       -- ISO 6523 ICD, 0235 = UAE TIN
    value          text NOT NULL,       -- e.g. 0235:1000000001
    name           text NOT NULL,
    country        text NOT NULL DEFAULT 'AE',
    status         text NOT NULL,       -- pending, registered, failed, deleted
    status_detail  text,
    created_at     timestamptz NOT NULL DEFAULT now(),
    updated_at     timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX participants_value ON participants (lower(value)) WHERE status <> 'deleted';

CREATE TABLE documents (
    id                uuid PRIMARY KEY,
    client_id         uuid NOT NULL REFERENCES clients(id),
    direction         text NOT NULL,    -- outbound, inbound
    state             text NOT NULL,    -- received, validated, rejected, sent, delivered, failed
    fta_state         text NOT NULL,    -- pending, reported, accepted, rejected, not_required, failed
    kind              text NOT NULL,    -- invoice, credit_note
    number            text,
    doc_uuid          text,
    issue_date        text,
    sender            text NOT NULL,
    receiver          text NOT NULL,
    doctype           text NOT NULL,
    process           text NOT NULL,
    idempotency_key   text,
    request_sha256    bytea NOT NULL,
    payload           bytea NOT NULL,   -- sealed UBL as received
    tdd               bytea,            -- sealed Tax Data Document
    sbdh_instance_id  text NOT NULL,
    tdd_instance_id   text,
    as4_message_id    text,
    peer_ap           text,             -- the other access point (certificate CN)
    mls_to            text,             -- inbound: where the sender wants the MLS (SBDH MLS_TO)
    receipt           bytea,            -- sealed AS4 receipt (delivery evidence)
    errors            bytea,            -- sealed JSON list of rule violations
    acknowledged_at   timestamptz,
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_at        timestamptz NOT NULL DEFAULT now(),
    retain_until      timestamptz NOT NULL
);
CREATE UNIQUE INDEX documents_idempotency ON documents (client_id, idempotency_key) WHERE idempotency_key IS NOT NULL;
CREATE INDEX documents_client ON documents (client_id, direction, created_at DESC);
-- The same transmission is outbound for the sender and inbound for the receiver when both are ours.
CREATE UNIQUE INDEX documents_sbdh ON documents (sbdh_instance_id, direction);
CREATE INDEX documents_tdd ON documents (tdd_instance_id);
CREATE INDEX documents_retention ON documents (retain_until);

CREATE TABLE document_events (
    id           bigserial PRIMARY KEY,
    document_id  uuid NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
    state        text NOT NULL,
    detail       bytea,                 -- sealed text
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX document_events_doc ON document_events (document_id, id);

-- Work that must survive restarts and be retried with backoff.
CREATE TABLE jobs (
    id            bigserial PRIMARY KEY,
    kind          text NOT NULL,        -- send, report, webhook, smp_register, smp_delete, mls
    ref_id        uuid NOT NULL,
    run_at        timestamptz NOT NULL DEFAULT now(),
    attempts      integer NOT NULL DEFAULT 0,
    max_attempts  integer NOT NULL,
    locked_until  timestamptz,
    last_error    text,
    done_at       timestamptz,
    created_at    timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX jobs_due ON jobs (run_at) WHERE done_at IS NULL;

CREATE TABLE webhook_events (
    id            uuid PRIMARY KEY,
    client_id     uuid NOT NULL REFERENCES clients(id),
    event         text NOT NULL,
    payload       bytea NOT NULL,       -- sealed JSON
    created_at    timestamptz NOT NULL DEFAULT now(),
    delivered_at  timestamptz,
    attempts      integer NOT NULL DEFAULT 0,
    last_error    text
);

-- AS4 duplicate detection (ebMS MessageId of every user message received).
CREATE TABLE as4_received (
    message_id   text PRIMARY KEY,
    document_id  uuid,
    received_at  timestamptz NOT NULL DEFAULT now()
);

-- One row per Peppol transmission, for the monthly Peppol Reporting (TSR and EUSR).
CREATE TABLE transmissions (
    id               bigserial PRIMARY KEY,
    at               timestamptz NOT NULL DEFAULT now(),
    direction        text NOT NULL,     -- tx, rx
    other_ap         text NOT NULL,     -- the other access point's seat id (certificate CN)
    doctype          text NOT NULL,
    process          text NOT NULL,
    transport        text NOT NULL DEFAULT 'peppol-transport-as4-v2_0',
    c1_country       text,
    c4_country       text,
    end_user         text,              -- our participant (sender for tx, receiver for rx); none for MLS
    end_user_country text
);
CREATE INDEX transmissions_at ON transmissions (at);

-- Monthly Peppol Reporting (TSR + EUSR), one row per period YYYY-MM.
CREATE TABLE peppol_reports (
    id          uuid PRIMARY KEY,
    period      text NOT NULL UNIQUE,
    created_at  timestamptz NOT NULL DEFAULT now(),
    sent_at     timestamptz
);

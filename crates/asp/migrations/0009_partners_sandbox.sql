-- Partners and the sandbox.
--
-- A partner (an ERP or accounting vendor reselling e-invoicing) owns client companies and manages them through
-- the partner API (/v1/partner) with keys of its own. A client company is either a sandbox or a production
-- account, decided when it is created and never changed: a sandbox account's documents go through the whole
-- pipeline but only to a simulated receiver and a simulated corner 5, and its participants are never published.
-- Every change here is new tables, nullable columns, or columns with a constant default (catalogue changes, no
-- table rewrite). Indexes on existing tables are built without blocking writes (0010, 0012, 0015, 0016); the new
-- foreign key is checked in 0017, outside this transaction.
SET LOCAL lock_timeout = '5s';

CREATE TABLE partners (
    id                  uuid PRIMARY KEY,
    name                text NOT NULL,
    -- May create production clients (set by the operator after vetting the partner). Sandbox clients always.
    production_allowed  boolean NOT NULL DEFAULT false,
    -- The client-key scopes this partner may grant (a subset of auth::SCOPES, set by the operator).
    grantable_scopes    text[] NOT NULL,
    disabled            boolean NOT NULL DEFAULT false,
    webhook_url         text,
    webhook_secret      bytea,              -- sealed
    created_at          timestamptz NOT NULL DEFAULT now()
);

-- Partner API keys: `fasp_partner_<id>_<secret>`, HMAC-SHA256(API_KEY_PEPPER, secret) at rest like client keys.
CREATE TABLE partner_keys (
    id            text PRIMARY KEY,
    partner_id    uuid NOT NULL REFERENCES partners(id),
    hash          bytea NOT NULL,
    scopes        text[] NOT NULL,
    label         text,
    created_at    timestamptz NOT NULL DEFAULT now(),
    revoked_at    timestamptz,
    last_used_at  timestamptz
);

ALTER TABLE clients ADD COLUMN partner_id uuid;
ALTER TABLE clients ADD CONSTRAINT clients_partner_id_fkey FOREIGN KEY (partner_id) REFERENCES partners(id) NOT VALID;
ALTER TABLE clients ADD COLUMN sandbox boolean NOT NULL DEFAULT false;

-- A sandbox account never becomes a production one (or the reverse), and a client never changes partner.
CREATE FUNCTION asp_clients_fixed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (NEW.sandbox, NEW.partner_id) IS DISTINCT FROM (OLD.sandbox, OLD.partner_id) THEN
        RAISE EXCEPTION 'a client''s sandbox flag and partner never change';
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER clients_fixed BEFORE UPDATE ON clients FOR EACH ROW EXECUTE FUNCTION asp_clients_fixed();

-- What a partner sent with a participant for the operator's check (sealed JSON; never interpreted by us).
ALTER TABLE participants ADD COLUMN evidence bytea;

-- Copied from the client when a document is stored: the job worker, the transport, the corner-5 sender and the
-- retention purge decide on the document itself.
ALTER TABLE documents ADD COLUMN sandbox boolean NOT NULL DEFAULT false;

-- Events for a partner's webhook (about one of its clients); NULL: the client's own webhook.
ALTER TABLE webhook_events ADD COLUMN partner_id uuid;

-- Who did what through the partner API and the operator's commands. Never a secret in `detail`.
CREATE TABLE audit_log (
    id          bigserial PRIMARY KEY,
    at          timestamptz NOT NULL DEFAULT now(),
    actor       text NOT NULL,              -- 'operator' or 'partner_key:<key id>'
    partner_id  uuid,
    client_id   uuid,
    action      text NOT NULL,              -- client.create, key.create, participant.verify, ...
    target      text,
    detail      jsonb
);
CREATE INDEX audit_log_partner ON audit_log (partner_id, at DESC);
CREATE INDEX audit_log_client ON audit_log (client_id, action, at DESC);

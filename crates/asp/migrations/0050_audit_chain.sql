-- The audit log shows whether somebody has touched it (asp::audit). Every entry gets its place in a chain: a MAC of
-- itself and of the entry before it, with a key that this database does not have. audit_log keeps its columns: a node
-- of the release before goes on writing entries, a trigger notes them for the chain, and the next node that adds to the
-- chain seals them.
SET LOCAL lock_timeout = '5s';

CREATE TABLE audit_chain (
    entry bigint PRIMARY KEY,               -- audit_log.id
    n     bigint UNIQUE,                    -- its place, from 1 on; NULL: not sealed yet
    key   text,                             -- which of ARCHIVE_KEYS
    mac   bytea,
    late  boolean NOT NULL DEFAULT false    -- sealed by another transaction than the one that wrote it
);

-- One row: the end of the chain, locked by whoever adds to it, and its beginning. Entries up to the id `after` were
-- there before and are in no chain.
CREATE TABLE audit_head (
    one   boolean PRIMARY KEY DEFAULT true CHECK (one),
    after bigint NOT NULL,
    since timestamptz NOT NULL DEFAULT now(),
    n     bigint NOT NULL DEFAULT 0,
    mac   bytea NOT NULL DEFAULT ''
);

CREATE FUNCTION asp_audit_chained() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO audit_chain (entry) VALUES (NEW.id);
    RETURN NULL;
END
$$;
CREATE TRIGGER audit_log_chained AFTER INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION asp_audit_chained();

-- Of a webhook's address the host only (asp::webhooks::host): what comes after it may be a secret of the receiver, and
-- a node of the release before writes all of it.
CREATE FUNCTION asp_audit_host() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.target := substring(NEW.target FROM '^[a-z]+://[^/?#]+');
    RETURN NEW;
END
$$;
CREATE TRIGGER audit_log_host BEFORE INSERT ON audit_log FOR EACH ROW WHEN (NEW.action = 'webhook.set')
    EXECUTE FUNCTION asp_audit_host();
-- (After the triggers: they have waited for the writers. And before the one below.)
UPDATE audit_log SET target = substring(target FROM '^[a-z]+://[^/?#]+') WHERE action = 'webhook.set';

-- No entry is changed, and none deleted but by the retention purge (asp::audit::purge), which says that it is one and
-- takes nothing younger than a year.
CREATE FUNCTION asp_audit_stays() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND current_setting('asp.purge', true) = 'audit_log'
       AND OLD.at < now() - interval '366 days' THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'an entry of the audit log is neither changed nor deleted';
END
$$;
CREATE TRIGGER audit_log_stays BEFORE UPDATE OR DELETE ON audit_log FOR EACH ROW EXECUTE FUNCTION asp_audit_stays();
CREATE TRIGGER audit_log_stays_whole BEFORE TRUNCATE ON audit_log EXECUTE FUNCTION asp_audit_stays();

-- (After the triggers: they have waited for the writers.)
INSERT INTO audit_head (after) SELECT coalesce(max(id), 0) FROM audit_log;
